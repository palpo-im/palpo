use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::value::to_raw_value;
use ulid::Ulid;

use crate::core::client::filter::{RoomEventFilter, UrlFilter};
use crate::core::events::room::history_visibility::{
    HistoryVisibility, RoomHistoryVisibilityEventContent,
};
use crate::core::events::room::member::{MembershipState, RoomMemberEventContent};
use crate::core::events::room::redaction::RoomRedactionEventContent;
use crate::core::events::space::child::HierarchySpaceChildEvent;
use crate::core::events::sticky::StickyDurationMs;
use crate::core::events::{
    AnyMessageLikeEvent, AnyStateEvent, AnyStrippedStateEvent, AnySyncStateEvent,
    AnySyncTimelineEvent, AnyTimelineEvent, MessageLikeEventContent, StateEvent, StateEventContent,
    StateEventType, TimelineEventType,
};
use crate::core::identifiers::*;
use crate::core::room_version_rules::{RedactionRules, RoomIdFormatVersion};
use crate::core::serde::canonical_json::{CANONICALJSON_MAX_INT, redact_content_in_place};
use crate::core::serde::{
    CanonicalJsonObject, CanonicalJsonValue, JsonObject, JsonValue, RawJson, RawJsonValue,
    default_false, to_canonical_object, to_canonical_value, validate_canonical_json,
};
use crate::core::state::{StateError, event_auth};
use crate::core::{Seqnum, UnixMillis, UserId};
use crate::data::connect;
use crate::data::room::{DbEventData, NewDbEvent};
use crate::data::schema::*;
use crate::event::{BatchToken, SeqnumQueueGuard};
use crate::room::state;
use crate::room::timeline::get_pdu;
use crate::{AppError, AppResult, MatrixError, room};

/// Unstable name of the top-level sticky object ([MSC4354]).
///
/// [MSC4354]: https://github.com/matrix-org/matrix-spec-proposals/pull/4354
pub const STICKY_KEY: &str = "msc4354_sticky";

/// Unstable name of the remaining-stickiness hint added to `unsigned` in `/sync`.
pub const STICKY_TTL_KEY: &str = "msc4354_sticky_duration_ttl_ms";

/// Matrix specification fan-in limit on `prev_events` per PDU.
pub const MAX_PREV_EVENTS: usize = 20;

/// Matrix specification fan-in limit on `auth_events` per PDU.
pub const MAX_AUTH_EVENTS: usize = 10;

/// Enforce Matrix DAG fan-in limits on raw canonical JSON before signature verification
/// or full PDU deserialization.
pub fn validate_pdu_dag_bounds(value: &CanonicalJsonObject) -> AppResult<()> {
    if let Some(prev_events) = value.get("prev_events") {
        let arr = prev_events
            .as_array()
            .ok_or_else(|| MatrixError::invalid_param("prev_events must be an array"))?;
        if arr.len() > MAX_PREV_EVENTS {
            return Err(MatrixError::invalid_param(format!(
                "PDU has {} prev_events, exceeding maximum of {MAX_PREV_EVENTS}",
                arr.len()
            ))
            .into());
        }
    }
    if let Some(auth_events) = value.get("auth_events") {
        let arr = auth_events
            .as_array()
            .ok_or_else(|| MatrixError::invalid_param("auth_events must be an array"))?;
        if arr.len() > MAX_AUTH_EVENTS {
            return Err(MatrixError::invalid_param(format!(
                "PDU has {} auth_events, exceeding maximum of {MAX_AUTH_EVENTS}",
                arr.len()
            ))
            .into());
        }
    }
    Ok(())
}

/// Content hashes of a PDU.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EventHash {
    /// The SHA-256 hash.
    pub sha256: String,
}

#[derive(Clone, Deserialize, Serialize, Debug)]
pub struct SnPduEvent {
    #[serde(flatten)]
    pub pdu: PduEvent,
    #[serde(skip_serializing)]
    pub event_sn: Seqnum,

    #[serde(skip, default)]
    pub is_outlier: bool,
    #[serde(skip, default = "default_false")]
    pub soft_failed: bool,
    #[serde(skip, default = "default_false")]
    pub is_backfill: bool,
}
impl SnPduEvent {
    pub fn new(
        pdu: PduEvent,
        event_sn: Seqnum,
        is_outlier: bool,
        soft_failed: bool,
        is_backfill: bool,
    ) -> Self {
        Self {
            pdu,
            event_sn,
            is_outlier,
            soft_failed,
            is_backfill,
        }
    }

    pub async fn user_can_see(&self, user_id: &UserId) -> AppResult<bool> {
        self.fanout_visibility(&[]).allows(user_id).await
    }

    pub(crate) fn fanout_visibility<'a>(
        &'a self,
        candidates: &'a [OwnedUserId],
    ) -> FanoutVisibility<'a> {
        FanoutVisibility {
            event: self,
            candidates,
            cache: Default::default(),
            joined: Default::default(),
        }
    }
}

enum Visibility {
    World,
    Restricted {
        frame_id: i64,
        history_visibility: HistoryVisibility,
        after_history_visibility: Option<HistoryVisibility>,
    },
}

pub(crate) struct FanoutVisibility<'a> {
    event: &'a SnPduEvent,
    candidates: &'a [OwnedUserId],
    cache: tokio::sync::OnceCell<Option<Visibility>>,
    joined: tokio::sync::OnceCell<std::collections::HashSet<String>>,
}

async fn joined_at_event(
    frame_id: i64,
    candidates: &[OwnedUserId],
) -> AppResult<std::collections::HashSet<String>> {
    let layers = state::load_frame_info_arc(frame_id).await?;
    let frame = &layers.last().expect("one state layer").full_state;
    let mut joined = std::collections::HashSet::new();
    for chunk in candidates.chunks(256) {
        let fields = room_state_fields::table
            .filter(room_state_fields::event_ty.eq("m.room.member"))
            .filter(room_state_fields::state_key.eq_any(chunk.iter().map(|id| id.as_str())))
            .select((room_state_fields::id, room_state_fields::state_key))
            .load::<(i64, String)>(&mut crate::data::db())
            .await?;
        let keys: std::collections::HashMap<_, _> = fields
            .into_iter()
            .filter_map(|(field_id, key)| {
                Some((
                    state::find_compressed_event(frame, field_id)?.event_sn(),
                    key,
                ))
            })
            .collect();
        if keys.is_empty() {
            continue;
        }
        let ids = event_points::table
            .filter(event_points::event_sn.eq_any(keys.keys().copied()))
            .select(event_points::event_id)
            .load::<OwnedEventId>(&mut crate::data::db())
            .await?;
        for pdu in crate::room::timeline::get_pdus(&ids).await? {
            if let Some(key) = keys.get(&pdu.event_sn)
                && pdu.event_ty == TimelineEventType::RoomMember
                && pdu.state_key.as_deref() == Some(key.as_str())
                && pdu.get_content::<RoomMemberEventContent>()?.membership == MembershipState::Join
            {
                joined.insert(key.clone());
            }
        }
    }
    Ok(joined)
}

/// One viewer, one room and one bounded timeline chunk. A join is reusable
/// only for the exact immutable frame that established it. Never cache an
/// event's visibility decision (sticky, rejection and expiry are per-event).
pub(crate) struct TimelineViewer<'a> {
    user: &'a UserId,
    room: &'a RoomId,
    frames: std::collections::HashMap<OwnedEventId, (Seqnum, Option<i64>, Option<i64>)>,
    joined: Option<i64>,
    membership: Option<(i64, MembershipState)>,
}

impl<'a> TimelineViewer<'a> {
    pub(crate) async fn load(user: &'a UserId, room: &'a RoomId, ids: Vec<&EventId>) -> Self {
        // Optional prefetch. A failed batch must leave the original per-event
        // error handling intact, including publication-window failures.
        let rows = event_points::table
            .filter(event_points::room_id.eq(room))
            .filter(event_points::event_id.eq_any(ids))
            .select((
                event_points::event_id,
                event_points::event_sn,
                event_points::before_frame_id,
                event_points::frame_id,
            ))
            .load::<(OwnedEventId, Seqnum, Option<i64>, Option<i64>)>(&mut crate::data::db())
            .await
            .unwrap_or_default();
        Self {
            user,
            room,
            joined: None,
            membership: None,
            frames: rows
                .into_iter()
                .map(|(id, sn, before, after)| (id, (sn, before, after)))
                .collect(),
        }
    }

    pub(crate) fn user(&self) -> &UserId {
        self.user
    }

    fn frames_for(&self, pdu: &SnPduEvent) -> Option<(Option<i64>, Option<i64>)> {
        if pdu.state_key.is_some() || pdu.room_id != self.room {
            return None;
        }
        let &(sn, before, after) = self.frames.get(&pdu.event_id)?;
        (sn == pdu.event_sn).then_some((before, after))
    }

    pub(crate) async fn allows(&mut self, pdu: &SnPduEvent) -> AppResult<bool> {
        pdu.fanout_visibility(&[])
            .allows_inner(self.user, Some(self))
            .await
    }

    pub(crate) async fn add_membership(&mut self, pdu: &mut SnPduEvent) -> AppResult<()> {
        let Some((_, Some(frame))) = self.frames_for(pdu) else {
            return pdu.add_unsigned_membership(self.user).await;
        };
        let membership = if self.joined == Some(frame) {
            MembershipState::Join
        } else if let Some((id, value)) = &self.membership
            && *id == frame
        {
            value.clone()
        } else {
            let Ok(value) = state::user_membership(frame, self.user).await else {
                return pdu.add_unsigned_membership(self.user).await;
            };
            self.membership = Some((frame, value.clone()));
            value
        };
        pdu.unsigned.insert(
            "membership".to_owned(),
            to_raw_value(&membership.to_string())?,
        );
        Ok(())
    }
}

