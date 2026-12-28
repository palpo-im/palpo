use std::collections::{BTreeMap, HashMap, HashSet};

use indexmap::IndexMap;
use state::DbRoomStateField;

use crate::core::client::filter::{
    FilterDefinition, LazyLoadOptions, NonRoomDataFilter, RoomDataFilter, RoomEventFilter,
};
use crate::core::client::sync_events::UnreadNotificationsCount;
use crate::core::client::sync_events::v3::{
    Ephemeral, Filter, GlobalAccountData, InviteState, InvitedRoom, JoinedRoom, KnockState,
    KnockedRoom, LeftRoom, Presence, RoomAccountData, RoomSummary, Rooms, State, Sticky,
    SyncEventsReqArgs, SyncEventsResBody, Timeline, ToDevice,
};
use crate::core::events::receipt::SyncReceiptEvent;
use crate::core::events::room::member::{MembershipState, RoomMemberEventContent};
use crate::core::events::{
    AnyRawAccountDataEvent, AnySyncEphemeralRoomEvent, StateEventType, TimelineEventType,
};
use crate::core::identifiers::*;
use crate::core::serde::RawJson;
use crate::core::{Seqnum, UnixMillis};
use crate::event::search::event_type_matches;
use crate::event::{BatchToken, EventHash, PduEvent, SnPduEvent};
use crate::room::{state, timeline};
use crate::{AppError, AppResult, MatrixError, config, data, extract_variant, room};

pub const DEFAULT_BUMP_TYPES: &[TimelineEventType; 6] = &[
    TimelineEventType::CallInvite,
    TimelineEventType::PollStart,
    TimelineEventType::Beacon,
    TimelineEventType::RoomEncrypted,
    TimelineEventType::RoomMessage,
    TimelineEventType::Sticker,
];

fn includes_room(filter: &RoomDataFilter, room_id: &RoomId) -> bool {
    !filter.not_rooms.iter().any(|room| room == room_id)
        && filter
            .rooms
            .as_ref()
            .is_none_or(|rooms| rooms.iter().any(|room| room == room_id))
}

/// Only skip work for filters that provably cannot return any event.
fn room_section_is_empty(filter: &RoomEventFilter) -> bool {
    filter.limit == Some(0) || room_types_are_empty(filter)
}

fn room_types_are_empty(filter: &RoomEventFilter) -> bool {
    filter.not_types.iter().any(|ty| ty == "*") || filter.types.as_ref().is_some_and(Vec::is_empty)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RoomPublication {
    frame_id: i64,
    sn: Seqnum,
}

/// Capture per-room publication frames with bounded SQL batches. These bounds
/// match the scalar lookup; current room tips may be newer than this response.
async fn captured_sync_frames(
    rooms: &[OwnedRoomId],
    until: Seqnum,
) -> AppResult<HashMap<OwnedRoomId, RoomPublication>> {
    use diesel::sql_types::{Array, BigInt, Text};
    use horme::RunQueryDsl;

    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        room_id: OwnedRoomId,
        #[diesel(sql_type = BigInt)]
        frame_id: i64,
        #[diesel(sql_type = BigInt)]
        sn: Seqnum,
    }

    let mut frames = HashMap::new();
    for chunk in rooms.chunks(256) {
        let mut unique: Vec<&str> = chunk.iter().map(|r| r.as_str()).collect();
        unique.sort_unstable();
        unique.dedup();
        // Fast branch reads only the newest publication per room via
        // `(room_id, live_published_sn DESC)`. The UNION ALL fallback runs only
        // when that newest publication was an outlier, soft-failed, rejected,
        // or had negative stream_ordering.
        let rows = diesel::sql_query(
            "SELECT r.room_id, p.frame_id, p.sn
             FROM unnest($1::text[]) AS r(room_id)
             CROSS JOIN LATERAL (
                 (
                     SELECT candidate.frame_id, candidate.sn
                     FROM (
                         SELECT ep.live_published_frame_id AS frame_id,
                                ep.live_published_sn AS sn,
                                e.is_outlier,
                                e.soft_failed,
                                e.is_rejected,
                                e.stream_ordering
                         FROM event_points ep
                         INNER JOIN events e
                           ON e.id = ep.event_id AND e.room_id = ep.room_id
                         WHERE ep.room_id = r.room_id
                           AND ep.live_published_frame_id IS NOT NULL
                           AND ep.live_published_sn <= $2
                         ORDER BY ep.live_published_sn DESC
                         LIMIT 1
                     ) AS candidate
                     WHERE NOT candidate.is_outlier
                       AND NOT candidate.soft_failed
                       AND NOT candidate.is_rejected
                       AND candidate.stream_ordering >= 0
                 )
                 UNION ALL
                 (
                     SELECT ep.live_published_frame_id AS frame_id,
                            ep.live_published_sn AS sn
                     FROM event_points ep
                     INNER JOIN events e
                       ON e.id = ep.event_id AND e.room_id = ep.room_id
                     WHERE ep.room_id = r.room_id
                       AND ep.live_published_frame_id IS NOT NULL
                       AND ep.live_published_sn <= $2
                       AND NOT e.is_outlier
                       AND NOT e.soft_failed
                       AND NOT e.is_rejected
                       AND e.stream_ordering >= 0
                     ORDER BY ep.live_published_sn DESC
                     LIMIT 1
                 )
                 LIMIT 1
             ) AS p",
        )
        .bind::<Array<Text>, _>(&unique)
        .bind::<BigInt, _>(until)
        .load::<Row>(&mut data::db())
        .await?;
        for row in rows {
            frames.insert(
                row.room_id,
                RoomPublication {
                    frame_id: row.frame_id,
                    sn: row.sn,
                },
            );
        }
    }
    Ok(frames)
}

/// These readers, like the room payload readers, include updates published
/// after the captured timeline window. Errors must prevent acknowledging it.
async fn changed_auxiliary_rooms(
    user_id: &UserId,
    rooms: &[OwnedRoomId],
    filter: &RoomDataFilter,
    since: Seqnum,
) -> AppResult<HashSet<OwnedRoomId>> {
    use diesel::prelude::*;
    use horme::RunQueryDsl;

    use crate::data::schema::{event_receipts, room_typings, user_datas};
    let mut changed = HashSet::new();
    for chunk in rooms.chunks(256) {
        if !room_section_is_empty(&filter.ephemeral) {
            changed.extend(
                event_receipts::table
                    .filter(event_receipts::room_id.eq_any(chunk))
                    .filter(event_receipts::sn.ge(since))
                    .filter(event_receipts::ty.ne("m.read.private"))
                    .select(event_receipts::room_id)
                    .distinct()
                    .load::<OwnedRoomId>(&mut data::db())
                    .await?,
            );
            changed.extend(
                room_typings::table
                    .filter(room_typings::room_id.eq_any(chunk))
                    .filter(room_typings::occur_sn.ge(since))
                    .select(room_typings::room_id)
                    .distinct()
                    .load::<OwnedRoomId>(&mut data::db())
                    .await?,
            );
        }
        if !room_section_is_empty(&filter.account_data) {
            changed.extend(
                user_datas::table
                    .filter(user_datas::user_id.eq(user_id))
                    .filter(user_datas::room_id.eq_any(chunk))
                    .filter(user_datas::occur_sn.ge(since))
                    .select(user_datas::room_id)
                    .distinct()
                    .load::<Option<OwnedRoomId>>(&mut data::db())
                    .await?
                    .into_iter()
                    .flatten(),
            );
        }
    }
    Ok(changed)
}

fn includes_global_event(
    filter: &NonRoomDataFilter,
    event_type: &str,
    sender: Option<&UserId>,
) -> bool {
    let matches_type = |pattern: &String| event_type_matches(pattern, event_type);
    let matches_sender = |user: &OwnedUserId| sender.is_some_and(|sender| user == sender);
    !filter.not_types.iter().any(matches_type)
        && filter
            .types
            .as_ref()
            .is_none_or(|types| types.iter().any(matches_type))
        && !filter.not_senders.iter().any(matches_sender)
        && filter
            .senders
            .as_ref()
            .is_none_or(|senders| senders.iter().any(matches_sender))
}

fn includes_room_section_event(
    filter: &RoomEventFilter,
    room_id: &RoomId,
    event: &serde_json::Value,
) -> bool {
    let ty = event["type"].as_str().unwrap_or_default();
    let sender = event["sender"].as_str();
    let matches_sender = |user: &OwnedUserId| sender == Some(user.as_str());
    !filter.not_rooms.iter().any(|room| room == room_id)
        && filter
            .rooms
            .as_ref()
            .is_none_or(|rooms| rooms.iter().any(|room| room == room_id))
        && !filter
            .not_types
            .iter()
            .any(|pattern| event_type_matches(pattern, ty))
        && filter
            .types
            .as_ref()
            .is_none_or(|types| types.iter().any(|pattern| event_type_matches(pattern, ty)))
        && !filter.not_senders.iter().any(matches_sender)
        && filter
            .senders
            .as_ref()
            .is_none_or(|senders| senders.iter().any(matches_sender))
        && filter.url_filter.as_ref().is_none_or(|url_filter| {
            matches!(
                url_filter,
                crate::core::client::filter::UrlFilter::EventsWithUrl
            ) == event["content"]
                .as_object()
                .is_some_and(|content| content.contains_key("url"))
        })
}

fn parse_sync_position(input: &str) -> AppResult<BatchToken> {
    // History cursors have different bounds, and their signed ordering must
    // never reach event_sn(), which takes an absolute value for history reads.
    match input.parse::<BatchToken>()? {
        BatchToken::Live { stream_ordering } | BatchToken::Publication { stream_ordering }
            if stream_ordering >= 0 =>
        {
            Ok(BatchToken::new_publication(stream_ordering))
        }
        _ => Err(MatrixError::invalid_param("not a nonnegative sync position").into()),
    }
}

fn sync_window_end(curr_sn: Seqnum) -> AppResult<Seqnum> {
    curr_sn
        .checked_add(1)
        .ok_or_else(|| AppError::internal("Sync stream position is exhausted"))
}

