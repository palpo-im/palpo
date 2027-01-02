use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use indexmap::IndexMap;
use lru_cache::LruCache;

use crate::core::Seqnum;
use crate::core::events::room::member::{MembershipState, RoomMemberEventContent};
use crate::core::events::{
    AnyStrippedStateEvent, AnySyncStateEvent, GlobalAccountDataEventType, StateEventType,
};
use crate::core::identifiers::*;
use crate::core::push::{NewPushRule, NewSimplePushRule};
use crate::core::serde::{JsonValue, RawJson};
use crate::data::diesel_exists;
use crate::data::room::{DbEventPushSummary, DbRoomTag, NewDbRoomTag};
use crate::data::schema::*;
use crate::event::BatchToken;
use crate::exts::*;
use crate::{AppError, AppResult, MatrixError, utils};

// Membership events and their before-state are immutable. Cache by event, so a
// profile update can reuse the previous join's result without walking the whole
// membership history on every sync. A real rejoin has a different event key.
static JOIN_SN_CACHE: LazyLock<Mutex<LruCache<OwnedEventId, Seqnum>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(10_000)));

#[derive(Debug, Clone, Default)]
pub struct UserNotifySummary {
    pub notification_count: u64,
    pub unread_count: u64,
    pub highlight_count: u64,

    pub threads: BTreeMap<OwnedEventId, ThreadPushSummary>,
}

#[derive(Debug, Clone)]
pub struct ThreadPushSummary {
    pub notification_count: u64,
    pub unread_count: u64,
    pub highlight_count: u64,
}

impl UserNotifySummary {
    pub fn all_notification_count(&self) -> u64 {
        self.notification_count
            + self
                .threads
                .values()
                .map(|t| t.notification_count)
                .sum::<u64>()
    }
    pub fn all_unread_count(&self) -> u64 {
        self.unread_count + self.threads.values().map(|t| t.unread_count).sum::<u64>()
    }
    pub fn all_highlight_count(&self) -> u64 {
        self.highlight_count
            + self
                .threads
                .values()
                .map(|t| t.highlight_count)
                .sum::<u64>()
    }
}

impl From<Vec<DbEventPushSummary>> for UserNotifySummary {
    fn from(summaries: Vec<DbEventPushSummary>) -> Self {
        let mut notification_count = 0;
        let mut unread_count = 0;
        let mut highlight_count = 0;
        let mut threads = BTreeMap::new();

        for summary in summaries {
            if let Some(thread_id) = summary.thread_id {
                threads.insert(
                    thread_id,
                    ThreadPushSummary {
                        notification_count: summary.notification_count as u64,
                        unread_count: summary.unread_count as u64,
                        highlight_count: summary.highlight_count as u64,
                    },
                );
            } else {
                notification_count += summary.notification_count as u64;
                unread_count += summary.unread_count as u64;
                highlight_count += summary.highlight_count as u64;
            }
        }

        UserNotifySummary {
            notification_count,
            unread_count,
            highlight_count,
            threads,
        }
    }
}

pub async fn notify_summary(user_id: &UserId, room_id: &RoomId) -> AppResult<UserNotifySummary> {
    let summaries = event_push_summaries::table
        .filter(event_push_summaries::user_id.eq(user_id))
        .filter(event_push_summaries::room_id.eq(room_id))
        .load::<DbEventPushSummary>(&mut crate::data::db())
        .await?;
    Ok(summaries.into())
}

pub async fn highlight_count(user_id: &UserId, room_id: &RoomId) -> AppResult<u64> {
    let count = event_push_summaries::table
        .filter(event_push_summaries::user_id.eq(user_id))
        .filter(event_push_summaries::room_id.eq(room_id))
        .select(event_push_summaries::highlight_count)
        .first::<i64>(&mut crate::data::db())
        .await
        .unwrap_or_default();
    Ok(count as u64)
}

pub async fn last_read_notification(user_id: &UserId, room_id: &RoomId) -> AppResult<Seqnum> {
    let cursors = last_read_notifications(user_id, &[room_id.to_owned()]).await?;
    Ok(cursors.get(room_id).copied().unwrap_or_default())
}

