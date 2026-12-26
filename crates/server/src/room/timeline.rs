use std::borrow::Borrow;
use std::collections::{BTreeSet, HashMap, HashSet};

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use serde::Deserialize;

use crate::core::Seqnum;
use crate::core::events::TimelineEventType;
use crate::core::events::push_rules::{PushRulesEvent, PushRulesEventContent};
use crate::core::events::relation::RelationType;
use crate::core::events::room::encrypted::Relation;
use crate::core::events::room::member::MembershipState;
use crate::core::identifiers::*;
use crate::core::presence::PresenceState;
use crate::core::push::{
    Action, FlattenedJson, HighlightTweakValue, PushConditionPowerLevelsCtx, Ruleset, Tweak,
};
use crate::core::room_version_rules::RoomVersionRules;
use crate::core::serde::{CanonicalJsonObject, CanonicalJsonValue, JsonValue, to_canonical_object};
use crate::core::state::Event;
use crate::data::room::{DbEvent, DbEventData, NewDbEventEdge};
use crate::data::schema::*;
use crate::data::sending::NewDbOutgoingRequest;
use crate::data::{connect, coordination_connect, diesel_exists};
use crate::event::{PduBuilder, PduEvent};
use crate::room::{push_action, state, timeline};
use crate::{
    AppError, AppResult, MatrixError, RoomMutexGuard, SnPduEvent, config, data, membership,
};

mod backfill;
mod batch;
#[cfg(test)]
mod batch_tests;
pub(crate) mod publication;
pub mod stream;
pub mod topolo;
pub use backfill::*;

// In-memory caches removed for cluster support.
// All timeline counts are queried from the database directly.

#[tracing::instrument]
pub async fn first_pdu_in_room(room_id: &RoomId) -> AppResult<Option<PduEvent>> {
    let event_id = event_datas::table
        .filter(event_datas::room_id.eq(room_id))
        .order(event_datas::event_sn.asc())
        .select(event_datas::event_id)
        .first::<OwnedEventId>(&mut crate::data::db())
        .await
        .optional()?;
    match event_id {
        Some(event_id) => Ok(Some(get_pdu(&event_id).await?.pdu)),
        None => Ok(None),
    }
}

#[tracing::instrument]
pub async fn last_event_sn(user_id: &UserId, room_id: &RoomId) -> AppResult<Seqnum> {
    let event_sn = events::table
        .filter(events::room_id.eq(room_id))
        .filter(events::sn.is_not_null())
        .select(events::sn)
        .order(events::sn.desc())
        .first::<Seqnum>(&mut crate::data::db())
        .await?;
    Ok(event_sn)
}

/// Returns the json of a pdu.
pub async fn get_pdu_json(event_id: &EventId) -> AppResult<Option<CanonicalJsonObject>> {
    let result = event_datas::table
        .filter(event_datas::event_id.eq(event_id))
        .select((event_datas::room_id, event_datas::json_data))
        .first::<(OwnedRoomId, JsonValue)>(&mut crate::data::db())
        .await
        .optional()?;
    let Some((room_id, json)) = result else {
        return Ok(None);
    };
    prepare_stored_pdu_json(event_id, &room_id, json)
        .await
        .map(Some)
}

async fn prepare_stored_pdu_json(
    event_id: &EventId,
    room_id: &RoomId,
    json: JsonValue,
) -> AppResult<CanonicalJsonObject> {
    #[cfg(feature = "unstable-msc1763")]
    let mut json = json;
    #[cfg(feature = "unstable-msc1763")]
    crate::retention::sanitize_json(event_id, room_id, &mut json).await?;
    #[cfg(not(feature = "unstable-msc1763"))]
    let _ = (event_id, room_id);
    serde_json::from_value(json).map_err(|_e| AppError::internal("invalid pdu in db"))
}

/// An ordered consumer must call `get` in its input order: decoding and
/// retention checks deliberately remain lazy so a later malformed/missing PDU
/// cannot replace the first error produced by the single-event loader.
pub(crate) struct PduJsonBatch {
    stored: HashMap<OwnedEventId, (OwnedRoomId, JsonValue)>,
}

impl PduJsonBatch {
    pub(crate) async fn get(&self, event_id: &EventId) -> AppResult<Option<CanonicalJsonObject>> {
        let Some((room_id, json)) = self.stored.get(event_id) else {
            return Ok(None);
        };
        prepare_stored_pdu_json(event_id, room_id, json.clone())
            .await
            .map(Some)
    }
}

/// Read each requested event once, without bypassing the shared retention
/// boundary. Bound parameters even for recovery batches larger than PDU_LIMIT.
pub(crate) async fn load_pdu_json_batch(event_ids: &[OwnedEventId]) -> AppResult<PduJsonBatch> {
    let ids: Vec<_> = event_ids
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut stored = HashMap::with_capacity(ids.len());
    for ids in ids.chunks(1_000) {
        let rows = event_datas::table
            .filter(event_datas::event_id.eq_any(ids))
            .select((
                event_datas::event_id,
                event_datas::room_id,
                event_datas::json_data,
            ))
            .load::<(OwnedEventId, OwnedRoomId, JsonValue)>(&mut crate::data::db())
            .await?;
        stored.extend(rows.into_iter().map(|(id, room, json)| (id, (room, json))));
    }
    Ok(PduJsonBatch { stored })
}

/// Returns the pdu.
pub async fn get_non_outlier_pdu(event_id: &EventId) -> AppResult<Option<SnPduEvent>> {
    let Some((event_sn, room_id, stream_ordering)) = events::table
        .filter(events::is_outlier.eq(false))
        .filter(events::id.eq(event_id))
        .select((events::sn, events::room_id, events::stream_ordering))
        .first::<(Seqnum, OwnedRoomId, i64)>(&mut crate::data::db())
        .await
        .optional()?
    else {
        return Ok(None);
    };
    let json = event_datas::table
        .filter(event_datas::event_id.eq(event_id))
        .select(event_datas::json_data)
        .first::<JsonValue>(&mut crate::data::db())
        .await
        .optional()?;
    let mut pdu = if let Some(json) = json {
        #[cfg(feature = "unstable-msc1763")]
        let mut json = json;
        #[cfg(feature = "unstable-msc1763")]
        crate::retention::sanitize_json(event_id, &room_id, &mut json).await?;
        Some({
            SnPduEvent::from_json_value(
                &room_id,
                event_id,
                event_sn,
                json,
                false,
                false,
                stream_ordering < 0,
            )
            .map_err(|_e| AppError::internal("invalid pdu in db"))?
        })
    } else {
        None
    };
    if let Some(pdu) = pdu.as_mut() {
        let event = events::table
            .filter(events::id.eq(event_id))
            .first::<DbEvent>(&mut crate::data::db())
            .await?;
        pdu.is_outlier = event.is_outlier;
        pdu.soft_failed = event.soft_failed;
        pdu.rejection_reason = event.rejection_reason;
        pdu.load_client_metadata().await?;
    }
    Ok(pdu)
}

pub async fn get_pdu(event_id: &EventId) -> AppResult<SnPduEvent> {
    batch::load_one(event_id).await
}

