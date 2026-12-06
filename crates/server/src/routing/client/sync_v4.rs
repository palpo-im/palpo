//! Core room delivery for the pending-publication simplified sliding sync API.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use diesel::prelude::*;
use diesel::sql_types::{BigInt, Bool, Json, Nullable, Text};
use horme::RunQueryDsl;
use salvo::prelude::*;
use uuid::Uuid;

use crate::core::client::filter::RoomEventFilter;
use crate::core::client::sync_events::v4::{self, request, response};
use crate::core::events::{StateEventType, TimelineEventType};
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
        .map_err(|_| MatrixError::invalid_param("Invalid sliding sync request"))?;
    body.validate()?;
    if !body.extensions.is_empty() {
        return Err(
            MatrixError::invalid_param("This build supports core v4 room sync only").into(),
        );
    }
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
    let (mut result, mut next) = compute(user, device, &body, &prior).await?;
    if result.rooms.is_empty()
        && prior.counts == next.counts
        && let Some(baseline) = baseline
    {
        if let Ok(wake) = tokio::time::timeout(
            timeout,
            crate::watcher::watch_from(user, device, false, None, baseline),
        )
        .await
            && wake?
        {
            (result, next) = compute(user, device, &body, &prior).await?;
        }
    }
    conn.offered = Some((result.pos.clone(), Arc::new(next)));
    json_ok(result)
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
    #[diesel(sql_type=Bool)]
    joined_before: bool,
    #[diesel(sql_type=Bool)]
    removed: bool,
    #[diesel(sql_type=Nullable<BigInt>)]
    frame_id: Option<i64>,
    #[diesel(sql_type=Nullable<BigInt>)]
    activity: Option<i64>,
}

async fn inventory(user: &UserId, until: i64) -> AppResult<Vec<MemberRoom>> {
    Ok(diesel::sql_query("WITH latest AS (
      SELECT DISTINCT ON (room_id) * FROM room_users WHERE user_id=$1 ORDER BY room_id,id DESC
    ) SELECT m.room_id,m.event_id,m.membership,m.event_sn,m.state_data,
      EXISTS (SELECT 1 FROM room_users i WHERE i.user_id=$1 AND i.room_id=m.room_id AND i.membership IN ('invite','knock')) AS invited_before,
      EXISTS (SELECT 1 FROM room_users j WHERE j.user_id=$1 AND j.room_id=m.room_id AND j.membership='join') AS joined_before,
      m.sender_id <> $1 AS removed, p.live_published_frame_id AS frame_id, p.live_published_sn AS activity
      FROM latest m LEFT JOIN event_points membership_event ON membership_event.event_id=m.event_id AND membership_event.room_id=m.room_id LEFT JOIN LATERAL (SELECT live_published_frame_id,live_published_sn FROM event_points
        WHERE room_id=m.room_id AND live_published_sn < $2 AND (m.membership='join' OR event_id=m.event_id)
        ORDER BY live_published_sn DESC LIMIT 1) p ON TRUE
      WHERE NOT m.forgotten AND (membership_event.live_published_sn IS NULL OR membership_event.live_published_sn < $2) ORDER BY COALESCE(p.live_published_sn,m.event_sn) DESC,m.room_id")
        .bind::<Text,_>(user).bind::<BigInt,_>(until).load(&mut data::db()).await?)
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

async fn passes(
    f: &request::ListFilters,
    m: &MemberRoom,
    dm: bool,
    user: &UserId,
    stripped: &[crate::core::serde::RawJson<crate::core::events::AnyStrippedStateEvent>],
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
        let tags = data::user::get_room_data::<crate::core::events::tag::TagEventContent>(
            user, &m.room_id, "m.tag",
        )
        .await?;
        let has = |t: &_| tags.as_ref().is_some_and(|tags| tags.tags.contains_key(t));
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
    let rooms = inventory(user, until).await?;
    let retained: BTreeSet<_> = rooms.iter().map(|m| &m.room_id).collect();
    next.rooms.retain(|id, _| retained.contains(id));
    let mut selected: BTreeMap<&RoomId, Selection<'_>> = BTreeMap::new();
    next.counts.clear();
    for (name, list) in &body.lists {
        let mut count = 0usize;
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
            )
            .await?
            {
                continue;
            }
            if list
                .range
                .is_none_or(|(lo, hi)| (u64::from(lo)..=u64::from(hi)).contains(&(count as u64)))
            {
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
    Ok((result, next))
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