// The transactional projection has one row per user/room. Neither aggregates
// nor planner-dependent top-one probes should scan the append-only history.
pub(crate) const NOTIFICATION_CURSOR_QUERY: &str = "\
    SELECT room_id, sn FROM event_receipts_notification_cursors \
    WHERE user_id = $1 AND room_id = ANY($2::text[])";

/// The latest receipt publication per room, using the transactional projection.
/// Missing receipts mean zero; query failures must not advance a sync cursor.
pub(crate) async fn last_read_notifications(
    user_id: &UserId,
    rooms: &[OwnedRoomId],
) -> AppResult<HashMap<OwnedRoomId, Seqnum>> {
    use diesel::sql_types::{Array, BigInt, Text};
    #[derive(diesel::QueryableByName)]
    struct Cursor {
        #[diesel(sql_type = Text)]
        room_id: OwnedRoomId,
        #[diesel(sql_type = BigInt)]
        sn: Seqnum,
    }
    let mut result = HashMap::new();
    for chunk in rooms.chunks(256) {
        let rows = diesel::sql_query(NOTIFICATION_CURSOR_QUERY)
            .bind::<Text, _>(user_id.as_str())
            .bind::<Array<Text>, _>(chunk.iter().map(|room| room.as_str()).collect::<Vec<_>>())
            .load::<Cursor>(&mut crate::data::db())
            .await?;
        result.extend(rows.into_iter().map(|cursor| (cursor.room_id, cursor.sn)));
    }
    Ok(result)
}

pub async fn shared_rooms(user_ids: Vec<OwnedUserId>) -> AppResult<Vec<OwnedRoomId>> {
    let mut user_rooms: Vec<(OwnedUserId, Vec<OwnedRoomId>)> = Vec::new();
    for user_id in user_ids {
        let room_ids = room_users::table
            .filter(room_users::user_id.eq(&user_id))
            .filter(room_users::membership.eq("join"))
            .select(room_users::room_id)
            .load::<OwnedRoomId>(&mut crate::data::db())
            .await?;
        user_rooms.push((user_id, room_ids));
    }

    let mut shared_rooms = user_rooms.pop().map(|i| i.1).unwrap_or_default();
    if shared_rooms.is_empty() {
        return Ok(shared_rooms);
    }
    while let Some((_user_id, room_ids)) = user_rooms.pop() {
        let set1: HashSet<_> = shared_rooms.into_iter().collect();
        let set2: HashSet<_> = room_ids.into_iter().collect();
        shared_rooms = set1.intersection(&set2).cloned().collect();
        if shared_rooms.is_empty() {
            return Ok(shared_rooms);
        }
    }
    Ok(shared_rooms)
}

pub async fn join_sn(user_id: &UserId, room_id: &RoomId) -> AppResult<Seqnum> {
    let (event_id, event_sn) = room_users::table
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::membership.eq("join"))
        .select((room_users::event_id, room_users::event_sn))
        .first::<(OwnedEventId, Seqnum)>(&mut crate::data::db())
        .await?;

    join_sn_for_event(user_id, event_id, event_sn).await
}

/// `CompressedEvent` derives `Ord` over `[u8; 16]` (`field_id.to_be_bytes()`
/// followed by `event_sn.to_be_bytes()`). In unsigned byte order, `0_i64`
/// (`[0x00; 8]`) is the minimum 8-byte suffix and `-1_i64` (`[0xff; 8]`) is
/// the maximum, covering every positive and negative backfilled `event_sn` in
/// `O(log S)` without scanning unrelated state entries.
fn find_state_entry(
    full_state: &super::state::CompressedState,
    field_id: i64,
) -> Option<super::state::CompressedEvent> {
    let start = super::state::CompressedEvent::new(field_id, 0);
    let end = super::state::CompressedEvent::new(field_id, -1);
    full_state.range(start..=end).next().copied()
}

