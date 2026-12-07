//! Device tracking at immutable sync publication boundaries.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex};

use diesel::prelude::*;
use diesel::sql_types::{Array, BigInt, Bool, Nullable, Text};
use horme::RunQueryDsl;
use indexmap::IndexMap;

use crate::core::device::DeviceLists;
use crate::core::events::StateEventType;
use crate::core::events::room::member::{MembershipState, RoomMemberEventContent};
use crate::core::{OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, Seqnum, UserId};
use crate::data::schema::*;
use crate::{AppResult, MatrixError, room};

#[cfg(test)]
mod regression;
#[cfg(test)]
pub(crate) use regression::assert_large_custom_state_is_not_resolved;

const FRAME_CACHE_SHARDS: usize = 16;
const FRAME_CACHE_SHARD_CAPACITY: usize = 256;

#[derive(Default)]
struct Sharing {
    all: BTreeSet<OwnedUserId>,
    encrypted: BTreeSet<OwnedUserId>,
    joined_rooms: BTreeMap<OwnedRoomId, Seqnum>,
    encrypted_rooms: BTreeSet<OwnedRoomId>,
    room_members: BTreeMap<OwnedRoomId, Arc<BTreeMap<OwnedUserId, MemberPoint>>>,
}

struct MemberPoint {
    event_id: OwnedEventId,
    event_sn: Seqnum,
}

#[derive(Clone)]
struct ImmutableFrameSharing {
    joined: Arc<BTreeMap<OwnedUserId, MemberPoint>>,
    encrypted: bool,
}

static IMMUTABLE_FRAME_CACHE: LazyLock<
    [Mutex<IndexMap<i64, ImmutableFrameSharing>>; FRAME_CACHE_SHARDS],
> = LazyLock::new(|| {
    std::array::from_fn(|_| Mutex::new(IndexMap::with_capacity(FRAME_CACHE_SHARD_CAPACITY)))
});

fn frame_cache_shard(frame_id: i64) -> &'static Mutex<IndexMap<i64, ImmutableFrameSharing>> {
    let index = (frame_id as u64 as usize) & (FRAME_CACHE_SHARDS - 1);
    &IMMUTABLE_FRAME_CACHE[index]
}

fn get_cached_frame(frame_id: i64) -> Option<ImmutableFrameSharing> {
    let mut shard = frame_cache_shard(frame_id).lock().unwrap();
    let (idx, _, value) = shard.get_full(&frame_id)?;
    let cloned = value.clone();
    let last = shard.len() - 1;
    if idx != last {
        shard.move_index(idx, last);
    }
    Some(cloned)
}

fn insert_cached_frame(frame_id: i64, value: ImmutableFrameSharing) {
    let mut shard = frame_cache_shard(frame_id).lock().unwrap();
    if let Some((idx, _, existing)) = shard.get_full_mut(&frame_id) {
        *existing = value;
        let last = shard.len() - 1;
        if idx != last {
            shard.move_index(idx, last);
        }
        return;
    }
    if shard.len() >= FRAME_CACHE_SHARD_CAPACITY {
        shard.shift_remove_index(0);
    }
    shard.insert(frame_id, value);
}

#[cfg(test)]
pub(crate) fn clear_frame_cache_for_tests() {
    for shard in IMMUTABLE_FRAME_CACHE.iter() {
        shard.lock().unwrap().clear();
    }
}

#[cfg(test)]
pub(crate) fn cached_frame_count_for_tests() -> usize {
    IMMUTABLE_FRAME_CACHE
        .iter()
        .map(|shard| shard.lock().unwrap().len())
        .sum()
}

async fn joined_period(
    user: &UserId,
    point: &MemberPoint,
    periods: &mut HashMap<OwnedEventId, Seqnum>,
) -> AppResult<Seqnum> {
    if let Some(period) = periods.get(&point.event_id) {
        return Ok(*period);
    }
    let period =
        room::user::join_sn_for_event(user, point.event_id.clone(), point.event_sn).await?;
    periods.insert(point.event_id.clone(), period);
    Ok(period)
}