impl FanoutVisibility<'_> {
    pub(crate) async fn allows(&self, user_id: &UserId) -> AppResult<bool> {
        self.allows_inner(user_id, None).await
    }

    async fn allows_inner(
        &self,
        user_id: &UserId,
        viewer: Option<&mut TimelineViewer<'_>>,
    ) -> AppResult<bool> {
        #[cfg(feature = "unstable-msc1763")]
        if crate::retention::is_expired(
            &self.event.event_id,
            &self.event.room_id,
            self.event.state_key.as_deref(),
            self.event.origin_server_ts,
        )
        .await?
        {
            return Ok(false);
        }
        // A policy refusal must not be bypassed by the own-membership exception.
        if self.event.rejection_reason.is_some() {
            return Ok(false);
        }
        // Clients must always be able to observe their own membership transitions.
        // In particular, a `knock` -> `leave` transition would otherwise be hidden
        // by shared history visibility because neither side is a joined membership.
        // The event only describes the requesting user's own membership/profile.
        if self.event.event_ty == TimelineEventType::RoomMember
            && self.event.state_key.as_deref() == Some(user_id.as_str())
        {
            return Ok(true);
        }
        // MSC4354: any joined user may see an event while it is sticky, regardless of
        // history visibility.
        if crate::event::sticky::user_can_see_while_sticky(self.event, user_id).await? {
            return Ok(true);
        }

        if let Some(viewer) = viewer.as_ref()
            && let Some((Some(before), _)) = viewer.frames_for(self.event)
            && viewer.joined == Some(before)
        {
            return Ok(true);
        }
        let visibility = self
            .cache
            .get_or_try_init(|| self.event.visibility())
            .await?;
        let Some(visibility) = visibility else {
            return Ok(false);
        };
        let Visibility::Restricted {
            frame_id,
            history_visibility,
            after_history_visibility,
        } = visibility
        else {
            return Ok(true);
        };
        let frame_id = *frame_id;
        // Only use actual room member PDUs selected from this immutable before-frame.
        // Current membership is insufficient for historical visibility.
        if self.candidates.len() > 1
            && self.event.state_key.is_none()
            && self.event.sticky_duration_ms().is_none()
            && self
                .joined
                .get_or_try_init(|| Box::pin(joined_at_event(frame_id, self.candidates)))
                .await?
                .contains(user_id.as_str())
        {
            return Ok(true);
        }
        let after_membership = (self.event.event_ty == TimelineEventType::RoomMember
            && self.event.state_key.as_deref() == Some(user_id.as_str()))
        .then(|| {
            self.event
                .get_content::<RoomMemberEventContent>()
                .ok()
                .map(|content| content.membership)
        })
        .flatten();
        let uses_shared_visibility = state::uses_shared_history_visibility(history_visibility)
            || after_history_visibility
                .as_ref()
                .is_some_and(state::uses_shared_history_visibility);
        let state::StateBefore::Resolved(membership) =
            state::user_membership_before(self.event, frame_id, user_id).await?
        else {
            return Ok(false);
        };
        // A user joined at the event already satisfies every non-world-readable
        // visibility rule. Avoid the considerably more expensive ancestry lookup on
        // this overwhelmingly common path.
        if membership.as_ref() == Some(&MembershipState::Join) {
            if let Some(viewer) = viewer
                && viewer
                    .frames_for(self.event)
                    .is_some_and(|(before, _)| before == Some(frame_id))
            {
                viewer.joined = Some(frame_id);
            }
            return Ok(true);
        }
        let joined_after = uses_shared_visibility
            && room::user::joined_after(
                user_id,
                &self.event.room_id,
                &self.event.event_id,
                self.event.depth,
            )
            .await?;

        Ok(
            state::history_visibility_allows(history_visibility, membership.as_ref(), joined_after)
                || after_history_visibility.as_ref().is_some_and(|visibility| {
                    state::history_visibility_allows(visibility, membership.as_ref(), joined_after)
                })
                || after_membership.as_ref().is_some_and(|membership| {
                    state::history_visibility_allows(
                        history_visibility,
                        Some(membership),
                        joined_after,
                    )
                }),
        )
    }
}

impl SnPduEvent {
    async fn visibility(&self) -> AppResult<Option<Visibility>> {
        let frame_id = match state::get_pdu_before_frame_id(&self.event_id).await {
            Ok(frame_id) => frame_id,
            // Non-state event frames have always been immutable because `save_state`
            // only rewrites events present in the state map. They are a safe fallback
            // for data written before `before_frame_id` existed. Legacy state events
            // deliberately fail closed instead of risking future-state disclosure.
            Err(e) if e.is_not_found() && self.state_key.is_none() => {
                match state::get_pdu_frame_id(&self.event_id).await {
                    Ok(frame_id) => frame_id,
                    Err(e) if e.is_not_found() => return Ok(None),
                    Err(e) => return Err(e),
                }
            }
            Err(e) if e.is_not_found() => return Ok(None),
            Err(e) => return Err(e),
        };
        let state::StateBefore::Resolved(history_visibility) =
            state::history_visibility_before(self, frame_id).await?
        else {
            return Ok(None);
        };
        let after_history_visibility = (self.event_ty == TimelineEventType::RoomHistoryVisibility)
            .then(|| {
                self.get_content::<RoomHistoryVisibilityEventContent>()
                    .map(|content| content.history_visibility)
                    .unwrap_or(HistoryVisibility::Shared)
            });
        if history_visibility == HistoryVisibility::WorldReadable
            || after_history_visibility == Some(HistoryVisibility::WorldReadable)
        {
            return Ok(Some(Visibility::World));
        }

        Ok(Some(Visibility::Restricted {
            frame_id,
            history_visibility,
            after_history_visibility,
        }))
    }

    pub async fn add_unsigned_membership(&mut self, user_id: &UserId) -> AppResult<()> {
        #[derive(Deserialize)]
        struct ExtractMemebership {
            membership: String,
        }
        let membership = if self.event_ty == TimelineEventType::RoomMember
            && self.state_key == Some(user_id.to_string())
        {
            self.get_content::<ExtractMemebership>()
                .map(|m| m.membership)
                .ok()
        } else if let Ok(frame_id) = crate::event::get_frame_id(&self.room_id, self.event_sn).await
        {
            state::user_membership(frame_id, user_id)
                .await
                .ok()
                .map(|m| m.to_string())
        } else {
            None
        };
        if let Some(membership) = membership {
            self.unsigned.insert(
                "membership".to_owned(),
                to_raw_value(&membership).expect("should always work"),
            );
        } else {
            self.unsigned.insert(
                "membership".to_owned(),
                to_raw_value("leave").expect("should always work"),
            );
        }
        Ok(())
    }

    pub fn from_canonical_object(
        room_id: &RoomId,
        event_id: &EventId,
        event_sn: Seqnum,
        json: CanonicalJsonObject,
        is_outlier: bool,
        soft_failed: bool,
        is_backfill: bool,
    ) -> Result<Self, serde_json::Error> {
        let pdu = PduEvent::from_canonical_object(room_id, event_id, json)?;
        Ok(Self::new(
            pdu,
            event_sn,
            is_outlier,
            soft_failed,
            is_backfill,
        ))
    }

    pub fn from_json_value(
        room_id: &RoomId,
        event_id: &EventId,
        event_sn: Seqnum,
        json: JsonValue,
        is_outlier: bool,
        soft_failed: bool,
        is_backfill: bool,
    ) -> AppResult<Self> {
        let pdu = PduEvent::from_json_value(room_id, event_id, json)?;
        Ok(Self::new(
            pdu,
            event_sn,
            is_outlier,
            soft_failed,
            is_backfill,
        ))
    }

    pub fn into_inner(self) -> PduEvent {
        self.pdu
    }

    pub fn live_token(&self) -> BatchToken {
        BatchToken::Live {
            stream_ordering: self.event_sn,
        }
    }
    pub fn historic_token(&self) -> BatchToken {
        BatchToken::Historic {
            stream_ordering: if self.is_backfill {
                -self.event_sn
            } else {
                self.event_sn
            },
            topological_ordering: self.depth as i64,
        }
    }
    pub fn prev_historic_token(&self) -> BatchToken {
        BatchToken::Historic {
            stream_ordering: if self.is_backfill {
                -self.event_sn - 1
            } else {
                self.event_sn - 1
            },
            topological_ordering: self.depth as i64,
        }
    }
}
impl AsRef<PduEvent> for SnPduEvent {
    fn as_ref(&self) -> &PduEvent {
        &self.pdu
    }
}
impl AsMut<PduEvent> for SnPduEvent {
    fn as_mut(&mut self) -> &mut PduEvent {
        &mut self.pdu
    }
}
impl DerefMut for SnPduEvent {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.pdu
    }
}
impl Deref for SnPduEvent {
    type Target = PduEvent;

    fn deref(&self) -> &Self::Target {
        &self.pdu
    }
}
// impl TryFrom<(PduEvent, Option<Seqnum>)> for SnPduEvent {
//     type Error = AppError;

//     fn try_from((pdu, event_sn): (PduEvent, Option<Seqnum>)) -> Result<Self, Self::Error> {
//         if let Some(sn) = event_sn {
//             Ok(SnPduEvent::new(pdu, sn))
//         } else {
//             Err(AppError::internal(
//                 "Cannot convert PDU without event_sn to SnPduEvent.",
//             ))
//         }
//     }
// }
impl crate::core::state::Event for SnPduEvent {
    type Id = OwnedEventId;

    fn event_id(&self) -> &Self::Id {
        &self.event_id
    }

    fn room_id(&self) -> &RoomId {
        &self.room_id
    }

    fn sender(&self) -> &UserId {
        &self.sender
    }

    fn event_type(&self) -> &TimelineEventType {
        &self.event_ty
    }

    fn content(&self) -> &RawJsonValue {
        &self.content
    }

    fn origin_server_ts(&self) -> UnixMillis {
        self.origin_server_ts
    }

    fn state_key(&self) -> Option<&str> {
        self.state_key.as_deref()
    }

    fn prev_events(&self) -> &[Self::Id] {
        self.prev_events.deref()
    }

    fn auth_events(&self) -> &[Self::Id] {
        self.auth_events.deref()
    }

    fn redacts(&self) -> Option<&Self::Id> {
        self.redacts.as_ref()
    }

    fn rejected(&self) -> bool {
        self.pdu.rejected()
    }
}

// These impl's allow us to dedup state snapshots when resolving state
// for incoming events (federation/send/{txn}).
impl Eq for SnPduEvent {}
impl PartialEq for SnPduEvent {
    fn eq(&self, other: &Self) -> bool {
        self.event_id == other.event_id
    }
}
impl PartialOrd for SnPduEvent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        // self.event_id.partial_cmp(&other.event_id)
        Some(self.cmp(other))
    }
}
impl Ord for SnPduEvent {
    fn cmp(&self, other: &Self) -> Ordering {
        self.event_id.cmp(&other.event_id)
    }
}

#[derive(Clone, Deserialize, Serialize, Debug)]
pub struct PduEvent {
    pub event_id: OwnedEventId,
    #[serde(rename = "type")]
    pub event_ty: TimelineEventType,
    pub room_id: OwnedRoomId,
    pub sender: OwnedUserId,
    pub origin_server_ts: UnixMillis,
    pub content: Box<RawJsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_key: Option<String>,
    #[serde(default)]
    pub prev_events: Vec<OwnedEventId>,
    pub depth: u64,
    #[serde(default)]
    pub auth_events: Vec<OwnedEventId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redacts: Option<OwnedEventId>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unsigned: BTreeMap<String, Box<RawJsonValue>>,
    pub hashes: EventHash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signatures: Option<Box<RawJsonValue>>, /* BTreeMap<Box<ServerName>,
                                                * BTreeMap<ServerSigningKeyId, String>> */
    #[serde(default, flatten, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_data: BTreeMap<String, JsonValue>,

    #[serde(skip, default)]
    pub rejection_reason: Option<String>,

    // Trusted local provenance, never accepted from or emitted into event JSON.
    #[serde(skip)]
    pub(crate) transaction_device: Option<OwnedDeviceId>,
    #[serde(skip)]
    pub(crate) transaction_endpoint: Option<String>,
    #[serde(skip)]
    pub(crate) thread_participants: std::collections::BTreeSet<OwnedUserId>,
    /// The latest reply of the thread this event starts, as the user it names may see it now.
    /// The reply stored with the event is the one that was sent, whoever reads the event.
    #[serde(skip)]
    pub(crate) thread_latest: Option<(OwnedUserId, JsonValue)>,
    /// The version of the room, known for a redaction only: it decides which `redacts` field
    /// holds the target.
    #[serde(skip)]
    pub(crate) redaction_room_version: Option<RoomVersionId>,
}

impl PduEvent {
    #[tracing::instrument]
    pub fn redact(&mut self, reason: &PduEvent) -> AppResult<()> {
        self.redact_with_rules(&RedactionRules::V11, reason)
    }