#[tracing::instrument(skip_all)]
pub async fn sync_events(
    sender_id: &UserId,
    device_id: &DeviceId,
    args: &SyncEventsReqArgs,
) -> AppResult<SyncEventsResBody> {
    crate::user::get_push_rules(sender_id).await?;
    let curr_sn = crate::event::sticky::curr_sn_after_sync_writes(sender_id, device_id).await?;
    crate::seqnum_reach(curr_sn).await;
    let max_since_sn = sync_window_end(curr_sn)?;
    let since_tk = if let Some(since_str) = args.since.as_ref() {
        let since_tk = parse_sync_position(since_str)?;
        // An issued next token is C + 1 even while the event stream is idle.
        // Accept its ACK with every feature set. A cursor beyond that bound
        // cannot acknowledge unseen events, including during a full-state sync.
        if since_tk.stream_ordering() > max_since_sn {
            let mut response = SyncEventsResBody::new(since_str.to_owned());
            // Key uploads and claims need not allocate a stream position. Even
            // an idle incremental sync must report their current usage state.
            response.device_one_time_keys_count =
                data::user::count_one_time_keys(sender_id, device_id).await?;
            response.device_unused_fallback_key_types =
                Some(data::user::key::unused_fallback_key_types(sender_id, device_id).await?);
            return Ok(response);
        }
        Some(since_tk)
    } else {
        None
    };
    // Snapshot fencing above ensures all earlier inbox allocations have committed.
    // Limit the entire response window, not just the returned vector: a high-water
    // token past omitted messages would delete them on the next sync ACK.
    let curr_sn = data::user::device::sync_to_device_until(
        sender_id,
        device_id,
        since_tk.unwrap_or(BatchToken::LIVE_MIN).event_sn(),
        curr_sn,
        100,
        512 * 1024,
    )
    .await?;
    let (_, invite_batch, _, cursors) = args
        .since
        .as_deref()
        .map(crate::event::sync_token_parts)
        .transpose()?
        .unwrap_or_default();
    let since_sn = since_tk.unwrap_or(BatchToken::LIVE_MIN).event_sn();
    if cursors.account.is_some_and(|sn| sn > since_sn) {
        return Err(
            MatrixError::invalid_param("Account data position exceeds sync position").into(),
        );
    }
    if cursors.presence.is_some_and(|sn| sn > since_sn) {
        return Err(MatrixError::invalid_param("Presence position exceeds sync position").into());
    }
    crate::membership::acknowledge_invite_delivery(sender_id, device_id, invite_batch).await?;
    // Capture invitations before constructing any stream-bounded response data.
    // Current invitation eligibility must not advance the original stream window.
    let mut invite_snapshot = crate::membership::invited_rooms_for_sync(
        sender_id,
        since_tk.unwrap_or(BatchToken::LIVE_MIN).stream_ordering(),
        device_id,
        curr_sn,
    )
    .await?;
    let curr_sn = invite_snapshot.until_sn;
    let next_batch = BatchToken::new_publication(sync_window_end(curr_sn)?);

    // Load filter
    let filter = match &args.filter {
        None => FilterDefinition::default(),
        Some(Filter::FilterDefinition(filter)) => filter.to_owned(),
        Some(Filter::FilterId(filter_id)) => {
            let filter_id: i64 = filter_id
                .parse()
                .map_err(|_| MatrixError::invalid_param("Invalid filter ID"))?;
            data::user::get_filter(sender_id, filter_id).await?
        }
    };
    let _lazy_load_enabled = filter.room.state.lazy_load_options.is_enabled()
        || filter.room.timeline.lazy_load_options.is_enabled();

    let full_state = args.full_state;

    let mut joined_rooms = BTreeMap::new();
    // Users that have joined any encrypted rooms the sender was in
    let mut joined_users = HashSet::new();
    // Users that have left any encrypted rooms the sender was in
    let mut left_users = HashSet::new();

    let all_joined_rooms = data::user::joined_rooms(sender_id).await?;
    let frames = captured_sync_frames(&all_joined_rooms, curr_sn).await?;
    let previous_frames = if let Some(since) = since_tk {
        captured_sync_frames(&all_joined_rooms, since.event_sn().saturating_sub(1)).await?
    } else {
        frames.clone()
    };
    let incremental = !full_state && since_tk.is_some_and(|since| since.event_sn() > 0);
    let visible_rooms = all_joined_rooms
        .iter()
        .filter(|room| includes_room(&filter.room, room) && frames.contains_key(*room))
        .cloned()
        .collect::<Vec<_>>();
    let notification_cursors = if incremental {
        Some(room::user::last_read_notifications(sender_id, &visible_rooms).await?)
    } else {
        None
    };
    let can_skip = incremental;
    let auxiliary_rooms = if can_skip {
        changed_auxiliary_rooms(
            sender_id,
            &visible_rooms,
            &filter.room,
            since_tk.expect("incremental token").event_sn(),
        )
        .await?
    } else {
        HashSet::new()
    };
    let sticky_rooms = if can_skip {
        crate::event::sticky::changed_rooms(
            &visible_rooms,
            since_tk.expect("incremental token").event_sn(),
            next_batch.event_sn(),
            UnixMillis::now(),
        )
        .await?
    } else {
        HashSet::new()
    };
    for room_id in &all_joined_rooms {
        let publication = frames.get(room_id);
        let frame = publication.map(|p| p.frame_id);
        let previous = previous_frames.get(room_id).map(|p| p.frame_id);
        let last_read = notification_cursors
            .as_ref()
            .map(|cursors| cursors.get(room_id).copied().unwrap_or_default());
        let deliver = includes_room(&filter.room, room_id);
        if incremental
            && frame.is_some()
            && frame == previous
            && (!deliver
                || (can_skip
                    // Even an empty type filter can emit publication-gap metadata.
                    && publication.is_some_and(|p| p.sn < since_tk.expect("incremental token").event_sn())
                    && !auxiliary_rooms.contains(room_id)
                    && last_read.is_some_and(|read| {
                        read < since_tk.expect("incremental token").event_sn()
                    })
                    && !sticky_rooms.contains(room_id)))
        {
            // Membership/device/presence deltas are unchanged at these frames.
            // Room payload streams were checked in batches. Publication frames
            // also preserve membership changes even for excluded room IDs.
            if deliver {
                room::lazy_loading::lazy_load_confirm_delivery(
                    sender_id,
                    device_id,
                    room_id,
                    since_tk.expect("incremental token").event_sn(),
                )?;
            }
            continue;
        }
        let (joined_room, _) = load_joined_room_with_frames(
            sender_id,
            device_id,
            room_id,
            false,
            since_tk,
            Some(BatchToken::new_live(curr_sn)),
            next_batch,
            full_state,
            &filter,
            args.use_state_after,
            &mut joined_users,
            &mut left_users,
            Some(CapturedRoom {
                current: frame,
                previous,
                last_read,
            }),
        )
        // Do not acknowledge a window that a joined room failed to load.
        .await?;
        if includes_room(&filter.room, room_id) && (since_tk.is_none() || !joined_room.is_empty()) {
            joined_rooms.insert(room_id.to_owned(), joined_room);
        }
    }

    // MSC2753: rooms this user is peeking (not a member of). They use the same
    // shape as joined rooms. Skip any the user is actually joined to to avoid
    // duplicate delivery.
    //
    // Presence accumulators are separate and discarded: peeking a world-readable
    // room must not disclose activity for users without joined sharing. Device
    // lists are computed independently from proven joined publication frames.
    let mut peeked_rooms = BTreeMap::new();
    let mut peek_joined_users = HashSet::new();
    let mut peek_left_users = HashSet::new();
    for room_id in data::room::peek::user_peeked_rooms(sender_id, device_id).await? {
        if all_joined_rooms.contains(&room_id) {
            continue;
        }
        // Re-check peekability every sync: if the room is no longer
        // world-readable, peek access is revoked. Drop the peek so it stops
        // appearing in sync (and the maintenance task tears down any federation
        // subscription once no device peeks it), rather than leaking subsequent
        // private state to a non-member.
        if !room::is_world_readable(&room_id).await {
            let _ = data::room::peek::remove_user_peek(sender_id, device_id, &room_id).await;
            continue;
        }
        if !includes_room(&filter.room, &room_id) {
            continue;
        }
        let loaded = load_joined_room(
            sender_id,
            device_id,
            &room_id,
            true,
            since_tk,
            Some(BatchToken::new_live(curr_sn)),
            next_batch,
            full_state,
            &filter,
            args.use_state_after,
            &mut peek_joined_users,
            &mut peek_left_users,
        )
        .await;
        let (mut peeked_room, _) = match loaded {
            Ok(room) => room,
            Err(error) if error.is_sticky_sync() => return Err(error),
            Err(error) => {
                warn!(%room_id, error = ?error, "failed to load peeked room for sync");
                continue;
            }
        };
        // Strip joined-only ephemeral (read receipts, typing) and the
        // user's own room account data: a peeker is not a member and
        // shouldn't receive that activity for a room they only preview.
        peeked_room.ephemeral = Default::default();
        peeked_room.account_data = Default::default();
        if since_tk.is_none() || !peeked_room.is_empty() {
            peeked_rooms.insert(room_id, peeked_room);
        }
    }
    // Peek presence accumulators go out of scope unused; peeking does not
    // contribute activity to the real sync sets.

    let mut left_rooms = BTreeMap::new();
    for room_id in published_departures(sender_id, since_tk, curr_sn, &filter.room).await? {
        if !includes_room(&filter.room, &room_id) {
            continue;
        }
        let left_room = load_left_room(
            sender_id, device_id, &room_id, since_tk, next_batch, &filter,
        )
        .await?;
        left_rooms.insert(room_id, left_room);
    }

    let invited_rooms: BTreeMap<_, _> = std::mem::take(&mut invite_snapshot.rooms)
        .into_iter()
        .filter(|(room_id, _)| includes_room(&filter.room, room_id))
        .map(|(room_id, invite_state_events)| {
            (
                room_id,
                InvitedRoom::new(InviteState::new(invite_state_events)),
            )
        })
        .collect();

    let mut knocked_rooms: BTreeMap<_, _> = BTreeMap::default();
    for (room_id, knock_state) in data::user::knocked_rooms(sender_id, 0).await?.into_iter() {
        if !includes_room(&filter.room, &room_id) {
            continue;
        }
        let knock_sn = room::user::knock_sn(sender_id, &room_id).await.ok();

        // Knocked before last sync
        if since_tk.map(|t| t.event_sn()) > knock_sn {
            continue;
        }

        let knocked_room = KnockedRoom {
            knock_state: KnockState {
                events: knock_state,
            },
        };

        knocked_rooms.insert(room_id, knocked_room);
    }

    let mut presence = Presence { events: Vec::new() };
    let mut pending_presence = None;
    if config::get().presence.allow_local {
        // New members need a snapshot even if presence sharing restamped
        // their row after the room publication boundary.
        let include_self = joined_users.contains(sender_id);
        let joined = joined_users.into_iter().collect::<Vec<_>>();
        let updates =
            data::user::sync_presence_rows(cursors.presence.unwrap_or(since_sn), curr_sn, &joined)
                .await?;
        for row in updates {
            let user = &row.user_id;
            if (!include_self && user == sender_id)
                || !includes_global_event(&filter.presence, "m.presence", Some(user))
                || !presence_visible_to(user, sender_id).await?
            {
                continue;
            }
            if presence.events.len() >= filter.presence.limit.unwrap_or(usize::MAX) {
                // Later snapshots are already reachable via the main cursor.
                pending_presence = (row.occur_sn <= curr_sn).then_some(row.occur_sn);
                break;
            }
            let event = row.to_presence_event(user).await?;
            presence
                .events
                .push(RawJson::new(&event).expect("PresenceEvent always serializes successfully"));
        }
    }

    // Remove all to-device events the device received *last time*
    data::user::device::remove_to_device_events(
        sender_id,
        device_id,
        since_tk.unwrap_or(BatchToken::LIVE_MIN).event_sn() - 1,
    )
    .await?;

    // Page only this stream. Rewinding the main cursor would replay room
    // events and interfere with device/invitation acknowledgements.
    let mut account_events = data::user::data_changes_map(
        None,
        sender_id,
        cursors.account.unwrap_or(since_sn),
        Some(curr_sn),
        |sn, event| (sn, event),
    )
    .await?
    .into_iter()
    .filter_map(|(sn, event)| {
        let event = extract_variant!(event, AnyRawAccountDataEvent::Global)?;
        (filter.account_data.is_empty()
            || event
                .get_field::<String>("type")
                .ok()
                .flatten()
                .is_some_and(|ty| includes_global_event(&filter.account_data, &ty, None)))
        .then_some((sn, event))
    });
    let account_data = GlobalAccountData {
        events: account_events
            .by_ref()
            .take(filter.account_data.limit.unwrap_or(usize::MAX))
            .map(|(_, event)| event)
            .collect(),
    };
    let pending_account = account_events.next().map(|(sn, _)| sn);

    let rooms = Rooms {
        leave: left_rooms,
        join: joined_rooms,
        invite: invited_rooms,
        knock: knocked_rooms,
        peek: peeked_rooms,
    };
    let device_lists = crate::user::device_lists::changes(
        sender_id,
        since_tk.unwrap_or(BatchToken::LIVE_MIN).event_sn(),
        next_batch.event_sn(),
    )
    .await?;

    let to_device = ToDevice {
        events: data::user::device::get_to_device_events(
            sender_id,
            device_id,
            since_tk.map(|s| s.event_sn()),
            Some(next_batch.event_sn()),
        )
        .await?,
    };

    let mut res_body = SyncEventsResBody {
        next_batch: next_batch.to_string(),
        rooms,
        presence,
        account_data,
        device_lists,
        device_one_time_keys_count: data::user::count_one_time_keys(sender_id, device_id).await?,
        to_device,
        device_unused_fallback_key_types: Some(
            data::user::key::unused_fallback_key_types(sender_id, device_id).await?,
        ),
    };
    let delivery = invite_snapshot
        .record_returned(
            &res_body
                .rooms
                .invite
                .keys()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>(),
        )
        .await?;
    if let Some(sn) = pending_presence {
        res_body.next_batch.push_str(&format!("_r{sn}"));
    }
    if let Some(sn) = pending_account {
        res_body.next_batch.push_str(&format!("_a{sn}"));
    }
    if let Some(delivery) = delivery {
        res_body.next_batch.push_str(&format!("_i{delivery}"));
    }
    Ok(res_body)
}

