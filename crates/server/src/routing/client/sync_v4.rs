//! Core room delivery for the pending-publication simplified sliding sync API.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Bool, Json, Nullable, Text};
use horme::RunQueryDsl;
use ring::hmac;
use salvo::prelude::*;
use uuid::Uuid;

use crate::core::client::filter::RoomEventFilter;
use crate::core::client::sync_events::v4::{self, request, response};
use crate::core::events::receipt::combine_receipt_event_contents;
use crate::core::events::tag::TagEventContent;
use crate::core::events::{AnyRawAccountDataEvent, StateEventType, TimelineEventType};
use crate::core::serde::RawJson;
use crate::core::{
    DeviceId, OwnedDeviceId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
};
use crate::event::BatchToken;
use crate::routing::prelude::*;
use crate::{AppResult, data, room};

type Key = (OwnedUserId, OwnedDeviceId, String);
type Slot = Arc<tokio::sync::Mutex<Connection>>;
type StateKey = (StateEventType, String);

#[derive(Clone, Default)]
struct Snapshot {
    until: Option<i64>,
    invite_delivery: Option<i64>,
    rooms: BTreeMap<OwnedRoomId, Arc<SeenRoom>>,
    counts: BTreeMap<String, usize>,
    e2ee_until: Option<i64>,
    e2ee_otk_count: Option<BTreeMap<crate::core::OneTimeKeyAlgorithm, v4::UInt>>,
    e2ee_unused_fallback: Option<Vec<crate::core::OneTimeKeyAlgorithm>>,
    account_data_global_until: Option<i64>,
    account_data_rooms_until: BTreeMap<OwnedRoomId, i64>,
    receipts_rooms_until: BTreeMap<OwnedRoomId, i64>,
    typing_until: Option<i64>,
    typing_delivered: BTreeMap<OwnedRoomId, BTreeSet<OwnedUserId>>,
    #[cfg(feature = "unstable-msc4360")]
    threads_until: Option<i64>,
}

#[derive(Default, Clone)]
struct SeenRoom {
    until: i64,
    membership: String,
    membership_sn: i64,
    lists: Vec<String>,
    limit: usize,
    state: BTreeMap<StateKey, OwnedEventId>,
    metadata: BTreeMap<StateEventType, OwnedEventId>,
    frame: Option<i64>,
    policies: Vec<u8>,
    activity: Option<i64>,
    summary: RoomSummary,
    bump: Option<i64>,
    is_dm: bool,
}

#[derive(Default, Clone)]
struct RoomSummary {
    joined: usize,
    invited: usize,
    heroes: Vec<response::Hero>,
}

#[derive(Default)]
struct Connection {
    acknowledged: Option<(String, Arc<Snapshot>)>,
    offered: Option<(String, Arc<Snapshot>)>,
}

impl Connection {
    fn resume(&mut self, pos: Option<&str>) -> AppResult<Arc<Snapshot>> {
        let Some(pos) = pos else {
            *self = Self::default();
            return Ok(Default::default());
        };
        if self.offered.as_ref().is_some_and(|(id, _)| id == pos) {
            self.acknowledged = self.offered.take();
        }
        self.acknowledged
            .as_ref()
            .filter(|(id, _)| id == pos)
            .map(|(_, snapshot)| snapshot.clone())
            .ok_or_else(|| MatrixError::unknown_pos("Unknown sliding sync position").into())
    }
}

fn connection(key: Key, initial: bool) -> AppResult<Slot> {
    static CONNECTIONS: LazyLock<Mutex<BTreeMap<Key, (Instant, Slot)>>> =
        LazyLock::new(Default::default);
    let mut slots = CONNECTIONS.lock().unwrap();
    slots.retain(|_, (used, slot)| {
        used.elapsed() < Duration::from_secs(3600) || Arc::strong_count(slot) > 1
    });
    if let Some((used, slot)) = slots.get_mut(&key) {
        *used = Instant::now();
        return Ok(slot.clone());
    }
    if !initial {
        return Err(MatrixError::unknown_pos("Expired sliding sync connection").into());
    }
    // Give other devices their own share of the cache.
    let at_device_limit = slots
        .keys()
        .filter(|(u, d, _)| u == &key.0 && d == &key.1)
        .count()
        >= 16;
    if slots.len() >= 1024 || at_device_limit {
        let oldest = slots
            .iter()
            .filter(|((u, d, _), (_, slot))| {
                Arc::strong_count(slot) == 1 && (!at_device_limit || (u == &key.0 && d == &key.1))
            })
            .min_by_key(|(_, (used, _))| *used)
            .map(|(key, _)| key.clone());
        if let Some(key) = oldest {
            slots.remove(&key);
        } else {
            return Err(MatrixError::limit_exceeded(
                "Too many active sliding sync connections",
                None,
            )
            .into());
        }
    }
    let slot = Slot::default();
    slots.insert(key, (Instant::now(), slot.clone()));
    Ok(slot)
}

#[handler]
pub(super) async fn sync(
    req: &mut Request,
    depot: &mut Depot,
) -> JsonResult<v4::SyncEventsResBody> {
    let authed = depot.authed_info()?;
    let user = authed.user_id();
    let device = authed.require_device_id()?;
    let body: v4::SyncEventsReqBody = req
        .parse_json()
        .await
        .map_err(|_| MatrixError::bad_json("Invalid sliding sync request"))?;
    body.validate()?;
    let td = &body.extensions.to_device;
    if td.enabled && td.limit.is_some_and(|limit| u64::from(limit) == 0) {
        return Err(MatrixError::bad_json("to_device limit must be positive").into());
    }
    let since_sn = if td.enabled {
        td.since
            .as_deref()
            .map(|token| parse_to_device_since(token, user, device))
            .transpose()?
    } else {
        None
    };
    let id = body.conn_id.clone().unwrap_or_default();

    let slot = connection((user.to_owned(), device.to_owned(), id), body.pos.is_none())?;
    let mut conn = slot.lock().await;
    let prior = conn.resume(body.pos.as_deref())?;
    crate::membership::acknowledge_invite_delivery(user, device, prior.invite_delivery).await?;
    #[cfg(not(feature = "unstable-msc4532"))]
    crate::user::ping_presence(user, &body.set_presence).await?;
    #[cfg(feature = "unstable-msc4532")]
    crate::user::presence::revised::touch(
        user,
        crate::user::presence::revised::ClientId::Device(device.as_str()),
        body.set_presence.as_str(),
    )
    .await?;
    let timeout = body
        .timeout
        .unwrap_or_default()
        .min(Duration::from_secs(30));
    let baseline = if body.pos.is_some() && !timeout.is_zero() {
        Some(crate::watcher::load_watch_snapshot(user, device, false).await?)
    } else {
        None
    };
    let (mut result, mut next) = compute(user, device, &body, &prior, since_sn).await?;
    if result.rooms.is_empty()
        && prior.counts == next.counts
        && !has_extension_updates(&result, &prior)
        && let Some(baseline) = baseline
    {
        if crate::watcher::wait_for_updates(timeout, user, device, false, None, &baseline).await? {
            (result, next) = compute(user, device, &body, &prior, since_sn).await?;
        }
    }
    conn.offered = Some((result.pos.clone(), Arc::new(next)));
    json_ok(result)
}