    #[tracing::instrument]
    pub fn redact_for_version(
        &mut self,
        room_version: &RoomVersionId,
        reason: &PduEvent,
    ) -> AppResult<()> {
        let rules = room::get_version_rules(room_version)
            .map(|r| r.redaction)
            .unwrap_or(RedactionRules::V11);
        self.redact_with_rules(&rules, reason)
    }

    #[tracing::instrument]
    pub fn redact_with_rules(
        &mut self,
        rules: &RedactionRules,
        reason: &PduEvent,
    ) -> AppResult<()> {
        let mut content = match to_canonical_object(&self.content) {
            Ok(content) => content,
            Err(_) => {
                // Pre-v6 rooms may carry non-canonical floats in unretained fields.
                let raw = self
                    .get_content::<BTreeMap<String, JsonValue>>()
                    .map_err(|_| AppError::internal("PDU in db has invalid content."))?;
                raw.into_iter()
                    .filter_map(|(k, v)| to_canonical_value(v).ok().map(|v| (k, v)))
                    .collect()
            }
        };
        redact_content_in_place(&mut content, rules, self.event_ty.to_string())
            .map_err(|_| AppError::internal("PDU in db has invalid content."))?;

        // Top-level `redacts` is never retained on a redacted event; in room versions
        // 11+, `content.redacts` is retained by `redact_content_in_place` instead.
        self.redacts = None;

        // Keep the local scheduling reference available to the sender after redaction.
        self.unsigned.retain(|key, _| key == STORED_DELAY_ID_KEY);
        self.unsigned.insert(
            "redacted_because".to_owned(),
            to_raw_value(reason).expect("to_raw_value(PduEvent) always works"),
        );

        // MSC4354 leaves the sticky object unprotected from redaction: a redacted sticky
        // event is an ordinary event. Top-level `origin`, `membership`, and `prev_state`
        // are retained only prior to room version 11.
        self.extra_data.remove(STICKY_KEY);
        self.extra_data.retain(|key, _| {
            rules.keep_origin_membership_prev_state
                && matches!(key.as_str(), "origin" | "membership" | "prev_state")
        });
        self.thread_latest = None;

        self.content = to_raw_value(&content).expect("to string always works");

        Ok(())
    }

    pub fn redacts_id(&self, room_version: &RoomVersionId) -> Option<OwnedEventId> {
        use RoomVersionId::*;

        if self.event_ty != TimelineEventType::RoomRedaction || self.state_key.is_some() {
            return None;
        }

        let content_redacts = room_version
            .rules()
            .map(|rules| rules.redaction.content_field_redacts)
            .unwrap_or(!matches!(
                *room_version,
                V1 | V2 | V3 | V4 | V5 | V6 | V7 | V8 | V9 | V10
            ));

        if content_redacts {
            self.get_content::<RoomRedactionEventContent>()
                .ok()?
                .redacts
        } else {
            self.redacts.clone()
        }
    }

    /// The event a redaction removes, for the top level of the formats clients are sent.
    ///
    /// Since room version 11 the signed event names it in `content.redacts` only. The
    /// Client-Server API asks for a copy at the top level, and Element Web reads just that one.
    /// The copy follows the room version, so it is always the target this server acts on.
    fn client_redacts(&self) -> Option<OwnedEventId> {
        match &self.redaction_room_version {
            Some(room_version) => self.redacts_id(room_version),
            None => self.redacts.clone(),
        }
    }

    /// Strip unsigned metadata which is only visible to the event sender.
    pub fn remove_sender_only_unsigned(&mut self) -> AppResult<()> {
        self.unsigned.remove("transaction_id");
        self.unsigned.remove(STORED_DELAY_ID_KEY);
        self.unsigned.remove(DELAY_ID_KEY);
        Ok(())
    }