#[tracing::instrument(skip_all)]
async fn load_joined_room(
    sender_id: &UserId,
    device_id: &DeviceId,
    room_id: &RoomId,
    is_peeking: bool,
    since_tk: Option<BatchToken>,
    until_tk: Option<BatchToken>,
    next_batch: BatchToken,
    full_state: bool,
    filter: &FilterDefinition,
    _use_state_after: bool, // TODO
    joined_users: &mut HashSet<OwnedUserId>,
    left_users: &mut HashSet<OwnedUserId>,
) -> AppResult<(JoinedRoom, Option<BatchToken>)> {
    load_joined_room_with_frames(
        sender_id,
        device_id,
        room_id,
        is_peeking,
        since_tk,
        until_tk,
        next_batch,
        full_state,
        filter,
        _use_state_after,
        joined_users,
        left_users,
        None,
    )
    .await
}

#[derive(Clone, Copy)]
struct CapturedRoom {
    current: Option<i64>,
    previous: Option<i64>,
    last_read: Option<Seqnum>,
}

/// State::Before ends just before the first returned publication. Use
/// resolved live state, which can differ from the event's own DAG branch.
async fn timeline_start_frame(
    room_id: &RoomId,
    timeline: &TimelineData,
    current_frame_id: i64,
    initial: bool,
) -> AppResult<Option<i64>> {
    let Some((_, first)) = timeline.events.first() else {
        return Ok(Some(current_frame_id));
    };
    if let Some(position) = timeline::publication::position(room_id, first.event_sn).await? {
        // Preserve the existing initial-sync creation/name baseline.
        let until = if initial
            && matches!(
                first.event_ty,
                TimelineEventType::RoomCreate | TimelineEventType::RoomName
            ) {
            position
        } else {
            position.saturating_sub(1)
        };
        Ok(captured_sync_frames(&[room_id.to_owned()], until)
            .await?
            .remove(room_id)
            .map(|publication| publication.frame_id))
    } else {
        // Historical backfill has no live publication position.
        match state::get_pdu_before_frame_id(&first.event_id).await {
            Ok(frame) => Ok(Some(frame)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error),
        }
    }
}