fn has_extension_updates(result: &v4::SyncEventsResBody, prior: &Snapshot) -> bool {
    let ext = &result.extensions;
    let has = !ext.account_data.is_empty()
        || !ext.receipts.is_empty()
        || !ext.typing.is_empty()
        || ext
            .to_device
            .as_ref()
            .is_some_and(|td| !td.messages.is_empty())
        || ext.e2ee.as_ref().is_some_and(|e| {
            !e.device_lists.is_empty()
                || prior.e2ee_until.is_none()
                || prior.e2ee_otk_count.as_ref() != Some(&e.device_one_time_keys_count)
                || prior.e2ee_unused_fallback.as_ref() != Some(&e.device_unused_fallback_key_types)
        });
    #[cfg(feature = "unstable-msc4360")]
    let has = has || !ext.threads.is_empty();
    has
}

#[derive(QueryableByName)]
struct MemberRoom {
    #[diesel(sql_type=Text)]
    room_id: OwnedRoomId,
    #[diesel(sql_type=Text)]
    event_id: OwnedEventId,
    #[diesel(sql_type=Bool)]
    invited_before: bool,
    #[diesel(sql_type=Text)]
    membership: String,
    #[diesel(sql_type=BigInt)]
    event_sn: i64,
    #[diesel(sql_type=Nullable<Json>)]
    state_data: Option<serde_json::Value>,
    #[diesel(sql_type=Nullable<Json>)]
    tag_data: Option<serde_json::Value>,
    #[diesel(sql_type=Bool)]
    joined_before: bool,
    #[diesel(sql_type=Bool)]
    removed: bool,
    #[diesel(sql_type=Nullable<BigInt>)]
    frame_id: Option<i64>,
    #[diesel(sql_type=Nullable<BigInt>)]
    activity: Option<i64>,
}

async fn inventory(user: &UserId, until: i64, with_tags: bool) -> AppResult<Vec<MemberRoom>> {
    // user_datas is unique on (user_id, room_id, data_type) for non-null rooms.
    // Keep tombstones out of the join without dropping the room from the list.
    Ok(diesel::sql_query("WITH latest AS (
      SELECT DISTINCT ON (room_id) * FROM room_users WHERE user_id=$1 ORDER BY room_id,id DESC
    ) SELECT m.room_id,m.event_id,m.membership,m.event_sn,m.state_data,t.json_data AS tag_data,
      EXISTS (SELECT 1 FROM room_users i WHERE i.user_id=$1 AND i.room_id=m.room_id AND i.membership IN ('invite','knock')) AS invited_before,
      EXISTS (SELECT 1 FROM room_users j WHERE j.user_id=$1 AND j.room_id=m.room_id AND j.membership='join') AS joined_before,
      m.sender_id <> $1 AS removed, p.live_published_frame_id AS frame_id, p.live_published_sn AS activity
      FROM latest m
      LEFT JOIN user_datas t ON $3 AND t.user_id=$1 AND t.room_id=m.room_id AND t.data_type='m.tag' AND NOT t.is_deleted
      LEFT JOIN event_points membership_event ON membership_event.event_id=m.event_id AND membership_event.room_id=m.room_id LEFT JOIN LATERAL (SELECT live_published_frame_id,live_published_sn FROM event_points
        WHERE room_id=m.room_id AND live_published_sn < $2 AND (m.membership='join' OR event_id=m.event_id)
        ORDER BY live_published_sn DESC LIMIT 1) p ON TRUE
      WHERE NOT m.forgotten AND (membership_event.live_published_sn IS NULL OR membership_event.live_published_sn < $2) ORDER BY COALESCE(p.live_published_sn,m.event_sn) DESC,m.room_id")
        .bind::<Text,_>(user).bind::<BigInt,_>(until).bind::<Bool,_>(with_tags).load(&mut data::db()).await?)
}

#[derive(Default)]
struct Selection<'a> {
    lists: Vec<String>,
    policies: Vec<&'a request::RequiredState>,
    limit: usize,
}

impl<'a> Selection<'a> {
    fn add(&mut self, policy: &'a request::RequiredState, limit: v4::UInt) {
        self.policies.push(policy);
        self.limit = self.limit.max(u64::from(limit).min(100) as usize);
    }
    fn wants(&self, ty: &StateEventType, key: &str) -> bool {
        let matches = |el: &request::RequiredStateElement| {
            el.event_type.as_ref().is_none_or(|t| t == ty)
                && el.state_key.as_deref().is_none_or(|k| k == key)
        };
        self.policies.iter().any(|p| {
            p.include.iter().any(|el| {
                matches(el)
                    && !(p.lazy_members
                        && *ty == StateEventType::RoomMember
                        && el.state_key.is_none())
            }) && !p.exclude.iter().any(matches)
        })
    }
}