    fn unsigned_for_recipient(
        &self,
        recipient: &UserId,
        device_id: Option<&DeviceId>,
    ) -> Cow<'_, BTreeMap<String, Box<RawJsonValue>>> {
        let is_sender = self.sender == recipient;
        let originating_device =
            is_sender && device_id.is_some() && self.transaction_device.as_deref() == device_id;
        if originating_device
            && !self.unsigned.contains_key(STORED_DELAY_ID_KEY)
            && !self.unsigned.contains_key(DELAY_ID_KEY)
            && !self.unsigned.contains_key("redacted_because")
            && !self.unsigned.contains_key("m.relations")
        {
            Cow::Borrowed(&self.unsigned)
        } else {
            let mut unsigned = self.unsigned_without_transaction_id();
            if originating_device && let Some(txn) = self.unsigned.get("transaction_id") {
                unsigned.insert("transaction_id".into(), txn.clone());
            }
            // MSC4140: the delay id is visible to every device of the sender.
            if is_sender && let Some(delay_id) = self.unsigned.get(STORED_DELAY_ID_KEY) {
                unsigned.insert(DELAY_ID_KEY.into(), delay_id.clone());
                unsigned.insert(STORED_DELAY_ID_KEY.into(), delay_id.clone());
            }
            // A thread's summary goes to the user its latest reply was checked for.
            if let Some((reader, latest)) = &self.thread_latest
                && *reader == recipient
                && let Some(mut thread) = self.stored_thread_summary()
            {
                let mut latest = latest.clone();
                strip_embedded_metadata(&mut latest);
                thread.insert("latest_event".into(), latest);
                thread.insert(
                    "current_user_participated".into(),
                    JsonValue::Bool(
                        self.sender == recipient || self.thread_participants.contains(recipient),
                    ),
                );
                let mut relations = unsigned
                    .get("m.relations")
                    .and_then(|raw| serde_json::from_str::<JsonObject>(raw.get()).ok())
                    .unwrap_or_default();
                relations.insert("m.thread".into(), JsonValue::Object(thread));
                unsigned.insert(
                    "m.relations".into(),
                    to_raw_value(&relations).expect("relations serialize"),
                );
            }
            Cow::Owned(unsigned)
        }
    }

    fn unsigned_without_transaction_id(&self) -> BTreeMap<String, Box<RawJsonValue>> {
        self.filtered_unsigned(true)
    }

    fn filtered_unsigned(&self, for_client: bool) -> BTreeMap<String, Box<RawJsonValue>> {
        let mut unsigned = self.unsigned.clone();
        unsigned.remove("transaction_id");
        unsigned.remove(STORED_DELAY_ID_KEY);
        unsigned.remove(DELAY_ID_KEY);
        // Embedded events have independent senders and devices. Old stored bundles
        // may predate the privacy filtering at their creation sites.
        for key in ["redacted_because", "m.relations"] {
            if let Some(raw) = unsigned.remove(key)
                && let Ok(mut value) = serde_json::from_str::<JsonValue>(raw.get())
            {
                strip_embedded_metadata(&mut value);
                // As in `client_redacts`: this event is what the redaction inside it removed.
                if for_client && key == "redacted_because" && value["type"] == "m.room.redaction" {
                    value["redacts"] = json!(self.event_id);
                }
                // The summary of a thread holds its latest reply, which not everyone who is
                // sent this event may see: `unsigned_for_recipient` adds it for a user it
                // was checked for.
                if key == "m.relations"
                    && let Some(relations) = value.as_object_mut()
                {
                    relations.remove("m.thread");
                    if relations.is_empty() {
                        continue;
                    }
                }
                unsigned.insert(key.into(), to_raw_value(&value).expect("valid JSON"));
            }
        }
        unsigned
    }

    /// The summary of the thread this event starts, as it is stored with the event.
    fn stored_thread_summary(&self) -> Option<JsonObject> {
        let relations: JsonValue =
            serde_json::from_str(self.unsigned.get("m.relations")?.get()).ok()?;
        relations.get("m.thread")?.as_object().cloned()
    }

    /// Decide what `recipient` is shown of the thread this event starts.
    ///
    /// The summary stored with a thread's first event holds the latest reply as it was sent.
    /// A user may see the first event and not that reply, and the reply may have been redacted
    /// since. So an event goes out without the summary unless this found the reply to be one
    /// that `recipient` may see, and the summary then holds the reply as it is now.
    ///
    /// A reply that cannot be loaded or checked leaves the event without the summary: the
    /// request that serves the first event does not fail for it.
    pub(crate) async fn load_thread_summary_for(&mut self, recipient: &UserId) {
        self.thread_latest = None;
        let Some(latest_id) = self.stored_thread_summary().and_then(|thread| {
            let id = thread.get("latest_event")?.get("event_id")?.clone();
            serde_json::from_value::<OwnedEventId>(id).ok()
        }) else {
            return;
        };
        let Ok(latest) = get_pdu(&latest_id).await else {
            return;
        };
        if latest.room_id != self.room_id
            || latest.is_outlier
            || latest.soft_failed
            || crate::event::is_ignored_sender_pdu(&latest, recipient).await
            || !latest.user_can_see(recipient).await.unwrap_or(false)
        {
            return;
        }
        let latest = latest.to_message_like_event_without_transaction_id();
        self.thread_latest = serde_json::from_str(latest.as_str())
            .ok()
            .map(|latest| (recipient.to_owned(), latest));
    }

    fn transaction_metadata(&self) -> Option<JsonValue> {
        if self.transaction_device.is_none() && self.transaction_endpoint.is_none() {
            return None;
        }
        let txn: OwnedTransactionId =
            serde_json::from_str(self.unsigned.get("transaction_id")?.get()).ok()?;
        Some(
            json!({"transaction_device": self.transaction_device, "transaction_endpoint": self.transaction_endpoint,
                "transaction_id": txn, "transaction_user": self.sender}),
        )
    }

    /// Hydrate device provenance, thread participation and the room version of a redaction
    /// from trusted local state.
    pub(crate) async fn load_client_metadata(&mut self) -> AppResult<()> {
        let room_version = if self.event_ty == TimelineEventType::RoomRedaction {
            // Not `room::get_version`: it may load the create event, and so end up here again.
            rooms::table
                .find(&self.room_id)
                .select(rooms::version)
                .first::<String>(&mut connect())
                .await
                .optional()?
                .and_then(|version| RoomVersionId::try_from(version.as_str()).ok())
        } else {
            None
        };
        self.load_client_metadata_with_room_version(room_version, None)
            .await
    }

    pub(crate) async fn load_client_metadata_with_room_version(
        &mut self,
        room_version: Option<RoomVersionId>,
        metadata: Option<&JsonValue>,
    ) -> AppResult<()> {
        self.redaction_room_version = if self.event_ty == TimelineEventType::RoomRedaction {
            room_version
        } else {
            None
        };
        self.transaction_device = None;
        if let Some(txn_id) = self.unsigned.get("transaction_id")
            && let Ok(txn_id) = serde_json::from_str::<OwnedTransactionId>(txn_id.get())
        {
            use crate::data::room::transaction_id;
            self.transaction_device =
                transaction_id::transaction_device(metadata, &self.sender, &txn_id);
            if self.transaction_device.is_none() {
                self.transaction_device = transaction_id::get_event_device(
                    &txn_id,
                    &self.sender,
                    &self.room_id,
                    &self.event_id,
                )
                .await?;
            }
        }
        self.thread_participants.clear();
        if self
            .unsigned
            .get("m.relations")
            .and_then(|raw| serde_json::from_str::<JsonValue>(raw.get()).ok())
            .is_some_and(|relations| relations.get("m.thread").is_some())
        {
            self.thread_participants =
                crate::data::room::thread_participants(&self.room_id, &self.event_id).await?;
        }
        Ok(())
    }

    pub fn add_age(&mut self) -> AppResult<()> {
        let now: i128 = UnixMillis::now().get().into();
        let then: i128 = self.origin_server_ts.get().into();
        let age = now.saturating_sub(then);

        self.unsigned
            .insert("age".to_owned(), to_raw_value(&age).unwrap());

        Ok(())
    }

    fn to_sync_room_event_with_unsigned(
        &self,
        unsigned: &BTreeMap<String, Box<RawJsonValue>>,
    ) -> RawJson<AnySyncTimelineEvent> {
        let mut json = json!({
            "content": self.content,
            "type": self.event_ty,
            "event_id": *self.event_id,
            "sender": self.sender,
            "origin_server_ts": self.origin_server_ts,
        });

        if !unsigned.is_empty() {
            json["unsigned"] = json!(unsigned);
        }
        if let Some(state_key) = &self.state_key {
            json["state_key"] = json!(state_key);
        }
        if let Some(redacts) = self.client_redacts() {
            json["redacts"] = json!(redacts);
        }
        if let Some(sticky) = self.sticky_object() {
            json[STICKY_KEY] = sticky;
        }

        serde_json::from_value(json).expect("RawJson::from_value always works")
    }

    pub fn to_sync_room_event_for(
        &self,
        recipient: &UserId,
        device_id: Option<&DeviceId>,
    ) -> RawJson<AnySyncTimelineEvent> {
        self.to_sync_room_event_with_unsigned(
            self.unsigned_for_recipient(recipient, device_id).as_ref(),
        )
    }

    pub fn to_sync_room_event_without_transaction_id(&self) -> RawJson<AnySyncTimelineEvent> {
        self.to_sync_room_event_with_unsigned(&self.unsigned_without_transaction_id())
    }

    fn to_room_event_with_unsigned(
        &self,
        unsigned: &BTreeMap<String, Box<RawJsonValue>>,
    ) -> RawJson<AnyTimelineEvent> {
        let age = UnixMillis::now()
            .get()
            .saturating_sub(self.origin_server_ts.get());
        let mut data = json!({
            "content": self.content,
            "type": self.event_ty,
            "event_id": *self.event_id,
            "sender": self.sender,
            "origin_server_ts": self.origin_server_ts,
            "room_id": self.room_id,
        });

        if unsigned.is_empty() {
            data["unsigned"] = json!({ "age": age });
        } else {
            let mut unsigned_json = json!(unsigned);
            unsigned_json["age"] = json!(age);
            data["unsigned"] = unsigned_json;
        }
        if let Some(state_key) = &self.state_key {
            data["state_key"] = json!(state_key);
        }
        if let Some(redacts) = self.client_redacts() {
            data["redacts"] = json!(redacts);
        }
        if let Some(sticky) = self.sticky_object() {
            data[STICKY_KEY] = sticky;
        }

        serde_json::from_value(data).expect("RawJson::from_value always works")
    }

    pub fn to_room_event_for(
        &self,
        recipient: &UserId,
        device_id: Option<&DeviceId>,
    ) -> RawJson<AnyTimelineEvent> {
        self.to_room_event_with_unsigned(self.unsigned_for_recipient(recipient, device_id).as_ref())
    }

    pub fn to_room_event_without_transaction_id(&self) -> RawJson<AnyTimelineEvent> {
        self.to_room_event_with_unsigned(&self.unsigned_without_transaction_id())
    }

    fn to_message_like_event_with_unsigned(
        &self,
        unsigned: &BTreeMap<String, Box<RawJsonValue>>,
        redacts: Option<&EventId>,
    ) -> RawJson<AnyMessageLikeEvent> {
        let mut data = json!({
            "content": self.content,
            "type": self.event_ty,
            "event_id": *self.event_id,
            "sender": self.sender,
            "origin_server_ts": self.origin_server_ts,
            "room_id": self.room_id,
        });

        if !unsigned.is_empty() {
            data["unsigned"] = json!(unsigned);
        }
        if let Some(state_key) = &self.state_key {
            data["state_key"] = json!(state_key);
        }
        if let Some(redacts) = redacts {
            data["redacts"] = json!(redacts);
        }
        if let Some(sticky) = self.sticky_object() {
            data[STICKY_KEY] = sticky;
        }

        serde_json::from_value(data).expect("RawJson::from_value always works")
    }

    pub fn to_message_like_event_for(
        &self,
        recipient: &UserId,
        device_id: Option<&DeviceId>,
    ) -> RawJson<AnyMessageLikeEvent> {
        self.to_message_like_event_with_unsigned(
            self.unsigned_for_recipient(recipient, device_id).as_ref(),
            self.client_redacts().as_deref(),
        )
    }

    pub fn to_message_like_event_without_transaction_id(&self) -> RawJson<AnyMessageLikeEvent> {
        self.to_message_like_event_with_unsigned(
            &self.unsigned_without_transaction_id(),
            self.client_redacts().as_deref(),
        )
    }

    /// Persist a shared reply without adding client-only redaction fields.
    pub(crate) fn to_stored_thread_reply(&self) -> RawJson<AnyMessageLikeEvent> {
        self.to_message_like_event_with_unsigned(
            &self.filtered_unsigned(false),
            self.redacts.as_deref(),
        )
    }

    #[tracing::instrument]
    pub fn to_state_event_with_sender_only_unsigned(&self) -> RawJson<AnyStateEvent> {
        serde_json::from_value(self.to_state_event_value_with_unsigned(&self.unsigned))
            .expect("RawJson::from_value always works")
    }

    pub fn to_state_event_for(
        &self,
        recipient: &UserId,
        device_id: Option<&DeviceId>,
    ) -> RawJson<AnyStateEvent> {
        serde_json::from_value(self.to_state_event_value_with_unsigned(
            self.unsigned_for_recipient(recipient, device_id).as_ref(),
        ))
        .expect("RawJson::from_value always works")
    }

    fn to_state_event_value_with_unsigned(
        &self,
        unsigned: &BTreeMap<String, Box<RawJsonValue>>,
    ) -> JsonValue {
        let JsonValue::Object(mut data) = json!({
            "content": self.content,
            "type": self.event_ty,
            "event_id": *self.event_id,
            "sender": self.sender,
            "origin_server_ts": self.origin_server_ts,
            "room_id": self.room_id,
            "state_key": self.state_key,
        }) else {
            panic!("Invalid JSON value, never happened!");
        };

        if !unsigned.is_empty() {
            data.insert("unsigned".into(), json!(unsigned));
        }

        for (key, value) in &self.extra_data {
            // The sticky object goes through validation below rather than being copied
            // verbatim, so a malformed annotation is not echoed back to clients.
            if key != STICKY_KEY && !data.contains_key(key) {
                data.insert(key.clone(), value.clone());
            }
        }
        if let Some(sticky) = self.sticky_object() {
            data.insert(STICKY_KEY.to_owned(), sticky);
        }

        JsonValue::Object(data)
    }

    pub fn to_state_event_value_for(
        &self,
        recipient: &UserId,
        device_id: Option<&DeviceId>,
    ) -> JsonValue {
        self.to_state_event_value_with_unsigned(
            self.unsigned_for_recipient(recipient, device_id).as_ref(),
        )
    }

    fn to_sync_state_event_with_unsigned(
        &self,
        unsigned: &BTreeMap<String, Box<RawJsonValue>>,
    ) -> RawJson<AnySyncStateEvent> {
        let mut data = json!({
            "content": self.content,
            "type": self.event_ty,
            "event_id": *self.event_id,
            "sender": self.sender,
            "origin_server_ts": self.origin_server_ts,
            "state_key": self.state_key,
        });

        if !unsigned.is_empty() {
            data["unsigned"] = json!(unsigned);
        }
        if let Some(sticky) = self.sticky_object() {
            data[STICKY_KEY] = sticky;
        }

        serde_json::from_value(data).expect("RawJson::from_value always works")
    }

    pub fn to_sync_state_event_for(
        &self,
        recipient: &UserId,
        device_id: Option<&DeviceId>,
    ) -> RawJson<AnySyncStateEvent> {
        self.to_sync_state_event_with_unsigned(
            self.unsigned_for_recipient(recipient, device_id).as_ref(),
        )
    }

    #[tracing::instrument]
    pub async fn to_stripped_state_event(&self) -> RawJson<AnyStrippedStateEvent> {
        let data = json!({
            "content": self.content,
            "type": self.event_ty,
            "sender": self.sender,
            "state_key": self.state_key,
        });

        serde_json::from_value(data).expect("RawJson::from_value always works")
    }

    #[tracing::instrument]
    pub fn to_stripped_space_child_event(&self) -> RawJson<HierarchySpaceChildEvent> {
        let data = json!({
            "content": self.content,
            "type": self.event_ty,
            "sender": self.sender,
            "state_key": self.state_key,
            "origin_server_ts": self.origin_server_ts,
        });

        serde_json::from_value(data).expect("RawJson::from_value always works")
    }

    #[tracing::instrument]
    pub fn to_member_event_for(
        &self,
        recipient: &UserId,
        device_id: Option<&DeviceId>,
    ) -> RawJson<StateEvent<RoomMemberEventContent>> {
        let unsigned = self.unsigned_for_recipient(recipient, device_id);
        let mut data = json!({
            "content": self.content,
            "type": self.event_ty,
            "event_id": *self.event_id,
            "sender": self.sender,
            "origin_server_ts": self.origin_server_ts,
            "redacts": self.redacts,
            "room_id": self.room_id,
            "state_key": self.state_key,
        });

        if !unsigned.is_empty() {
            data["unsigned"] = json!(unsigned);
        }
        if let Some(sticky) = self.sticky_object() {
            data[STICKY_KEY] = sticky;
        }

        serde_json::from_value(data).expect("RawJson::from_value always works")
    }

    pub fn from_canonical_object(
        room_id: &RoomId,
        event_id: &EventId,
        mut json: CanonicalJsonObject,
    ) -> Result<Self, serde_json::Error> {
        json.insert("room_id".to_owned(), room_id.as_str().into());
        json.insert(
            "event_id".to_owned(),
            CanonicalJsonValue::String(event_id.as_str().to_owned()),
        );

        serde_json::from_value(serde_json::to_value(json).expect("valid JSON"))
    }

    pub fn from_json_value(
        room_id: &RoomId,
        event_id: &EventId,
        json: JsonValue,
    ) -> AppResult<Self> {
        if let JsonValue::Object(mut obj) = json {
            obj.insert("event_id".to_owned(), event_id.as_str().into());
            obj.insert("room_id".to_owned(), room_id.as_str().into());

            serde_json::from_value(serde_json::Value::Object(obj)).map_err(Into::into)
        } else {
            Err(AppError::public("invalid json value"))
        }
    }

    pub fn get_content<T>(&self) -> Result<T, serde_json::Error>
    where
        T: for<'de> Deserialize<'de>,
    {
        serde_json::from_str(self.content.get())
    }

    /// The sticky duration of this event, if it is a valid sticky event ([MSC4354]).
    ///
    /// Returns `None` for a malformed or out-of-range `msc4354_sticky` object: an invalid
    /// sticky annotation makes the event ordinary rather than making it invalid, so that a
    /// peer cannot get an event rejected by attaching nonsense to it.
    ///
    /// [MSC4354]: https://github.com/matrix-org/matrix-spec-proposals/pull/4354
    pub fn sticky_duration_ms(&self) -> Option<StickyDurationMs> {
        let duration = self.extra_data.get(STICKY_KEY)?.get("duration_ms")?;
        // Only unsigned integers within range; floats and negatives are not durations.
        let duration = duration.as_u64()?;
        if duration > StickyDurationMs::MAX as u64 {
            return None;
        }
        Some(StickyDurationMs::new_clamped(duration))
    }

    /// The `msc4354_sticky` object to expose to clients, if the event is sticky.
    ///
    /// Built from the validated duration rather than copied from `extra_data`, so an
    /// out-of-range or malformed annotation is not echoed back as if the server had
    /// accepted it.
    pub fn sticky_object(&self) -> Option<JsonValue> {
        self.sticky_duration_ms()
            .map(|duration| json!({ "duration_ms": duration.get() }))
    }

    /// The instant at which this event stops being sticky.
    ///
    /// The start of the sticky window is `min(received_at, origin_server_ts)`, so a sender
    /// with a clock set in the future cannot extend how long its events stay sticky.
    pub fn sticky_expires_at(&self, received_at: UnixMillis) -> Option<UnixMillis> {
        let duration = self.sticky_duration_ms()?;
        let start = received_at.0.min(self.origin_server_ts.0);
        Some(UnixMillis(start.saturating_add(duration.get() as u64)))
    }

    pub fn check_dag_bounds(&self) -> AppResult<()> {
        if self.prev_events.len() > MAX_PREV_EVENTS {
            return Err(MatrixError::invalid_param(format!(
                "PDU has {} prev_events, exceeding maximum of {MAX_PREV_EVENTS}",
                self.prev_events.len()
            ))
            .into());
        }
        if self.auth_events.len() > MAX_AUTH_EVENTS {
            return Err(MatrixError::invalid_param(format!(
                "PDU has {} auth_events, exceeding maximum of {MAX_AUTH_EVENTS}",
                self.auth_events.len()
            ))
            .into());
        }
        Ok(())
    }

    pub fn is_room_state(&self) -> bool {
        self.state_key.as_deref() == Some("")
    }
    pub fn is_user_state(&self) -> bool {
        self.state_key.is_some() && self.state_key.as_deref() != Some("")
    }

    pub fn can_pass_filter(&self, filter: &RoomEventFilter) -> bool {
        let event_type = self.event_ty.to_string();
        if filter
            .not_types
            .iter()
            .any(|pattern| crate::event::search::event_type_matches(pattern, &event_type))
        {
            return false;
        }
        if filter.not_rooms.contains(&self.room_id) {
            return false;
        }
        if filter.not_senders.contains(&self.sender) {
            return false;
        }

        if let Some(rooms) = &filter.rooms
            && !rooms.contains(&self.room_id)
        {
            return false;
        }
        if let Some(senders) = &filter.senders
            && !senders.contains(&self.sender)
        {
            return false;
        }
        if let Some(types) = &filter.types
            && !types
                .iter()
                .any(|pattern| crate::event::search::event_type_matches(pattern, &event_type))
        {
            return false;
        }
        if let Some(url_filter) = &filter.url_filter {
            let wants_url = matches!(url_filter, UrlFilter::EventsWithUrl);
            if self.contains_url() != wants_url {
                return false;
            }
        }

        true
    }

    /// Whether the event's `content` has a `url` key, which is what the `contains_url`
    /// filter option matches on. This is the same test the `events.contains_url` column
    /// is populated with.
    pub fn contains_url(&self) -> bool {
        serde_json::from_str::<BTreeMap<String, serde::de::IgnoredAny>>(self.content.get())
            .is_ok_and(|content| content.contains_key("url"))
    }
}