async fn load_joined_room_with_frames(
    sender_id: &UserId,
    device_id: &DeviceId,
    room_id: &RoomId,
    is_peeking: bool,
    since_tk: Option<BatchToken>,
    until_tk: Option<BatchToken>,
    next_batch: BatchToken,
    full_state: bool,
    filter: &FilterDefinition,
    _use_state_after: bool,
    joined_users: &mut HashSet<OwnedUserId>,
    left_users: &mut HashSet<OwnedUserId>,
    frames: Option<CapturedRoom>,
) -> AppResult<(JoinedRoom, Option<BatchToken>)> {
    #[cfg(test)]
    if joined_room_failure_tests::FAIL_ROOM
        .lock()
        .unwrap()
        .as_deref()
        == Some(room_id)
    {
        return Err(AppError::internal("injected joined room database failure"));
    }
    let until_sn = until_tk
        .map(|token| token.event_sn())
        .unwrap_or_else(|| next_batch.event_sn().saturating_sub(1));
    if !full_state && since_tk.map(|s| s.event_sn()) > Some(until_sn) {
        return Ok((JoinedRoom::default(), None));
    }
    let deliver_room = includes_room(&filter.room, room_id);
    let lazy_load_enabled = filter.room.state.lazy_load_options.is_enabled()
        || filter.room.timeline.lazy_load_options.is_enabled();

    let lazy_load_send_redundant = match filter.room.state.lazy_load_options {
        LazyLoadOptions::Enabled {
            include_redundant_members: redundant,
        } => redundant,
        _ => false,
    };

    // Another worker may already have appended state past this captured sync
    // window. Resolve the delta against the frame this response can include.
    let current_frame_id = if let Some(CapturedRoom { current: frame, .. }) = frames {
        let Some(frame) = frame else {
            return Ok((JoinedRoom::default(), None));
        };
        frame
    } else {
        match captured_sync_frame(room_id, until_sn).await {
            Ok(frame) => frame,
            Err(error) if error.is_not_found() => return Ok((JoinedRoom::default(), None)),
            Err(error) => return Err(error),
        }
    };
    // V3 next_batch is the first unseen position, and timeline reads include
    // `since`. Its previous state must therefore be strictly before that point.
    let since_frame_id = if let Some(CapturedRoom { previous, .. }) = frames {
        previous
    } else if let Some(since_tk) = since_tk {
        match captured_sync_frame(room_id, since_tk.event_sn().saturating_sub(1)).await {
            Ok(frame) => Some(frame),
            Err(error) if error.is_not_found() => None,
            Err(error) => return Err(error),
        }
    } else {
        Some(current_frame_id)
    };

    if !deliver_room {
        // Filtered rooms still contribute independent presence/device membership
        // changes, but must not fetch timelines, backfill, receipts or account data.
        let current_join = joined_period_at(current_frame_id, sender_id).await?;
        let previous_join = if let Some(frame) = since_frame_id {
            joined_period_at(frame, sender_id).await?
        } else {
            None
        };
        if since_tk.is_none() || current_join != previous_join {
            joined_users.extend(joined_users_at_frame(current_frame_id).await?);
        } else if let Some(previous) = since_frame_id
            && previous != current_frame_id
        {
            collect_window_membership(
                previous,
                current_frame_id,
                sender_id,
                joined_users,
                left_users,
            )
            .await?;
        }
        return Ok((JoinedRoom::default(), None));
    }

    let mut timeline = load_timeline(
        sender_id,
        room_id,
        since_tk,
        Some(next_batch),
        Some(&filter.room.timeline),
    )
    .await
    .inspect_err(|error| warn!(stage="captured_timeline", %room_id, %error, "failed to load captured room sync data"))?;

    let initial_sync = since_tk.is_none();
    let join_sn = joined_period_at(current_frame_id, sender_id)
        .await
        .inspect_err(|error| warn!(stage="joined_period_current", %room_id, %error, "failed to load captured room sync data"))?
        .unwrap_or_default();
    let previous_join = if let Some(frame) = since_frame_id {
        joined_period_at(frame, sender_id).await
            .inspect_err(|error| warn!(stage="joined_period_previous", %room_id, %error, "failed to load captured room sync data"))?
    } else {
        None
    };
    let joined_since_incremental = !initial_sync && join_sn != 0 && Some(join_sn) != previous_join;
    let should_fill_join_history = joined_since_incremental
        || (since_tk.is_none() && timeline_contains_own_join(&timeline, sender_id));
    if should_fill_join_history {
        let limit = filter.room.timeline.limit.unwrap_or(10);
        match crate::room::timeline::backfill_if_required(
            room_id,
            &BatchToken::new_live(join_sn),
            &timeline.events,
            limit,
        )
        .await
        {
            Ok(filled_events) if !filled_events.is_empty() => {
                timeline = load_timeline_with_backfilled_history(
                    sender_id,
                    room_id,
                    // Keep every live event in this captured response window,
                    // including profile updates committed after the join.
                    next_batch,
                    Some(&filter.room.timeline),
                )
                .await?;
            }
            Ok(_) => {}
            Err(e) => {
                warn!(room_id = %room_id, error = ?e, "failed to backfill newly joined room timeline");
            }
        }
    }

    // MSC4354: sticky events must reach the client even when the room's timeline was
    // truncated to `timeline_limit`, so they get their own section. Delivery is
    // stream-like -- a client sees each sticky event once -- except that a user who has
    // just joined, or is syncing for the first time, gets every unexpired sticky event in
    // the room.
    let (sticky, sticky_ttls) = load_sticky(
        sender_id,
        device_id,
        room_id,
        crate::event::sticky::delivery_since(
            since_tk.map(|since_tk| since_tk.event_sn()),
            joined_since_incremental,
        ),
        next_batch.event_sn(),
        &timeline,
        is_peeking,
    )
    // Deliberately not swallowed: returning a successful sync with an advanced token would
    // move the client past sticky events it never received, and nothing would ever send
    // them again. Failing here makes the client retry from the same token.
    .await
    .map_err(AppError::sticky_sync)?;

    let since_tk = if let Some(since_tk) = since_tk {
        since_tk
    } else {
        BatchToken::new_live(join_sn)
    };

    let send_notification_counts = initial_sync
        || full_state
        || !timeline.events.is_empty()
        || if let Some(read) = frames.and_then(|frame| frame.last_read) {
            read >= since_tk.event_sn()
        } else {
            room::user::last_read_notification(sender_id, room_id).await? >= since_tk.event_sn()
        };
    let mut timeline_users = HashSet::new();
    let mut timeline_pdu_ids = HashSet::new();
    for (_, event) in &timeline.events {
        timeline_users.insert(event.sender.as_str().to_owned());
        timeline_pdu_ids.insert(event.event_id.clone());
    }
    room::lazy_loading::lazy_load_confirm_delivery(
        sender_id,
        device_id,
        room_id,
        since_tk.event_sn(),
    )?;
    let (heroes, joined_member_count, invited_member_count, joined_since_last_sync, state_events) =
        if !full_state
            && !initial_sync
            && !joined_since_incremental
            && timeline.events.is_empty()
            && (since_frame_id == Some(current_frame_id) || since_frame_id.is_none())
        {
            // No state changes
            (Vec::new(), None, None, false, Vec::new())
        } else {
            // Calculates joined_member_count, invited_member_count and heroes
            let calculate_counts = || async {
                let joined_member_count = room::joined_member_count(room_id).await.unwrap_or(0);
                let invited_member_count = room::invited_member_count(room_id).await.unwrap_or(0);

                let heroes = if joined_member_count + invited_member_count <= 5 {
                    load_room_heroes(sender_id, room_id).await?
                } else {
                    Vec::new()
                };
                Ok::<_, AppError>((
                    Some(joined_member_count),
                    Some(invited_member_count),
                    heroes,
                ))
            };

            let joined_since_last_sync = joined_since_incremental;
            let response_frame = timeline_start_frame(
                room_id,
                &timeline,
                current_frame_id,
                initial_sync || joined_since_last_sync,
            )
            .await?;
            if initial_sync
                || (full_state && since_frame_id.is_none())
                || since_tk.event_sn() == 0
                || joined_since_last_sync
            {
                // Probably since = 0, we will do an initial sync
                let (joined_member_count, invited_member_count, heroes) =
                    calculate_counts().await?;
                let mut response_ids = match response_frame {
                    Some(frame) => state::get_full_state_ids(frame).await?,
                    None => IndexMap::new(),
                };
                if response_frame != Some(current_frame_id) {
                    let current = state::get_full_state_ids(current_frame_id).await?;
                    joined_users.extend(joined_users_from_state(&current).await?);
                    // Keep the before-state where the timeline supplies the final
                    // event. Otherwise the client cannot replay the missing change.
                    response_ids.extend(
                        current
                            .into_iter()
                            .filter(|(_, id)| !timeline_pdu_ids.contains(id)),
                    );
                }
                let field_ids = response_ids.keys().copied().collect::<Vec<_>>();
                let state_fields = state::get_fields(&field_ids).await?;
                if response_frame == Some(current_frame_id) {
                    joined_users.extend(
                        joined_users_from_state_with_fields(&response_ids, Some(&state_fields))
                            .await?,
                    );
                }
                let mut state_events = Vec::new();
                let mut lazy_loaded = HashSet::new();

                if filter.room.state.limit != Some(0) {
                    let mut candidates = Vec::new();
                    for (state_key_id, event_id) in &response_ids {
                        let DbRoomStateField {
                            event_ty,
                            state_key,
                            ..
                        } = state_fields
                            .get(state_key_id)
                            .ok_or(diesel::result::Error::NotFound)?;

                        // Retain the creation baseline and the room name even
                        // when they also appear at the start of the timeline.
                        if timeline_pdu_ids.contains(event_id)
                            && !matches!(
                                event_ty,
                                StateEventType::RoomName | StateEventType::RoomCreate
                            )
                        {
                            continue;
                        }
                        if *event_ty != StateEventType::RoomMember
                            || !lazy_load_enabled
                            || full_state
                            || timeline_users.contains(state_key)
                            // TODO: Delete the following line when this is resolved: https://github.com/vector-im/element-web/issues/22565
                            || sender_id.as_str() == state_key.as_str()
                        {
                            candidates.push((event_ty, state_key.as_str(), event_id));
                        }
                    }

                    let batch_size = filter
                        .room
                        .state
                        .limit
                        .map_or(256, |state_limit| state_limit.clamp(1, 256));
                    for chunk in candidates.chunks(batch_size) {
                        if let Some(state_limit) = filter.room.state.limit
                            && state_events.len() >= state_limit
                        {
                            break;
                        }
                        let mut unique_ids = Vec::with_capacity(chunk.len());
                        let mut seen_ids = HashSet::with_capacity(chunk.len());
                        for &(_, _, event_id) in chunk {
                            if seen_ids.insert(event_id.clone()) {
                                unique_ids.push(event_id.clone());
                            }
                        }
                        let loaded_pdus: HashMap<OwnedEventId, SnPduEvent> =
                            timeline::get_pdus(&unique_ids)
                                .await?
                                .into_iter()
                                .map(|pdu| (pdu.event_id.clone(), pdu))
                                .collect();

                        for &(event_ty, state_key, event_id) in chunk {
                            if let Some(state_limit) = filter.room.state.limit
                                && state_events.len() >= state_limit
                            {
                                break;
                            }
                            let Some(pdu) = loaded_pdus.get(event_id) else {
                                if *event_ty != StateEventType::RoomMember {
                                    warn!(
                                        "pdu in state not found: {} event_type: {}",
                                        event_id, event_ty
                                    );
                                } else {
                                    warn!(
                                        "pdu in state not found: {} state_key: {}",
                                        event_id, state_key
                                    );
                                }
                                continue;
                            };
                            if *event_ty == StateEventType::RoomMember
                                && let Ok(uid) = UserId::parse(state_key)
                            {
                                // This check is in case a bad user ID made it into the database
                                lazy_loaded.insert(uid);
                            }
                            if pdu.can_pass_filter(&filter.room.state) {
                                state_events.push(pdu.clone());
                            }
                        }
                    }
                }

                if deliver_room {
                    // The response contains the room's initial member state.
                    room::lazy_loading::lazy_load_reset(sender_id, device_id, room_id).await?;
                    room::lazy_loading::lazy_load_mark_sent(
                        sender_id,
                        device_id,
                        room_id,
                        lazy_loaded,
                        next_batch.event_sn(),
                    )
                    .await;
                }

                (
                    heroes,
                    joined_member_count,
                    invited_member_count,
                    true,
                    state_events,
                )
            } else if let Some(since_frame_id) = since_frame_id {
                // Incremental /sync
                let mut state_events = Vec::new();
                let mut lazy_loaded = HashSet::new();

                let send_member_count = since_frame_id != current_frame_id
                    && collect_window_membership(
                        since_frame_id,
                        current_frame_id,
                        sender_id,
                        joined_users,
                        left_users,
                    )
                    .await?;
                if let Some(frame) = response_frame
                    && (full_state || since_frame_id != frame || frame != current_frame_id)
                {
                    let before_layers = state::load_frame_info_arc(frame).await?;
                    let before = &before_layers
                        .last()
                        .expect("there is always one layer")
                        .full_state;
                    let since_layers = state::load_frame_info_arc(since_frame_id).await?;
                    let since = &since_layers
                        .last()
                        .expect("there is always one layer")
                        .full_state;
                    let entries = if full_state {
                        either::Either::Left(before.iter())
                    } else {
                        either::Either::Right(before.difference(since))
                    };

                    // A timeline filter can hide a later state change even
                    // when it admits the message preceding it. Prefer the
                    // final value for such keys; keep the actual before-state
                    // for keys the client can advance by replaying the timeline.
                    let mut omitted = BTreeMap::new();
                    if frame != current_frame_id {
                        let layers = state::load_frame_info_arc(current_frame_id).await?;
                        let current = &layers.last().expect("there is always one layer").full_state;
                        for event in current.difference(before) {
                            if !timeline.events.contains_key(&event.event_sn()) {
                                omitted.insert(event.field_id(), *event);
                            }
                        }
                    }
                    let entries = entries
                        .filter(|event| !omitted.contains_key(&event.field_id()))
                        .chain(omitted.values());
                    for compressed in entries {
                        if let Some(state_limit) = filter.room.state.limit
                            && state_events.len() >= state_limit
                        {
                            break;
                        }
                        let (_, id) = compressed.split().await?;
                        let pdu = match timeline::get_pdu(&id).await {
                            Ok(pdu) => pdu,
                            Err(_) => {
                                warn!("pdu in state not found: {}", id);
                                continue;
                            }
                        };
                        if pdu.event_ty == TimelineEventType::RoomMember {
                            match UserId::parse(
                                pdu.state_key
                                    .as_ref()
                                    .expect("state event has state key")
                                    .clone(),
                            ) {
                                Ok(state_key_user_id) => {
                                    lazy_loaded.insert(state_key_user_id);
                                }
                                Err(e) => error!("invalid state key for member event: {}", e),
                            }
                        }
                        if pdu.can_pass_filter(&filter.room.state) {
                            state_events.push(pdu);
                        }
                    }
                }

                if lazy_load_enabled && let Some(frame) = response_frame {
                    for (_, event) in &timeline.events {
                        if let Some(state_limit) = filter.room.state.limit
                            && state_events.len() >= state_limit
                        {
                            break;
                        }
                        if lazy_loaded.contains(&event.sender) {
                            continue;
                        }
                        if !room::lazy_loading::lazy_load_was_sent_before(
                            sender_id,
                            device_id,
                            room_id,
                            &event.sender,
                        )
                        .await?
                            || lazy_load_send_redundant
                        {
                            let member_event = match state::get_state(
                                frame,
                                &StateEventType::RoomMember,
                                event.sender.as_str(),
                            )
                            .await
                            {
                                Ok(member_event) => member_event,
                                Err(error) if error.is_not_found() => continue,
                                Err(error) => return Err(error),
                            };
                            lazy_loaded.insert(event.sender.clone());
                            if member_event.can_pass_filter(&filter.room.state) {
                                state_events.push(member_event);
                            }
                        }
                    }
                }
                if deliver_room {
                    // A join inside the returned timeline is no longer echoed in
                    // before-state. Record the delivered membership by its state
                    // key (not its sender) after computing any lazy pre-state.
                    lazy_loaded.extend(timeline.events.values().filter_map(|event| {
                        if event.event_ty != TimelineEventType::RoomMember {
                            return None;
                        }
                        UserId::parse(event.state_key.as_deref()?).ok()
                    }));
                    room::lazy_loading::lazy_load_mark_sent(
                        sender_id,
                        device_id,
                        room_id,
                        lazy_loaded,
                        next_batch.event_sn(),
                    )
                    .await;
                }

                let send_member_count = send_member_count
                    || state_events
                        .iter()
                        .any(|event| event.event_ty == TimelineEventType::RoomMember);

                let (joined_member_count, invited_member_count, heroes) = if send_member_count {
                    calculate_counts().await?
                } else {
                    (None, None, Vec::new())
                };

                (
                    heroes,
                    joined_member_count,
                    invited_member_count,
                    joined_since_last_sync,
                    state_events,
                )
            } else {
                (Vec::new(), None, None, false, Vec::new())
            }
        };

    let mut limited = timeline.limited || joined_since_last_sync;
    if let Some((_, first_event)) = timeline.events.first()
        && first_event.event_ty == TimelineEventType::RoomCreate
    {
        limited = false;
    }

    let mut edus: Vec<RawJson<AnySyncEphemeralRoomEvent>> = Vec::new();
    if !room_section_is_empty(&filter.room.ephemeral) {
        for (_, content) in
            data::room::receipt::read_receipts(room_id, since_tk.event_sn(), Some(sender_id))
                .await?
        {
            let receipt = SyncReceiptEvent { content };
            edus.push(RawJson::new(&receipt)?.cast());
        }
        if room::typing::last_typing_update(room_id).await? >= since_tk.event_sn() {
            edus.push(
                serde_json::from_str(&serde_json::to_string(
                    &room::typing::all_typings(room_id).await?,
                )?)
                .expect("event is valid, we just created it"),
            );
        }
    }

    edus.retain(|event| {
        serde_json::from_str(event.as_str())
            .is_ok_and(|event| includes_room_section_event(&filter.room.ephemeral, room_id, &event))
    });
    edus.truncate(filter.room.ephemeral.limit.unwrap_or(usize::MAX));

    let account_events = if room_section_is_empty(&filter.room.account_data) {
        Vec::new()
    } else {
        data::user::data_changes(Some(room_id), sender_id, since_tk.event_sn(), None)
            .await?
            .into_iter()
            .filter_map(|e| extract_variant!(e, AnyRawAccountDataEvent::Room))
            .filter(|event| {
                serde_json::from_str(event.as_str()).is_ok_and(|event| {
                    includes_room_section_event(&filter.room.account_data, room_id, &event)
                })
            })
            .take(filter.room.account_data.limit.unwrap_or(usize::MAX))
            .collect()
    };
    let notify_summary =
        if send_notification_counts || filter.room.timeline.unread_thread_notifications {
            room::user::notify_summary(sender_id, room_id).await?
        } else {
            // These counters are omitted from this response. Keep the independent
            // read-progress probe above, but do not load unused per-thread rows.
            room::user::UserNotifySummary::default()
        };
    let mut notification_count = None;
    let mut highlight_count = None;
    let mut unread_count = None;
    if send_notification_counts {
        if filter.room.timeline.unread_thread_notifications {
            notification_count = Some(notify_summary.notification_count);
            highlight_count = Some(notify_summary.highlight_count);
        } else {
            notification_count = Some(notify_summary.all_notification_count());
            highlight_count = Some(notify_summary.all_highlight_count());
        }
        unread_count = Some(notify_summary.all_unread_count())
    }

    let joined_room = JoinedRoom {
        account_data: RoomAccountData {
            events: account_events,
        },
        summary: RoomSummary {
            heroes,
            joined_member_count: joined_member_count.map(|n| (n as u32).into()),
            invited_member_count: invited_member_count.map(|n| (n as u32).into()),
        },
        unread_notifications: UnreadNotificationsCount {
            highlight_count,
            notification_count,
        },
        timeline: Timeline {
            limited,
            prev_batch: timeline.prev_batch.map(|sn| sn.to_string()),
            events: timeline
                .events
                .iter()
                .map(|(event_sn, pdu)| match sticky_ttls.get(event_sn) {
                    // A sticky event that made it into the timeline is not repeated in the
                    // sticky section, so this is the only copy the client gets -- it has to
                    // be the one carrying the remaining stickiness.
                    Some(ttl) => {
                        let mut pdu = pdu.clone();
                        pdu.pdu.unsigned.insert(
                            crate::event::STICKY_TTL_KEY.to_owned(),
                            serde_json::value::to_raw_value(ttl).expect("u64 is valid json"),
                        );
                        pdu.to_sync_room_event_for(sender_id, Some(device_id))
                    }
                    None => pdu.to_sync_room_event_for(sender_id, Some(device_id)),
                })
                .collect(),
        },
        state: State::Before(
            state_events
                .iter()
                .map(|pdu| pdu.to_sync_state_event_for(sender_id, Some(device_id)))
                .collect::<Vec<_>>()
                .into(),
        ),
        ephemeral: Ephemeral { events: edus },
        sticky,
        unread_thread_notifications: if filter.room.timeline.unread_thread_notifications {
            notify_summary
                .threads
                .iter()
                .map(|(thread_id, summary)| {
                    (
                        thread_id.to_owned(),
                        UnreadNotificationsCount {
                            notification_count: Some(summary.notification_count),
                            highlight_count: Some(summary.highlight_count),
                        },
                    )
                })
                .collect()
        } else {
            BTreeMap::new()
        },
        unread_count,
    };
    Ok((joined_room, timeline.next_batch))
}