pub(crate) async fn join_sn_for_event(
    user_id: &UserId,
    mut event_id: OwnedEventId,
    mut event_sn: Seqnum,
) -> AppResult<Seqnum> {
    // room_users records the latest membership event, including join-to-join
    // name/avatar changes. Sync needs the beginning of the current joined
    // period instead. Follow the server's stored before-state, not unsigned
    // prev_content supplied by another server or unrelated timeline branches.
    let mut visited = HashSet::new();
    let mut member_field_id = None;
    loop {
        if let Some(join_sn) = JOIN_SN_CACHE.lock().unwrap().get_mut(&event_id).copied() {
            event_sn = join_sn;
            break;
        }
        if !visited.insert(event_id.clone()) {
            return Err(AppError::internal("cycle in membership before-state"));
        }
        let Some(frame_id) = crate::data::room::get_pdu_before_frame_id(&event_id).await? else {
            // Partial history has no earlier membership proof. Keep the oldest
            // known join, but don't cache it: missing state may arrive later.
            return Ok(event_sn);
        };
        let field_id = match member_field_id {
            Some(id) => id,
            None => *member_field_id.insert(
                super::state::get_field_id(&StateEventType::RoomMember, user_id.as_str()).await?,
            ),
        };
        // Only this member's before-state proves the joined period. Other
        // imported state fields can legitimately have unavailable history.
        let layers = match super::state::load_frame_info(frame_id).await {
            Ok(layers) => layers,
            // An imported frame can predate its delta. As with a missing
            // before-frame ID, don't cache this provisional start.
            Err(error) if error.is_not_found() => return Ok(event_sn),
            Err(error) => return Err(error),
        };
        let before = layers
            .last()
            .ok_or_else(|| AppError::internal("membership before-state has no layers"))?;
        let Some(compressed) = find_state_entry(&before.full_state, field_id) else {
            break;
        };
        let previous_id = match compressed.split().await {
            Ok((_, event_id)) => event_id,
            // The selected historical membership is not available yet. Do not
            // cache this provisional start: a later fetch can extend the proof.
            Err(error) if error.is_not_found() => return Ok(event_sn),
            Err(error) => return Err(error),
        };
        let previous = match super::timeline::get_pdu(&previous_id).await {
            Ok(previous) => previous,
            Err(error) if error.is_not_found() => return Ok(event_sn),
            Err(error) => return Err(error),
        };
        if previous.get_content::<RoomMemberEventContent>()?.membership != MembershipState::Join {
            break;
        }
        event_sn = previous.event_sn;
        event_id = previous.event_id.clone();
    }
    let mut cache = JOIN_SN_CACHE.lock().unwrap();
    for event_id in visited {
        cache.insert(event_id, event_sn);
    }
    Ok(event_sn)
}
pub async fn join_depth(user_id: &UserId, room_id: &RoomId) -> AppResult<u64> {
    let join_sn = join_sn(user_id, room_id).await?;
    events::table
        .filter(events::sn.eq(join_sn))
        .select(events::depth)
        .first::<i64>(&mut crate::data::db())
        .await
        .map(|depth| depth as u64)
        .map_err(Into::into)
}
pub async fn join_count(room_id: &RoomId) -> AppResult<i64> {
    let count = room_users::table
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::membership.eq("join"))
        .select(room_users::user_id)
        .count()
        .get_result(&mut crate::data::db())
        .await?;
    Ok(count)
}

#[derive(QueryableByName)]
struct CausalJoinExists {
    #[diesel(sql_type = diesel::sql_types::Bool)]
    exists: bool,
}