impl crate::core::state::Event for PduEvent {
    type Id = OwnedEventId;

    fn event_id(&self) -> &Self::Id {
        &self.event_id
    }

    fn room_id(&self) -> &RoomId {
        &self.room_id
    }

    fn sender(&self) -> &UserId {
        &self.sender
    }

    fn event_type(&self) -> &TimelineEventType {
        &self.event_ty
    }

    fn content(&self) -> &RawJsonValue {
        &self.content
    }

    fn origin_server_ts(&self) -> UnixMillis {
        self.origin_server_ts
    }

    fn state_key(&self) -> Option<&str> {
        self.state_key.as_deref()
    }

    fn prev_events(&self) -> &[Self::Id] {
        self.prev_events.deref()
    }

    fn auth_events(&self) -> &[Self::Id] {
        self.auth_events.deref()
    }

    fn redacts(&self) -> Option<&Self::Id> {
        self.redacts.as_ref()
    }

    fn rejected(&self) -> bool {
        self.rejection_reason.is_some()
    }
}

// These impl's allow us to dedup state snapshots when resolving state
// for incoming events (federation/send/{txn}).
impl Eq for PduEvent {}
impl PartialEq for PduEvent {
    fn eq(&self, other: &Self) -> bool {
        self.event_id == other.event_id
    }
}
impl PartialOrd for PduEvent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        // self.event_id.partial_cmp(&other.event_id)
        Some(self.cmp(other))
    }
}
impl Ord for PduEvent {
    fn cmp(&self, other: &Self) -> Ordering {
        self.event_id.cmp(&other.event_id)
    }
}

/// Build the start of a PDU in order to add it to the Database.
#[derive(Debug, Deserialize)]
pub struct PduBuilder {
    #[serde(rename = "type")]
    pub event_type: TimelineEventType,
    pub content: Box<RawJsonValue>,
    #[serde(default)]
    pub unsigned: BTreeMap<String, Box<RawJsonValue>>,
    pub state_key: Option<String>,
    pub redacts: Option<OwnedEventId>,
    pub timestamp: Option<UnixMillis>,
    /// Authenticated local provenance; never accept this field from JSON.
    #[serde(skip)]
    pub transaction_device: Option<OwnedDeviceId>,
    #[serde(skip)]
    pub transaction_endpoint: Option<String>,
    /// How long the event should stay sticky, per [MSC4354].
    ///
    /// This becomes the top-level `msc4354_sticky` object, which is part of the PDU and so
    /// is covered by the event hash and signature.
    ///
    /// Only the validated `org.matrix.msc4354.sticky_duration_ms` query parameter sets it;
    /// event JSON (such as `initial_state` in `/createRoom`) cannot.
    ///
    /// [MSC4354]: https://github.com/matrix-org/matrix-spec-proposals/pull/4354
    #[serde(skip)]
    pub sticky_duration_ms: Option<StickyDurationMs>,
}

fn next_event_depth(max_prev_depth: u64) -> u64 {
    max_prev_depth
        .saturating_add(1)
        .min(CANONICALJSON_MAX_INT as u64)
}

impl PduBuilder {
    pub fn state<T>(state_key: String, content: &T) -> Self
    where
        T: StateEventContent,
    {
        Self {
            event_type: content.event_type().into(),
            content: to_raw_value(content)
                .expect("builder failed to serialize state event content to RawValue"),
            state_key: Some(state_key),
            ..Self::default()
        }
    }

    pub fn timeline<T>(content: &T) -> Self
    where
        T: MessageLikeEventContent,
    {
        Self {
            event_type: content.event_type().into(),
            content: to_raw_value(content)
                .expect("builder failed to serialize timeline event content to RawValue"),
            ..Self::default()
        }
    }

    /// Persist an already authorised and signed local event as an outlier.
    ///
    /// Keeping this separate from [`Self::hash_sign`] lets callers perform checks which
    /// may fail (notably a Policy Server round trip) without leaving an event that can
    /// never be appended behind in the database.
    pub async fn save_as_outlier(
        pdu: PduEvent,
        pdu_json: CanonicalJsonObject,
        sender_id: &UserId,
    ) -> AppResult<(SnPduEvent, CanonicalJsonObject, Option<SeqnumQueueGuard>)> {
        let room_id = &pdu.room_id;
        let room_version = crate::room::get_version(room_id).await?;
        let mut wire = pdu_json.clone();
        if !matches!(room_version, RoomVersionId::V1 | RoomVersionId::V2) {
            wire.remove("event_id");
        }
        sanitize_federation_unsigned(&mut wire);
        crate::core::signatures::validate_pdu_size(&wire).map_err(|_| {
            MatrixError::too_large(format!(
                "complete signed event exceeds {} bytes",
                crate::core::signatures::MAX_PDU_BYTES
            ))
        })?;
        let received_at = UnixMillis::now();
        let content_value: JsonValue = serde_json::from_str(pdu.content.get())?;
        let json_data = serde_json::to_value(&pdu_json)?;
        let internal_metadata = pdu.transaction_metadata();
        let (event_sn, event_guard) = connect()
            .transaction::<_, AppError, _>(async |conn| {
                let (event_sn, guard) =
                    super::reserve_event_sn(conn, room_id, &pdu.event_id).await?;
                let db_event = NewDbEvent {
                    id: pdu.event_id.to_owned(),
                    sn: event_sn,
                    ty: pdu.event_ty.to_string(),
                    room_id: pdu.room_id.to_owned(),
                    unrecognized_keys: None,
                    depth: pdu.depth as i64,
                    topological_ordering: pdu.depth as i64,
                    stream_ordering: event_sn,
                    origin_server_ts: pdu.origin_server_ts,
                    received_at: Some(received_at.0 as i64),
                    sender_id: Some(sender_id.to_owned()),
                    contains_url: content_value.get("url").is_some(),
                    worker_id: None,
                    state_key: pdu.state_key.clone(),
                    is_outlier: true,
                    soft_failed: false,
                    is_rejected: false,
                    rejection_reason: None,
                };
                let event_data = DbEventData {
                    event_id: pdu.event_id.clone(),
                    event_sn,
                    room_id: pdu.room_id.to_owned(),
                    internal_metadata,
                    json_data,
                    format_version: None,
                };
                db_event.save_with_conn(conn).await?;
                event_data.save_with_conn(conn).await?;
                crate::event::sticky::record_with_conn(conn, &pdu, event_sn, received_at).await?;
                Ok((event_sn, guard))
            })
            .await?;

        Ok((
            SnPduEvent {
                pdu,
                event_sn,
                is_outlier: true,
                soft_failed: false,
                is_backfill: false,
            },
            pdu_json,
            event_guard,
        ))
    }

    pub async fn hash_sign(
        self,
        sender_id: &UserId,
        room_id: &RoomId,
        room_version: &RoomVersionId,
    ) -> AppResult<(PduEvent, CanonicalJsonObject)> {
        let (pdu, json, _) = self
            .hash_sign_with_tips(sender_id, room_id, room_version)
            .await?;
        Ok((pdu, json))
    }