/// Event identity is assigned before an outlier may reach the live timeline.
/// Capture the immutable after-frame at its actual publication position, so a
/// cached old membership promoted after newer events cannot disappear here.
/// The migration initializes only legacy accepted live rows; outliers never
/// gain a fabricated publication through a fallback to their identity.
pub(crate) async fn captured_sync_frame(room_id: &RoomId, until: Seqnum) -> AppResult<i64> {
    use diesel::prelude::*;
    use horme::RunQueryDsl;

    use crate::data::schema::{event_points, events};

    event_points::table
        .inner_join(
            events::table.on(events::id
                .eq(event_points::event_id)
                .and(events::room_id.eq(event_points::room_id))),
        )
        .filter(event_points::room_id.eq(room_id))
        .filter(event_points::live_published_frame_id.is_not_null())
        .filter(events::is_outlier.eq(false))
        .filter(events::soft_failed.eq(false))
        .filter(events::is_rejected.eq(false))
        .filter(events::stream_ordering.ge(0))
        .filter(event_points::live_published_sn.le(until))
        .select(event_points::live_published_frame_id)
        .order_by(event_points::live_published_sn.desc())
        .first::<Option<i64>>(&mut crate::data::db())
        .await?
        .ok_or_else(|| MatrixError::not_found("captured sync frame is not found").into())
}

/// Current membership rows can already have been overwritten by later joins or
/// leaves. The captured state frame retains both the members present then and
/// the absence of members whose joins fall outside this response window.
pub(crate) async fn joined_users_at_frame(frame_id: i64) -> AppResult<HashSet<OwnedUserId>> {
    joined_users_from_state(&state::get_full_state_ids(frame_id).await?).await
}

async fn joined_users_from_state(
    state_ids: &IndexMap<i64, OwnedEventId>,
) -> AppResult<HashSet<OwnedUserId>> {
    joined_users_from_state_with_fields(state_ids, None).await
}

async fn joined_users_from_state_with_fields(
    state_ids: &IndexMap<i64, OwnedEventId>,
    preloaded_fields: Option<&HashMap<i64, DbRoomStateField>>,
) -> AppResult<HashSet<OwnedUserId>> {
    use diesel::prelude::*;
    use horme::RunQueryDsl;

    use crate::data::schema::room_users;

    if state_ids.is_empty() {
        return Ok(HashSet::new());
    }

    let owned_fields;
    let fields = match preloaded_fields {
        Some(fields) => fields,
        None => {
            let field_ids: Vec<i64> = state_ids.keys().copied().collect();
            owned_fields = state::get_fields(&field_ids).await?;
            &owned_fields
        }
    };

    let mut member_entries: Vec<(&str, &OwnedEventId)> = Vec::new();
    for (field_id, event_id) in state_ids {
        let field = fields
            .get(field_id)
            .ok_or(diesel::result::Error::NotFound)?;
        if field.event_ty == StateEventType::RoomMember {
            member_entries.push((field.state_key.as_str(), event_id));
        }
    }
    if member_entries.is_empty() {
        return Ok(HashSet::new());
    }

    let mut membership_by_event: HashMap<OwnedEventId, String> =
        HashMap::with_capacity(member_entries.len());
    for chunk in member_entries.chunks(512) {
        let chunk_ids: Vec<&EventId> = chunk.iter().map(|&(_, event_id)| &**event_id).collect();
        let rows = room_users::table
            .filter(room_users::event_id.eq_any(chunk_ids))
            .select((room_users::event_id, room_users::membership))
            .load::<(OwnedEventId, String)>(&mut crate::data::db())
            .await?;
        for (event_id, membership) in rows {
            membership_by_event.insert(event_id, membership);
        }
    }

    let mut fallback_entries: Vec<(&str, &OwnedEventId)> = Vec::new();
    let mut users = HashSet::new();
    for &(state_key, event_id) in &member_entries {
        match membership_by_event.get(event_id) {
            Some(membership) => {
                if membership == "join" {
                    let user = UserId::parse(state_key)
                        .map_err(|_| AppError::public("invalid UserId in member pdu"))?;
                    users.insert(user);
                }
            }
            None => {
                fallback_entries.push((state_key, event_id));
            }
        }
    }

    if !fallback_entries.is_empty() {
        for chunk in fallback_entries.chunks(256) {
            let mut unique_ids = Vec::with_capacity(chunk.len());
            let mut seen = HashSet::with_capacity(chunk.len());
            for &(_, event_id) in chunk {
                if seen.insert(event_id.clone()) {
                    unique_ids.push(event_id.clone());
                }
            }
            let loaded_pdus: HashMap<OwnedEventId, SnPduEvent> = timeline::get_pdus(&unique_ids)
                .await?
                .into_iter()
                .map(|pdu| (pdu.event_id.clone(), pdu))
                .collect();
            for &(state_key, event_id) in chunk {
                let pdu = match loaded_pdus.get(event_id) {
                    Some(pdu) => pdu.clone(),
                    None => timeline::get_pdu(event_id).await?,
                };
                if pdu.get_content::<RoomMemberEventContent>()?.membership == MembershipState::Join
                {
                    let user = UserId::parse(state_key)
                        .map_err(|_| AppError::public("invalid UserId in member pdu"))?;
                    users.insert(user);
                }
            }
        }
    }

    Ok(users)
}

async fn joined_period_at(frame_id: i64, user_id: &UserId) -> AppResult<Option<Seqnum>> {
    let member =
        match state::get_state(frame_id, &StateEventType::RoomMember, user_id.as_str()).await {
            Ok(member) => member,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        };
    if member.get_content::<RoomMemberEventContent>()?.membership != MembershipState::Join {
        return Ok(None);
    }
    Ok(Some(
        room::user::join_sn_for_event(user_id, member.event_id.clone(), member.event_sn).await?,
    ))
}

/// Presence/device changes use the entire captured window independently
/// of where the response timeline starts and which room events are filtered.
async fn collect_window_membership(
    previous: i64,
    current_frame_id: i64,
    sender_id: &UserId,
    joined_users: &mut HashSet<OwnedUserId>,
    left_users: &mut HashSet<OwnedUserId>,
) -> AppResult<bool> {
    let mut changed = false;
    let before_layers = state::load_frame_info_arc(previous).await?;
    let before = std::sync::Arc::clone(
        &before_layers
            .last()
            .expect("there is always one layer")
            .full_state,
    );
    let current_layers = state::load_frame_info_arc(current_frame_id).await?;
    let current = std::sync::Arc::clone(
        &current_layers
            .last()
            .expect("there is always one layer")
            .full_state,
    );
    for compressed in current.difference(&before) {
        if state::get_field(compressed.field_id()).await?.event_ty == StateEventType::RoomMember {
            changed = true;
            let (_, event) = compressed.split().await?;
            collect_membership_change(
                &timeline::get_pdu(&event).await?,
                sender_id,
                joined_users,
                left_users,
            )
            .await?;
        }
    }
    Ok(changed)
}

async fn collect_membership_change(
    event: &SnPduEvent,
    sender_id: &UserId,
    joined_users: &mut HashSet<OwnedUserId>,
    left_users: &mut HashSet<OwnedUserId>,
) -> AppResult<()> {
    // The changed state frames already certify the publication window. Its
    // member PDU can have an older cached identity; filtering that identity
    // would lose a genuinely new publication of an old outlier.
    let Some(state_key) = &event.state_key else {
        return Ok(());
    };
    let user_id = UserId::parse(state_key.clone())
        .map_err(|_| AppError::public("invalid UserId in member pdu"))?;
    if user_id == sender_id {
        return Ok(());
    }
    let membership = event
        .get_content::<RoomMemberEventContent>()
        .map_err(|_| AppError::public("invalid pdu in database"))?
        .membership;
    match membership {
        MembershipState::Join => {
            joined_users.insert(user_id);
        }
        MembershipState::Leave => {
            left_users.insert(user_id);
        }
        _ => {}
    }
    Ok(())
}

/// Initial sync only includes departures on request. Incremental departures
/// are membership transitions and must be delivered even with default filters.
/// Select eligible publication identities together, without loading event JSON.
async fn published_departures(
    user: &UserId,
    since: Option<BatchToken>,
    until: Seqnum,
    filter: &RoomDataFilter,
) -> AppResult<Vec<OwnedRoomId>> {
    use diesel::prelude::*;
    use horme::RunQueryDsl;

    use crate::data::schema::{event_points, events, room_users};

    if (since.is_none() && !filter.include_leave)
        || filter.rooms.as_ref().is_some_and(Vec::is_empty)
    {
        return Ok(Vec::new());
    }
    let mut query = room_users::table
        .inner_join(
            event_points::table.on(event_points::event_id
                .eq(room_users::event_id)
                .and(event_points::room_id.eq(room_users::room_id))),
        )
        .inner_join(
            events::table.on(events::id
                .eq(event_points::event_id)
                .and(events::room_id.eq(event_points::room_id))),
        )
        .filter(room_users::user_id.eq(user))
        .filter(room_users::membership.eq_any(["leave", "ban"]))
        .filter(events::is_outlier.eq(false))
        .filter(events::soft_failed.eq(false))
        .filter(events::is_rejected.eq(false))
        .filter(events::stream_ordering.ge(0))
        .filter(event_points::live_published_sn.le(until))
        .select(room_users::room_id)
        .into_boxed();
    if let Some(token) = since {
        query = query.filter(event_points::live_published_sn.ge(token.stream_ordering()));
        if !matches!(token, BatchToken::Publication { .. }) {
            query = query.filter(room_users::event_sn.ge(token.event_sn()));
        }
    } else {
        query = query.filter(room_users::forgotten.eq(false));
    }
    Ok(query.load::<OwnedRoomId>(&mut data::db()).await?)
}