pub async fn joined_after(
    user_id: &UserId,
    room_id: &RoomId,
    event_id: &EventId,
    event_depth: u64,
) -> AppResult<bool> {
    let result = diesel::sql_query(
        r#"
        WITH RECURSIVE candidate_joins AS (
            SELECT events.id
            FROM events
            INNER JOIN event_datas ON event_datas.event_id = events.id
            WHERE events.room_id = $1
              AND events.ty = 'm.room.member'
              AND events.state_key = $2
              AND events.depth > $3
              AND events.is_outlier = FALSE
              AND events.soft_failed = FALSE
              AND events.is_rejected = FALSE
              AND event_datas.json_data -> 'content' ->> 'membership' = 'join'
        ), ancestors(event_id) AS (
            SELECT event_edges.prev_id
            FROM event_edges
            INNER JOIN candidate_joins ON candidate_joins.id = event_edges.event_id
            WHERE event_edges.room_id = $1
            UNION
            SELECT event_edges.prev_id
            FROM event_edges
            INNER JOIN ancestors ON ancestors.event_id = event_edges.event_id
            WHERE event_edges.room_id = $1
        )
        SELECT EXISTS (
            SELECT 1 FROM ancestors WHERE event_id = $4
        ) AS exists
        "#,
    )
    .bind::<diesel::sql_types::Text, _>(room_id.as_str())
    .bind::<diesel::sql_types::Text, _>(user_id.as_str())
    .bind::<diesel::sql_types::BigInt, _>(utils::u64_to_i64(event_depth))
    .bind::<diesel::sql_types::Text, _>(event_id.as_str())
    .get_result::<CausalJoinExists>(&mut crate::data::db())
    .await?;

    Ok(result.exists)
}

pub async fn server_user_joined_after(
    server_name: &ServerName,
    room_id: &RoomId,
    event_id: &EventId,
    event_depth: u64,
) -> AppResult<bool> {
    let result = diesel::sql_query(
        r#"
        WITH RECURSIVE candidate_joins AS (
            SELECT events.id
            FROM events
            INNER JOIN event_datas ON event_datas.event_id = events.id
            WHERE events.room_id = $1
              AND events.ty = 'm.room.member'
              AND substring(events.state_key from position(':' in events.state_key) + 1) = $2
              AND events.depth > $3
              AND events.is_outlier = FALSE
              AND events.soft_failed = FALSE
              AND events.is_rejected = FALSE
              AND event_datas.json_data -> 'content' ->> 'membership' = 'join'
        ), ancestors(event_id) AS (
            SELECT event_edges.prev_id
            FROM event_edges
            INNER JOIN candidate_joins ON candidate_joins.id = event_edges.event_id
            WHERE event_edges.room_id = $1
            UNION
            SELECT event_edges.prev_id
            FROM event_edges
            INNER JOIN ancestors ON ancestors.event_id = event_edges.event_id
            WHERE event_edges.room_id = $1
        )
        SELECT EXISTS (
            SELECT 1 FROM ancestors WHERE event_id = $4
        ) AS exists
        "#,
    )
    .bind::<diesel::sql_types::Text, _>(room_id.as_str())
    .bind::<diesel::sql_types::Text, _>(server_name.as_str())
    .bind::<diesel::sql_types::BigInt, _>(utils::u64_to_i64(event_depth))
    .bind::<diesel::sql_types::Text, _>(event_id.as_str())
    .get_result::<CausalJoinExists>(&mut crate::data::db())
    .await?;

    Ok(result.exists)
}

pub async fn knock_sn(user_id: &UserId, room_id: &RoomId) -> AppResult<i64> {
    room_users::table
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::membership.eq("knock"))
        .select(room_users::event_sn)
        .first::<i64>(&mut crate::data::db())
        .await
        .map_err(Into::into)
}
pub async fn knock_count(room_id: &RoomId) -> AppResult<i64> {
    let count = room_users::table
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::membership.eq("knock"))
        .select(room_users::user_id)
        .count()
        .get_result(&mut crate::data::db())
        .await?;
    Ok(count)
}
pub async fn leave_sn(user_id: &UserId, room_id: &RoomId) -> AppResult<i64> {
    room_users::table
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::membership.eq("leave"))
        .select(room_users::event_sn)
        .first::<i64>(&mut crate::data::db())
        .await
        .map_err(Into::into)
}

#[tracing::instrument]
pub async fn is_invited(user_id: &UserId, room_id: &RoomId) -> AppResult<bool> {
    let query = room_users::table
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::membership.eq(MembershipState::Invite.to_string()));
    diesel_exists!(query, &mut crate::data::db()).map_err(Into::into)
}

#[tracing::instrument]
pub async fn is_banned(user_id: &UserId, room_id: &RoomId) -> AppResult<bool> {
    let query = room_users::table
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::membership.eq(MembershipState::Ban.to_string()));
    diesel_exists!(query, &mut crate::data::db()).map_err(Into::into)
}