    /// Return the full forward set used for signing so a caller releasing
    /// the append fence for policy approval can revalidate even unselected tips.
    pub(crate) async fn hash_sign_with_tips(
        self,
        sender_id: &UserId,
        room_id: &RoomId,
        room_version: &RoomVersionId,
    ) -> AppResult<(PduEvent, CanonicalJsonObject, Vec<OwnedEventId>)> {
        let PduBuilder {
            event_type,
            content,
            mut unsigned,
            state_key,
            redacts,
            timestamp,
            transaction_device,
            transaction_endpoint,
            sticky_duration_ms,
            ..
        } = self;

        let tips = state::get_forward_extremities(room_id).await?;
        let prev_events: Vec<_> = tips.iter().take(MAX_PREV_EVENTS).cloned().collect();

        let conf = crate::config::get();
        // If there was no create event yet, assume we are creating a room with the default
        // version right now
        // let room_version = if let Ok(room_version) = super::get_version(room_id) {
        //     room_version
        // } else if event_type == TimelineEventType::RoomCreate {
        //     let content: RoomCreateEventContent = serde_json::from_str(content.get())?;
        //     content.room_version
        // } else {
        //     return Err(AppError::public(format!(
        //         "non-create event for room `{room_id}` of unknown version"
        //     )));
        // };
        let version_rules = crate::room::get_version_rules(room_version)?;
        let auth_rules = &version_rules.authorization;

        let auth_events = state::get_auth_events(
            room_id,
            &event_type,
            sender_id,
            state_key.as_deref(),
            &content,
            auth_rules,
        )
        .await?;

        let mut max_depth = 0;
        for event_id in &prev_events {
            if let Ok(prev_pdu) = get_pdu(event_id).await {
                max_depth = max_depth.max(prev_pdu.depth);
            }
        }
        let depth = next_event_depth(max_depth);

        if let Some(state_key) = &state_key
            && let Ok(prev_pdu) =
                crate::room::get_state(room_id, &event_type.to_string().into(), state_key, None)
                    .await
        {
            unsigned.insert("prev_content".to_owned(), prev_pdu.content.clone());
            unsigned.insert(
                "prev_sender".to_owned(),
                to_raw_value(&prev_pdu.sender).expect("UserId::to_value always works"),
            );
            unsigned.insert(
                "replaces_state".to_owned(),
                to_raw_value(&prev_pdu.event_id).expect("EventId is valid json"),
            );
        }

        let temp_event_id =
            OwnedEventId::try_from(format!("$backfill_{}", Ulid::generate())).unwrap();
        let redaction_room_version =
            (event_type == TimelineEventType::RoomRedaction).then(|| room_version.clone());

        let mut pdu = PduEvent {
            event_id: temp_event_id.clone(),
            event_ty: event_type,
            room_id: room_id.to_owned(),
            sender: sender_id.to_owned(),
            origin_server_ts: timestamp.unwrap_or_else(UnixMillis::now),
            content,
            state_key,
            prev_events,
            depth,
            auth_events: auth_events
                .values()
                .map(|pdu| pdu.event_id.clone())
                .collect(),
            redacts,
            unsigned,
            hashes: EventHash {
                sha256: "aaa".to_owned(),
            },
            signatures: None,
            extra_data: Default::default(),
            rejection_reason: None,
            transaction_device,
            transaction_endpoint,
            thread_participants: Default::default(),
            thread_latest: None,
            redaction_room_version,
        };

        // MSC4354: the sticky object is top level, not inside `content`, so that it stays
        // visible on encrypted events. Setting it here means it is hashed and signed with
        // the rest of the PDU and travels over federation unchanged.
        if let Some(duration) = sticky_duration_ms {
            pdu.extra_data.insert(
                STICKY_KEY.to_owned(),
                serde_json::json!({ "duration_ms": duration.get() }),
            );
        }

        let fetch_event = async |event_id: OwnedEventId| {
            get_pdu(&event_id)
                .await
                .map(|s| s.pdu)
                .map_err(|_| StateError::other("missing PDU 6"))
        };
        let fetch_state = async |k: StateEventType, s: String| {
            if let Some(pdu) = auth_events
                .get(&(k.clone(), s.to_owned()))
                .map(|s| s.pdu.clone())
            {
                return Ok(pdu);
            }
            if auth_rules.room_create_event_id_as_room_id && k == StateEventType::RoomCreate {
                let pdu = crate::room::get_create(room_id)
                    .await
                    .map_err(|_| StateError::other("missing create event"))?
                    .into_inner();
                if pdu.room_id != *room_id {
                    Err(StateError::other("mismatched room id in create event"))
                } else {
                    Ok(pdu.into_inner())
                }
            } else {
                // If the state event is not found in auth_events, try to look it up
                // directly from room state as a fallback.
                if let Ok(state_pdu) = crate::room::get_state(room_id, &k, &s, None).await {
                    return Ok(state_pdu.pdu);
                }
                warn!(
                    "hash_sign: missing state event in auth_events for room {room_id}, event_type: {k}, state_key: {s}, auth_events keys: {:?}",
                    auth_events.keys().collect::<Vec<_>>()
                );
                Err(StateError::other(format!(
                    "failed hash and sign event, missing state event, event_type: {k}, state_key:{s}"
                )))
            }
        };
        event_auth::auth_check(auth_rules, &pdu, &fetch_event, &fetch_state).await?;

        // Hash and sign
        // NOTE: `pdu.content` originates from the client request (via `PduBuilder`),
        // so it may legitimately fail canonical-JSON serialization — e.g. if the
        // client submitted a float, which the Matrix canonical-JSON spec forbids.
        // Return a 400 `M_BAD_JSON` rather than panicking the server thread.
        let mut pdu_json = to_canonical_object(&pdu).map_err(|e| {
            tracing::warn!(error = ?e, "event content is not valid canonical JSON");
            MatrixError::bad_json(format!("event content is not valid canonical JSON: {e}"))
        })?;

        pdu_json.remove("event_id");

        if version_rules.room_id_format == RoomIdFormatVersion::V2
            && pdu.event_ty == TimelineEventType::RoomCreate
        {
            pdu_json.remove("room_id");
        }

        // Add origin because synapse likes that (and it's required in the spec)
        pdu_json.insert(
            "origin".to_owned(),
            to_canonical_value(&conf.server_name)
                .expect("server name is a valid CanonicalJsonValue"),
        );

        match crate::server_key::hash_and_sign_event(&mut pdu_json, room_version) {
            Ok(_) => {}
            Err(e) => {
                return match e {
                    AppError::Signatures(crate::core::signatures::Error::PduSize) => {
                        Err(MatrixError::too_large("message is too long").into())
                    }
                    _ => Err(MatrixError::unknown("signing event failed").into()),
                };
            }
        }

        // Generate event id
        pdu.event_id = crate::event::gen_event_id(&pdu_json, room_version)?;
        if version_rules.room_id_format == RoomIdFormatVersion::V2
            && pdu.event_ty == TimelineEventType::RoomCreate
        {
            pdu.room_id = RoomId::new_v2(pdu.event_id.localpart())?;
            diesel::update(
                event_forward_extremities::table
                    .filter(event_forward_extremities::room_id.eq(room_id)),
            )
            .set(event_forward_extremities::room_id.eq(&pdu.room_id))
            .execute(&mut crate::data::db())
            .await?;
        }

        pdu_json.insert(
            "event_id".to_owned(),
            CanonicalJsonValue::String(pdu.event_id.as_str().to_owned()),
        );

        if let Err(e) = validate_canonical_json(&pdu_json) {
            error!("invalid event json: {}", e);
            return Err(MatrixError::bad_json(e.to_string()).into());
        }

        Ok((pdu, pdu_json, tips))
    }
}

impl Default for PduBuilder {
    fn default() -> Self {
        Self {
            event_type: "m.room.message".into(),
            content: Box::<RawJsonValue>::default(),
            unsigned: Default::default(),
            state_key: None,
            redacts: None,
            timestamp: None,
            transaction_device: None,
            transaction_endpoint: None,
            sticky_duration_ms: None,
        }
    }
}

/// The database promotion trigger uses the original MSC4140 key for crash recovery.
pub(crate) const STORED_DELAY_ID_KEY: &str = "org.matrix.msc4140.delay_id";
const DELAY_ID_KEY: &str = "delay_id";

/// Only event metadata is private; similarly named fields inside content are user data.
///
/// An event inside another event also loses the summary of the thread it starts: the reply
/// in it is checked for no reader.
fn strip_embedded_metadata(value: &mut JsonValue) {
    match value {
        JsonValue::Object(object) => {
            if let Some(JsonValue::Object(unsigned)) = object.get_mut("unsigned") {
                unsigned.remove("transaction_id");
                unsigned.remove(STORED_DELAY_ID_KEY);
                unsigned.remove(DELAY_ID_KEY);
                if let Some(JsonValue::Object(relations)) = unsigned.get_mut("m.relations") {
                    relations.remove("m.thread");
                }
            }
            for (key, value) in object {
                if key != "content" {
                    strip_embedded_metadata(value);
                }
            }
        }
        JsonValue::Array(values) => {
            for value in values {
                strip_embedded_metadata(value);
            }
        }
        _ => {}
    }
}

/// Federation has no originating-device context, including for embedded events.
pub(crate) fn sanitize_federation_unsigned(pdu: &mut CanonicalJsonObject) {
    let Some(CanonicalJsonValue::Object(unsigned)) = pdu.get_mut("unsigned") else {
        return;
    };
    unsigned.remove("transaction_id");
    unsigned.remove(STORED_DELAY_ID_KEY);
    unsigned.remove(DELAY_ID_KEY);
    for key in ["redacted_because", "m.relations"] {
        if let Some(value) = unsigned.get_mut(key) {
            let mut json = serde_json::to_value(&*value).expect("valid canonical JSON");
            strip_embedded_metadata(&mut json);
            *value =
                serde_json::from_value(json).expect("removing fields preserves canonical JSON");
        }
    }
    // The summary of a thread is put together for a local reader who may see its latest reply.
    let emptied = match unsigned.get_mut("m.relations") {
        Some(CanonicalJsonValue::Object(relations)) => {
            relations.remove("m.thread");
            relations.is_empty()
        }
        _ => false,
    };
    if emptied {
        unsigned.remove("m.relations");
    }
}

#[test]
fn event_depth_stays_within_canonical_integer_bounds() {
    let limit = CANONICALJSON_MAX_INT as u64;
    for (previous, expected) in [
        (0, 1),
        (42, 43),
        (limit - 1, limit),
        (limit, limit),
        (limit + 1, limit),
        (u64::MAX, limit),
    ] {
        let depth = next_event_depth(previous);
        assert_eq!(depth, expected);
        assert!(to_canonical_value(depth).is_ok());
    }
}

#[cfg(test)]
mod sender_only_unsigned_tests {
    use serde_json::value::to_raw_value;

    use super::*;

    fn event_with_transaction_id() -> PduEvent {
        let mut unsigned = BTreeMap::new();
        unsigned.insert("transaction_id".to_owned(), to_raw_value("txn").unwrap());
        unsigned.insert("age".to_owned(), to_raw_value(&10_u64).unwrap());

        PduEvent {
            event_id: "$event:example.org".try_into().unwrap(),
            sender: "@alice:example.org".try_into().unwrap(),
            origin_server_ts: UnixMillis(1),
            event_ty: TimelineEventType::RoomMessage,
            content: to_raw_value(&json!({"body": "hi", "msgtype": "m.text"})).unwrap(),
            state_key: None,
            room_id: "!room:example.org".try_into().unwrap(),
            prev_events: Vec::new(),
            depth: 1,
            auth_events: Vec::new(),
            redacts: None,
            hashes: EventHash {
                sha256: String::new(),
            },
            signatures: None,
            unsigned,
            extra_data: Default::default(),
            rejection_reason: None,
            transaction_device: None,
            transaction_endpoint: None,
            thread_participants: Default::default(),
            thread_latest: None,
            redaction_room_version: None,
        }
    }