#[tracing::instrument(skip_all)]
async fn load_left_room(
    sender_id: &UserId,
    device_id: &DeviceId,
    room_id: &RoomId,
    since_tk: Option<BatchToken>,
    next_batch: BatchToken,
    filter: &FilterDefinition,
) -> AppResult<LeftRoom> {
    let conf = crate::config::get();
    if !room::room_exists(room_id).await? {
        let event = PduEvent {
            event_id: EventId::new_v1(&conf.server_name),
            sender: sender_id.to_owned(),
            origin_server_ts: UnixMillis::now(),
            event_ty: TimelineEventType::RoomMember,
            content: serde_json::from_str(r#"{"membership":"leave"}"#).expect("this is valid JSON"),
            state_key: Some(sender_id.to_string()),
            unsigned: Default::default(),
            // The following keys are dropped on conversion
            room_id: room_id.to_owned(),
            prev_events: vec![],
            depth: 1,
            auth_events: vec![],
            redacts: None,
            hashes: EventHash {
                sha256: String::new(),
            },
            signatures: None,
            extra_data: Default::default(),
            rejection_reason: None,
            transaction_device: None,
            transaction_endpoint: None,
            thread_participants: Default::default(),
            thread_latest: None,
            redaction_room_version: None,
        };
        return Ok(LeftRoom {
            account_data: RoomAccountData::default(),
            timeline: Timeline {
                limited: false,
                prev_batch: Some(next_batch.to_string()),
                events: Vec::new(),
            },
            state: State::Before(
                vec![event.to_sync_state_event_for(sender_id, Some(device_id))].into(),
            ),
        });
    }

    let curr_frame_id = room::get_frame_id(room_id, None).await?;
    let left_event_id = state::get_state_event_id(
        curr_frame_id,
        &StateEventType::RoomMember,
        sender_id.as_str(),
    )
    .await?;
    let left_frame_id = state::get_pdu_frame_id(&left_event_id).await?;
    let timeline = load_timeline(
        sender_id,
        room_id,
        since_tk,
        None,
        Some(&filter.room.timeline),
    )
    .await?;
    let mut limited = timeline.limited;
    let mut timeline_users = HashSet::new();
    let mut timeline_pdu_ids = HashSet::new();
    for (_, event) in &timeline.events {
        timeline_users.insert(event.sender.as_str().to_owned());
        timeline_pdu_ids.insert(event.event_id.clone());
    }

    let mut state_events = Vec::new();
    let mut left_state_ids = state::get_full_state_ids(left_frame_id).await?;
    let leave_state_key_id =
        state::ensure_field_id(&StateEventType::RoomMember, sender_id.as_str()).await?;
    left_state_ids.insert(leave_state_key_id, left_event_id.clone());

    for (key, event_id) in left_state_ids {
        if let Some(state_limit) = filter.room.state.limit
            && state_events.len() >= state_limit
        {
            break;
        }
        if timeline_pdu_ids.contains(&event_id) {
            continue;
        }
        let DbRoomStateField { state_key, .. } = state::get_field(key).await?;

        if *sender_id == state_key {
            let pdu = timeline::get_pdu(&event_id).await?;

            if pdu.can_pass_filter(&filter.room.state) {
                state_events.push(pdu);
            }
        }
    }

    if let Some((_, first_event)) = timeline.events.first()
        && first_event.event_ty == TimelineEventType::RoomCreate
    {
        limited = false;
    }
    let prev_batch = timeline.prev_batch.map(|token| token.to_string());

    Ok(LeftRoom {
        account_data: RoomAccountData { events: Vec::new() },
        timeline: Timeline {
            limited,
            prev_batch,
            events: timeline
                .events
                .iter()
                .map(|(_, pdu)| pdu.to_sync_room_event_for(sender_id, Some(device_id)))
                .collect(),
        },
        state: State::Before(
            state_events
                .iter()
                .map(|pdu| pdu.to_sync_state_event_for(sender_id, Some(device_id)))
                .collect::<Vec<_>>()
                .into(),
        ),
    })
}

pub struct TimelineData {
    pub events: IndexMap<Seqnum, SnPduEvent>,
    pub limited: bool,
    pub prev_batch: Option<BatchToken>,
    pub next_batch: Option<BatchToken>,
}

/// Collects the room's unexpired sticky events for one sync response ([MSC4354]).
///
/// `since_sn` is `None` for a sync that must carry the room's full sticky state: an initial
/// sync, or the sync in which the user joined. Otherwise only sticky events past that
/// position are returned, so each one reaches the client exactly once.
///
/// Sticky events already present in `timeline.events` are not repeated here -- they are the
/// same events, and duplicating them would only bloat the response. Their remaining TTLs
/// come back in the second value, keyed by sequence number, so the caller can annotate the
/// timeline copy: it is the only copy the client sees and still has to carry the remaining
/// stickiness. The timeline filter has already been applied at this point, so an event the
/// filter removed from the timeline is delivered in the sticky section as normal.
///
/// [MSC4354]: https://github.com/matrix-org/matrix-spec-proposals/pull/4354
async fn load_sticky(
    user_id: &UserId,
    device_id: &DeviceId,
    room_id: &RoomId,
    since_sn: Option<Seqnum>,
    until_sn: Seqnum,
    timeline: &TimelineData,
    enforce_history_visibility: bool,
) -> AppResult<(Sticky, BTreeMap<Seqnum, u64>)> {
    let now = UnixMillis::now();
    let timeline_sticky_sns: Vec<_> = timeline
        .events
        .iter()
        .filter_map(|(event_sn, pdu)| pdu.sticky_duration_ms().is_some().then_some(*event_sn))
        .collect();
    let timeline_ttls = crate::event::sticky::timeline_ttls(&timeline_sticky_sns, now).await?;
    let entries = crate::event::sticky::unexpired(room_id, since_sn, until_sn, now).await?;
    if entries.is_empty() {
        return Ok((Sticky::default(), timeline_ttls));
    }

    let ignored_users = crate::user::ignored_users(user_id).await;
    let mut events = Vec::with_capacity(entries.len());
    for entry in entries {
        if timeline.events.contains_key(&entry.event_sn) {
            // Not repeated in the sticky section; `timeline_ttls` already covers the
            // timeline copy independently of its delivery-stream position.
            continue;
        }
        let mut pdu = match timeline::get_pdu(&entry.event_id).await {
            Ok(pdu) => pdu,
            Err(error) if error.is_not_found() => continue,
            Err(error) => return Err(error),
        };

        if crate::event::is_ignored_pdu_by_ignored_users(&pdu, &ignored_users) {
            continue;
        }

        // A sticky event omitted from the normal timeline still has exactly the same
        // visibility and per-recipient unsigned-data rules as its timeline copy.
        // MSC4354 deliberately exempts sticky events from history visibility for joined
        // users, including users who joined after the event was sent. A peeker is not a
        // joined user, so it retains the ordinary visibility check and cannot use the
        // sticky section to read otherwise-hidden history.
        #[cfg(feature = "unstable-msc1763")]
        if crate::retention::is_expired(
            &pdu.event_id,
            &pdu.room_id,
            pdu.state_key.as_deref(),
            pdu.origin_server_ts,
        )
        .await?
        {
            continue;
        }
        if enforce_history_visibility && !pdu.user_can_see(user_id).await? {
            continue;
        }
        if pdu.sender != user_id {
            pdu.remove_sender_only_unsigned()?;
        }
        pdu.add_unsigned_membership(user_id).await?;
        pdu.load_thread_summary_for(user_id).await;
        pdu.add_age()?;
        events.push(
            crate::event::sticky::with_ttl(pdu, entry.expires_at, now)
                .to_sync_room_event_for(user_id, Some(device_id)),
        );
    }

    Ok((Sticky { events }, timeline_ttls))
}

fn timeline_contains_own_join(timeline: &TimelineData, user_id: &UserId) -> bool {
    timeline.events.values().any(|pdu| {
        pdu.event_ty == TimelineEventType::RoomMember
            && pdu.state_key.as_deref() == Some(user_id.as_str())
            && pdu
                .get_content::<RoomMemberEventContent>()
                .is_ok_and(|content| content.membership == MembershipState::Join)
    })
}

async fn load_timeline_with_backfilled_history(
    user_id: &UserId,
    room_id: &RoomId,
    until: BatchToken,
    filter: Option<&RoomEventFilter>,
) -> AppResult<TimelineData> {
    let limit = filter.and_then(|f| f.limit).unwrap_or(10).min(100);
    let mut timeline_pdus = timeline::topolo::load_pdus_backward_captured(
        Some(user_id),
        room_id,
        until,
        filter,
        limit + 1,
    )
    .await?;

    let mut limited = false;
    if timeline_pdus.len() > limit {
        timeline_pdus.pop();
        limited = true;
    }
    timeline_pdus = timeline_pdus.into_iter().rev().collect();

    let prev_batch = timeline_pdus
        .first()
        .map(|(_, pdu)| pdu.prev_historic_token());

    Ok(TimelineData {
        events: timeline_pdus,
        limited,
        prev_batch,
        next_batch: None,
    })
}

#[tracing::instrument]
pub(crate) async fn load_timeline(
    user_id: &UserId,
    room_id: &RoomId,
    since_tk: Option<BatchToken>,
    until_tk: Option<BatchToken>,
    filter: Option<&RoomEventFilter>,
) -> AppResult<TimelineData> {
    load_timeline_with_ignored(user_id, room_id, since_tk, until_tk, filter, None).await
}

pub(crate) async fn load_timeline_with_ignored(
    user_id: &UserId,
    room_id: &RoomId,
    since_tk: Option<BatchToken>,
    until_tk: Option<BatchToken>,
    filter: Option<&RoomEventFilter>,
    ignored_users: Option<&std::collections::BTreeSet<OwnedUserId>>,
) -> AppResult<TimelineData> {
    // Genuine backfill is ordered by topology, never by a negated receipt ID.
    // Keep historical sync prev_batch in the legacy t domain; q is messages-only.
    if since_tk.is_none() && timeline::publication::has_history(room_id).await? {
        return load_timeline_with_backfilled_history(
            user_id,
            room_id,
            until_tk.unwrap_or(BatchToken::LIVE_MAX),
            filter,
        )
        .await;
    }
    let limit = filter.and_then(|f| f.limit).unwrap_or(10).min(100);
    let mut is_backward = false;
    let mut timeline_pdus = if filter.is_some_and(room_types_are_empty) {
        // Empty types skip payload reads, but publication gaps below remain meaningful.
        // A zero limit alone still probes one visible event to preserve truncation.
        IndexMap::new()
    } else if let Some(since_tk) = since_tk {
        if let Some(until_tk) = until_tk {
            let (min, max) = if until_tk.stream_ordering() > since_tk.stream_ordering() {
                (since_tk, until_tk)
            } else {
                is_backward = true;
                (until_tk, since_tk)
            };

            timeline::stream::load_pdus_backward_captured_with_ignored(
                Some(user_id),
                room_id,
                Some(max),
                Some(min),
                filter,
                limit + 1,
                ignored_users,
            )
            .await?
        } else {
            timeline::stream::load_pdus_backward_captured_with_ignored(
                Some(user_id),
                room_id,
                None,
                Some(since_tk),
                filter,
                limit + 1,
                ignored_users,
            )
            .await?
        }
    } else {
        timeline::stream::load_pdus_backward_captured_with_ignored(
            Some(user_id),
            room_id,
            until_tk,
            None,
            filter,
            limit + 1,
            ignored_users,
        )
        .await?
    };

    let mut limited = false;
    if timeline_pdus.len() > limit {
        if !is_backward {
            timeline_pdus.pop();
            timeline_pdus = timeline_pdus.into_iter().rev().collect();
        } else if let Some(key) = timeline_pdus.first().map(|(key, _)| *key) {
            timeline_pdus.shift_remove(&key);
        }
        limited = true;
    } else if !is_backward {
        timeline_pdus = timeline_pdus.into_iter().rev().collect();
    }

    // A filtered-out gap still separates visible events. Query its publication
    // position across the captured window, independently of selected PDU types.
    let (lower, upper) = match (since_tk, until_tk) {
        (Some(a), Some(b)) => (
            Some(a.stream_ordering().min(b.stream_ordering())),
            Some(a.stream_ordering().max(b.stream_ordering())),
        ),
        (Some(a), None) => (Some(a.stream_ordering()), None),
        (None, b) => (None, b.map(|token| token.stream_ordering())),
    };
    let gaps = timeline::publication::gaps(room_id, lower, upper).await?;
    if let Some(last_gap) = gaps.iter().max() {
        limited = true;
        if !is_backward {
            let mut after_gap = IndexMap::new();
            for (identity, pdu) in timeline_pdus {
                if timeline::publication::position(room_id, identity)
                    .await?
                    .is_some_and(|position| position >= *last_gap)
                {
                    after_gap.insert(identity, pdu);
                }
            }
            timeline_pdus = after_gap;
        }
    }
    // Preserve the existing non-limited sync boundary. Only a limited
    // forward batch starts a gap before its oldest returned event.
    let boundary = if limited && !is_backward {
        timeline_pdus.first()
    } else {
        timeline_pdus.last()
    };
    let prev_batch = if let Some((identity, _)) = boundary {
        timeline::publication::position(room_id, *identity)
            .await?
            .map(BatchToken::new_publication)
    } else {
        None
    };
    let next_batch = if !gaps.is_empty() {
        let newest = if is_backward {
            timeline_pdus.first()
        } else {
            timeline_pdus.last()
        };
        if let Some((identity, _)) = newest {
            timeline::publication::position(room_id, *identity)
                .await?
                .map(|position| BatchToken::new_publication(position + 1))
        } else {
            None
        }
    } else {
        None
    };
    Ok(TimelineData {
        events: timeline_pdus,
        limited,
        prev_batch,
        next_batch,
    })
}

/// Whether `viewer_id` may be shown `sender_id`'s presence.
///
/// Without selective presence this is the historical rule: anyone you share a room with.
/// With MSC4495 enabled, presence goes only to the sender's recipient set, so the
/// shared-room test is not sufficient on its own.
async fn presence_visible_to(sender_id: &UserId, viewer_id: &UserId) -> AppResult<bool> {
    #[cfg(feature = "unstable-msc4495")]
    {
        return crate::user::presence::sharing::may_see(sender_id, viewer_id).await;
    }
    #[cfg(not(feature = "unstable-msc4495"))]
    {
        state::user_can_see_user(viewer_id, sender_id).await
    }
}

/// Resolve at most five heroes from membership rows, without reading messages.
async fn load_room_heroes(sender_id: &UserId, room_id: &RoomId) -> AppResult<Vec<String>> {
    use horme::RunQueryDsl;
    #[derive(diesel::QueryableByName)]
    struct Hero {
        #[diesel(sql_type = diesel::sql_types::Text)]
        user_id: String,
    }
    let rows = diesel::sql_query(
        "SELECT user_id FROM (
            SELECT DISTINCT ON (user_id) user_id, membership, event_sn
            FROM room_users WHERE room_id = $1
            ORDER BY user_id, id DESC
        ) AS current_members
        WHERE membership IN ('join', 'invite') AND user_id <> $2
        ORDER BY event_sn, user_id LIMIT 5",
    )
    .bind::<diesel::sql_types::Text, _>(room_id.as_str())
    .bind::<diesel::sql_types::Text, _>(sender_id.as_str())
    .load::<Hero>(&mut crate::data::db())
    .await?;
    Ok(rows.into_iter().map(|row| row.user_id).collect())
}