#[tracing::instrument]
pub async fn is_left(user_id: &UserId, room_id: &RoomId) -> AppResult<bool> {
    let left = room_users::table
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::room_id.eq(room_id))
        .order_by(room_users::id.desc())
        .select(room_users::membership)
        .first::<String>(&mut crate::data::db())
        .await
        .map(|m| m == MembershipState::Leave.to_string())
        .unwrap_or(true);
    Ok(left)
}

#[tracing::instrument]
pub async fn is_knocked(user_id: &UserId, room_id: &RoomId) -> AppResult<bool> {
    let query = room_users::table
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::membership.eq(MembershipState::Knock.to_string()));
    diesel_exists!(query, &mut crate::data::db()).map_err(Into::into)
}
#[tracing::instrument]
pub async fn is_joined(user_id: &UserId, room_id: &RoomId) -> AppResult<bool> {
    let joined = room_users::table
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::room_id.eq(room_id))
        .order_by(room_users::id.desc())
        .select(room_users::membership)
        .first::<String>(&mut crate::data::db())
        .await
        .map(|m| m == MembershipState::Join.to_string())
        .unwrap_or(false);
    Ok(joined)
}

#[tracing::instrument]
pub async fn left_sn(room_id: &RoomId, user_id: &UserId) -> AppResult<Seqnum> {
    room_users::table
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::user_id.eq(user_id))
        .filter(
            room_users::membership
                .eq("leave")
                .or(room_users::membership.eq("ban")),
        )
        .select(room_users::event_sn)
        .first::<Seqnum>(&mut crate::data::db())
        .await
        .map_err(Into::into)
}

#[tracing::instrument(level = "trace")]
pub async fn invite_state(
    user_id: &UserId,
    room_id: &RoomId,
) -> AppResult<Vec<RawJson<AnyStrippedStateEvent>>> {
    if let Some(state) = room_users::table
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::membership.eq(MembershipState::Invite.to_string()))
        .select(room_users::state_data)
        .first::<Option<JsonValue>>(&mut crate::data::db())
        .await
        .unwrap_or_default()
    {
        Ok(serde_json::from_value(state)?)
    } else {
        Ok(vec![])
    }
}

#[tracing::instrument(level = "trace")]
pub async fn membership(user_id: &UserId, room_id: &RoomId) -> AppResult<MembershipState> {
    let membership = room_users::table
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::room_id.eq(room_id))
        .order_by(room_users::id.desc())
        .select(room_users::membership)
        .first::<String>(&mut crate::data::db())
        .await;
    if let Ok(membership) = membership {
        Ok(membership.into())
    } else {
        Err(
            MatrixError::not_found(format!("User {user_id} is not a member of room {room_id}"))
                .into(),
        )
    }
}
/// A user's current membership of a room.
#[derive(Debug)]
pub struct CurrentMembership {
    pub membership: MembershipState,
    /// The position of the membership event.
    pub event_sn: Seqnum,
    /// The stripped state kept with an invitation or a knock.
    pub stripped_state: Option<JsonValue>,
}

/// The user's current membership of a room, or `None` for a user who has never been in the
/// room, been invited to it or knocked on it.
#[tracing::instrument(level = "trace")]
pub async fn current_membership(
    user_id: &UserId,
    room_id: &RoomId,
) -> AppResult<Option<CurrentMembership>> {
    let row = room_users::table
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::room_id.eq(room_id))
        .order_by(room_users::id.desc())
        .select((
            room_users::membership,
            room_users::event_sn,
            room_users::state_data,
        ))
        .first::<(String, Seqnum, Option<JsonValue>)>(&mut crate::data::db())
        .await
        .optional()?;
    Ok(
        row.map(|(membership, event_sn, stripped_state)| CurrentMembership {
            membership: membership.into(),
            event_sn,
            stripped_state,
        }),
    )
}