    #[test]
    fn originating_device_keeps_its_transaction_id() {
        let mut event = event_with_transaction_id();
        event.transaction_device = Some("PHONE".into());
        let sender: OwnedUserId = "@alice:example.org".try_into().unwrap();

        let converted = event.to_room_event_for(&sender, Some("PHONE".into()));
        let json: JsonValue = serde_json::from_str(converted.as_str()).unwrap();

        assert_eq!(
            json.pointer("/unsigned/transaction_id"),
            Some(&json!("txn"))
        );
    }

    #[test]
    fn other_users_do_not_receive_the_transaction_id() {
        let event = event_with_transaction_id();
        let recipient: OwnedUserId = "@bob:example.org".try_into().unwrap();

        let converted = event.to_room_event_for(&recipient, Some("PHONE".into()));
        let json: JsonValue = serde_json::from_str(converted.as_str()).unwrap();

        assert!(json.pointer("/unsigned/transaction_id").is_none());
        assert!(json.pointer("/unsigned/age").is_some());
    }

    #[test]
    fn member_listing_does_not_leak_the_transaction_id() {
        let mut event = event_with_transaction_id();
        event.event_ty = TimelineEventType::RoomMember;
        event.state_key = Some(event.sender.to_string());
        event.content = to_raw_value(&json!({"membership": "join"})).unwrap();
        let recipient: OwnedUserId = "@bob:example.org".try_into().unwrap();

        let converted = event.to_member_event_for(&recipient, Some("PHONE".into()));
        let json: JsonValue = serde_json::from_str(converted.as_str()).unwrap();

        assert!(json.pointer("/unsigned/transaction_id").is_none());
        assert_eq!(json.pointer("/unsigned/age"), Some(&json!(10)));
    }

    #[test]
    fn another_device_and_device_less_consumers_do_not_receive_transaction_ids() {
        let mut event = event_with_transaction_id();
        event.transaction_device = Some("PHONE".into());
        let laptop: &DeviceId = "LAPTOP".into();
        for device in [Some(laptop), None] {
            let converted = event.to_room_event_for(&event.sender, device);
            let json: JsonValue = serde_json::from_str(converted.as_str()).unwrap();
            assert!(json.pointer("/unsigned/transaction_id").is_none());
        }
    }

    #[test]
    fn event_json_cannot_supply_trusted_device_provenance() {
        let event = event_with_transaction_id();
        let mut json = serde_json::to_value(&event).unwrap();
        json["transaction_device"] = json!("PHONE");
        let parsed: PduEvent = serde_json::from_value(json).unwrap();
        assert!(parsed.transaction_device.is_none());
        let builder: PduBuilder = serde_json::from_value(json!({
            "type": "m.room.message", "content": {}, "transaction_device": "PHONE"
        }))
        .unwrap();
        assert!(builder.transaction_device.is_none());
        let converted = parsed.to_room_event_for(&parsed.sender, Some("PHONE".into()));
        let json: JsonValue = serde_json::from_str(converted.as_str()).unwrap();
        assert!(json.pointer("/unsigned/transaction_id").is_none());
    }

    #[test]
    fn delay_id_is_visible_to_every_sender_device_only() {
        let mut event = event_with_transaction_id();
        event.transaction_device = Some("PHONE".into());
        event.unsigned.insert(
            STORED_DELAY_ID_KEY.to_owned(),
            to_raw_value("delay").unwrap(),
        );
        let bob: OwnedUserId = "@bob:example.org".try_into().unwrap();
        let laptop: &DeviceId = "LAPTOP".into();

        for device in [Some("PHONE".into()), Some(laptop), None] {
            let json: JsonValue =
                serde_json::from_str(event.to_room_event_for(&event.sender, device).as_str())
                    .unwrap();
            for key in [DELAY_ID_KEY, STORED_DELAY_ID_KEY] {
                assert_eq!(json["unsigned"][key], "delay");
            }
        }
        // Either spelling in input must be stripped before building a shared event.
        event
            .unsigned
            .insert(DELAY_ID_KEY.into(), to_raw_value("delay").unwrap());
        let other: JsonValue =
            serde_json::from_str(event.to_room_event_for(&bob, Some(laptop)).as_str()).unwrap();
        let shared: JsonValue = serde_json::from_str(
            event
                .to_message_like_event_without_transaction_id()
                .as_str(),
        )
        .unwrap();
        let mut federation = to_canonical_object(&event).unwrap();
        sanitize_federation_unsigned(&mut federation);
        let federation = serde_json::to_value(federation).unwrap();
        for form in [other, shared, federation] {
            for key in ["transaction_id", DELAY_ID_KEY, STORED_DELAY_ID_KEY] {
                assert!(form["unsigned"].get(key).is_none(), "{key}");
            }
        }
        event.redact(&event_with_transaction_id()).unwrap();
        let redacted: JsonValue =
            serde_json::from_str(event.to_room_event_for(&event.sender, None).as_str()).unwrap();
        assert_eq!(redacted["unsigned"][DELAY_ID_KEY], "delay");
        event.remove_sender_only_unsigned().unwrap();
        for key in ["transaction_id", DELAY_ID_KEY, STORED_DELAY_ID_KEY] {
            assert!(!event.unsigned.contains_key(key));
        }
    }

    #[test]
    fn nested_events_never_expose_a_transaction_id() {
        let event = event_with_transaction_id();

        let converted = event.to_message_like_event_without_transaction_id();
        let json: JsonValue = serde_json::from_str(converted.as_str()).unwrap();

        assert!(json.pointer("/unsigned/transaction_id").is_none());
        assert_eq!(json.pointer("/unsigned/age"), Some(&json!(10)));
    }

    #[test]
    fn a_thread_summary_goes_to_the_user_it_was_checked_for() {
        let mut event = event_with_transaction_id();
        let reply = |content: JsonValue| {
            json!({
                "type": "m.room.message", "event_id": "$reply:example.org",
                "sender": "@other:example.org", "content": content
            })
        };
        event.unsigned.insert(
            "m.relations".into(),
            to_raw_value(&json!({"m.thread": {
                "latest_event": reply(json!({"body": "as it was sent"})), "count": 2,
                "current_user_participated": false
            }}))
            .unwrap(),
        );
        let reader: OwnedUserId = "@reader:example.org".try_into().unwrap();
        let summary = |event: &PduEvent, user: &UserId| {
            let json: JsonValue =
                serde_json::from_str(event.to_room_event_for(user, None).as_str()).unwrap();
            json.pointer("/unsigned/m.relations").cloned()
        };

        // Checked for no one, the stored reply goes to no one.
        assert_eq!(summary(&event, &reader), None);
        assert_eq!(summary(&event, &event.sender), None);
        let neutral: JsonValue =
            serde_json::from_str(event.to_room_event_without_transaction_id().as_str()).unwrap();
        assert!(neutral.pointer("/unsigned/m.relations").is_none());

        // Checked for one reader, it goes to that reader, as the reply is now.
        let now = reply(json!({}));
        event.thread_latest = Some((reader.clone(), now.clone()));
        assert_eq!(
            summary(&event, &reader),
            Some(json!({"m.thread": {
                "latest_event": now, "count": 2, "current_user_participated": false
            }}))
        );
        assert_eq!(summary(&event, &event.sender), None);

        // An event inside this one, here the redaction, keeps no summary of its own thread.
        event.unsigned.insert(
            "redacted_because".into(),
            to_raw_value(&json!({
                "type": "m.room.redaction", "sender": "@other:example.org", "content": {},
                "unsigned": {"age": 3, "m.relations": {"m.thread": {
                    "latest_event": reply(json!({"body": "as it was sent"})), "count": 1
                }}}
            }))
            .unwrap(),
        );
        let nested = "/unsigned/redacted_because/unsigned";
        let client: JsonValue =
            serde_json::from_str(event.to_room_event_for(&reader, None).as_str()).unwrap();
        let mut federation = to_canonical_object(&event).unwrap();
        sanitize_federation_unsigned(&mut federation);
        for form in [client, serde_json::to_value(federation).unwrap()] {
            assert_eq!(form.pointer(&format!("{nested}/age")), Some(&json!(3)));
            assert_eq!(
                form.pointer(&format!("{nested}/m.relations/m.thread")),
                None
            );
        }
    }

    #[test]
    fn stored_redactions_and_relation_bundles_do_not_leak_device_metadata() {
        let mut event = event_with_transaction_id();
        event.transaction_device = Some("PHONE".into());
        let embedded = json!({
            "type": "m.room.message", "sender": "@other:example.org",
            "content": {"unsigned": {"transaction_id": "user content"}},
            "unsigned": {"transaction_id": "private nested transaction", "age": 12,
                "delay_id": "delay", "org.matrix.msc4140.delay_id": "delay"}
        });
        event
            .unsigned
            .insert("redacted_because".into(), to_raw_value(&embedded).unwrap());
        event.unsigned.insert(
            "m.relations".into(),
            to_raw_value(&json!({
                "m.thread": {"latest_event": embedded}, "m.replace": embedded
            }))
            .unwrap(),
        );
        event.thread_latest = Some((event.sender.clone(), embedded.clone()));
        for device in [Some("PHONE".into()), Some("LAPTOP".into()), None] {
            let converted = event.to_room_event_for(&event.sender, device);
            let json: JsonValue = serde_json::from_str(converted.as_str()).unwrap();
            assert_eq!(
                json.pointer("/unsigned/transaction_id").is_some(),
                device == Some("PHONE".into())
            );
            for path in [
                "/unsigned/redacted_because",
                "/unsigned/m.relations/m.thread/latest_event",
                "/unsigned/m.relations/m.replace",
            ] {
                for key in ["transaction_id", DELAY_ID_KEY, STORED_DELAY_ID_KEY] {
                    assert!(json.pointer(&format!("{path}/unsigned/{key}")).is_none());
                }
                assert_eq!(
                    json.pointer(&format!("{path}/unsigned/age")),
                    Some(&json!(12))
                );
                assert_eq!(
                    json.pointer(&format!("{path}/content/unsigned/transaction_id")),
                    Some(&json!("user content"))
                );
            }
        }
        let mut federation = to_canonical_object(&event).unwrap();
        sanitize_federation_unsigned(&mut federation);
        let federation = serde_json::to_value(federation).unwrap();
        assert!(federation.pointer("/unsigned/transaction_id").is_none());
        // A thread's summary is for a local reader it was checked for.
        assert!(
            federation
                .pointer("/unsigned/m.relations/m.thread")
                .is_none()
        );
        for path in [
            "/unsigned/redacted_because",
            "/unsigned/m.relations/m.replace",
        ] {
            for key in ["transaction_id", DELAY_ID_KEY, STORED_DELAY_ID_KEY] {
                assert!(
                    federation
                        .pointer(&format!("{path}/unsigned/{key}"))
                        .is_none()
                );
            }
            assert_eq!(
                federation.pointer(&format!("{path}/content/unsigned/transaction_id")),
                Some(&json!("user content"))
            );
        }
    }
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_transaction_device_is_scoped_to_the_event() {
        crate::test_database::init();
        let mut event = event_with_transaction_id();
        let phone: &DeviceId = "PHONE".into();
        let laptop: &DeviceId = "LAPTOP".into();
        crate::data::room::transaction_id::add_txn_id(
            "txn".into(),
            &event.sender,
            Some(phone),
            Some(&event.room_id),
            Some(&event.event_id),
        )
        .await
        .unwrap();
        // Another device can reuse the transaction string for a different event.
        let other = EventId::parse("$other:example.org").unwrap();
        crate::data::room::transaction_id::add_txn_id(
            "txn".into(),
            &event.sender,
            Some(laptop),
            Some(&event.room_id),
            Some(&other),
        )
        .await
        .unwrap();
        event.load_client_metadata().await.unwrap();
        assert_eq!(event.transaction_device.as_deref(), Some(phone));
        for (device, expected) in [(phone, true), (laptop, false)] {
            let json: JsonValue = serde_json::from_str(
                event
                    .to_room_event_for(&event.sender, Some(device))
                    .as_str(),
            )
            .unwrap();
            assert_eq!(json.pointer("/unsigned/transaction_id").is_some(), expected);
        }
        event.event_id = other;
        event.load_client_metadata().await.unwrap();
        assert_eq!(event.transaction_device.as_deref(), Some(laptop));
        event.room_id = "!other:example.org".try_into().unwrap();
        event.load_client_metadata().await.unwrap();
        assert!(event.transaction_device.is_none());

        // A newly visible event already has device provenance even while its route
        // has not yet written the idempotency-completion row.
        event.event_id = "$before-idempotency:example.org".try_into().unwrap();
        event.transaction_device = Some(phone.to_owned());
        let metadata = event.transaction_metadata();
        let event_data = DbEventData {
            event_id: event.event_id.clone(),
            event_sn: 500,
            room_id: event.room_id.clone(),
            json_data: serde_json::to_value(&event).unwrap(),
            internal_metadata: metadata,
            format_version: None,
        };
        event_data.save().await.unwrap();
        assert!(
            crate::data::room::transaction_id::get_event_id(
                "txn".into(),
                &event.sender,
                Some(phone),
                Some(&event.room_id)
            )
            .await
            .unwrap()
            .is_none()
        );
        event.transaction_device = None;
        event.load_client_metadata().await.unwrap();
        assert_eq!(event.transaction_device.as_deref(), Some(phone));
        // Later JSON updates must not clear trusted metadata.
        let mut update = event_data;
        update.internal_metadata = None;
        update.save().await.unwrap();
        event.load_client_metadata().await.unwrap();
        assert_eq!(event.transaction_device.as_deref(), Some(phone));
    }
}