#[cfg(test)]
#[path = "sync_v3/member_presence_tests.rs"]
mod member_presence_tests;

#[cfg(test)]
mod pagination_database_tests {
    use diesel::ExpressionMethods;
    use horme::RunQueryDsl;

    use super::*;
    use crate::core::serde::to_canonical_object;
    use crate::data::room::{DbEventData, NewDbEvent};

    async fn save_event(event_id: &str, sn: i64, depth: i64, membership: bool) -> SnPduEvent {
        let pdu: PduEvent = serde_json::from_value(serde_json::json!({
            "event_id": event_id, "room_id": "!pagination:example.org", "sender": "@alice:example.org",
            "type": if membership { "m.room.member" } else { "m.room.message" },
            "state_key": if membership { Some("@alice:example.org") } else { None },
            "content": if membership { serde_json::json!({"membership":"join"}) } else { serde_json::json!({"body":"test", "msgtype":"m.text"}) },
            "origin_server_ts": 1, "depth": depth, "hashes": {"sha256":""}
        })).unwrap();
        let json = to_canonical_object(&pdu).unwrap();
        let mut event = NewDbEvent::from_canonical_json_with_room_id(
            &pdu.event_id,
            sn,
            &json,
            false,
            &pdu.room_id,
        )
        .unwrap();
        event.is_outlier = false;
        let mut conn = data::connect();
        event.save_with_conn(&mut conn).await.unwrap();
        DbEventData {
            event_id: pdu.event_id.clone(),
            event_sn: sn,
            room_id: pdu.room_id.clone(),
            json_data: serde_json::to_value(&json).unwrap(),
            internal_metadata: None,
            format_version: None,
        }
        .save_with_conn(&mut conn)
        .await
        .unwrap();
        // This fixture models accepted, published live events rather than
        // unsourced event rows. Their identity and publication happen together.
        diesel::insert_into(data::schema::event_points::table)
            .values((
                data::schema::event_points::event_id.eq(&pdu.event_id),
                data::schema::event_points::event_sn.eq(sn),
                data::schema::event_points::room_id.eq(&pdu.room_id),
                data::schema::event_points::live_published_sn.eq(Some(sn)),
                data::schema::event_points::live_published_frame_id.eq(Some(1)),
            ))
            .on_conflict(data::schema::event_points::event_id)
            .do_update()
            .set((
                data::schema::event_points::live_published_sn.eq(Some(sn)),
                data::schema::event_points::live_published_frame_id.eq(Some(1)),
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        SnPduEvent::new(pdu, sn, false, false, false)
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_pagination_is_chronological_and_keeps_the_join() {
        crate::test_database::init();
        let a = save_event("$page-a", 100, 1, false).await;
        let b = save_event("$page-b", 101, 2, false).await;
        let join = save_event("$page-join", 102, 2, true).await;
        let c = save_event("$page-c", 103, 3, false).await;
        let first = timeline::topolo::load_pdus_forward(
            None,
            &a.room_id,
            Some(BatchToken::new_live(100)),
            None,
            None,
            2,
        )
        .await
        .unwrap();
        assert_eq!(first.keys().copied().collect::<Vec<_>>(), vec![100, 101]);
        let next = timeline::topolo::load_pdus_forward(
            None,
            &a.room_id,
            Some(b.historic_token()),
            None,
            None,
            2,
        )
        .await
        .unwrap();
        assert_eq!(next.keys().copied().collect::<Vec<_>>(), vec![102, 103]);
        let bounded = timeline::topolo::load_pdus_forward(
            None,
            &a.room_id,
            Some(a.historic_token()),
            Some(join.historic_token()),
            None,
            10,
        )
        .await
        .unwrap();
        assert_eq!(bounded.keys().copied().collect::<Vec<_>>(), vec![101, 102]);
        let reverse = timeline::topolo::load_pdus_backward(
            None,
            &a.room_id,
            Some(BatchToken::new_live(c.event_sn)),
            None,
            None,
            2,
        )
        .await
        .unwrap();
        assert_eq!(reverse.keys().copied().collect::<Vec<_>>(), vec![102, 101]);
        let profile = save_event("$page-profile", 104, 4, true).await;
        save_event("$page-future-profile", 105, 5, true).await;
        let recovered = load_timeline_with_backfilled_history(
            &join.sender,
            &join.room_id,
            BatchToken::new_live(105),
            None,
        )
        .await
        .unwrap();
        assert!(timeline_contains_own_join(&recovered, &join.sender));
        assert!(recovered.events.contains_key(&profile.event_sn));
        assert!(!recovered.events.contains_key(&105));
    }
}

#[cfg(test)]
mod hero_database_tests {
    use diesel::prelude::*;
    use horme::RunQueryDsl;

    use super::*;
    use crate::data::schema::room_users;

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_heroes_use_bounded_current_membership_without_history() {
        crate::test_database::init();
        let room: OwnedRoomId = "!heroes:example.org".try_into().unwrap();
        let sender: OwnedUserId = "@sender:example.org".try_into().unwrap();
        for (name, membership, sn) in [
            ("sender", "join", 1),
            ("alice", "join", 2),
            ("bob", "join", 3),
            ("carol", "invite", 4),
            ("dave", "ban", 5),
            ("alice", "join", 8),
            ("bob", "leave", 9),
            ("future", "join", 20),
        ] {
            let user: OwnedUserId = format!("@{name}:example.org").try_into().unwrap();
            diesel::delete(
                room_users::table
                    .filter(room_users::room_id.eq(&room))
                    .filter(room_users::user_id.eq(&user)),
            )
            .execute(&mut crate::data::db())
            .await
            .unwrap();
            diesel::insert_into(room_users::table)
                .values(data::room::NewDbRoomUser {
                    event_id: format!("$hero-{sn}:example.org").try_into().unwrap(),
                    event_sn: sn,
                    room_id: room.clone(),
                    room_server_id: None,
                    user_id: user,
                    user_server_id: "example.org".try_into().unwrap(),
                    sender_id: sender.clone(),
                    membership: membership.into(),
                    forgotten: false,
                    display_name: None,
                    avatar_url: None,
                    state_data: None,
                    created_at: UnixMillis::now(),
                })
                .execute(&mut crate::data::db())
                .await
                .unwrap();
        }
        // No events/event_datas exist: scanning the timeline cannot supply heroes.
        assert_eq!(
            load_room_heroes(&sender, &room).await.unwrap(),
            [
                "@carol:example.org",
                "@alice:example.org",
                "@future:example.org"
            ]
        );
        diesel::update(
            room_users::table
                .filter(room_users::room_id.eq(&room))
                .filter(room_users::user_id.eq("@carol:example.org")),
        )
        .set(room_users::membership.eq("leave"))
        .execute(&mut crate::data::db())
        .await
        .unwrap();
        assert_eq!(
            load_room_heroes(&sender, &room).await.unwrap(),
            ["@alice:example.org", "@future:example.org"]
        );
        for sn in 40..60 {
            diesel::insert_into(room_users::table)
                .values(data::room::NewDbRoomUser {
                    event_id: format!("$hero-{sn}:example.org").try_into().unwrap(),
                    event_sn: sn,
                    room_id: room.clone(),
                    room_server_id: None,
                    user_id: format!("@member{sn}:example.org").try_into().unwrap(),
                    user_server_id: "example.org".try_into().unwrap(),
                    sender_id: sender.clone(),
                    membership: "join".into(),
                    forgotten: false,
                    display_name: None,
                    avatar_url: None,
                    state_data: None,
                    created_at: UnixMillis::now(),
                })
                .execute(&mut crate::data::db())
                .await
                .unwrap();
        }
        assert_eq!(load_room_heroes(&sender, &room).await.unwrap().len(), 5);
    }
}

#[cfg(test)]
mod joined_room_failure_tests {
    use horme::RunQueryDsl;

    use super::*;
    use crate::data::schema::room_users;

    pub(super) static FAIL_ROOM: std::sync::Mutex<Option<OwnedRoomId>> =
        std::sync::Mutex::new(None);

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_joined_room_failure_cannot_advance_sync_cursor() {
        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "server_name": "sync-failure.example", "db": {"url": "unused-test-config"}
            }))
            .unwrap()
        });
        let user =
            UserId::parse_with_server_name("sync_failure_reader", crate::config::server_name())
                .unwrap();
        let failed: OwnedRoomId = "!failed:sync-failure.example".try_into().unwrap();
        for name in ["healthy", "failed"] {
            let room: OwnedRoomId = format!("!{name}:sync-failure.example").try_into().unwrap();
            diesel::insert_into(room_users::table)
                .values(data::room::NewDbRoomUser {
                    event_id: format!("$member-{name}:sync-failure.example")
                        .try_into()
                        .unwrap(),
                    event_sn: data::next_sn().await.unwrap(),
                    room_id: room,
                    room_server_id: None,
                    user_id: user.clone(),
                    user_server_id: user.server_name().to_owned(),
                    sender_id: user.clone(),
                    membership: "join".to_owned(),
                    forgotten: false,
                    display_name: None,
                    avatar_url: None,
                    state_data: None,
                    created_at: UnixMillis::now(),
                })
                .execute(&mut crate::data::db())
                .await
                .unwrap();
        }
        // A SQL failure during state lookup is not a missing state frame.
        diesel::sql_query(
            "ALTER TABLE rooms RENAME COLUMN state_frame_id TO unavailable_state_frame",
        )
        .execute(&mut crate::data::db())
        .await
        .unwrap();
        let current_lookup_failure = room::get_frame_id(&failed, None).await;
        // A captured sync reads historical event points instead of the live
        // room pointer. Fault both real sources so this regression covers
        // either loader implementation without relaxing cursor assertions.
        diesel::sql_query("ALTER TABLE event_points RENAME COLUMN frame_id TO unavailable_frame")
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        let historical_lookup_failure = room::get_frame_id(&failed, Some(99)).await;
        // Live publication has its own immutable frame source. Keep the
        // legacy faults above and cover this real captured lookup as well.
        diesel::sql_query("ALTER TABLE event_points RENAME COLUMN live_published_frame_id TO unavailable_live_frame")
            .execute(&mut crate::data::db()).await.unwrap();
        let captured_lookup_failure = captured_sync_frame(&failed, 99).await;
        let lookup_failure = load_joined_room(
            &user,
            "TEST".into(),
            &failed,
            false,
            None,
            None,
            BatchToken::new_live(100),
            false,
            &FilterDefinition::default(),
            false,
            &mut HashSet::new(),
            &mut HashSet::new(),
        )
        .await;
        diesel::sql_query("ALTER TABLE event_points RENAME COLUMN unavailable_live_frame TO live_published_frame_id")
            .execute(&mut crate::data::db()).await.unwrap();
        diesel::sql_query("ALTER TABLE event_points RENAME COLUMN unavailable_frame TO frame_id")
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        diesel::sql_query(
            "ALTER TABLE rooms RENAME COLUMN unavailable_state_frame TO state_frame_id",
        )
        .execute(&mut crate::data::db())
        .await
        .unwrap();
        assert!(!current_lookup_failure.unwrap_err().is_not_found());
        assert!(!historical_lookup_failure.unwrap_err().is_not_found());
        assert!(!captured_lookup_failure.unwrap_err().is_not_found());
        assert!(!lookup_failure.unwrap_err().is_not_found());
        let args: SyncEventsReqArgs = serde_json::from_value(serde_json::json!({})).unwrap();
        *FAIL_ROOM.lock().unwrap() = Some(failed.clone());
        let response = sync_events(&user, "TEST".into(), &args).await;
        *FAIL_ROOM.lock().unwrap() = None;
        assert!(
            response
                .unwrap_err()
                .to_string()
                .contains("injected joined room database failure")
        );
        let retry = sync_events(&user, "TEST".into(), &args).await.unwrap();
        assert!(retry.rooms.join.contains_key(&failed));
        assert_eq!(retry.rooms.join.len(), 2);
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_classic_invite_join_at_returned_timeline_boundary() {
        use salvo::prelude::*;
        use salvo::test::{ResponseExt, TestClient};
        use serde_json::{Value, json};

        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(json!({
                "server_name": "syncv3state.example",
                "db": {"url": "unused-test-config"},
                "ip_range_denylist": [],
            }))
            .unwrap()
        });
        let service = Service::new(crate::routing::root());

        let alice =
            crate::core::UserId::parse(format!("@v3s_alice:{}", crate::config::server_name()))
                .unwrap();
        let bob = crate::core::UserId::parse(format!("@v3s_bob:{}", crate::config::server_name()))
            .unwrap();
        for (user, token) in [(&alice, "v3s-alice-tok"), (&bob, "v3s-bob-tok")] {
            crate::data::user::create_user(&crate::data::user::NewDbUser {
                id: user.clone(),
                ty: None,
                is_admin: false,
                is_guest: false,
                is_local: true,
                localpart: user.localpart().to_owned(),
                server_name: user.server_name().to_owned(),
                appservice_id: None,
                created_at: crate::core::UnixMillis::now(),
            })
            .await
            .unwrap();
            let dev: crate::core::OwnedDeviceId = "D".into();
            crate::data::user::device::create_device(user, &dev, token, None, None)
                .await
                .unwrap();
        }

        // Alice creates a room with initial name and invites Bob.
        let mut create_res = TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .add_header("Authorization", "Bearer v3s-alice-tok", true)
            .json(&json!({"name": "Initial Name", "preset": "private_chat"}))
            .send(&service)
            .await;
        assert_eq!(create_res.status_code, Some(StatusCode::OK));
        let room_id = create_res.take_json::<Value>().await.unwrap()["room_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // A private room rejects an uninvited join as a client error. The
        // same user must be able to join immediately after the invitation.
        let mut denied =
            TestClient::post(format!("http://localhost/_matrix/client/v3/join/{room_id}"))
                .add_header("Authorization", "Bearer v3s-bob-tok", true)
                .json(&json!({}))
                .send(&service)
                .await;
        assert_eq!(denied.status_code, Some(StatusCode::FORBIDDEN));
        assert_eq!(
            denied.take_json::<Value>().await.unwrap()["errcode"],
            "M_FORBIDDEN"
        );
        let inv_res = TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_id}/invite"
        ))
        .add_header("Authorization", "Bearer v3s-alice-tok", true)
        .json(&json!({"user_id": bob.as_str()}))
        .send(&service)
        .await;
        assert_eq!(inv_res.status_code, Some(StatusCode::OK));

        // Bob syncs while invited to capture pre-join `since`.
        let mut pre_sync = TestClient::get("http://localhost/_matrix/client/v3/sync?timeout=0")
            .add_header("Authorization", "Bearer v3s-bob-tok", true)
            .send(&service)
            .await;
        assert_eq!(pre_sync.status_code, Some(StatusCode::OK));
        let pre_body = pre_sync.take_json::<Value>().await.unwrap();
        let pre_since = pre_body["next_batch"].as_str().unwrap().to_owned();
        assert!(
            pre_body["rooms"]["invite"].get(&room_id).is_some(),
            "{pre_body}"
        );

        // Bob accepts the invite, then Alice sends a message and updates room name.
        let join_res =
            TestClient::post(format!("http://localhost/_matrix/client/v3/join/{room_id}"))
                .add_header("Authorization", "Bearer v3s-bob-tok", true)
                .json(&json!({}))
                .send(&service)
                .await;
        assert_eq!(join_res.status_code, Some(StatusCode::OK));

        let msg_res = TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_id}/send/m.room.message/v3s-msg-1"
        ))
        .add_header("Authorization", "Bearer v3s-alice-tok", true)
        .json(&json!({"msgtype": "m.text", "body": "after join"}))
        .send(&service)
        .await;
        assert_eq!(msg_res.status_code, Some(StatusCode::OK));

        let name_res = TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_id}/state/m.room.name/"
        ))
        .add_header("Authorization", "Bearer v3s-alice-tok", true)
        .json(&json!({"name": "Renamed After Join"}))
        .send(&service)
        .await;
        assert_eq!(name_res.status_code, Some(StatusCode::OK));

        // Case 1: Incremental sync from pre_since with timeline limit=0 must return Bob's join
        // state.
        let filter_limit0 =
            serde_json::to_string(&json!({"room": {"timeline": {"limit": 0}}})).unwrap();
        let mut inc0 = TestClient::get("http://localhost/_matrix/client/v3/sync")
            .query("since", &pre_since)
            .query("timeout", "0")
            .query("filter", &filter_limit0)
            .add_header("Authorization", "Bearer v3s-bob-tok", true)
            .send(&service)
            .await;
        assert_eq!(inc0.status_code, Some(StatusCode::OK));
        let inc0_body = inc0.take_json::<Value>().await.unwrap();
        let state0 = inc0_body["rooms"]["join"][&room_id]["state"]["events"]
            .as_array()
            .unwrap();
        assert!(
            state0.iter().any(|ev| ev["type"] == "m.room.member"
                && ev["state_key"] == bob.as_str()
                && ev["content"]["membership"] == "join"),
            "incremental sync after invite join with limit=0 must include join membership in state: {inc0_body}"
        );

        // Case 2: Incremental sync from pre_since filtering only m.room.message must include join
        // membership in state.
        let filter_msg = serde_json::to_string(&json!({
            "room": {"timeline": {"types": ["m.room.message"]}}
        }))
        .unwrap();
        let mut inc_msg = TestClient::get("http://localhost/_matrix/client/v3/sync")
            .query("since", &pre_since)
            .query("timeout", "0")
            .query("filter", &filter_msg)
            .add_header("Authorization", "Bearer v3s-bob-tok", true)
            .send(&service)
            .await;
        assert_eq!(inc_msg.status_code, Some(StatusCode::OK));
        let inc_msg_body = inc_msg.take_json::<Value>().await.unwrap();
        let state_msg = inc_msg_body["rooms"]["join"][&room_id]["state"]["events"]
            .as_array()
            .unwrap();
        assert!(
            state_msg.iter().any(|ev| ev["type"] == "m.room.member"
                && ev["state_key"] == bob.as_str()
                && ev["content"]["membership"] == "join"),
            "incremental sync after invite join with message-only filter must include join membership in state: {inc_msg_body}"
        );

        // Case 3: Initial sync with limit=0 must NOT return an empty state block.
        let mut init0 = TestClient::get("http://localhost/_matrix/client/v3/sync")
            .query("timeout", "0")
            .query("filter", &filter_limit0)
            .add_header("Authorization", "Bearer v3s-bob-tok", true)
            .send(&service)
            .await;
        assert_eq!(init0.status_code, Some(StatusCode::OK));
        let init0_body = init0.take_json::<Value>().await.unwrap();
        let init_state0 = init0_body["rooms"]["join"][&room_id]["state"]["events"]
            .as_array()
            .unwrap();
        assert!(
            init_state0.iter().any(|ev| ev["type"] == "m.room.create"),
            "initial sync with limit=0 must include room state: {init0_body}"
        );

        // Case 4: Initial sync with timeline limit=2 (starts at the message, BEFORE
        // m.room.name="Renamed After Join") must have state="Initial Name" in `state`, NOT the
        // later "Renamed After Join".
        let filter_limit2 =
            serde_json::to_string(&json!({"room": {"timeline": {"limit": 2}}})).unwrap();
        let mut init2 = TestClient::get("http://localhost/_matrix/client/v3/sync")
            .query("timeout", "0")
            .query("filter", &filter_limit2)
            .add_header("Authorization", "Bearer v3s-bob-tok", true)
            .send(&service)
            .await;
        assert_eq!(init2.status_code, Some(StatusCode::OK));
        let init2_body = init2.take_json::<Value>().await.unwrap();
        let init_state2 = init2_body["rooms"]["join"][&room_id]["state"]["events"]
            .as_array()
            .unwrap();
        let name_in_state = init_state2
            .iter()
            .find(|ev| ev["type"] == "m.room.name")
            .and_then(|ev| ev["content"]["name"].as_str());
        assert_eq!(
            name_in_state,
            Some("Initial Name"),
            "initial sync state block must reflect state before the first timeline event: {init2_body}"
        );
    }
}

#[cfg(test)]
#[path = "sync_v3/resource_review_tests.rs"]
mod resource_review_tests;

#[cfg(test)]
mod activity_review_tests;

#[cfg(test)]
mod protocol_contract_tests;

#[cfg(test)]
mod account_data_publication_tests;

#[cfg(test)]
mod to_device_batch_tests;