/// Match current_membership's latest row by ID, including stripped invite/knock
/// state. Rooms without a membership row are absent from the result.
pub(crate) async fn current_memberships(
    user_id: &UserId,
    rooms: &[&RoomId],
) -> AppResult<HashMap<OwnedRoomId, CurrentMembership>> {
    let mut memberships = HashMap::with_capacity(rooms.len());
    for chunk in rooms.chunks(512) {
        let rows = room_users::table
            .filter(room_users::user_id.eq(user_id))
            .filter(room_users::room_id.eq_any(chunk))
            .distinct_on(room_users::room_id)
            .order_by((room_users::room_id, room_users::id.desc()))
            .select((
                room_users::room_id,
                room_users::membership,
                room_users::event_sn,
                room_users::state_data,
            ))
            .load::<(OwnedRoomId, String, Seqnum, Option<JsonValue>)>(&mut crate::data::db())
            .await?;
        for (room, membership, event_sn, stripped_state) in rows {
            memberships.insert(
                room,
                CurrentMembership {
                    membership: membership.into(),
                    event_sn,
                    stripped_state,
                },
            );
        }
    }
    Ok(memberships)
}

/// Returns an iterator over all rooms a user left.
#[tracing::instrument]
pub async fn left_rooms(
    user_id: &UserId,
    since_tk: Option<BatchToken>,
) -> AppResult<HashMap<OwnedRoomId, Vec<RawJson<AnySyncStateEvent>>>> {
    let query = room_users::table
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::membership.eq_any(vec![
            MembershipState::Leave.to_string(),
            MembershipState::Ban.to_string(),
        ]))
        .into_boxed();
    let query = if let Some(since_tk) = since_tk {
        if matches!(since_tk, BatchToken::Publication { .. }) {
            query.filter(
                room_users::event_id.eq_any(
                    event_points::table
                        .filter(event_points::live_published_sn.ge(since_tk.stream_ordering()))
                        .select(event_points::event_id),
                ),
            )
        } else {
            query.filter(room_users::event_sn.ge(since_tk.event_sn()))
        }
    } else {
        query.filter(room_users::forgotten.eq(false))
    };
    let room_event_ids = query
        .select((room_users::room_id, room_users::event_id))
        .load::<(OwnedRoomId, OwnedEventId)>(&mut crate::data::db())
        .await
        .map(|rows| {
            let mut map: HashMap<OwnedRoomId, Vec<OwnedEventId>> = HashMap::new();
            for (room_id, event_id) in rows {
                map.entry(room_id).or_default().push(event_id);
            }
            map
        })?;
    let mut room_events = HashMap::new();
    for (room_id, event_ids) in room_event_ids {
        let events = event_datas::table
            .filter(event_datas::event_id.eq_any(&event_ids))
            .select(event_datas::json_data)
            .load::<JsonValue>(&mut crate::data::db())
            .await?
            .into_iter()
            .filter_map(|value| RawJson::<AnySyncStateEvent>::from_value(&value).ok())
            .collect::<Vec<_>>();
        room_events.insert(room_id, events);
    }
    Ok(room_events)
}

pub async fn get_tags(user_id: &UserId, room_id: &RoomId) -> AppResult<Vec<DbRoomTag>> {
    let tags = room_tags::table
        .filter(room_tags::user_id.eq(user_id))
        .filter(room_tags::room_id.eq(room_id))
        .load::<DbRoomTag>(&mut crate::data::db())
        .await?;
    Ok(tags)
}
pub async fn local_users(room_id: &RoomId) -> AppResult<Vec<OwnedUserId>> {
    let users = room_users::table
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::membership.eq("join"))
        .select(room_users::user_id)
        .distinct()
        .load::<OwnedUserId>(&mut crate::data::db())
        .await?;
    let users = users
        .into_iter()
        .filter(|user_id| user_id.server_name().is_local())
        .collect::<Vec<_>>();
    Ok(users)
}