/// Loads the given events, in the order they are named. An event that is not stored is left
/// out.
pub(crate) async fn get_pdus(event_ids: &[OwnedEventId]) -> AppResult<Vec<SnPduEvent>> {
    let mut pdus = Vec::with_capacity(event_ids.len());
    for chunk in event_ids.chunks(batch::CHUNK_SIZE) {
        let mut stored = batch::PduBatch::load(chunk.iter().map(|event_id| &**event_id)).await?;
        for event_id in chunk {
            match stored.take(event_id).await {
                Ok(pdu) => pdus.push(pdu),
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(pdus)
}

pub async fn get_pdu_and_data(event_id: &EventId) -> AppResult<(SnPduEvent, CanonicalJsonObject)> {
    let event = events::table
        .filter(events::id.eq(event_id))
        .first::<DbEvent>(&mut crate::data::db())
        .await?;
    let (event_sn, room_id, json) = event_datas::table
        .filter(event_datas::event_id.eq(event_id))
        .select((
            event_datas::event_sn,
            event_datas::room_id,
            event_datas::json_data,
        ))
        .first::<(Seqnum, OwnedRoomId, JsonValue)>(&mut crate::data::db())
        .await?;
    #[cfg(feature = "unstable-msc1763")]
    let mut json = json;
    #[cfg(feature = "unstable-msc1763")]
    crate::retention::sanitize_json(event_id, &room_id, &mut json).await?;
    let data = serde_json::from_value(json.clone())
        .map_err(|_e| AppError::internal("invalid pdu in db"))?;
    let mut pdu = PduEvent::from_json_value(&room_id, event_id, json)
        .map_err(|_e| AppError::internal("invalid pdu in db"))?;
    pdu.rejection_reason = event.rejection_reason;
    pdu.load_client_metadata().await?;
    Ok((
        SnPduEvent {
            pdu,
            event_sn,
            is_outlier: event.is_outlier,
            soft_failed: event.soft_failed,
            is_backfill: event.stream_ordering < 0,
        },
        data,
    ))
}

pub async fn get_may_missing_pdus(
    room_id: &RoomId,
    event_ids: &[OwnedEventId],
) -> AppResult<(Vec<SnPduEvent>, Vec<OwnedEventId>)> {
    let events = event_datas::table
        .filter(event_datas::room_id.eq(room_id))
        .filter(event_datas::event_id.eq_any(event_ids))
        .select(event_datas::event_id)
        .load::<OwnedEventId>(&mut crate::data::db())
        .await?;

    let mut pdus = Vec::with_capacity(events.len());
    let mut missing_ids = event_ids.iter().cloned().collect::<HashSet<_>>();
    for event_id in events {
        let Ok(pdu) = timeline::get_pdu(&event_id).await else {
            continue;
        };
        pdus.push(pdu);
        missing_ids.remove(&event_id);
    }
    Ok((pdus, missing_ids.into_iter().collect()))
}

pub async fn has_pdu(event_id: &EventId) -> bool {
    diesel_exists!(
        event_datas::table.filter(event_datas::event_id.eq(event_id)),
        &mut connect()
    )
    .unwrap_or(false)
}

/// Removes a pdu and creates a new one with the same id.
#[tracing::instrument]
pub async fn replace_pdu(event_id: &EventId, pdu_json: &CanonicalJsonObject) -> AppResult<()> {
    diesel::update(event_datas::table.filter(event_datas::event_id.eq(event_id)))
        .set(event_datas::json_data.eq(serde_json::to_value(pdu_json)?))
        .execute(&mut crate::data::db())
        .await?;
    // PDU_CACHE.lock().unwrap().remove(&(*pdu.event_id).to_owned());

    Ok(())
}

/// Canonicalize a stored state event's content for use as
/// `unsigned.prev_content`. Returns `None` (and emits a structured
/// `WARN`) when the stored content is not valid Matrix canonical
/// JSON (most commonly because it contains a float). Never panics.
fn canonicalize_prev_content(
    content: &serde_json::value::RawValue,
    event_id: &EventId,
    room_id: &RoomId,
    prev_event_id: &EventId,
) -> Option<CanonicalJsonObject> {
    match to_canonical_object(content) {
        Ok(obj) => Some(obj),
        Err(e) => {
            tracing::warn!(
                error = ?e,
                event_id = %event_id,
                room_id = %room_id,
                prev_event_id = %prev_event_id,
                "skipping unsigned.prev_content: stored state content is not canonical JSON",
            );
            None
        }
    }
}

/// Creates a new persisted data unit and adds it to a room.
///
/// By this point the incoming event should be fully authenticated, no auth happens
/// in `append_pdu`.
///
/// Returns pdu id
#[tracing::instrument(skip_all)]
pub async fn append_pdu(
    pdu: &SnPduEvent,
    pdu_json: CanonicalJsonObject,
    state_lock: &RoomMutexGuard,
) -> AppResult<()> {
    if pdu.is_backfill {
        return append_backfilled_pdu(pdu, pdu_json).await;
    }
    // Federation and direct promotion callers participate in the same fence as
    // local authors and history purge. Local builders already hold this lock and
    // call the private body below, avoiding re-entry through a second connection.
    coordination_connect()
        .transaction::<_, AppError, _>(async |conn| {
            data::room::timeline::lock_event_append(conn, &pdu.room_id).await?;
            append_pdu_fenced(pdu, pdu_json, state_lock).await
        })
        .await
}

async fn save_predecessors(
    conn: &mut diesel_async::AsyncPgConnection,
    pdu: &SnPduEvent,
) -> AppResult<()> {
    let edges: Vec<_> = pdu
        .prev_events
        .iter()
        .map(|prev_id| NewDbEventEdge {
            room_id: pdu.room_id.clone(),
            event_depth: pdu.depth as i64,
            event_id: pdu.event_id.clone(),
            event_sn: pdu.event_sn,
            prev_id: prev_id.clone(),
        })
        .collect();
    NewDbEventEdge::save_batch_with_conn(conn, &edges).await?;
    Ok(())
}

async fn append_pdu_fenced(
    pdu: &SnPduEvent,
    mut pdu_json: CanonicalJsonObject,
    state_lock: &RoomMutexGuard,
) -> AppResult<()> {
    if pdu.is_backfill {
        return append_backfilled_pdu(pdu, pdu_json).await;
    }
    if pdu.soft_failed || pdu.rejected() {
        return Err(AppError::internal(
            "cannot append a soft-failed or rejected event to the live timeline",
        ));
    }
    let conf = crate::config::get();

    // Make unsigned fields correct. This is not properly documented in the spec, but state
    // events need to have previous content in the unsigned field, so clients can easily
    // interpret things like membership changes
    if let Some(state_key) = &pdu.state_key {
        if let CanonicalJsonValue::Object(unsigned) = pdu_json
            .entry("unsigned".to_owned())
            .or_insert_with(|| CanonicalJsonValue::Object(Default::default()))
        {
            // Third arm (`canonicalize_prev_content`) emits a WARN and yields
            // None when stored prev state has non-canonical JSON; in that case
            // we skip the whole prev_* trio rather than panic.
            let before_frame = match state::get_pdu_before_frame_id(&pdu.event_id).await {
                Ok(frame) => Some(frame),
                // Local events have not had their after-state appended yet.
                Err(error) if error.is_not_found() => {
                    state::get_room_frame_id(&pdu.room_id, None).await.ok()
                }
                Err(error) => return Err(error),
            };
            if let Some(state_frame_id) = before_frame
                && let Ok(prev_state) =
                    state::get_state(state_frame_id, &pdu.event_ty.to_string().into(), state_key)
                        .await
                && let Some(prev_content_obj) = canonicalize_prev_content(
                    &prev_state.content,
                    &pdu.event_id,
                    &pdu.room_id,
                    &prev_state.event_id,
                )
            {
                unsigned.insert(
                    "prev_content".to_owned(),
                    CanonicalJsonValue::Object(prev_content_obj),
                );
                unsigned.insert(
                    "prev_sender".to_owned(),
                    CanonicalJsonValue::String(prev_state.sender.to_string()),
                );
                unsigned.insert(
                    "replaces_state".to_owned(),
                    CanonicalJsonValue::String(prev_state.event_id.to_string()),
                );
            }
        } else {
            error!("invalid unsigned type in pdu");
        }
    }

    let mut leaves: BTreeSet<_> = state::get_forward_extremities(&pdu.room_id)
        .await?
        .into_iter()
        .collect();
    // Remove any forward extremities that are referenced by this incoming event's prev_events
    leaves.retain(|event_id| !pdu.prev_events.contains(event_id));
    if !diesel_exists!(
        event_edges::table.filter(event_edges::prev_id.eq(&pdu.event_id)),
        &mut crate::data::db()
    )? {
        // Only add the incoming event as a forward extremity if it is not already in the DB
        leaves.insert(pdu.event_id.clone());
    }
    // Gap discovery can traverse history and needs separate query connections.
    // Local outliers only need a marker, written with the forward set below.
    if !pdu.is_outlier {
        state::update_backward_extremities(pdu).await?;
    }

    #[derive(Deserialize, Clone, Debug)]
    struct ExtractEventId {
        event_id: OwnedEventId,
        #[serde(default)]
        rel_type: Option<RelationType>,
    }
    #[derive(Deserialize, Clone, Debug)]
    struct ExtractRelatesToEventId {
        #[serde(rename = "m.relates_to")]
        relates_to: ExtractEventId,
    }
    let mut relates_added = false;
    if let Ok(content) = pdu.get_content::<ExtractRelatesTo>() {
        let rel_type = content.relates_to.rel_type();
        match content.relates_to {
            Relation::Reply { in_reply_to } => {
                // We need to do it again here, because replies don't have event_id as a top level
                // field
                super::pdu_metadata::add_relation(
                    &pdu.room_id,
                    &in_reply_to.event_id,
                    &pdu.event_id,
                    rel_type,
                )
                .await?;
                relates_added = true;
            }
            Relation::Thread(thread) => {
                super::pdu_metadata::add_relation(
                    &pdu.room_id,
                    &thread.event_id,
                    &pdu.event_id,
                    rel_type,
                )
                .await?;
                relates_added = true;
                // thread_id = Some(thread.event_id.clone());
                super::thread::add_to_thread(&thread.event_id, pdu).await?;
            }
            _ => {} // Handled below with extracted event_id and rel_type
        }
    }
    if !relates_added && let Ok(content) = pdu.get_content::<ExtractRelatesToEventId>() {
        super::pdu_metadata::add_relation(
            &pdu.room_id,
            &content.relates_to.event_id,
            &pdu.event_id,
            content.relates_to.rel_type,
        )
        .await?;
    }

    match pdu.event_ty {
        TimelineEventType::RoomRedaction => {
            let room_version = crate::room::get_version(&pdu.room_id).await?;
            if let Some(redact_id) = pdu.redacts_id(&room_version) {
                redact_pdu(&redact_id, pdu, &room_version).await?;
            }
        }
        TimelineEventType::SpaceChild => {
            if let Some(_state_key) = &pdu.state_key {
                let mut cache = super::space::ROOM_ID_SPACE_CHUNK_CACHE.lock().unwrap();
                cache.remove(&(pdu.room_id.clone(), false));
                cache.remove(&(pdu.room_id.clone(), true));
            }
        }
        TimelineEventType::RoomMember => {
            if let Some(state_key) = &pdu.state_key {
                #[derive(Deserialize)]
                struct ExtractMembership {
                    membership: MembershipState,
                }

                // if the state_key fails
                let target_user_id = UserId::parse(state_key.clone())
                    .expect("This state_key was previously validated");

                let content = pdu
                    .get_content::<ExtractMembership>()
                    .map_err(|_| AppError::internal("Invalid content in pdu."))?;

                let stripped_state = match content.membership {
                    // Only an invitation of one of this server's users may name the room's
                    // other members. No member of the room asked for a knock, and no client
                    // reads the state kept for a user of another server.
                    MembershipState::Invite
                        if crate::config::get().server_name == target_user_id.server_name() =>
                    {
                        Some(state::invitation_stripped(pdu).await?)
                    }
                    MembershipState::Invite | MembershipState::Knock => {
                        let state = state::summary_stripped(pdu).await?;
                        Some(state)
                    }
                    _ => None,
                };

                if content.membership == MembershipState::Join {
                    let _ = crate::user::ping_presence(&pdu.sender, &PresenceState::Online).await;
                }
                // Update our membership info, we do this here incase a user is invited
                // and immediately leaves we need the DB to record the invite event for auth
                membership::update_membership(
                    &pdu.event_id,
                    pdu.event_sn,
                    &pdu.room_id,
                    &target_user_id,
                    content.membership,
                    &pdu.sender,
                    stripped_state,
                )
                .await?;

                // Invalidate appservice room cache when membership changes
                // This ensures that when a bridge user joins a room, subsequent messages
                // will correctly check if the appservice should receive them
                crate::APPSERVICE_IN_ROOM_CACHE
                    .write()
                    .unwrap()
                    .remove(&pdu.room_id);
            }
        }
        TimelineEventType::RoomMessage => {
            #[derive(Deserialize)]
            struct ExtractBody {
                body: Option<String>,
            }

            let content = pdu
                .get_content::<ExtractBody>()
                .map_err(|_| AppError::internal("Invalid content in pdu."))?;

            if let Some(body) = content.body
                && let Ok(admin_room) = super::resolve_local_alias(
                    <&RoomAliasId>::try_from(format!("#admins:{}", conf.server_name).as_str())
                        .expect("#admins:server_name is a valid room alias"),
                )
                .await
            {
                let server_user = config::server_user_id();

                let to_palpo = body.starts_with(&format!("{server_user}: "))
                    || body.starts_with(&format!("{server_user} "))
                    || body == format!("{server_user}:")
                    || body == format!("{server_user}");

                // This will evaluate to false if the emergency password is set up so that
                // the administrator can execute commands as palpo
                let from_palpo = pdu.sender == server_user && conf.emergency_password.is_none();

                // Whoever controls the room, only a current local admin may
                // drive the admin console. This is re-read from the DB so a
                // revoked admin who is still in the room loses it at once.
                let sender_is_admin = pdu.sender == server_user
                    || (pdu.sender.server_name() == conf.server_name
                        && data::user::is_admin(&pdu.sender).await.unwrap_or(false));

                if to_palpo && !from_palpo && admin_room == pdu.room_id && sender_is_admin {
                    let _ = crate::admin::executor()
                        .command(body, Some(pdu.event_id.clone()))
                        .await;
                }
            }
        }
        TimelineEventType::RoomTombstone => {
            #[derive(Deserialize)]
            struct ExtractReplacementRoom {
                replacement_room: Option<OwnedRoomId>,
            }

            let content = pdu
                .get_content::<ExtractReplacementRoom>()
                .map_err(|_| AppError::internal("invalid content in tombstone pdu"))?;

            if let Some(new_room_id) = content.replacement_room {
                let local_user_ids = super::user::local_users(&pdu.room_id).await?;
                for user_id in &local_user_ids {
                    super::user::copy_room_tags_and_direct_to_room(
                        user_id,
                        &pdu.room_id,
                        &new_room_id,
                    )
                    .await?;
                    super::user::copy_push_rules_from_room_to_room(
                        user_id,
                        &pdu.room_id,
                        &new_room_id,
                    )
                    .await?;
                }
            }
        }
        _ => {}
    }

    // Prepare the exact after-state while the PDU is still an outlier. Its
    // publication cursor, immutable snapshot and live visibility commit below.
    let frame_id = state::prepare_append_frame(pdu).await?;
    let event_data = DbEventData {
        event_id: pdu.event_id.clone(),
        event_sn: pdu.event_sn,
        room_id: pdu.room_id.to_owned(),
        internal_metadata: None,
        json_data: serde_json::to_value(&pdu_json)?,
        format_version: None,
    };
    // An idempotent retry can return the published event without appending it
    // again. Commit the graph with visibility, before notifying any readers.
    connect()
        .transaction::<_, AppError, _>(async |conn| {
            event_data.save_with_conn(conn).await?;
            state::replace_extremities(
                conn,
                &pdu.room_id,
                leaves.iter().map(Borrow::borrow).collect(),
                pdu.is_outlier.then_some(&*pdu.event_id),
                state_lock,
            )
            .await?;
            save_predecessors(conn, pdu).await?;
            crate::event::sticky::publish_live_frame_with_conn(conn, pdu, frame_id).await?;
            if pdu.state_key.is_none() {
                state::attach_message_frame(conn, &pdu.event_id, frame_id).await?;
            }
            Ok(())
        })
        .await?;

    crate::watcher::notify_scope(pdu.room_id.as_str());

    // Update Relationships
    #[derive(Deserialize, Clone, Debug)]
    struct ExtractRelatesTo {
        #[serde(rename = "m.relates_to")]
        relates_to: Relation,
    }

    crate::event::search::save_pdu(pdu, &pdu_json).await?;

    // We set the room state after inserting the pdu, so that we never have a moment in time
    // where events in the current room state do not exist
    // Non-state events already reference the current room frame. Avoid a
    // separate invitation-lock transaction and a redundant room row update.
    if pdu.state_key.is_some() {
        state::set_room_state(&pdu.room_id, frame_id).await?;
    }

    #[cfg(feature = "unstable-msc4495")]
    {
        if pdu.event_ty == TimelineEventType::RoomMember {
            if let Some(state_key) = &pdu.state_key
                && let Ok(user_id) = UserId::parse(state_key)
            {
                // A leaving local user is no longer returned by `local_users`, but their
                // own recipient set changed too and still needs a final removal delta.
                crate::user::presence::recipients::schedule_recipients_changed(&user_id);
            }
            crate::user::presence::recipients::schedule_room_recipients_changed(&pdu.room_id);
        }
        let event_type = pdu.event_ty.to_string();
        if matches!(
            event_type.as_str(),
            "org.continuwuity.presence_v2.msc4495.room.presence_sharing"
                | "m.room.presence_sharing"
        ) {
            crate::user::presence::recipients::schedule_room_recipients_changed(&pdu.room_id);
        }
    }
    if pdu.state_key.is_some()
        && let Err(e) = crate::room::update_currents(&pdu.room_id).await
    {
        error!("failed to update statistics for room {}: {e}", pdu.room_id);
    }
    if pdu.state_key.is_some() {
        // MSC4354: the room's new current state may authorise sticky events that were
        // soft failed against the previous one. Spawned only now that the state is set,
        // so the re-evaluation sees it.
        crate::event::sticky::reevaluate_soft_failed_later(pdu.room_id.clone());
    }

    // Publish membership and the event's visibility frame before evaluating or
    // waking push work. In particular, a new invitation must be current when
    // the worker validates its target, and the PDU must already be readable.
    // Use the same bounded relation resolver as receipt validation, including
    // indirect references/reactions. Do this once before per-recipient actions.
    let thread_root = super::receipt::event_thread_root(pdu).await?;
    // Plain messages already have a NULL thread. Avoid rewriting the row,
    // but still clear a stale thread when reprocessing an event.
    diesel::update(
        event_points::table
            .find(&pdu.event_id)
            .filter(event_points::thread_id.is_distinct_from(thread_root.as_deref())),
    )
    .set(event_points::thread_id.eq(thread_root.as_deref()))
    .execute(&mut crate::data::db())
    .await?;
    let mut recipients = super::get_our_real_users(&pdu.room_id).await?;
    let invite_target = crate::user::pusher::local_invite_target(pdu);
    // Invited users do not receive ordinary room events. Only the exact local
    // target of this newly published invitation is an additional candidate.
    if let Some(target) = &invite_target
        && !recipients.contains(target)
    {
        recipients.push(target.clone());
    }
    let local_server = crate::config::server_name();
    let candidate_recipients: Vec<OwnedUserId> = recipients
        .into_iter()
        .filter(|uid| uid.server_name() == local_server && uid != &pdu.sender)
        .collect();

    if !candidate_recipients.is_empty() {
        let sync_pdu = pdu.to_sync_room_event_without_transaction_id();

        // Fetch power levels and the member count once for the room, outside the per-user loop
        let power_levels = crate::room::get_power_levels(pdu.room_id()).await.ok();
        let member_count = crate::room::joined_member_count(pdu.room_id()).await?;

        let mut push_inputs = data::user::pusher::load_recipient_push_inputs(
            &pdu.room_id,
            &candidate_recipients,
            &pdu.sender,
        )
        .await?;
        let flattened_pdu = FlattenedJson::from_raw(&sync_pdu);
        let power_levels_ctx = power_levels.as_ref().map(|pl| PushConditionPowerLevelsCtx {
            users: pl.users.clone(),
            users_default: pl.users_default,
            notifications: pl.notifications.clone(),
            rules: pl.rules.clone(),
        });

        let mut push_action_entries: Vec<(OwnedUserId, bool, bool)> =
            Vec::with_capacity(candidate_recipients.len());
        let mut outbound_pushes: Vec<(OwnedUserId, String)> = Vec::new();

        let visibility = pdu.fanout_visibility(&candidate_recipients);
        for user_id in &candidate_recipients {
            let Some(input) = push_inputs.remove(user_id) else {
                continue;
            };
            let allowed = if input.membership == "join" {
                visibility.allows(user_id).await?
            } else {
                input.membership == "invite"
                    && input.membership_event_id == pdu.event_id
                    && invite_target.as_ref() == Some(user_id)
            };
            if !allowed {
                continue;
            }

            let mut highlight = false;
            let mut notify = false;

            if !input.sender_ignored
                && let Some(pl_ctx) = &power_levels_ctx
            {
                let rules_for_user = resolve_recipient_push_ruleset(user_id, input.raw_push_rules);
                for action in data::user::pusher::evaluate_actions_with_ctx(
                    user_id,
                    input.display_name,
                    input.is_direct,
                    &rules_for_user,
                    pl_ctx,
                    &flattened_pdu,
                    &pdu.room_id,
                    member_count,
                )
                .await
                {
                    match action {
                        Action::Notify => notify = true,
                        Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes)) => {
                            highlight = true;
                        }
                        _ => {}
                    }
                }
            }

            push_action_entries.push((user_id.clone(), notify, highlight));
            if notify {
                for push_key in input.push_keys {
                    outbound_pushes.push((user_id.clone(), push_key));
                }
            }
        }

        if let Err(e) = push_action::upsert_push_actions_batch(
            &pdu.room_id,
            &pdu.event_id,
            &push_action_entries,
        )
        .await
        {
            error!("failed to upsert batched event push actions: {}", e);
        }

        enqueue_outbound_pushes_batch(&pdu.event_id, outbound_pushes).await?;
    }

    let all_appservices = crate::appservice::all().await?;
    let service_room = super::AppserviceRoom::new(&pdu.room_id);
    for appservice in all_appservices.values() {
        // Inbound-only registrations still own their namespaces, but cannot
        // receive transactions. Skip them before loading room membership.
        if appservice
            .registration
            .url
            .as_deref()
            .is_none_or(|url| url.trim().is_empty())
        {
            continue;
        }
        if service_room.includes(appservice).await? {
            crate::sending::send_pdu_appservice(appservice.registration.id.clone(), &pdu.event_id)
                .await?;
            continue;
        }

        // If the RoomMember event has a non-empty state_key, it is targeted at someone.
        // If it is our appservice user, we send this PDU to it.
        if pdu.event_ty == TimelineEventType::RoomMember
            && let Some(state_key_uid) = &pdu
                .state_key
                .as_ref()
                .and_then(|state_key| UserId::parse(state_key.as_str()).ok())
            && let Ok(appservice_uid) = UserId::parse_with_server_name(
                &*appservice.registration.sender_localpart,
                &conf.server_name,
            )
            && state_key_uid == &appservice_uid
        {
            crate::sending::send_pdu_appservice(appservice.registration.id.clone(), &pdu.event_id)
                .await?;
            continue;
        }
        let matching_users = || {
            config::get().server_name == pdu.sender.server_name()
                && appservice.is_user_match(&pdu.sender)
                || pdu.event_ty == TimelineEventType::RoomMember
                    && pdu.state_key.as_ref().is_some_and(|state_key| {
                        UserId::parse(state_key).is_ok_and(|user_id| {
                            config::get().server_name == user_id.server_name()
                                && appservice.is_user_match(&user_id)
                        })
                    })
        };
        let matching_aliases = service_room.matches_alias(appservice).await;
        if matching_aliases || appservice.rooms.is_match(pdu.room_id.as_str()) || matching_users() {
            crate::sending::send_pdu_appservice(appservice.registration.id.clone(), &pdu.event_id)
                .await?;
        }
    }

    // MSC2444: relay this event to remote servers holding a live peek on the
    // room. This is the single choke point for timeline events, so it covers
    // both locally authored events and events received from other member servers
    // (we are the resident forwarding to peekers). Guarded by world-readability:
    // if the room is no longer world-readable we must not leak events to
    // unaffiliated peekers (their peek will also fail to renew and lapse). On a
    // non-resident server there are no peekers, so this is a cheap no-op.
    let peeking_servers = crate::federation::peek::active_peeking_servers(&pdu.room_id).await;
    if !peeking_servers.is_empty() && crate::room::is_world_readable(&pdu.room_id).await {
        // Re-apply the room's server ACL: a server banned via m.room.server_acl
        // after its peek started must stop receiving events immediately, not
        // only when its peek eventually fails to renew.
        let mut allowed = Vec::with_capacity(peeking_servers.len());
        for server in peeking_servers {
            if crate::event::handler::acl_check(&server, &pdu.room_id)
                .await
                .is_ok()
            {
                allowed.push(server);
            }
        }
        if !allowed.is_empty()
            && let Err(e) =
                crate::sending::send_pdu_servers(allowed.into_iter(), &pdu.event_id).await
        {
            error!("failed to forward pdu to peeking servers: {e}");
        }
    }

    Ok(())
}

fn resolve_recipient_push_ruleset(user_id: &UserId, raw: Option<JsonValue>) -> Ruleset {
    let parsed = raw.and_then(|stored| {
        serde_json::from_value::<PushRulesEventContent>(stored.clone())
            .ok()
            .or_else(|| {
                serde_json::from_value::<PushRulesEvent>(stored)
                    .ok()
                    .map(|ev| ev.content)
            })
    });
    let mut content =
        parsed.unwrap_or_else(|| PushRulesEventContent::new(Ruleset::server_default(user_id)));
    content
        .global
        .update_with_server_default(Ruleset::server_default(user_id));
    content.global
}

async fn enqueue_outbound_pushes_batch(
    pdu_id: &EventId,
    targets: Vec<(OwnedUserId, String)>,
) -> AppResult<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let kinds: Vec<crate::sending::OutgoingKind> = targets
        .into_iter()
        .map(|(uid, pushkey)| crate::sending::OutgoingKind::Push(uid, pushkey))
        .collect();
    connect()
        .transaction::<_, AppError, _>(async |conn| {
            for chunk in kinds.chunks(512) {
                let rows: Vec<NewDbOutgoingRequest> = chunk
                    .iter()
                    .map(|kind| match kind {
                        crate::sending::OutgoingKind::Push(uid, pushkey) => NewDbOutgoingRequest {
                            kind: kind.name().to_owned(),
                            appservice_id: None,
                            user_id: Some(uid.clone()),
                            pushkey: Some(pushkey.clone()),
                            server_id: None,
                            pdu_id: Some(pdu_id.to_owned()),
                            edu_json: None,
                        },
                        _ => unreachable!(),
                    })
                    .collect();
                diesel::insert_into(outgoing_requests::table)
                    .values(&rows)
                    .execute(conn)
                    .await?;
            }
            Ok(())
        })
        .await?;
    for kind in kinds {
        crate::sending::notify(kind)?;
    }
    Ok(())
}