#[cfg(test)]
mod filter_tests {
    use serde_json::value::to_raw_value;

    use super::*;

    fn message(content: JsonValue) -> PduEvent {
        PduEvent {
            event_id: "$event:example.org".try_into().unwrap(),
            sender: "@alice:example.org".try_into().unwrap(),
            origin_server_ts: UnixMillis(1),
            event_ty: TimelineEventType::RoomMessage,
            content: to_raw_value(&content).unwrap(),
            state_key: None,
            room_id: "!room:example.org".try_into().unwrap(),
            prev_events: Vec::new(),
            depth: 1,
            auth_events: Vec::new(),
            redacts: None,
            hashes: EventHash {
                sha256: String::new(),
            },
            signatures: None,
            unsigned: BTreeMap::new(),
            extra_data: Default::default(),
            rejection_reason: None,
            transaction_device: None,
            transaction_endpoint: None,
            thread_participants: Default::default(),
            thread_latest: None,
            redaction_room_version: None,
        }
    }

    #[test]
    fn contains_url_filter_matches_on_the_content_url_key() {
        let text = message(json!({"body": "hi", "msgtype": "m.text"}));
        let image = message(json!({
            "body": "cat.png",
            "msgtype": "m.image",
            "url": "mxc://example.org/cat"
        }));
        assert!(!text.contains_url());
        assert!(image.contains_url());

        let no_filter = RoomEventFilter::default();
        assert!(text.can_pass_filter(&no_filter));
        assert!(image.can_pass_filter(&no_filter));

        let with_url = RoomEventFilter {
            url_filter: Some(UrlFilter::EventsWithUrl),
            ..Default::default()
        };
        assert!(!text.can_pass_filter(&with_url));
        assert!(image.can_pass_filter(&with_url));

        let without_url = RoomEventFilter {
            url_filter: Some(UrlFilter::EventsWithoutUrl),
            ..Default::default()
        };
        assert!(text.can_pass_filter(&without_url));
        assert!(!image.can_pass_filter(&without_url));
    }

    #[test]
    fn client_formats_name_the_redacted_event_the_room_version_does() {
        let in_content = json!({"redacts": "$content:example.org", "reason": "spam"});
        let top_level = Some("$top:example.org".try_into().unwrap());
        for (version, redacts, content, expected) in [
            // The two fields as each room version signs them.
            (
                RoomVersionId::V11,
                None,
                in_content.clone(),
                Some("$content:example.org"),
            ),
            (
                RoomVersionId::V10,
                top_level.clone(),
                json!({"reason": "spam"}),
                Some("$top:example.org"),
            ),
            // The field a room version does not use can name any event, and this server neither
            // checks nor acts on it. Clients must not either.
            (
                RoomVersionId::V11,
                top_level.clone(),
                in_content.clone(),
                Some("$content:example.org"),
            ),
            (RoomVersionId::V11, top_level.clone(), json!({}), None),
            (
                RoomVersionId::V10,
                top_level.clone(),
                in_content.clone(),
                Some("$top:example.org"),
            ),
            (RoomVersionId::V10, None, in_content.clone(), None),
        ] {
            let loaded = PduEvent {
                event_ty: TimelineEventType::RoomRedaction,
                redacts,
                ..message(content.clone())
            };
            let event = PduEvent {
                redaction_room_version: Some(version.clone()),
                ..loaded.clone()
            };
            for served in [
                serde_json::to_value(event.to_sync_room_event_for(&event.sender, None)).unwrap(),
                serde_json::to_value(event.to_room_event_for(&event.sender, None)).unwrap(),
                serde_json::to_value(event.to_message_like_event_for(&event.sender, None)).unwrap(),
            ] {
                assert_eq!(
                    served.get("redacts").and_then(JsonValue::as_str),
                    expected,
                    "v{version}: {served}"
                );
                assert_eq!(served["content"], content);
            }
            // The signed event does not change with what clients are shown.
            assert_eq!(
                serde_json::to_string(&event).unwrap(),
                serde_json::to_string(&loaded).unwrap()
            );
            assert_eq!(
                to_canonical_object(&event).unwrap(),
                to_canonical_object(&loaded).unwrap()
            );
        }
    }

    #[test]
    fn redact_for_version_preserves_room_version_specific_keys() {
        let reason = message(json!({"reason": "cleanup"}));

        // V11/V12 m.room.create keeps full content (`room_version`, `additional_creators`),
        // whereas V1-V10 keeps only `creator`.
        let mut create_v12 = PduEvent {
            event_ty: TimelineEventType::RoomCreate,
            state_key: Some(String::new()),
            content: to_raw_value(&json!({
                "room_version": "12",
                "additional_creators": ["@coowner:example.org"],
                "m.federate": false
            }))
            .unwrap(),
            extra_data: BTreeMap::from([
                ("origin".to_owned(), json!("example.org")),
                (STICKY_KEY.to_owned(), json!({"duration_ms": 60_000})),
            ]),
            ..message(json!({}))
        };
        create_v12
            .redact_for_version(&RoomVersionId::V12, &reason)
            .unwrap();
        let v12_content: JsonValue = serde_json::from_str(create_v12.content.get()).unwrap();
        assert_eq!(
            v12_content,
            json!({
                "room_version": "12",
                "additional_creators": ["@coowner:example.org"],
                "m.federate": false
            })
        );
        assert!(!create_v12.extra_data.contains_key("origin"));
        assert!(!create_v12.extra_data.contains_key(STICKY_KEY));

        let mut create_v10 = PduEvent {
            event_ty: TimelineEventType::RoomCreate,
            state_key: Some(String::new()),
            content: to_raw_value(&json!({
                "creator": "@alice:example.org",
                "room_version": "10",
                "m.federate": true
            }))
            .unwrap(),
            extra_data: BTreeMap::from([("origin".to_owned(), json!("example.org"))]),
            ..message(json!({}))
        };
        create_v10
            .redact_for_version(&RoomVersionId::V10, &reason)
            .unwrap();
        let v10_content: JsonValue = serde_json::from_str(create_v10.content.get()).unwrap();
        assert_eq!(v10_content, json!({"creator": "@alice:example.org"}));
        assert_eq!(
            create_v10.extra_data.get("origin"),
            Some(&json!("example.org"))
        );

        // V8+ m.room.join_rules keeps `allow`; V6 strips `allow`.
        let join_rules_content = json!({
            "join_rule": "restricted",
            "allow": [{"type": "m.room_membership", "room_id": "!space:example.org"}],
            "extra": "drop"
        });
        let mut jr_v11 = PduEvent {
            event_ty: TimelineEventType::RoomJoinRules,
            state_key: Some(String::new()),
            content: to_raw_value(&join_rules_content).unwrap(),
            ..message(json!({}))
        };
        jr_v11
            .redact_for_version(&RoomVersionId::V11, &reason)
            .unwrap();
        let jr_v11_json: JsonValue = serde_json::from_str(jr_v11.content.get()).unwrap();
        assert_eq!(
            jr_v11_json,
            json!({
                "join_rule": "restricted",
                "allow": [{"type": "m.room_membership", "room_id": "!space:example.org"}]
            })
        );

        let mut jr_v6 = PduEvent {
            event_ty: TimelineEventType::RoomJoinRules,
            state_key: Some(String::new()),
            content: to_raw_value(&join_rules_content).unwrap(),
            ..message(json!({}))
        };
        jr_v6
            .redact_for_version(&RoomVersionId::V6, &reason)
            .unwrap();
        let jr_v6_json: JsonValue = serde_json::from_str(jr_v6.content.get()).unwrap();
        assert_eq!(jr_v6_json, json!({"join_rule": "restricted"}));

        // V11+ m.room.power_levels keeps `invite` and m.room.redaction keeps `content.redacts`.
        let mut pl_v11 = PduEvent {
            event_ty: TimelineEventType::RoomPowerLevels,
            state_key: Some(String::new()),
            content: to_raw_value(
                &json!({"invite": 50, "redact": 50, "notifications": {"room": 20}}),
            )
            .unwrap(),
            ..message(json!({}))
        };
        pl_v11
            .redact_for_version(&RoomVersionId::V11, &reason)
            .unwrap();
        let pl_v11_json: JsonValue = serde_json::from_str(pl_v11.content.get()).unwrap();
        assert_eq!(pl_v11_json, json!({"invite": 50, "redact": 50}));

        let mut redaction_v11 = PduEvent {
            event_ty: TimelineEventType::RoomRedaction,
            content: to_raw_value(&json!({"redacts": "$target:example.org", "reason": "spam"}))
                .unwrap(),
            ..message(json!({}))
        };
        assert_eq!(
            redaction_v11
                .redacts_id(&RoomVersionId::V11)
                .as_deref()
                .map(EventId::as_str),
            Some("$target:example.org")
        );
        redaction_v11
            .redact_for_version(&RoomVersionId::V11, &reason)
            .unwrap();
        let redaction_v11_json: JsonValue =
            serde_json::from_str(redaction_v11.content.get()).unwrap();
        assert_eq!(
            redaction_v11_json,
            json!({"redacts": "$target:example.org"})
        );
    }
}