/// Copies the tags and direct room state from one room to another.
pub async fn copy_room_tags_and_direct_to_room(
    user_id: &UserId,
    old_room_id: &RoomId,
    new_room_id: &RoomId,
) -> AppResult<()> {
    let Ok(mut direct_rooms) = crate::user::get_data::<IndexMap<String, Vec<OwnedRoomId>>>(
        user_id,
        None,
        &GlobalAccountDataEventType::Direct.to_string(),
    )
    .await
    else {
        return Ok(());
    };

    let old_room_id = old_room_id.to_owned();
    for (_key, room_ids) in direct_rooms.iter_mut() {
        if room_ids.contains(&old_room_id) {
            room_ids.retain(|r| r != &old_room_id);
            let new_room_id = new_room_id.to_owned();
            if !room_ids.contains(&new_room_id) {
                room_ids.push(new_room_id);
            }
        }
    }

    crate::user::set_data(
        user_id,
        None,
        &GlobalAccountDataEventType::Direct.to_string(),
        serde_json::to_value(direct_rooms)?,
    )
    .await?;

    let room_tags = get_tags(user_id, &old_room_id).await?;
    for tag in room_tags {
        let DbRoomTag {
            user_id,
            tag,
            content,
            ..
        } = tag;
        let new_tag = NewDbRoomTag {
            user_id,
            room_id: new_room_id.to_owned(),
            tag,
            content,
        };
        diesel::insert_into(room_tags::table)
            .values(&new_tag)
            .execute(&mut crate::data::db())
            .await?;
    }
    Ok(())
}

/// Copy all of the push rules from one room to another for a specific user
pub async fn copy_push_rules_from_room_to_room(
    user_id: &UserId,
    old_room_id: &RoomId,
    new_room_id: &RoomId,
) -> AppResult<()> {
    // `get_push_rules` falls back to server defaults for a record it cannot
    // parse, which is fine for evaluation but not here: this path writes back,
    // and writing the fallback would replace the raw value that fallback
    // exists to preserve.
    for _ in 0..4 {
        let Ok(Some(mut writable)) = crate::user::get_writable_push_rules(user_id).await else {
            return Ok(());
        };

        let Some(old_rule) = writable.content.global.room.get(old_room_id.as_str()) else {
            return Ok(());
        };
        if !old_rule.enabled {
            return Ok(());
        }
        let new_rule = NewPushRule::Room(NewSimplePushRule::new(
            new_room_id.to_owned(),
            old_rule.actions.clone(),
        ));
        if let Err(e) = writable.content.global.insert(new_rule, None, None) {
            error!("failed to insert copied push rule: {e}");
            return Ok(());
        }

        if writable.save(user_id).await? {
            return Ok(());
        }
    }

    warn!(%user_id, %old_room_id, %new_room_id, "push rules kept changing; skipped room-rule copy");
    Ok(())
}

#[cfg(test)]
mod notification_summary_tests {
    use super::*;

    #[test]
    fn gateway_badge_uses_notification_counts_in_every_scope() {
        let summary = UserNotifySummary {
            notification_count: 2,
            unread_count: 20,
            highlight_count: 0,
            threads: BTreeMap::from([(
                EventId::parse("$thread:badge.example").unwrap(),
                ThreadPushSummary {
                    notification_count: 3,
                    unread_count: 30,
                    highlight_count: 1,
                },
            )]),
        };
        assert_eq!(summary.all_notification_count(), 5);
        assert_eq!(summary.all_unread_count(), 50);
        assert_eq!(summary.all_highlight_count(), 1);
    }

    #[test]
    fn find_state_entry_binary_range_matches_all_signed_seqnums_and_field_bounds() {
        use crate::room::state::{CompressedEvent, CompressedState};

        let mut full_state = CompressedState::new();
        for field in [i64::MIN, -7, 0, 42, 43, 44, i64::MAX] {
            full_state.insert(CompressedEvent::new(field, field.saturating_mul(3)));
        }

        for sn in [0, 1, 99, i64::MAX, -1, -99, i64::MIN] {
            let mut state = full_state.clone();
            state.remove(&CompressedEvent::new(43, 129));
            let expected = CompressedEvent::new(43, sn);
            state.insert(expected);
            assert_eq!(super::find_state_entry(&state, 43), Some(expected));
        }

        assert_eq!(
            super::find_state_entry(&full_state, i64::MIN),
            Some(CompressedEvent::new(i64::MIN, i64::MIN))
        );
        assert_eq!(
            super::find_state_entry(&full_state, i64::MAX),
            Some(CompressedEvent::new(i64::MAX, i64::MAX))
        );
        assert_eq!(super::find_state_entry(&full_state, 999), None);
    }
}