async fn check_pdu_for_admin_room(pdu: &PduEvent, sender: &UserId) -> AppResult<()> {
    let conf = crate::config::get();
    match pdu.event_type() {
        TimelineEventType::RoomEncryption => {
            warn!("Encryption is not allowed in the admins room");
            return Err(MatrixError::forbidden(
                "Encryption is not allowed in the admins room.",
                None,
            )
            .into());
        }
        TimelineEventType::RoomMember => {
            #[derive(Deserialize)]
            struct ExtractMembership {
                membership: MembershipState,
            }

            let target = pdu
                .state_key
                .clone()
                .filter(|v| v.starts_with("@"))
                .unwrap_or(sender.as_str().to_owned());
            let server_name = &conf.server_name;
            let server_user = config::server_user_id();
            let content = pdu
                .get_content::<ExtractMembership>()
                .map_err(|_| AppError::internal("invalid content in pdu."))?;

            if content.membership == MembershipState::Leave {
                if target == *server_user {
                    warn!("Palpo user cannot leave from admins room");
                    return Err(MatrixError::forbidden(
                        "Palpo user cannot leave from admins room.",
                        None,
                    )
                    .into());
                }

                let count = super::joined_users(pdu.room_id(), None)
                    .await?
                    .iter()
                    .filter(|m| m.server_name() == server_name)
                    .filter(|m| m.as_str() != target)
                    .count();
                if count < 2 {
                    warn!("Last admin cannot leave from admins room");
                    return Err(MatrixError::forbidden(
                        "Last admin cannot leave from admins room.",
                        None,
                    )
                    .into());
                }
            }

            if content.membership == MembershipState::Ban && pdu.state_key().is_some() {
                if target == *server_user {
                    warn!("Palpo user cannot be banned in admins room");
                    return Err(MatrixError::forbidden(
                        "Palpo user cannot be banned in admins room.",
                        None,
                    )
                    .into());
                }

                let count = super::joined_users(pdu.room_id(), None)
                    .await?
                    .iter()
                    .filter(|m| m.server_name() == server_name)
                    .filter(|m| m.as_str() != target)
                    .count();
                if count < 2 {
                    warn!("Last admin cannot be banned in admins room");
                    return Err(MatrixError::forbidden(
                        "Last admin cannot be banned in admins room.",
                        None,
                    )
                    .into());
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Creates a new persisted data unit and adds it to a room.
#[tracing::instrument(skip_all)]
pub async fn build_and_append_pdu(
    pdu_builder: PduBuilder,
    sender: &UserId,
    room_id: &RoomId,
    room_version: &RoomVersionId,
    state_lock: &RoomMutexGuard,
) -> AppResult<SnPduEvent> {
    match build_and_append_pdu_with_transaction(
        pdu_builder,
        sender,
        room_id,
        room_version,
        state_lock,
        None,
    )
    .await?
    {
        AppendOutcome::Event(pdu) => Ok(*pdu),
        AppendOutcome::Receipt(_) => Err(AppError::internal(
            "unexpected receipt without a transaction",
        )),
    }
}

/// A transaction may outlive the history containing its event.
pub(crate) enum AppendOutcome {
    Event(Box<SnPduEvent>),
    Receipt(OwnedEventId),
}

impl AppendOutcome {
    pub(crate) fn into_event_id(self) -> OwnedEventId {
        match self {
            Self::Event(event) => event.pdu.event_id,
            Self::Receipt(id) => id,
        }
    }
}

const MAX_REMOTE_POLICY_APPEND_ATTEMPTS: usize = 4;

struct PendingRemotePolicy {
    pdu: PduEvent,
    pdu_json: CanonicalJsonObject,
    version_rules: RoomVersionRules,
    snapshot: (Option<i64>, BTreeSet<OwnedEventId>),
    policy: crate::core::events::room::policy::RoomPolicyEventContent,
}

enum AppendPhase {
    Done((AppendOutcome, bool)),
    NeedsRemotePolicy(Box<PendingRemotePolicy>),
}

fn clone_pdu_builder(builder: &PduBuilder) -> PduBuilder {
    PduBuilder {
        event_type: builder.event_type.clone(),
        content: builder.content.clone(),
        unsigned: builder.unsigned.clone(),
        state_key: builder.state_key.clone(),
        redacts: builder.redacts.clone(),
        timestamp: builder.timestamp,
        transaction_device: builder.transaction_device.clone(),
        transaction_endpoint: builder.transaction_endpoint.clone(),
        sticky_duration_ms: builder.sticky_duration_ms,
    }
}

async fn snapshot_room_append_cursor(
    room_id: &RoomId,
) -> AppResult<(Option<i64>, BTreeSet<OwnedEventId>)> {
    let frame = match state::get_room_frame_id(room_id, None).await {
        Ok(frame) => Some(frame),
        Err(error) if error.is_not_found() => None,
        Err(error) => return Err(error),
    };
    let leaves = state::get_forward_extremities(room_id)
        .await?
        .into_iter()
        .collect();
    Ok((frame, leaves))
}

async fn lookup_existing_transaction_pdu(
    pdu_builder: &PduBuilder,
    sender: &UserId,
    room_id: &RoomId,
    room_version: &RoomVersionId,
    transaction: Option<(&str, &TransactionId, Option<&DeviceId>)>,
) -> AppResult<Option<(AppendOutcome, bool)>> {
    let Some((endpoint, txn_id, device_id)) = transaction else {
        return Ok(None);
    };
    if let Some(event_id) = data::room::transaction_id::get_scoped_event_id(
        txn_id,
        sender,
        device_id,
        Some(room_id),
        endpoint,
    )
    .await?
    {
        // Purging history intentionally leaves completed receipts intact. Repair
        // missing federation deliveries only while the payload is still available.
        let retained = diesel_exists!(
            event_datas::table.filter(event_datas::event_id.eq(&event_id)),
            &mut data::db()
        )?;
        return Ok(Some((AppendOutcome::Receipt(event_id), retained)));
    }
    // Only /redact includes the target in its URL. A retry of /send with a
    // changed redaction body still identifies the original transaction.
    let redacts_target = if endpoint.starts_with("room/redact/") {
        pdu_builder_redacts_id(pdu_builder, room_version)
    } else {
        None
    };
    if let Some(event_id) = data::room::transaction_id::find_published_transaction_event(
        txn_id,
        sender,
        device_id,
        room_id,
        &pdu_builder.event_type.to_string(),
        redacts_target.as_deref(),
        endpoint,
    )
    .await?
    {
        data::room::transaction_id::add_scoped_txn_id(
            txn_id,
            sender,
            device_id,
            Some(room_id),
            Some(&event_id),
            endpoint,
        )
        .await?;
        return Ok(Some((AppendOutcome::Receipt(event_id), true)));
    }
    Ok(None)
}

async fn record_transaction_pdu(
    sender: &UserId,
    room_id: &RoomId,
    event_id: &EventId,
    transaction: Option<(&str, &TransactionId, Option<&DeviceId>)>,
) -> AppResult<()> {
    if let Some((endpoint, txn_id, device_id)) = transaction {
        data::room::transaction_id::add_scoped_txn_id(
            txn_id,
            sender,
            device_id,
            Some(room_id),
            Some(event_id),
            endpoint,
        )
        .await?;
    }
    Ok(())
}

/// Build a local event while fencing both transaction lookup and event append
/// across processes. A published event can be recovered if receipt recording fails.
///
/// When a room configures a remote MSC4284 Policy Server, the `COORDINATION_POOL`
/// lease and PostgreSQL append lock are released before awaiting the external HTTP
/// signing request, then re-acquired to verify the room's append cursor did not race
/// across processes before persisting the signed PDU.
pub(crate) async fn build_and_append_pdu_with_transaction(
    mut pdu_builder: PduBuilder,
    sender: &UserId,
    room_id: &RoomId,
    room_version: &RoomVersionId,
    state_lock: &RoomMutexGuard,
    transaction: Option<(&str, &TransactionId, Option<&DeviceId>)>,
) -> AppResult<AppendOutcome> {
    if let Some((endpoint, txn_id, device_id)) = transaction {
        pdu_builder.unsigned.insert(
            "transaction_id".to_owned(),
            serde_json::value::to_raw_value(txn_id)?,
        );
        pdu_builder.transaction_endpoint = Some(endpoint.to_owned());
        pdu_builder.transaction_device = device_id.map(ToOwned::to_owned);
    }
    // The process-local state mutex held by the caller is not sufficient when several
    // Palpo processes serve the same database. Keep a transaction-scoped PostgreSQL lock
    // from the first current-state/prev-event read through timeline publication, except
    // across outbound Policy Server HTTP round trips which must never pin COORDINATION_POOL.
    let mut resolved = None;
    for _ in 0..MAX_REMOTE_POLICY_APPEND_ATTEMPTS {
        let candidate_builder = clone_pdu_builder(&pdu_builder);
        let mut fence = coordination_connect();
        let phase = fence
            .transaction::<_, AppError, _>(async |conn| {
                crate::data::room::timeline::lock_event_append(conn, room_id)
                    .await
                    .map_err(|e| {
                        AppError::internal(format!(
                            "failed to acquire the event append lock for room {room_id}: {e}"
                        ))
                    })?;
                if let Some(existing) = lookup_existing_transaction_pdu(
                    &candidate_builder,
                    sender,
                    room_id,
                    room_version,
                    transaction,
                )
                .await?
                {
                    return Ok(AppendPhase::Done(existing));
                }
                let mut candidate_builder = candidate_builder;
                membership::ensure_membership_invite_allowed(&candidate_builder, sender).await?;
                #[cfg(feature = "unstable-msc1763")]
                crate::retention::validate_local(
                    &candidate_builder.event_type.to_string(),
                    candidate_builder.state_key.as_deref(),
                    candidate_builder.content.get(),
                )?;
                let version_rules = crate::room::get_version_rules(room_version)?;
                validate_local_redaction(&mut candidate_builder, sender, room_id, &version_rules)
                    .await?;
                if let Some(state_key) = &candidate_builder.state_key
                    && let Ok(curr_state) = super::get_state(
                        room_id,
                        &candidate_builder.event_type.to_string().into(),
                        state_key,
                        None,
                    )
                    .await
                    && curr_state.content.get() == candidate_builder.content.get()
                    && state_send_is_deduplicable(
                        candidate_builder.sticky_duration_ms,
                        curr_state.sticky_duration_ms(),
                    )
                {
                    record_transaction_pdu(sender, room_id, &curr_state.event_id, transaction)
                        .await?;
                    return Ok(AppendPhase::Done((
                        AppendOutcome::Event(Box::new(curr_state)),
                        transaction.is_some(),
                    )));
                }

                let snapshot = snapshot_room_append_cursor(room_id).await?;
                let (pdu, mut pdu_json) = candidate_builder
                    .hash_sign(sender, room_id, room_version)
                    .await?;
                let target_room_id = pdu.room_id.clone();
                crate::room::ensure_room(&target_room_id, room_version).await?;
                if crate::room::is_admin_room(&target_room_id).await? {
                    check_pdu_for_admin_room(&pdu, sender).await?;
                }

                if let Some(policy) = crate::room::policy::prepare_local_event_check(
                    &target_room_id,
                    &mut pdu_json,
                    &version_rules,
                )
                .await?
                {
                    return Ok(AppendPhase::NeedsRemotePolicy(Box::new(
                        PendingRemotePolicy {
                            pdu,
                            pdu_json,
                            version_rules,
                            snapshot,
                            policy,
                        },
                    )));
                }

                let (pdu, pdu_json, _event_guard) =
                    PduBuilder::save_as_outlier(pdu, pdu_json, sender).await?;
                append_pdu_fenced(&pdu, pdu_json, state_lock).await?;
                record_transaction_pdu(sender, room_id, &pdu.event_id, transaction).await?;
                Ok(AppendPhase::Done((
                    AppendOutcome::Event(Box::new(pdu)),
                    true,
                )))
            })
            .await?;

        let mut pending = match phase {
            AppendPhase::Done(done) => {
                resolved = Some(done);
                break;
            }
            AppendPhase::NeedsRemotePolicy(pending) => *pending,
        };

        // External HTTP round trip runs with zero COORDINATION_POOL connections held.
        crate::room::policy::sign_with_remote_policy(
            &pending.policy,
            &mut pending.pdu_json,
            &pending.version_rules,
        )
        .await?;

        let mut fence = coordination_connect();
        let committed = fence
            .transaction::<_, AppError, _>(async |conn| {
                crate::data::room::timeline::lock_event_append(conn, room_id)
                    .await
                    .map_err(|e| {
                        AppError::internal(format!(
                            "failed to acquire the event append lock for room {room_id}: {e}"
                        ))
                    })?;
                if let Some(existing) = lookup_existing_transaction_pdu(
                    &pdu_builder,
                    sender,
                    room_id,
                    room_version,
                    transaction,
                )
                .await?
                {
                    return Ok(Some(existing));
                }
                if snapshot_room_append_cursor(room_id).await? != pending.snapshot {
                    return Ok(None);
                }
                if crate::room::is_admin_room(&pending.pdu.room_id).await? {
                    check_pdu_for_admin_room(&pending.pdu, sender).await?;
                }
                let (pdu, pdu_json, _event_guard) =
                    PduBuilder::save_as_outlier(pending.pdu, pending.pdu_json, sender).await?;
                append_pdu_fenced(&pdu, pdu_json, state_lock).await?;
                record_transaction_pdu(sender, room_id, &pdu.event_id, transaction).await?;
                Ok(Some((AppendOutcome::Event(Box::new(pdu)), true)))
            })
            .await?;

        if let Some(done) = committed {
            resolved = Some(done);
            break;
        }
    }

    let (outcome, deliver) = resolved.ok_or_else(|| {
        AppError::internal(
            "room state changed concurrently during policy signing; retry event send",
        )
    })?;

    // Deliver to participating servers only after releasing the append fence. Queueing
    // unrelated destinations must not prevent another process from building the room's
    // next event.
    // A completed client receipt can survive a failed federation enqueue.
    // Retry delivery of the same PDU; federation deduplicates its event ID.
    if deliver {
        let event_id = match &outcome {
            AppendOutcome::Event(pdu) => &pdu.event_id,
            AppendOutcome::Receipt(id) => id,
        };
        let servers = super::participating_servers(room_id, false).await?;
        crate::sending::send_pdu_servers(servers.into_iter(), event_id).await?;
    }

    Ok(outcome)
}

/// Creates and appends a PDU even when an equivalent state event is already
/// current. Delayed events need this so each successful delay id is observable
/// on its own timeline event.
/// The caller must already hold the cross-process room append lock and must queue
/// federation delivery after its surrounding transaction commits.
#[tracing::instrument(skip_all)]
pub async fn build_and_append_pdu_force_locked(
    pdu_builder: PduBuilder,
    sender: &UserId,
    room_id: &RoomId,
    room_version: &RoomVersionId,
    state_lock: &RoomMutexGuard,
) -> AppResult<SnPduEvent> {
    let (pdu, appended) =
        build_and_append_pdu_locked(pdu_builder, sender, room_id, room_version, state_lock, true)
            .await?;
    debug_assert!(appended, "forced room event append cannot be deduplicated");
    Ok(pdu)
}

/// Queue a locally authored PDU for participating remote servers after its room append
/// fence has been released. Delayed-event callers invoke this after their row-locking
/// transaction commits as well.
pub(crate) async fn deliver_local_pdu(room_id: &RoomId, event_id: &EventId) -> AppResult<()> {
    let servers = super::participating_servers(room_id, false).await?;
    crate::sending::send_pdu_servers(servers.into_iter(), event_id).await
}

async fn build_and_append_pdu_locked(
    mut pdu_builder: PduBuilder,
    sender: &UserId,
    room_id: &RoomId,
    room_version: &RoomVersionId,
    state_lock: &RoomMutexGuard,
    force: bool,
) -> AppResult<(SnPduEvent, bool)> {
    membership::ensure_membership_invite_allowed(&pdu_builder, sender).await?;
    #[cfg(feature = "unstable-msc1763")]
    crate::retention::validate_local(
        &pdu_builder.event_type.to_string(),
        pdu_builder.state_key.as_deref(),
        pdu_builder.content.get(),
    )?;
    let version_rules = crate::room::get_version_rules(room_version)?;
    validate_local_redaction(&mut pdu_builder, sender, room_id, &version_rules).await?;
    if !force
        && let Some(state_key) = &pdu_builder.state_key
        && let Ok(curr_state) = super::get_state(
            room_id,
            &pdu_builder.event_type.to_string().into(),
            state_key,
            None,
        )
        .await
        && curr_state.content.get() == pdu_builder.content.get()
        && state_send_is_deduplicable(
            pdu_builder.sticky_duration_ms,
            curr_state.sticky_duration_ms(),
        )
    {
        return Ok((curr_state, false));
    }

    let (pdu, mut pdu_json) = pdu_builder.hash_sign(sender, room_id, room_version).await?;
    let room_id = pdu.room_id.clone();
    crate::room::ensure_room(&room_id, room_version).await?;

    // Ask the room's Policy Server (MSC4284) to vouch for the event before it goes
    // anywhere. A refusal means the policy server considers the event spam, so the client
    // request fails rather than the event being sent out unsigned. `append_pdu` persists
    // the signature we obtained, so it travels with the event over federation.
    crate::room::policy::check_event(&room_id, &mut pdu_json, &version_rules).await?;

    // let conf = crate::config::get();
    // let admin_room = super::resolve_local_alias(
    //     <&RoomAliasId>::try_from(format!("#admins:{}", &conf.server_name).as_str())
    //         .expect("#admins:server_name is a valid room alias"),
    // )?;
    if crate::room::is_admin_room(&room_id).await? {
        check_pdu_for_admin_room(&pdu, sender).await?;
    }

    let (pdu, pdu_json, _event_guard) = PduBuilder::save_as_outlier(pdu, pdu_json, sender).await?;

    append_pdu_fenced(&pdu, pdu_json, state_lock).await?;

    // In case we are kicking or banning a user, we need to inform their server of the change
    // move to append pdu
    // if pdu.event_ty == TimelineEventType::RoomMember {
    //     crate::room::update_joined_servers(&room_id)?;
    //     crate::room::update_currents(&room_id)?;
    // }

    Ok((pdu, true))
}

fn state_send_is_deduplicable(
    requested_sticky: Option<crate::core::events::sticky::StickyDurationMs>,
    current_sticky: Option<crate::core::events::sticky::StickyDurationMs>,
) -> bool {
    requested_sticky.is_none() && current_sticky.is_none()
}

fn pdu_builder_redacts_id(
    pdu_builder: &PduBuilder,
    room_version: &RoomVersionId,
) -> Option<OwnedEventId> {
    if pdu_builder.event_type != TimelineEventType::RoomRedaction || pdu_builder.state_key.is_some()
    {
        return None;
    }
    let content_redacts = room_version
        .rules()
        .map(|rules| rules.redaction.content_field_redacts)
        .unwrap_or(!matches!(
            *room_version,
            RoomVersionId::V1
                | RoomVersionId::V2
                | RoomVersionId::V3
                | RoomVersionId::V4
                | RoomVersionId::V5
                | RoomVersionId::V6
                | RoomVersionId::V7
                | RoomVersionId::V8
                | RoomVersionId::V9
                | RoomVersionId::V10
        ));
    if content_redacts {
        extract_content_redacts_id(&pdu_builder.content).ok()
    } else {
        pdu_builder.redacts.clone()
    }
}

fn extract_content_redacts_id(content: &serde_json::value::RawValue) -> AppResult<OwnedEventId> {
    let object: serde_json::Map<String, JsonValue> = serde_json::from_str(content.get())
        .map_err(|_| MatrixError::bad_json("Invalid JSON in `m.room.redaction` content."))?;
    let Some(redacts_val) = object.get("redacts") else {
        return Err(MatrixError::bad_json(
            "`m.room.redaction` content is missing `redacts` field.",
        )
        .into());
    };
    let Some(redacts_str) = redacts_val.as_str() else {
        return Err(MatrixError::bad_json(
            "`m.room.redaction` `content.redacts` must be a string.",
        )
        .into());
    };
    EventId::parse(redacts_str).map_err(|_| {
        MatrixError::bad_json("`m.room.redaction` `content.redacts` is not a valid event ID.")
            .into()
    })
}

async fn validate_local_redaction(
    pdu_builder: &mut PduBuilder,
    sender: &UserId,
    room_id: &RoomId,
    version_rules: &RoomVersionRules,
) -> AppResult<()> {
    if pdu_builder.event_type != TimelineEventType::RoomRedaction || pdu_builder.state_key.is_some()
    {
        return Ok(());
    }
    if !super::user::is_joined(sender, room_id).await? {
        return Err(MatrixError::forbidden("You are not joined to this room.", None).into());
    }
    let redact_id = if version_rules.redaction.content_field_redacts {
        pdu_builder.redacts = None;
        extract_content_redacts_id(&pdu_builder.content)?
    } else {
        match pdu_builder.redacts.clone() {
            Some(redact_id) => redact_id,
            None => {
                return Err(MatrixError::bad_json(
                    "`m.room.redaction` event is missing top-level `redacts` field.",
                )
                .into());
            }
        }
    };
    if let Ok(target_pdu) = get_pdu(&redact_id).await
        && target_pdu.room_id != *room_id
    {
        return Err(
            MatrixError::forbidden("Cannot redact an event from another room.", None).into(),
        );
    }
    if !state::user_can_redact(&redact_id, sender, room_id, false).await? {
        return Err(MatrixError::forbidden(
            "You don't have permission to redact this event.",
            None,
        )
        .into());
    }
    Ok(())
}

/// Replace a PDU with the redacted form.
#[tracing::instrument(skip(reason))]
pub async fn redact_pdu(
    event_id: &EventId,
    reason: &PduEvent,
    room_version: &RoomVersionId,
) -> AppResult<()> {
    // TODO: Don't reserialize, keep original json
    let mut pdu = match get_pdu(event_id).await {
        Ok(pdu) => pdu,
        Err(e) if e.is_not_found() => return Ok(()),
        Err(e) => return Err(e),
    };
    if pdu.room_id != reason.room_id {
        return Ok(());
    }
    pdu.redact_for_version(room_version, reason)?;
    let redacted_json = serde_json::to_value(to_canonical_object(&pdu)?)?;
    let scrubbed_roots = super::thread::prepare_scrubbed_thread_roots(&pdu).await?;
    connect()
        .transaction::<_, AppError, _>(async |conn| {
            diesel::update(event_datas::table.filter(event_datas::event_id.eq(event_id)))
                .set(event_datas::json_data.eq(&redacted_json))
                .execute(conn)
                .await?;
            diesel::update(events::table.filter(events::id.eq(event_id)))
                .set(events::is_redacted.eq(true))
                .execute(conn)
                .await?;
            diesel::delete(event_searches::table.filter(event_searches::event_id.eq(event_id)))
                .execute(conn)
                .await?;
            // The redacted event no longer carries a sticky object, so stop delivering it
            // outside the timeline.
            diesel::delete(event_stickies::table.filter(event_stickies::event_id.eq(event_id)))
                .execute(conn)
                .await?;
            for (root_id, root_json) in &scrubbed_roots {
                diesel::update(event_datas::table.filter(event_datas::event_id.eq(root_id)))
                    .set(event_datas::json_data.eq(root_json))
                    .execute(conn)
                    .await?;
            }
            push_action::remove_actions_for_event_with_conn(conn, &pdu.room_id, event_id).await?;

            Ok(())
        })
        .await
}

pub async fn is_event_next_to_backward_gap(event: &PduEvent) -> AppResult<bool> {
    let mut event_ids = event.prev_events.clone();
    event_ids.push(event.event_id().to_owned());
    let query = event_backward_extremities::table
        .filter(event_backward_extremities::room_id.eq(event.room_id()))
        .filter(event_backward_extremities::event_id.eq_any(event_ids));
    Ok(diesel_exists!(query, &mut crate::data::db())?)
}

pub async fn is_event_next_to_forward_gap(event: &PduEvent) -> AppResult<bool> {
    let mut event_ids = event.prev_events.clone();
    event_ids.push(event.event_id().to_owned());
    let query = event_forward_extremities::table
        .filter(event_forward_extremities::room_id.eq(event.room_id()))
        .filter(event_forward_extremities::event_id.eq_any(event_ids));
    Ok(diesel_exists!(query, &mut crate::data::db())?)
}

#[cfg(test)]
mod tests {
    use serde_json::value::RawValue;

    use super::{canonicalize_prev_content, state_send_is_deduplicable};
    use crate::core::events::sticky::StickyDurationMs;
    use crate::core::identifiers::{EventId, OwnedEventId, OwnedRoomId, RoomId};
    use crate::core::serde::to_canonical_object;

    fn ids() -> (OwnedEventId, OwnedRoomId, OwnedEventId) {
        (
            EventId::parse("$current:example.org").unwrap().to_owned(),
            RoomId::parse("!room:example.org").unwrap().to_owned(),
            EventId::parse("$prev:example.org").unwrap().to_owned(),
        )
    }

    fn raw(s: &str) -> Box<RawValue> {
        RawValue::from_string(s.to_owned()).unwrap()
    }

    #[test]
    fn canonicalize_prev_content_some_for_canonical_input() {
        let (event_id, room_id, prev_event_id) = ids();
        let content = raw(r#"{"membership":"join"}"#);

        let got = canonicalize_prev_content(&content, &event_id, &room_id, &prev_event_id);

        let expected = to_canonical_object(serde_json::json!({"membership":"join"})).unwrap();
        assert_eq!(got, Some(expected));
    }

    #[test]
    fn state_deduplication_preserves_sticky_form_changes() {
        let sticky = Some(StickyDurationMs::new_clamped(60_000_u64));

        assert!(state_send_is_deduplicable(None, None));
        assert!(!state_send_is_deduplicable(sticky, None));
        assert!(!state_send_is_deduplicable(None, sticky));
        assert!(!state_send_is_deduplicable(sticky, sticky));
    }

    #[test]
    fn canonicalize_prev_content_none_for_float_input() {
        let (event_id, room_id, prev_event_id) = ids();
        let content = raw(r#"{"temp_c":21.5}"#);

        let got = canonicalize_prev_content(&content, &event_id, &room_id, &prev_event_id);

        assert_eq!(got, None);
    }

    #[test]
    fn canonicalize_prev_content_warns_on_float_input() {
        let (_guard, logs) = crate::logging::capture_test_logs();
        let (event_id, room_id, prev_event_id) = ids();
        let content = raw(r#"{"wind_kph":3.4}"#);

        let got = canonicalize_prev_content(&content, &event_id, &room_id, &prev_event_id);

        assert_eq!(got, None);
        assert!(logs().contains("skipping unsigned.prev_content"));
        assert!(logs().contains("$current:example.org"));
        assert!(logs().contains("!room:example.org"));
        assert!(logs().contains("$prev:example.org"));
    }

    #[test]
    fn canonicalize_prev_content_single_warn_for_multiple_floats() {
        let (_guard, logs) = crate::logging::capture_test_logs();
        let (event_id, room_id, prev_event_id) = ids();
        let content = raw(r#"{"temp_c":21.5,"feels_like_c":18.2,"wind_kph":3.4}"#);

        let got = canonicalize_prev_content(&content, &event_id, &room_id, &prev_event_id);

        assert_eq!(got, None);

        assert_eq!(
            logs()
                .lines()
                .filter(|line| line.contains("skipping unsigned.prev_content"))
                .count(),
            1
        );
    }
}