async fn load_or_cache_frame_sharing(
    room_id: &RoomId,
    frame: i64,
) -> AppResult<ImmutableFrameSharing> {
    if let Some(cached) = get_cached_frame(frame) {
        return Ok(cached);
    }
    // Decode field/event sequence numbers without resolving event IDs.
    // get_full_state_ids calls CompressedEvent::split for every entry,
    // which adds one event_points lookup per unrelated custom event.
    let layers = room::state::load_frame_info(frame).await?;
    let layer = layers
        .last()
        .ok_or_else(|| MatrixError::unknown("published state frame missing"))?;
    let state: HashMap<_, _> = layer
        .full_state
        .iter()
        .map(|event| (event.field_id(), event.event_sn()))
        .collect();
    let field_ids: Vec<_> = state.keys().copied().collect();
    let mut joined = BTreeMap::new();
    let mut encrypted = false;
    // Restrict field metadata before loading event bodies: unrelated
    // custom state never adds PDU reads.
    for ids in field_ids.chunks(1_000) {
        let fields = room_state_fields::table
            .filter(room_state_fields::id.eq_any(ids))
            .filter(room_state_fields::event_ty.eq_any(["m.room.member", "m.room.encryption"]))
            .load::<crate::data::room::DbRoomStateField>(&mut crate::data::db())
            .await?;
        let members: HashMap<_, _> = fields
            .into_iter()
            .filter_map(|field| {
                if field.event_ty == StateEventType::RoomEncryption {
                    encrypted |= field.state_key.is_empty();
                    None
                } else {
                    Some((state[&field.id], field.state_key))
                }
            })
            .collect();
        if members.is_empty() {
            continue;
        }
        // event_points has a (room_id, event_sn) index; event_datas
        // has an event_id primary key, but no event_sn-only index.
        // Resolve only selected memberships in one indexed batch join.
        let bodies = event_points::table
            .inner_join(
                event_datas::table.on(event_datas::event_id
                    .eq(event_points::event_id)
                    .and(event_datas::event_sn.eq(event_points::event_sn))),
            )
            .filter(event_points::room_id.eq(room_id))
            .filter(event_points::event_sn.eq_any(members.keys()))
            .filter(event_datas::room_id.eq(room_id))
            .select((
                event_points::event_sn,
                event_points::event_id,
                event_datas::json_data,
            ))
            .load::<(Seqnum, crate::core::OwnedEventId, serde_json::Value)>(&mut crate::data::db())
            .await?;
        if bodies.len() != members.len() {
            return Err(MatrixError::unknown("published member event missing").into());
        }
        for (event_sn, event_id, body) in bodies {
            let content: RoomMemberEventContent = serde_json::from_value(body["content"].clone())?;
            if content.membership == MembershipState::Join {
                let member = UserId::parse(&members[&event_sn])?;
                let point = MemberPoint { event_id, event_sn };
                joined.insert(member, point);
            }
        }
    }
    let resolved = ImmutableFrameSharing {
        joined: Arc::new(joined),
        encrypted,
    };
    insert_cached_frame(frame, resolved.clone());
    Ok(resolved)
}

#[derive(QueryableByName)]
struct WindowPublishedFrameRow {
    #[diesel(sql_type = BigInt)]
    idx: i64,
    #[diesel(sql_type = Nullable<Bool>)]
    has_before: Option<bool>,
    #[diesel(sql_type = Nullable<BigInt>)]
    before_frame_id: Option<i64>,
    #[diesel(sql_type = Nullable<Bool>)]
    has_after: Option<bool>,
    #[diesel(sql_type = Nullable<BigInt>)]
    after_frame_id: Option<i64>,
}

struct RoomWindowFrames {
    room_id: OwnedRoomId,
    before: Option<Option<i64>>,
    after: Option<Option<i64>>,
}