async fn passes<'a>(
    f: &request::ListFilters,
    m: &'a MemberRoom,
    dm: bool,
    user: &UserId,
    stripped: &[crate::core::serde::RawJson<crate::core::events::AnyStrippedStateEvent>],
    tag_cache: &mut BTreeMap<&'a RoomId, TagEventContent>,
) -> AppResult<bool> {
    let mode = |f: request::FilterMode, v| Option::<bool>::from(f).is_none_or(|want| want == v);
    if !mode(f.is_dm, dm) || !mode(f.is_invited, m.membership == "invite") {
        return Ok(false);
    }
    let state_content = async |ty: StateEventType| -> AppResult<Option<serde_json::Value>> {
        if m.membership == "join"
            || (m.joined_before && matches!(m.membership.as_str(), "leave" | "ban"))
        {
            if let Some(frame) = m.frame_id {
                return match room::state::get_state(frame, &ty, "").await {
                    Ok(pdu) => Ok(Some(pdu.get_content()?)),
                    Err(e) if e.is_not_found() => Ok(None),
                    Err(e) => Err(e),
                };
            }
        }
        for raw in stripped {
            let value: serde_json::Value = serde_json::from_str(raw.as_str())?;
            if value["type"] == ty.to_string() && value["state_key"] == "" {
                return Ok(value.get("content").cloned());
            }
        }
        Ok(None)
    };
    if f.is_encrypted != request::FilterMode::Both
        && !mode(
            f.is_encrypted,
            state_content(StateEventType::RoomEncryption)
                .await?
                .is_some(),
        )
    {
        return Ok(false);
    }
    if !f.room_types.is_empty() || !f.not_room_types.is_empty() {
        let create = state_content(StateEventType::RoomCreate).await?;
        let ty = create.as_ref().and_then(|v| v["type"].as_str());
        let has = |types: &[crate::core::directory::RoomTypeFilter]| {
            types.iter().any(|t| t.as_str() == ty)
        };
        if has(&f.not_room_types) || (!f.room_types.is_empty() && !has(&f.room_types)) {
            return Ok(false);
        }
    }
    if !f.spaces.is_empty() {
        let mut found = false;
        for space in &f.spaces {
            if room::user::is_joined(user, space).await?
                && let Ok(child) =
                    room::get_state(space, &StateEventType::SpaceChild, m.room_id.as_str(), None)
                        .await
                && child.get_content::<serde_json::Value>()?["via"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty())
            {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
    }
    if !f.tags.is_empty() || !f.not_tags.is_empty() {
        // Decode only after the other filters pass, once across all lists.
        if let Some(value) = &m.tag_data
            && let std::collections::btree_map::Entry::Vacant(slot) = tag_cache.entry(&m.room_id)
        {
            slot.insert(serde::Deserialize::deserialize(value)?);
        }
        let tags = tag_cache.get::<RoomId>(&m.room_id);
        let has = |t: &_| tags.is_some_and(|tags| tags.tags.contains_key(t));
        if f.not_tags.iter().any(has) || (!f.tags.is_empty() && !f.tags.iter().any(has)) {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn compute(
    user: &UserId,
    device: &DeviceId,
    body: &v4::SyncEventsReqBody,
    prior: &Snapshot,
    since_sn: Option<i64>,
) -> AppResult<(v4::SyncEventsResBody, Snapshot)> {
    let now = crate::event::sticky::curr_sn_after_sync_writes(user, device).await?;
    let until = now
        .checked_add(1)
        .ok_or_else(|| crate::AppError::internal("Sync position exhausted"))?;
    let mut result = v4::SyncEventsResBody::new(format!("p{until}_w{}", Uuid::new_v4().simple()));
    let mut next = prior.clone();
    next.until = Some(until);
    let invites = crate::membership::invited_rooms_for_sync(user, 0, device, now).await?;
    let direct = data::user::get_global_data::<serde_json::Value>(user, "m.direct").await?;
    let dm: BTreeSet<&str> = direct
        .as_ref()
        .and_then(|v| v.as_object())
        .into_iter()
        .flat_map(|m| m.values())
        .filter_map(|v| v.as_array())
        .flatten()
        .filter_map(|v| v.as_str())
        .collect();
    let with_tags = body
        .lists
        .values()
        .any(|list| !list.filters.tags.is_empty() || !list.filters.not_tags.is_empty());
    let rooms = inventory(user, until, with_tags).await?;
    let mut tag_cache = BTreeMap::new();
    let retained: BTreeSet<_> = rooms.iter().map(|m| &m.room_id).collect();
    next.rooms.retain(|id, _| retained.contains(id));
    next.account_data_rooms_until
        .retain(|id, _| retained.contains(id));
    next.receipts_rooms_until
        .retain(|id, _| retained.contains(id));
    next.typing_delivered.clear();
    let mut selected: BTreeMap<&RoomId, Selection<'_>> = BTreeMap::new();
    let mut list_rooms: BTreeMap<String, BTreeSet<OwnedRoomId>> = BTreeMap::new();
    next.counts.clear();
    for (name, list) in &body.lists {
        let mut count = 0usize;
        let list_entry = list_rooms.entry(name.clone()).or_default();
        for m in &rooms {
            let stripped = match m.membership.as_str() {
                "invite" => match invites.rooms.get(&m.room_id) {
                    Some(s) => s.clone(),
                    None => continue,
                },
                "knock" => serde_json::from_value(m.state_data.clone().unwrap_or_default())
                    .unwrap_or_default(),
                "join" => Vec::new(),
                "leave" | "ban"
                    if (m.removed && m.joined_before) || prior.rooms.contains_key(&m.room_id) =>
                {
                    Vec::new()
                }
                _ => continue,
            };
            if !passes(
                &list.filters,
                m,
                dm.contains(m.room_id.as_str()),
                user,
                &stripped,
                &mut tag_cache,
            )
            .await?
            {
                continue;
            }
            if list
                .range
                .is_none_or(|(lo, hi)| (u64::from(lo)..=u64::from(hi)).contains(&(count as u64)))
            {
                list_entry.insert(m.room_id.clone());
                let selection = selected.entry(&m.room_id).or_default();
                selection.lists.push(name.clone());
                selection.add(&list.required_state, list.timeline_limit);
            }
            count += 1;
        }
        result.lists.insert(
            name.clone(),
            response::List::new(v4::UInt::try_from(count).unwrap_or(v4::UInt::MAX)),
        );
        next.counts.insert(name.clone(), count);
    }
    for (id, sub) in &body.room_subscriptions {
        selected
            .entry(id)
            .or_default()
            .add(&sub.required_state, sub.timeline_limit);
    }
    for m in &rooms {
        let Some(sel) = selected.get(m.room_id.as_ref() as &RoomId) else {
            continue;
        };
        let old = prior.rooms.get(&m.room_id).map(Arc::as_ref);
        let initial = old.is_none_or(|r| r.membership != m.membership);
        let mut seen = SeenRoom {
            until,
            membership: m.membership.clone(),
            membership_sn: m.event_sn,
            activity: m.activity,
            policies: serde_json::to_vec(&sel.policies)?,
            lists: sel.lists.clone(),
            limit: sel.limit,
            is_dm: dm.contains(m.room_id.as_str()),
            ..Default::default()
        };
        let changed = initial
            || old.is_some_and(|r| {
                r.membership_sn != m.event_sn || r.lists != sel.lists || r.is_dm != seen.is_dm
            });
        if !changed
            && old.is_some_and(|r| {
                r.limit == sel.limit
                    && r.policies == seen.policies
                    && r.activity == m.activity
                    && r.frame == m.frame_id
            })
        {
            continue;
        }
        let data = match m.membership.as_str() {
            "invite" | "knock" => {
                if !changed {
                    continue;
                }
                let stripped = if m.membership == "invite" {
                    invites.rooms.get(&m.room_id).cloned()
                } else {
                    m.state_data
                        .as_ref()
                        .and_then(|s| serde_json::from_value(s.clone()).ok())
                };
                let Some(stripped) = stripped else {
                    continue;
                };
                response::RoomData::Stripped(response::StrippedRoomData::new(stripped))
            }
            "leave" | "ban" if !m.joined_before && m.invited_before => {
                if !changed {
                    continue;
                }
                let event = match room::timeline::get_pdu(&m.event_id).await {
                    Ok(pdu) => pdu,
                    Err(e) if e.is_not_found() => continue,
                    Err(e) => return Err(e),
                };
                if event.room_id != m.room_id
                    || event.event_ty != TimelineEventType::RoomMember
                    || event.state_key.as_deref() != Some(user.as_str())
                {
                    continue;
                }
                response::RoomData::Stripped(response::StrippedRoomData::new(vec![
                    event.to_stripped_state_event().await,
                ]))
            }
            "join" | "leave" | "ban" if m.joined_before => {
                let full = full_room(
                    user,
                    device,
                    m,
                    sel,
                    old.filter(|_| !initial),
                    prior.until,
                    &mut seen,
                )
                .await?;
                let empty = !changed
                    && old.is_some_and(|r| r.bump == seen.bump)
                    && !full.expanded_timeline
                    && full.required_state.is_empty()
                    && full.timeline.is_empty()
                    && !full.limited
                    && !full.initial
                    && full.joined_count.is_none()
                    && full.invited_count.is_none()
                    && full.heroes.is_none()
                    && full.name.is_undefined()
                    && full.avatar.is_undefined();
                if empty {
                    next.rooms.insert(m.room_id.clone(), Arc::new(seen));
                    continue;
                }
                response::RoomData::Full(full)
            }
            _ => continue,
        };
        // Membership can change while reading frames, timelines and invite state.
        if !room::user::current_membership(user, &m.room_id)
            .await?
            .is_some_and(|current| current.event_sn == m.event_sn)
        {
            continue;
        }
        let mut out = response::Room::new(data);
        if m.membership != "join" {
            seen.bump = Some(m.event_sn);
        }
        if initial || old.is_none_or(|r| r.bump != seen.bump) {
            out.bump_stamp = seen.bump.and_then(|sn| v4::UInt::try_from(sn).ok());
        }
        out.membership = Some(m.membership.as_str().into());
        out.lists = sel.lists.clone();
        result.rooms.insert(m.room_id.clone(), out);
        next.rooms.insert(m.room_id.clone(), Arc::new(seen));
    }
    let returned = result
        .rooms
        .iter()
        .filter(|(_, r)| {
            r.membership
                .as_ref()
                .is_some_and(|m| m == &crate::core::events::room::member::MembershipState::Invite)
        })
        .map(|(id, _)| id.as_ref())
        .collect::<Vec<_>>();
    next.invite_delivery = invites.record_returned(&returned).await?;
    collect_extensions(
        user,
        device,
        body,
        prior,
        &mut next,
        &rooms,
        &list_rooms,
        since_sn,
        now,
        until,
        &mut result,
    )
    .await?;
    Ok((result, next))
}

fn extension_target_rooms(
    lists_filter: Option<&[String]>,
    rooms_filter: Option<&[OwnedRoomId]>,
    list_rooms: &BTreeMap<String, BTreeSet<OwnedRoomId>>,
    subscriptions: &BTreeMap<OwnedRoomId, request::RoomSubscription>,
    allowed: &BTreeSet<OwnedRoomId>,
) -> BTreeSet<OwnedRoomId> {
    let mut targets = BTreeSet::new();
    match lists_filter {
        None => {
            for room_ids in list_rooms.values() {
                targets.extend(room_ids.iter().filter(|id| allowed.contains(*id)).cloned());
            }
        }
        Some(names) => {
            for name in names {
                if let Some(room_ids) = list_rooms.get(name) {
                    targets.extend(room_ids.iter().filter(|id| allowed.contains(*id)).cloned());
                }
            }
        }
    }
    match rooms_filter {
        None => {
            targets.extend(
                subscriptions
                    .keys()
                    .filter(|id| allowed.contains(*id))
                    .cloned(),
            );
        }
        Some(room_ids) => {
            targets.extend(
                room_ids
                    .iter()
                    .filter(|id| subscriptions.contains_key(*id) && allowed.contains(*id))
                    .cloned(),
            );
        }
    }
    targets
}

// Acknowledging this cursor deletes inbox rows. Bind it to the same device across connections.
fn inbox_key() -> hmac::Key {
    hmac::Key::new(
        hmac::HMAC_SHA256,
        &*crate::config::keypair().derive_secret(b"palpo/sync-v4/to-device/v1"),
    )
}

fn to_device_token(sn: i64, user: &UserId, device: &DeviceId) -> AppResult<String> {
    let tag = hmac::sign(&inbox_key(), &serde_json::to_vec(&(user, device, sn))?);
    Ok(format!("{sn}.{}", URL_SAFE_NO_PAD.encode(tag)))
}

fn parse_to_device_since(token: &str, user: &UserId, device: &DeviceId) -> AppResult<i64> {
    let invalid = || MatrixError::invalid_param("Invalid to_device since token");
    let (sn, tag) = token.split_once('.').ok_or_else(invalid)?;
    let sn = sn.parse::<i64>().map_err(|_| invalid())?;
    let mut signature = [0u8; 32];
    if URL_SAFE_NO_PAD
        .decode_slice(tag, &mut signature)
        .map_err(|_| invalid())?
        != signature.len()
    {
        return Err(invalid().into());
    }
    hmac::verify(
        &inbox_key(),
        &serde_json::to_vec(&(user, device, sn))?,
        &signature,
    )
    .map_err(|_| invalid())?;
    Ok(sn)
}

fn diff_typing_snapshots(
    target_rooms: &BTreeSet<OwnedRoomId>,
    observed: BTreeMap<OwnedRoomId, crate::core::events::typing::TypingEventContent>,
    prior_delivered: &BTreeMap<OwnedRoomId, BTreeSet<OwnedUserId>>,
    next_delivered: &mut BTreeMap<OwnedRoomId, BTreeSet<OwnedUserId>>,
) -> BTreeMap<OwnedRoomId, crate::core::events::typing::TypingEventContent> {
    let mut delta = BTreeMap::new();
    for (room_id, content) in &observed {
        let current_users: BTreeSet<OwnedUserId> = content.user_ids.iter().cloned().collect();
        let prev_users = prior_delivered.get(room_id);
        let unchanged = match prev_users {
            Some(prev) => prev == &current_users,
            None => current_users.is_empty(),
        };
        if current_users.is_empty() {
            next_delivered.remove(room_id);
        } else {
            next_delivered.insert(room_id.clone(), current_users);
        }
        if !unchanged {
            delta.insert(room_id.clone(), content.clone());
        }
    }
    // Clear any previously non-empty typing indicator that expired or vanished from observed.
    for room_id in target_rooms {
        if !observed.contains_key(room_id) && prior_delivered.contains_key(room_id) {
            next_delivered.remove(room_id);
            delta.insert(
                room_id.clone(),
                crate::core::events::typing::TypingEventContent::new(Vec::new()),
            );
        }
    }
    delta
}

#[allow(clippy::too_many_arguments)]
async fn collect_extensions(
    user: &UserId,
    device: &DeviceId,
    body: &v4::SyncEventsReqBody,
    prior: &Snapshot,
    next: &mut Snapshot,
    rooms: &[MemberRoom],
    list_rooms: &BTreeMap<String, BTreeSet<OwnedRoomId>>,
    since_sn: Option<i64>,
    now: i64,
    until: i64,
    result: &mut v4::SyncEventsResBody,
) -> AppResult<()> {
    let all_known_rooms: BTreeSet<OwnedRoomId> = rooms.iter().map(|m| m.room_id.clone()).collect();
    let joined_rooms: BTreeSet<OwnedRoomId> = rooms
        .iter()
        .filter(|m| m.membership == "join")
        .map(|m| m.room_id.clone())
        .collect();

    // To-device extension (MSC4538): independent acknowledgement via `since`/`next_batch`.
    if body.extensions.to_device.enabled {
        if let Some(ack_sn) = since_sn {
            data::user::device::remove_to_device_events(user, device, ack_sn).await?;
        }
        let limit = body
            .extensions
            .to_device
            .limit
            .map(u64::from)
            .unwrap_or(100)
            .min(100) as usize;
        let (rows, _has_more) =
            data::user::device::to_device_events_from(user, device, since_sn, limit).await?;
        let last_sn = rows.last().map(|(sn, _)| *sn).or(since_sn).unwrap_or(0);
        let next_batch = to_device_token(last_sn, user, device)?;
        let messages = rows.into_iter().map(|(_, event)| event).collect();
        result.extensions.to_device = Some(response::ToDevice::new(next_batch, messages));
    }

    // E2EE extension (MSC4543): device list deltas + current OTK and fallback key state.
    if body.extensions.e2ee.enabled {
        let otk_count: BTreeMap<crate::core::OneTimeKeyAlgorithm, v4::UInt> =
            data::user::count_one_time_keys(user, device)
                .await?
                .into_iter()
                .map(|(alg, count)| {
                    (
                        crate::core::OneTimeKeyAlgorithm::from(alg.as_str()),
                        v4::UInt::try_from(count).unwrap_or(v4::UInt::MAX),
                    )
                })
                .collect();
        let mut unused_fallback: Vec<crate::core::OneTimeKeyAlgorithm> =
            data::user::key::unused_fallback_key_types(user, device)
                .await?
                .into_iter()
                .map(|alg| crate::core::OneTimeKeyAlgorithm::from(alg.as_str()))
                .collect();
        unused_fallback.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        next.e2ee_otk_count = Some(otk_count.clone());
        next.e2ee_unused_fallback = Some(unused_fallback.clone());
        let mut e2ee = response::E2EE::new(otk_count, unused_fallback);
        if let Some(from) = prior.until {
            e2ee.device_lists = crate::user::device_lists::changes(user, from, until).await?;
        }
        result.extensions.e2ee = Some(e2ee);
        next.e2ee_until = Some(until);
    } else {
        next.e2ee_until = None;
    }

    // Account data extension (MSC4548): global + scoped room account data.
    if body.extensions.account_data.enabled {
        let global_since = prior.account_data_global_until.unwrap_or(0);
        let global = data::user::data_changes(None, user, global_since, Some(now))
            .await?
            .into_iter()
            .filter_map(|e| match e {
                AnyRawAccountDataEvent::Global(ev) => Some(ev),
                AnyRawAccountDataEvent::Room(_) => None,
            })
            .collect();
        result.extensions.account_data.global = global;
        next.account_data_global_until = Some(until);

        let target_rooms = extension_target_rooms(
            body.extensions.account_data.lists.as_deref(),
            body.extensions.account_data.rooms.as_deref(),
            list_rooms,
            &body.room_subscriptions,
            &all_known_rooms,
        );
        for room_id in target_rooms {
            let room_since = prior
                .account_data_rooms_until
                .get(&room_id)
                .copied()
                .unwrap_or(0);
            let room_data: Vec<_> =
                data::user::data_changes(Some(&room_id), user, room_since, Some(now))
                    .await?
                    .into_iter()
                    .filter_map(|e| match e {
                        AnyRawAccountDataEvent::Room(ev) => Some(ev),
                        AnyRawAccountDataEvent::Global(_) => None,
                    })
                    .collect();
            if !room_data.is_empty() {
                result
                    .extensions
                    .account_data
                    .rooms
                    .insert(room_id.clone(), room_data);
            }
            next.account_data_rooms_until.insert(room_id, until);
        }
    }

    // Receipts extension (MSC4551): joined rooms only, with ignored-user and private-receipt rules.
    if body.extensions.receipts.enabled {
        let ignored_users = crate::user::ignored_users(user).await;
        let target_rooms = extension_target_rooms(
            body.extensions.receipts.lists.as_deref(),
            body.extensions.receipts.rooms.as_deref(),
            list_rooms,
            &body.room_subscriptions,
            &joined_rooms,
        );
        for room_id in target_rooms {
            let room_since = prior.receipts_rooms_until.get(&room_id).copied();
            let mut timeline = BTreeSet::new();
            if let Some(entry) = result.rooms.get(&room_id)
                && let response::RoomData::Full(full) = &entry.data
                && (room_since.is_none() || full.initial || full.expanded_timeline)
            {
                for event in &full.timeline {
                    if let Some(id) = event.get_field::<OwnedEventId>("event_id")? {
                        timeline.insert(id);
                    }
                }
            }
            // Expanded timelines need older receipts in addition to incremental changes.
            let lower = if timeline.is_empty() {
                room_since.unwrap_or(0)
            } else {
                0
            };
            let receipts: Vec<_> =
                crate::sync_v5::read_receipts_until(&room_id, lower, until, Some(user))
                    .await?
                    .into_iter()
                    .filter_map(|(sn, read_user, content)| {
                        let changed = room_since.is_some_and(|since| sn >= since);
                        let own_initial = room_since.is_none() && read_user == user;
                        let on_timeline = content.keys().any(|id| timeline.contains(id));
                        (!ignored_users.contains(&read_user)
                            && (changed || own_initial || on_timeline))
                            .then_some(content)
                    })
                    .collect();
            if !receipts.is_empty() {
                let combined = combine_receipt_event_contents(receipts);
                result
                    .extensions
                    .receipts
                    .rooms
                    .insert(room_id.clone(), RawJson::new(&combined)?);
            }
            next.receipts_rooms_until.insert(room_id, until);
        }
    }

    // Typing extension (MSC4508): joined rooms only; suppress unchanged active snapshots.
    if body.extensions.typing.enabled {
        let typing_since = prior.typing_until.unwrap_or(0);
        let target_rooms = extension_target_rooms(
            body.extensions.typing.lists.as_deref(),
            body.extensions.typing.rooms.as_deref(),
            list_rooms,
            &body.room_subscriptions,
            &joined_rooms,
        );
        let candidate_refs: Vec<&RoomId> = target_rooms.iter().map(AsRef::as_ref).collect();
        let observed = if !candidate_refs.is_empty() {
            room::typing::typings_for_sync(&candidate_refs, typing_since)
                .await?
                .into_iter()
                .map(|(room_id, event)| (room_id, event.content))
                .collect()
        } else {
            BTreeMap::new()
        };
        result.extensions.typing.rooms = diff_typing_snapshots(
            &target_rooms,
            observed,
            &prior.typing_delivered,
            &mut next.typing_delivered,
        );
        next.typing_until = Some(until);
    }

    // Threads extension (MSC4360): cross-room thread updates reusing shared thread_activity logic.
    #[cfg(feature = "unstable-msc4360")]
    if body.extensions.threads.enabled {
        let threads_since = prior.threads_until.unwrap_or(0);
        let mut delivered = BTreeSet::new();
        if !body.extensions.threads.include_roots {
            for room_data in result.rooms.values() {
                if let response::RoomData::Full(full) = &room_data.data {
                    for event in &full.timeline {
                        if let Some(id) = event.get_field::<OwnedEventId>("event_id")? {
                            delivered.insert(id);
                        }
                    }
                }
            }
        }
        result.extensions.threads = crate::room::thread::updates::for_sync_delivered(
            user,
            device,
            threads_since,
            until,
            &body.extensions.threads,
            &delivered,
        )
        .await?;
        next.threads_until = Some(until);
    }

    Ok(())
}

async fn full_room(
    user: &UserId,
    device: &DeviceId,
    m: &MemberRoom,
    sel: &Selection<'_>,
    old: Option<&SeenRoom>,
    prior_until: Option<i64>,
    seen: &mut SeenRoom,
) -> AppResult<response::FullRoomData> {
    let mut out = response::FullRoomData::new();
    out.initial = old.is_none();
    let expanded = old.is_some_and(|r| sel.limit > r.limit);
    let since = old
        .filter(|_| !expanded)
        .map(|r| BatchToken::new_publication(r.until));
    let ceiling = if m.membership == "join" {
        seen.until
    } else {
        room::timeline::publication::position(&m.room_id, m.event_sn)
            .await?
            .unwrap_or(0)
            .saturating_add(1)
            .min(seen.until)
    };
    let end = BatchToken::new_publication(ceiling);
    let timeline = if since.is_some_and(|since| since.stream_ordering() >= ceiling) {
        crate::sync_v3::TimelineData {
            events: Default::default(),
            limited: false,
            prev_batch: None,
            next_batch: None,
        }
    } else {
        crate::sync_v3::load_timeline(
            user,
            &m.room_id,
            since,
            Some(end),
            Some(&RoomEventFilter::with_limit(sel.limit)),
        )
        .await?
    };
    out.limited = timeline.limited;
    out.prev_batch = timeline.prev_batch.map(|t| t.to_string());
    out.is_dm = Some(seen.is_dm);
    let mut lazy = BTreeSet::new();
    seen.bump = if m.membership != "join" {
        Some(m.event_sn)
    } else {
        visible_bump(user, &m.room_id, ceiling).await?
    };
    let mut live = 0usize;
    for (identity, pdu) in &timeline.events {
        if let Some(prior_until) = prior_until
            && room::timeline::publication::position(&m.room_id, *identity)
                .await?
                .is_some_and(|sn| sn >= prior_until)
        {
            live += 1;
        }
        lazy.insert(pdu.sender.as_str().to_owned());
        if pdu.event_ty == TimelineEventType::RoomMember
            && let Some(key) = &pdu.state_key
        {
            lazy.insert(key.clone());
        }
        out.timeline
            .push(pdu.to_sync_room_event_for(user, Some(device)));
    }
    out.num_live = Some(v4::UInt::try_from(live).unwrap_or(v4::UInt::MAX));
    out.expanded_timeline = expanded && live < out.timeline.len();
    let Some(frame) = m.frame_id else {
        return Ok(out);
    };
    seen.frame = Some(frame);

    if let Some(old) = old
        && old.frame == Some(frame)
        && old.policies == seen.policies
        && timeline.events.is_empty()
        && !out.limited
    {
        seen.state.clone_from(&old.state);
        seen.metadata.clone_from(&old.metadata);
        seen.summary.clone_from(&old.summary);
        return Ok(out);
    }
    let state = room::state::get_full_state(frame).await?;
    let has_name = state
        .get(&(StateEventType::RoomName, String::new()))
        .and_then(|p| p.get_content::<serde_json::Value>().ok())
        .is_some_and(|v| v["name"].as_str().is_some_and(|s| !s.is_empty()));
    let mut members = Vec::new();
    for ((ty, key), pdu) in &state {
        if *ty != StateEventType::RoomMember {
            continue;
        }
        let content: serde_json::Value = pdu.get_content()?;
        let rank = match content["membership"].as_str() {
            Some("join") => {
                seen.summary.joined += 1;
                0
            }
            Some("invite") => {
                seen.summary.invited += 1;
                1
            }
            Some("leave") => 2,
            _ => continue,
        };
        if !has_name
            && key != user.as_str()
            && let Ok(id) = UserId::parse(key)
        {
            members.push((
                rank,
                pdu.event_sn,
                id,
                content["displayname"].as_str().map(str::to_owned),
                serde_json::from_value(content["avatar_url"].clone()).unwrap_or_default(),
            ));
        }
    }
    members.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    seen.summary.heroes = members
        .into_iter()
        .take(5)
        .map(|(_, _, id, name, avatar)| {
            let mut hero = response::Hero::new(id);
            hero.displayname = name;
            hero.avatar_url = avatar;
            hero
        })
        .collect();
    if old.is_none_or(|r| r.summary.joined != seen.summary.joined) {
        out.joined_count = v4::UInt::try_from(seen.summary.joined).ok();
    }
    if old.is_none_or(|r| r.summary.invited != seen.summary.invited) {
        out.invited_count = v4::UInt::try_from(seen.summary.invited).ok();
    }
    if !has_name && old.is_none_or(|r| r.summary.heroes != seen.summary.heroes) {
        out.heroes = Some(seen.summary.heroes.clone());
    }
    let want_lazy = sel.policies.iter().any(|p| p.lazy_members);
    let previous_frame = if want_lazy
        && !out.limited
        && let Some(prev) = old.and_then(|r| r.frame)
        && prev != frame
    {
        Some(room::state::get_full_state(prev).await?)
    } else {
        None
    };
    for ((ty, key), pdu) in &state {
        let sk = (ty.clone(), key.clone());
        let previous = old.and_then(|r| r.state.get(&sk));
        let changed = previous != Some(&pdu.event_id);
        if key.is_empty()
            && (*ty == StateEventType::RoomName || *ty == StateEventType::RoomAvatar)
            && old.and_then(|r| r.metadata.get(ty)) != Some(&pdu.event_id)
        {
            let content: serde_json::Value = pdu.get_content()?;
            if *ty == StateEventType::RoomName {
                out.name = serde_json::from_value(content["name"].clone()).unwrap_or_default();
            } else {
                out.avatar = serde_json::from_value(content["url"].clone()).unwrap_or_default();
            }
        }
        let requested = sel.wants(ty, key)
            || (want_lazy
                && *ty == StateEventType::RoomMember
                && (lazy.contains(key)
                    || previous_frame.as_ref().is_some_and(|prev| {
                        prev.get(&sk).is_none_or(|p| p.event_id != pdu.event_id)
                    })));
        if requested && changed {
            out.required_state.push(response::RequiredStateEntry::Event(
                pdu.to_sync_state_event_for(user, Some(device)),
            ));
        }
        if key.is_empty() && matches!(ty, StateEventType::RoomName | StateEventType::RoomAvatar) {
            seen.metadata.insert(ty.clone(), pdu.event_id.clone());
        }
        if requested
            || (want_lazy
                && !out.limited
                && *ty == StateEventType::RoomMember
                && previous == Some(&pdu.event_id))
        {
            seen.state.insert(sk, pdu.event_id.clone());
        }
    }
    if let Some(old) = old {
        for (ty, key) in old.state.keys().filter(|sk| !state.contains_key(*sk)) {
            if sel.wants(ty, key)
                || (want_lazy && *ty == StateEventType::RoomMember && !out.limited)
            {
                out.required_state
                    .push(response::RequiredStateEntry::Deleted(
                        response::StateStub::new(ty.clone(), key.clone()),
                    ));
            }
        }
        if old.metadata.contains_key(&StateEventType::RoomName)
            && !seen.metadata.contains_key(&StateEventType::RoomName)
        {
            out.name = js_option::JsOption::Null;
        }
        if old.metadata.contains_key(&StateEventType::RoomAvatar)
            && !seen.metadata.contains_key(&StateEventType::RoomAvatar)
        {
            out.avatar = js_option::JsOption::Null;
        }
    }
    Ok(out)
}

async fn visible_bump(user: &UserId, room_id: &RoomId, mut before: i64) -> AppResult<Option<i64>> {
    use crate::data::schema::{event_points, events};
    let types = [
        "m.room.create",
        "m.room.message",
        "m.room.encrypted",
        "m.sticker",
        "m.call.invite",
        "m.poll.start",
        "m.beacon_info",
    ];
    loop {
        let candidates = event_points::table
            .inner_join(events::table.on(events::id.eq(event_points::event_id)))
            .filter(event_points::room_id.eq(room_id))
            .filter(event_points::live_published_sn.lt(before))
            .filter(events::ty.eq_any(types))
            .filter(events::is_redacted.eq(false))
            .order(event_points::live_published_sn.desc())
            .limit(32)
            .select((
                events::id,
                event_points::live_published_sn.assume_not_null(),
            ))
            .load::<(OwnedEventId, i64)>(&mut data::db())
            .await?;
        let more = candidates.len() == 32;
        for (id, sn) in candidates {
            before = sn;
            let pdu = room::timeline::get_pdu(&id).await?;
            if pdu.user_can_see(user).await?
                && !crate::event::is_ignored_sender_pdu(&pdu, user).await
            {
                return Ok(Some(sn));
            }
        }
        if !more {
            return Ok(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_target_rooms_honors_none_empty_and_explicit_filters() {
        let r1 = RoomId::parse("!r1:example.org").unwrap();
        let r2 = RoomId::parse("!r2:example.org").unwrap();
        let r3 = RoomId::parse("!r3:example.org").unwrap();
        let forbidden = RoomId::parse("!forbidden:example.org").unwrap();

        let list_rooms = BTreeMap::from([
            ("a".to_owned(), BTreeSet::from([r1.clone()])),
            ("b".to_owned(), BTreeSet::from([r2.clone()])),
        ]);
        let subscriptions = BTreeMap::from([(
            r3.clone(),
            request::RoomSubscription::new(request::RequiredState::new(), v4::UInt::default()),
        )]);
        let allowed = BTreeSet::from([r1.clone(), r2.clone(), r3.clone()]);

        // None / None -> all lists + all room subscriptions.
        let all = extension_target_rooms(None, None, &list_rooms, &subscriptions, &allowed);
        assert_eq!(all, BTreeSet::from([r1.clone(), r2.clone(), r3.clone()]));

        // Empty lists + empty rooms -> nothing.
        let none =
            extension_target_rooms(Some(&[]), Some(&[]), &list_rooms, &subscriptions, &allowed);
        assert!(none.is_empty());

        // Specific list + explicit rooms (with forbidden filtered out).
        let subset = extension_target_rooms(
            Some(&["a".to_owned()]),
            Some(&[r2.clone(), r3.clone(), forbidden]),
            &list_rooms,
            &subscriptions,
            &allowed,
        );
        assert_eq!(subset, BTreeSet::from([r1, r3]));
    }

    #[test]
    fn typing_diff_suppresses_unchanged_active_typers_and_clears_stopped() {
        use crate::core::events::typing::TypingEventContent;

        let room = RoomId::parse("!r1:example.org").unwrap();
        let bob = UserId::parse("@bob:example.org").unwrap();
        let target_rooms = BTreeSet::from([room.clone()]);

        let prior = BTreeMap::new();
        let mut next = prior.clone();

        // First observation of bob typing must be emitted and recorded.
        let delta1 = diff_typing_snapshots(
            &target_rooms,
            BTreeMap::from([(room.clone(), TypingEventContent::new(vec![bob.clone()]))]),
            &prior,
            &mut next,
        );
        assert_eq!(delta1.get(&room).unwrap().user_ids, vec![bob.clone()]);
        assert_eq!(next.get(&room), Some(&BTreeSet::from([bob.clone()])));

        // Repeating the identical active-typer snapshot must be suppressed so long-polling waits.
        let prior2 = next.clone();
        let mut next2 = prior2.clone();
        let delta2 = diff_typing_snapshots(
            &target_rooms,
            BTreeMap::from([(room.clone(), TypingEventContent::new(vec![bob.clone()]))]),
            &prior2,
            &mut next2,
        );
        assert!(delta2.is_empty());
        assert_eq!(next2.get(&room), Some(&BTreeSet::from([bob])));

        // When bob stops typing (or expires), an empty typing event must be emitted once.
        let prior3 = next2.clone();
        let mut next3 = prior3.clone();
        let delta3 = diff_typing_snapshots(&target_rooms, BTreeMap::new(), &prior3, &mut next3);
        assert!(delta3.get(&room).unwrap().user_ids.is_empty());
        assert!(!next3.contains_key(&room));

        // Subsequent empty observations must stay quiet.
        let prior4 = next3.clone();
        let mut next4 = prior4.clone();
        let delta4 = diff_typing_snapshots(
            &target_rooms,
            BTreeMap::from([(room.clone(), TypingEventContent::new(Vec::new()))]),
            &prior4,
            &mut next4,
        );
        assert!(delta4.is_empty());
    }

    #[test]
    fn has_extension_updates_detects_e2ee_key_inventory_changes() {
        use crate::core::OneTimeKeyAlgorithm;

        let alg = OneTimeKeyAlgorithm::SignedCurve25519;
        let otk_10 = BTreeMap::from([(alg.clone(), v4::UInt::from(10u32))]);
        let otk_9 = BTreeMap::from([(alg.clone(), v4::UInt::from(9u32))]);
        let fb_present = vec![alg.clone()];
        let fb_empty = Vec::new();

        let prior = Snapshot {
            e2ee_until: Some(5),
            e2ee_otk_count: Some(otk_10.clone()),
            e2ee_unused_fallback: Some(fb_present.clone()),
            ..Default::default()
        };

        // Unchanged OTK count and fallback keys -> no update (allow long-poll).
        let mut unchanged = v4::SyncEventsResBody::new("p6".to_owned());
        unchanged.extensions.e2ee = Some(response::E2EE::new(otk_10.clone(), fb_present.clone()));
        assert!(!has_extension_updates(&unchanged, &prior));

        // Decreased OTK count -> immediate update.
        let mut otk_changed = v4::SyncEventsResBody::new("p6".to_owned());
        otk_changed.extensions.e2ee = Some(response::E2EE::new(otk_9, fb_present));
        assert!(has_extension_updates(&otk_changed, &prior));

        // Fallback key claimed -> immediate update.
        let mut fb_changed = v4::SyncEventsResBody::new("p6".to_owned());
        fb_changed.extensions.e2ee = Some(response::E2EE::new(otk_10, fb_empty));
        assert!(has_extension_updates(&fb_changed, &prior));
    }
}