async fn load_window_published_frames(
    rooms: &[OwnedRoomId],
    from: Seqnum,
    to: Seqnum,
) -> AppResult<Vec<RoomWindowFrames>> {
    let mut resolved = Vec::new();
    for chunk in rooms.chunks(1_000) {
        let room_ids: Vec<&str> = chunk
            .iter()
            .map(AsRef::as_ref)
            .map(RoomId::as_str)
            .collect();
        let rows = diesel::sql_query(
            "SELECT (r.ord - 1)::bigint AS idx, \
                    b.found AS has_before, \
                    b.live_published_frame_id AS before_frame_id, \
                    a.found AS has_after, \
                    a.live_published_frame_id AS after_frame_id \
             FROM unnest($1::text[]) WITH ORDINALITY AS r(room_id, ord) \
             LEFT JOIN LATERAL ( \
                 SELECT true AS found, live_published_frame_id \
                 FROM event_points \
                 WHERE event_points.room_id = r.room_id \
                   AND event_points.live_published_sn < $2 \
                 ORDER BY event_points.live_published_sn DESC \
                 LIMIT 1 \
             ) AS b ON true \
             LEFT JOIN LATERAL ( \
                 SELECT true AS found, live_published_frame_id \
                 FROM event_points \
                 WHERE event_points.room_id = r.room_id \
                   AND event_points.live_published_sn < $3 \
                 ORDER BY event_points.live_published_sn DESC \
                 LIMIT 1 \
             ) AS a ON true \
             WHERE b.found IS TRUE OR a.found IS TRUE \
             ORDER BY r.ord",
        )
        .bind::<Array<Text>, _>(&room_ids)
        .bind::<BigInt, _>(from)
        .bind::<BigInt, _>(to)
        .load::<WindowPublishedFrameRow>(&mut crate::data::db())
        .await?;
        for row in rows {
            let room_id = chunk[row.idx as usize].clone();
            resolved.push(RoomWindowFrames {
                room_id,
                before: (row.has_before == Some(true)).then_some(row.before_frame_id),
                after: (row.has_after == Some(true)).then_some(row.after_frame_id),
            });
        }
    }
    Ok(resolved)
}

async fn apply_frame_to_sharing(
    user: &UserId,
    room_id: &OwnedRoomId,
    frame_sharing: &ImmutableFrameSharing,
    join_periods: &mut HashMap<OwnedEventId, Seqnum>,
    sharing: &mut Sharing,
) -> AppResult<()> {
    if let Some(caller_point) = frame_sharing.joined.get(user) {
        // A profile-only member update retains the same joined period; leave+rejoin
        // starts a new one even if both endpoints contain this same room.
        let period = joined_period(user, caller_point, join_periods).await?;
        sharing.joined_rooms.insert(room_id.clone(), period);
        sharing
            .room_members
            .insert(room_id.clone(), Arc::clone(&frame_sharing.joined));
        sharing.all.extend(frame_sharing.joined.keys().cloned());
        if frame_sharing.encrypted {
            sharing.encrypted_rooms.insert(room_id.clone());
            sharing
                .encrypted
                .extend(frame_sharing.joined.keys().cloned());
        }
    }
    Ok(())
}

async fn build_window_sharing(
    user: &UserId,
    from: Seqnum,
    to: Seqnum,
    join_periods: &mut HashMap<OwnedEventId, Seqnum>,
) -> AppResult<(Sharing, Sharing)> {
    // Membership rows are retained on leave and forget. They locate candidate
    // rooms only: authorization comes from the immutable published frame.
    let rooms = room_users::table
        .filter(room_users::user_id.eq(user))
        .select(room_users::room_id)
        .distinct()
        .load::<OwnedRoomId>(&mut crate::data::db())
        .await?;
    let window_frames = load_window_published_frames(&rooms, from, to).await?;
    let mut local_frames: HashMap<i64, ImmutableFrameSharing> = HashMap::new();
    let mut before = Sharing::default();
    for entry in &window_frames {
        let Some(frame) = entry.before else { continue };
        let frame = frame.ok_or_else(|| MatrixError::unknown("published state frame missing"))?;
        let frame_sharing = match local_frames.get(&frame) {
            Some(cached) => cached.clone(),
            None => {
                let loaded = load_or_cache_frame_sharing(&entry.room_id, frame).await?;
                local_frames.insert(frame, loaded.clone());
                loaded
            }
        };
        apply_frame_to_sharing(
            user,
            &entry.room_id,
            &frame_sharing,
            join_periods,
            &mut before,
        )
        .await?;
    }
    before.all.remove(user);
    before.encrypted.remove(user);

    let mut after = Sharing::default();
    for entry in &window_frames {
        let Some(frame) = entry.after else { continue };
        let frame = frame.ok_or_else(|| MatrixError::unknown("published state frame missing"))?;
        let frame_sharing = match local_frames.get(&frame) {
            Some(cached) => cached.clone(),
            None => {
                let loaded = load_or_cache_frame_sharing(&entry.room_id, frame).await?;
                local_frames.insert(frame, loaded.clone());
                loaded
            }
        };
        apply_frame_to_sharing(
            user,
            &entry.room_id,
            &frame_sharing,
            join_periods,
            &mut after,
        )
        .await?;
    }
    after.all.remove(user);
    after.encrypted.remove(user);

    Ok((before, after))
}

/// `from` and `to` are next-sync positions: changes occupy [from, to).
/// The same calculation serves keys/changes, classic sync and sliding sync.
pub(crate) async fn changes(user: &UserId, from: Seqnum, to: Seqnum) -> AppResult<DeviceLists> {
    if from < 0 || to < from {
        return Err(MatrixError::invalid_param("invalid device-list sync interval").into());
    }
    if from == to {
        return Ok(DeviceLists::default());
    }
    let mut join_periods = HashMap::new();
    let (before, after) = build_window_sharing(user, from, to, &mut join_periods).await?;
    // Preserve the existing sync notification for newly shared plaintext
    // peers too. Enabling encryption in an existing room starts E2EE tracking
    // even when the users already shared that plaintext room.
    let mut changed: BTreeSet<_> = after.all.difference(&before.all).cloned().collect();
    changed.extend(after.encrypted.difference(&before.encrypted).cloned());
    // Endpoint user sets alone cannot detect leave+rejoin between two syncs.
    // First prove continuity from unchanged member identities in any shared
    // room. Only then walk changed peer identities that have no other proof;
    // ordinary polls and unrelated state never walk every peer's join history.
    let mut continuous = BTreeSet::new();
    let mut changed_members = Vec::new();
    for (room_id, before_members) in &before.room_members {
        if before.joined_rooms.get(room_id) != after.joined_rooms.get(room_id) {
            continue;
        }
        let Some(after_members) = after.room_members.get(room_id) else {
            continue;
        };
        for (peer, old) in before_members.iter() {
            if peer == user {
                continue;
            }
            let Some(new) = after_members.get(peer) else {
                continue;
            };
            if old.event_id == new.event_id {
                continuous.insert(peer.clone());
            } else {
                changed_members.push((peer, old, new));
            }
        }
    }
    for (peer, old, new) in changed_members {
        if continuous.contains(peer) {
            continue;
        }
        if joined_period(peer, old, &mut join_periods).await?
            == joined_period(peer, new, &mut join_periods).await?
        {
            continuous.insert(peer.clone());
        }
    }
    changed.extend(
        before
            .all
            .intersection(&after.all)
            .filter(|peer| !continuous.contains(*peer))
            .cloned(),
    );
    // An imported/federated join can publish membership without uploading a
    // device key or writing an own-user key marker. Other devices must still
    // learn about this user's newly joined room. Keep that notification apart
    // from peer tracking so the caller is never reported in `left`.
    if after
        .joined_rooms
        .iter()
        .any(|(room, period)| before.joined_rooms.get(room) != Some(period))
        || !after.encrypted_rooms.is_subset(&before.encrypted_rooms)
    {
        changed.insert(user.to_owned());
    }
    let candidates: Vec<_> = after
        .all
        .iter()
        .cloned()
        .chain(std::iter::once(user.to_owned()))
        .collect();
    for changed_user in
        crate::data::user::key::keys_changed_in_window(&candidates, from, to).await?
    {
        // Device key updates are relevant in plaintext shared rooms too. A
        // user's own devices remain tracked independently of room membership.
        if changed_user == user || after.all.contains(&changed_user) {
            changed.insert(changed_user);
        }
    }
    let mut left: BTreeSet<_> = before
        .encrypted
        .difference(&after.encrypted)
        .cloned()
        .collect();
    left.extend(before.all.difference(&after.all).cloned());
    Ok(DeviceLists {
        changed: changed.into_iter().collect(),
        left: left.into_iter().collect(),
    })
}
