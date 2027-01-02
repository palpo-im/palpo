use std::collections::HashMap;
use std::sync::Arc;

use diesel::prelude::*;
use diesel_async::AsyncPgConnection;
use horme::{OptionalExtension as _, RunQueryDsl};
use indexmap::IndexMap;
use serde::Deserialize;
use serde::de::DeserializeOwned;

mod diff;
pub use diff::*;
mod field;
pub use field::*;
mod frame;
pub use frame::*;
mod graph;
pub use graph::*;

use crate::core::events::room::history_visibility::{
    HistoryVisibility, RoomHistoryVisibilityEventContent,
};
use crate::core::events::room::member::{MembershipState, RoomMemberEventContent};
use crate::core::events::room::power_levels::RoomPowerLevelsEventContent;
use crate::core::events::{AnyStrippedStateEvent, StateEventType, TimelineEventType};
use crate::core::identifiers::*;
use crate::core::room::{AllowRule, JoinRule, RoomMembership};
use crate::core::room_version_rules::AuthorizationRules;
use crate::core::serde::{JsonValue, RawJson, RawJsonValue};
use crate::core::state::StateMap;
use crate::core::{EventId, OwnedEventId, RoomId, Seqnum, UserId};
use crate::data::connect;
pub use crate::data::room::DbRoomStateDelta;
use crate::data::room::{NewDbEventMissing, NewDbTimelineGap};
use crate::data::schema::*;
use crate::event::{PduEvent, update_before_frame_id, update_frame_id};
use crate::room::timeline;
use crate::{
    AppError, AppResult, MatrixError, RoomMutexGuard, SnPduEvent, membership, room, sending, utils,
};

pub async fn server_joined_rooms(server_name: &ServerName) -> AppResult<Vec<OwnedRoomId>> {
    room_joined_servers::table
        .filter(room_joined_servers::server_id.eq(server_name))
        .select(room_joined_servers::room_id)
        .load::<OwnedRoomId>(&mut crate::data::db())
        .await
        .map_err(Into::into)
}

/// Set the room to the given state_hash and update caches.
pub async fn force_state(
    room_id: &RoomId,
    frame_id: i64,
    appended: Arc<CompressedState>,
    disposed: Arc<CompressedState>,
) -> AppResult<()> {
    force_state_inner(room_id, frame_id, appended, disposed, None)
        .await
        .map(|_| ())
}

/// Without participating room state, only the original inviter can rescind an
/// out-of-band invitation. Check the current invitation inside the publication
/// transaction so a concurrent replacement cannot inherit an older decision.
pub(crate) async fn force_state_for_invite_withdrawal(
    room_id: &RoomId,
    frame_id: i64,
    appended: Arc<CompressedState>,
    disposed: Arc<CompressedState>,
    invitee: &UserId,
    sender: &UserId,
) -> AppResult<bool> {
    force_state_inner(
        room_id,
        frame_id,
        appended,
        disposed,
        Some((invitee, sender)),
    )
    .await
}

async fn force_state_inner(
    room_id: &RoomId,
    frame_id: i64,
    appended: Arc<CompressedState>,
    _disposed: Arc<CompressedState>,
    withdrawal: Option<(&UserId, &UserId)>,
) -> AppResult<bool> {
    let mut event_ids = Vec::new();
    for new in appended.iter() {
        if let Ok((_, id)) = new.split().await {
            event_ids.push(id);
        }
    }
    let mut memberships = Vec::new();
    let mut invalidate_space = false;
    for event_id in &event_ids {
        let pdu = match timeline::get_pdu(event_id).await {
            Ok(pdu) => pdu,
            _ => continue,
        };

        match pdu.event_ty {
            TimelineEventType::RoomMember => {
                #[derive(Deserialize)]
                struct ExtractMembership {
                    membership: MembershipState,
                }

                let membership = match pdu.get_content::<ExtractMembership>() {
                    Ok(e) => e.membership,
                    Err(_) => continue,
                };

                let state_key = match &pdu.state_key {
                    Some(k) => k,
                    None => continue,
                };

                let user_id = match UserId::parse(state_key) {
                    Ok(id) => id,
                    Err(_) => continue,
                };

                if let Some(row) = membership::prepare_membership(
                    &pdu.event_id,
                    pdu.event_sn,
                    room_id,
                    &user_id,
                    membership,
                    &pdu.sender,
                    None,
                )
                .await?
                {
                    memberships.push(row);
                }
            }
            TimelineEventType::SpaceChild => {
                invalidate_space = true;
            }
            _ => continue,
        }
    }

    // A resolved state is one publication, not a series of independently
    // committed memberships followed by a frame. Readers must see either state.
    let mut users = memberships
        .iter()
        .map(|row| row.user_id.clone())
        .collect::<Vec<_>>();
    if let Some((invitee, _)) = withdrawal {
        users.push(invitee.to_owned());
    }
    let published = connect()
        .transaction::<_, AppError, _>(async |conn| {
            crate::data::user::lock_invite_state_write(conn, &users, room_id).await?;
            if let Some((invitee, sender)) = withdrawal {
                let joined = room_users::table
                    .filter(room_users::room_id.eq(room_id))
                    .filter(room_users::user_server_id.eq(crate::config::server_name()))
                    .filter(room_users::membership.eq("join"));
                let participating = diesel::select(diesel::dsl::exists(joined))
                    .get_result::<bool>(conn)
                    .await?;
                let current = room_users::table
                    .filter(room_users::room_id.eq(room_id))
                    .filter(room_users::user_id.eq(invitee))
                    .select((room_users::membership, room_users::sender_id))
                    .first::<(String, OwnedUserId)>(conn)
                    .await
                    .optional()?;
                if !participating
                    && current.is_some_and(|(membership, inviter)| {
                        membership == "invite" && inviter != sender
                    })
                {
                    return Ok(false);
                }
            }
            for row in &memberships {
                membership::replace_membership_with_conn(conn, row).await?;
            }
            set_room_state_with_conn(conn, room_id, frame_id).await?;
            Ok(true)
        })
        .await?;
    if !published {
        return Ok(false);
    }
    if invalidate_space {
        let mut cache = room::space::ROOM_ID_SPACE_CHUNK_CACHE.lock().unwrap();
        cache.remove(&(room_id.to_owned(), false));
        cache.remove(&(room_id.to_owned(), true));
    }
    if !memberships.is_empty() {
        membership::finish_membership_update(room_id).await?;
    } else if let Err(e) = room::update_currents(room_id).await {
        error!("failed to update statistics for room {room_id}: {e}");
    }

    Ok(true)
}

#[tracing::instrument]
pub async fn set_room_state(room_id: &RoomId, frame_id: i64) -> AppResult<()> {
    connect()
        .transaction::<_, crate::AppError, _>(async |conn| {
            crate::data::user::lock_invite_room_write(conn, room_id).await?;
            set_room_state_with_conn(conn, room_id, frame_id).await
        })
        .await
}

/// Caller holds the room's exclusive invitation scope until commit.
async fn set_room_state_with_conn(
    conn: &mut AsyncPgConnection,
    room_id: &RoomId,
    frame_id: i64,
) -> AppResult<()> {
    diesel::update(rooms::table.find(room_id))
        .set(rooms::state_frame_id.eq(frame_id))
        .execute(conn)
        .await?;
    Ok(())
}

/// Generates a new StateHash and associates it with the incoming event.
///
/// This adds all current state events (not including the incoming event).
#[tracing::instrument(skip(state_ids_compressed), level = "debug")]
pub async fn set_event_state_before(
    event_id: &EventId,
    room_id: &RoomId,
    state_ids_compressed: Arc<CompressedState>,
) -> AppResult<i64> {
    let hash_data = utils::hash_keys(state_ids_compressed.iter().map(|s| &s[..]));
    if let Some(frame_id) = frame_if_present(get_frame_id(room_id, &hash_data).await)? {
        update_before_frame_id(event_id, frame_id).await?;
        Ok(frame_id)
    } else {
        let prev_frame_id = frame_if_present(get_room_frame_id(room_id, None).await)?;
        let frame_id = ensure_frame(room_id, hash_data).await?;
        let states_parents = if let Some(prev_frame_id) = prev_frame_id {
            load_frame_info(prev_frame_id).await?
        } else {
            Vec::new()
        };

        let (appended, disposed) = if let Some(parent_state_info) = states_parents.last() {
            let appended: CompressedState = state_ids_compressed
                .difference(&parent_state_info.full_state)
                .copied()
                .collect();

            let disposed: CompressedState = parent_state_info
                .full_state
                .difference(&state_ids_compressed)
                .copied()
                .collect();

            (Arc::new(appended), Arc::new(disposed))
        } else {
            (state_ids_compressed, Arc::new(CompressedState::new()))
        };

        update_before_frame_id(event_id, frame_id).await?;
        calc_and_save_state_delta(
            room_id,
            frame_id,
            appended,
            disposed,
            1_000_000,
            states_parents,
        )
        .await?;
        Ok(frame_id)
    }
}

/// Associate a PDU with its state outside live publication.
pub async fn append_to_state(new_pdu: &SnPduEvent) -> AppResult<i64> {
    let frame_id = prepare_append_frame(new_pdu).await?;
    if new_pdu.state_key.is_none() {
        attach_message_frame(&mut crate::data::db(), &new_pdu.event_id, frame_id).await?;
    }
    Ok(frame_id)
}

/// Preserve a separately resolved inbound before-frame. Live sends do this
/// on the publication connection so the frame and visibility commit together.
pub(super) async fn attach_message_frame(
    conn: &mut impl horme::GetConnection<Connection = AsyncPgConnection>,
    event_id: &EventId,
    frame_id: i64,
) -> AppResult<()> {
    diesel::sql_query(
        "UPDATE event_points SET frame_id = $1, before_frame_id = COALESCE(before_frame_id, $1) \
         WHERE event_id = $2",
    )
    .bind::<diesel::sql_types::BigInt, _>(frame_id)
    .bind::<diesel::sql_types::Text, _>(event_id)
    .execute(conn)
    .await?;
    Ok(())
}

#[tracing::instrument(skip(new_pdu))]
pub(super) async fn prepare_append_frame(new_pdu: &SnPduEvent) -> AppResult<i64> {
    let prev_frame_id = frame_if_present(get_room_frame_id(&new_pdu.room_id, None).await)?;
    let Some(state_key) = &new_pdu.state_key else {
        return prev_frame_id
            .ok_or_else(|| MatrixError::invalid_param("Room previous point must exists.").into());
    };
    let states_parents = if let Some(prev_frame_id) = prev_frame_id {
        load_frame_info(prev_frame_id).await?
    } else {
        Vec::new()
    };
    let state_before = states_parents
        .last()
        .map(|info| Arc::clone(&info.full_state))
        .unwrap_or_default();

    // Inbound federation records its exact resolved state before making the event
    // queryable. Local events and older callers reach this fallback with no snapshot,
    // in which case the locked current room state is the state before the event.
    if frame_if_present(get_pdu_before_frame_id(&new_pdu.event_id).await)?.is_none() {
        set_event_state_before(&new_pdu.event_id, &new_pdu.room_id, state_before).await?;
    }

    let field_id = ensure_field(&new_pdu.event_ty.to_string().into(), state_key)
        .await?
        .id;

    let new_compressed_event = CompressedEvent::new(field_id, new_pdu.event_sn);

    let replaces = states_parents
        .last()
        .and_then(|info| find_compressed_event(&info.full_state, field_id));

    if Some(new_compressed_event) == replaces {
        let frame_id = prev_frame_id
            .ok_or_else(|| MatrixError::invalid_param("Room previous point must exists."))?;
        // Federation may have already resolved this event into current
        // state. Its own publication still needs the accurate after-frame.
        update_frame_id(&new_pdu.event_id, frame_id).await?;
        return Ok(frame_id);
    }

    // TODO: state_hash with deterministic inputs
    let mut appended = CompressedState::new();
    appended.insert(new_compressed_event);

    let mut disposed = CompressedState::new();
    if let Some(replaces) = replaces {
        disposed.insert(replaces);
    }

    let hash_data = utils::hash_keys([new_compressed_event.as_bytes()].into_iter());
    let frame_id = ensure_frame(&new_pdu.room_id, hash_data).await?;
    update_frame_id(&new_pdu.event_id, frame_id).await?;
    calc_and_save_state_delta(
        &new_pdu.room_id,
        frame_id,
        Arc::new(appended),
        Arc::new(disposed),
        2,
        states_parents,
    )
    .await?;
    Ok(frame_id)
}

pub async fn summary_stripped(event: &PduEvent) -> AppResult<Vec<RawJson<AnyStrippedStateEvent>>> {
    let cells: [(&StateEventType, &str); 8] = [
        (&StateEventType::RoomCreate, ""),
        (&StateEventType::RoomJoinRules, ""),
        (&StateEventType::RoomCanonicalAlias, ""),
        (&StateEventType::RoomName, ""),
        (&StateEventType::RoomAvatar, ""),
        (&StateEventType::RoomMember, event.sender.as_str()), // Add recommended events
        (&StateEventType::RoomEncryption, ""),
        (&StateEventType::RoomTopic, ""),
    ];

    let mut state = Vec::new();
    // Add recommended events
    for (event_type, state_key) in cells {
        if let Ok(e) = super::get_state(&event.room_id, event_type, state_key, None).await {
            state.push(e.to_stripped_state_event().await);
        }
    }

    state.push(event.to_stripped_state_event().await);
    Ok(state)
}

/// The stripped state kept with `event`, an invitation of one of this server's users.
///
/// It is the summary of [`summary_stripped`]. A server whose `invite_state_member_limit` is
/// above zero adds the room's other members, so that a client can show who is in the room
/// before the user accepts.
pub async fn invitation_stripped(
    event: &PduEvent,
) -> AppResult<Vec<RawJson<AnyStrippedStateEvent>>> {
    invitation_stripped_with(event, crate::config::get().invite_state_member_limit).await
}

/// [`invitation_stripped`] with at most `member_limit` other members: the joined ones and then
/// the invited ones, each from the earliest membership. The invitation stays the last event.
pub(crate) async fn invitation_stripped_with(
    event: &PduEvent,
    member_limit: usize,
) -> AppResult<Vec<RawJson<AnyStrippedStateEvent>>> {
    let mut state = summary_stripped(event).await?;
    let Some(invited) = event.state_key.as_deref() else {
        return Ok(state);
    };
    if member_limit == 0 {
        return Ok(state);
    }
    // The summary holds the inviter's membership, and the invitation is the invited user's.
    let member_ids = room_users::table
        .filter(room_users::room_id.eq(&event.room_id))
        .filter(room_users::membership.eq_any(["join", "invite"]))
        .filter(room_users::user_id.ne_all([event.sender.as_str(), invited]))
        // "join" sorts after "invite".
        .order_by((room_users::membership.desc(), room_users::event_sn.asc()))
        .limit(i64::try_from(member_limit).unwrap_or(i64::MAX))
        .select(room_users::event_id)
        .load::<OwnedEventId>(&mut crate::data::db())
        .await?;
    let invitation = state.pop();
    for member in timeline::get_pdus(&member_ids).await? {
        if member.room_id == event.room_id
            && member.event_ty == TimelineEventType::RoomMember
            && member.state_key.is_some()
        {
            state.push(member.to_stripped_state_event().await);
        }
    }
    state.extend(invitation);
    Ok(state)
}

/// Build the room-state summary used by federation invites.
///
/// Matrix v1.16 requires every entry to be a full PDU in the room version's
/// wire format and requires the room's create event to be present.
fn federation_invite_state_cells(sender: &str) -> [(StateEventType, &str); 10] {
    [
        (StateEventType::RoomCreate, ""),
        (StateEventType::RoomJoinRules, ""),
        (StateEventType::RoomPowerLevels, ""),
        (StateEventType::RoomCanonicalAlias, ""),
        (StateEventType::RoomName, ""),
        (StateEventType::RoomAvatar, ""),
        (StateEventType::RoomMember, sender),
        (StateEventType::RoomEncryption, ""),
        (StateEventType::RoomTopic, ""),
        (StateEventType::RoomPolicy, ""),
    ]
}

pub async fn summary_pdus(event: &PduEvent) -> AppResult<Vec<Box<RawJsonValue>>> {
    let cells = federation_invite_state_cells(event.sender.as_str());

    let create = super::get_state(&event.room_id, &StateEventType::RoomCreate, "", None)
        .await
        .map_err(|_| AppError::internal("room create event is missing from invite state"))?;

    let mut events = vec![create];
    for (event_type, state_key) in cells.into_iter().skip(1) {
        if let Ok(state_event) =
            super::get_state(&event.room_id, &event_type, state_key, None).await
        {
            events.push(state_event);
        }
    }

    // First-time invitees also need signed evidence that the policy server is
    // joined. Include one current membership from that server, without duplicates.
    if let Some(policy) = crate::room::policy::policy_server(&event.room_id).await? {
        let member_id = room_users::table
            .filter(room_users::room_id.eq(&event.room_id))
            .filter(room_users::user_server_id.eq(policy.via.as_str()))
            .filter(room_users::membership.eq("join"))
            .select(room_users::event_id)
            .first::<OwnedEventId>(&mut crate::data::db())
            .await
            .optional()?;
        if let Some(member_id) = member_id
            && !events.iter().any(|event| event.event_id == member_id)
        {
            events.push(timeline::get_pdu(&member_id).await?);
        }
    }

    let mut pdus = Vec::with_capacity(events.len() + 1);
    for state_event in events {
        let json = timeline::get_pdu_json(&state_event.event_id)
            .await?
            .ok_or_else(|| {
                AppError::internal(format!(
                    "state event {} is missing its JSON data",
                    state_event.event_id
                ))
            })?;
        pdus.push(sending::convert_to_outgoing_federation_event(json).await);
    }

    let invite_json = timeline::get_pdu_json(&event.event_id)
        .await?
        .ok_or_else(|| AppError::internal("invite event is missing its JSON data"))?;
    pdus.push(sending::convert_to_outgoing_federation_event(invite_json).await);

    Ok(pdus)
}

pub async fn get_forward_extremities(room_id: &RoomId) -> AppResult<Vec<OwnedEventId>> {
    let event_ids = event_forward_extremities::table
        .filter(event_forward_extremities::room_id.eq(room_id))
        .select(event_forward_extremities::event_id)
        .distinct()
        .load::<OwnedEventId>(&mut crate::data::db())
        .await?
        .into_iter()
        .collect();
    Ok(event_ids)
}

pub async fn set_forward_extremities<'a, I>(
    room_id: &RoomId,
    event_ids: I,
    lock: &RoomMutexGuard,
) -> AppResult<()>
where
    I: Iterator<Item = &'a EventId> + Send + 'a,
{
    let event_ids: Vec<_> = event_ids.collect();
    connect()
        .transaction::<_, AppError, _>(async |conn| {
            replace_extremities(conn, room_id, event_ids, lock).await
        })
        .await
}

async fn replace_extremities(
    conn: &mut AsyncPgConnection,
    room_id: &RoomId,
    event_ids: Vec<&EventId>,
    _lock: &RoomMutexGuard,
) -> AppResult<()> {
    diesel::delete(
        event_forward_extremities::table
            .filter(event_forward_extremities::room_id.eq(room_id))
            .filter(event_forward_extremities::event_id.ne_all(&event_ids)),
    )
    .execute(conn)
    .await?;
    for event_id in event_ids {
        diesel::insert_into(event_forward_extremities::table)
            .values((
                event_forward_extremities::room_id.eq(room_id),
                event_forward_extremities::event_id.eq(event_id),
            ))
            .on_conflict_do_nothing()
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// The caller holds the room append fence and the publication transaction.
/// Leave unrelated branches alone, including tips beyond the PDU fan-in limit.
pub(super) async fn advance_extremities(
    conn: &mut AsyncPgConnection,
    pdu: &SnPduEvent,
    _lock: &RoomMutexGuard,
) -> AppResult<()> {
    use diesel::sql_types::{Array, Text};

    // Keep the delete and insert disjoint. A late parent with a known child
    // consumes its predecessors but must not become a new forward tip.
    diesel::sql_query(
        "WITH consumed AS (
            DELETE FROM event_forward_extremities
            WHERE room_id = $1 AND event_id = ANY($3) AND event_id <> $2
         )
         INSERT INTO event_forward_extremities (room_id, event_id)
         SELECT $1, $2 WHERE NOT EXISTS (SELECT 1 FROM event_edges WHERE prev_id = $2)
         ON CONFLICT DO NOTHING",
    )
    .bind::<Text, _>(&pdu.room_id)
    .bind::<Text, _>(&pdu.event_id)
    .bind::<Array<Text>, _>(&pdu.prev_events)
    .execute(&mut *conn)
    .await?;
    if pdu.is_outlier {
        insert_backward_marker(conn, &pdu.room_id, &pdu.event_id).await?;
    }
    Ok(())
}

pub async fn get_backward_extremities(room_id: &RoomId) -> AppResult<Vec<OwnedEventId>> {
    let event_ids = event_backward_extremities::table
        .filter(event_backward_extremities::room_id.eq(room_id))
        .select(event_backward_extremities::event_id)
        .distinct()
        .load::<OwnedEventId>(&mut crate::data::db())
        .await?
        .into_iter()
        .collect();
    Ok(event_ids)
}

async fn insert_backward_marker(
    conn: &mut impl horme::GetConnection<Connection = AsyncPgConnection>,
    room_id: &RoomId,
    event_id: &EventId,
) -> AppResult<()> {
    diesel::insert_into(event_backward_extremities::table)
        .values((
            event_backward_extremities::room_id.eq(room_id),
            event_backward_extremities::event_id.eq(event_id),
        ))
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn update_backward_extremities(pdu: &SnPduEvent) -> AppResult<()> {
    if pdu.is_outlier {
        insert_backward_marker(&mut crate::data::db(), &pdu.room_id, &pdu.event_id).await?;
    } else {
        let existing_ids = events::table
            .filter(events::room_id.eq(&pdu.room_id))
            .filter(events::id.eq_any(&pdu.prev_events))
            .filter(events::is_outlier.eq(false))
            .select(events::id)
            .load::<OwnedEventId>(&mut crate::data::db())
            .await?;
        let mut missing_ids = Vec::new();
        for event_id in &pdu.prev_events {
            if existing_ids.contains(event_id) {
                continue;
            }
            if timeline::history_has_missing_predecessors(
                &pdu.room_id,
                std::slice::from_ref(event_id),
            )
            .await?
            {
                missing_ids.push(event_id.clone());
            }
        }
        if missing_ids.is_empty() {
            diesel::delete(
                event_backward_extremities::table
                    .filter(event_backward_extremities::room_id.eq(&pdu.room_id))
                    .filter(event_backward_extremities::event_id.eq(&pdu.event_id)),
            )
            .execute(&mut crate::data::db())
            .await?;

            diesel::delete(
                timeline_gaps::table
                    .filter(timeline_gaps::room_id.eq(&pdu.room_id))
                    .filter(timeline_gaps::event_sn.eq(pdu.event_sn)),
            )
            .execute(&mut crate::data::db())
            .await?;
        } else {
            for event_id in &missing_ids {
                diesel::insert_into(event_backward_extremities::table)
                    .values((
                        event_backward_extremities::room_id.eq(&pdu.room_id),
                        event_backward_extremities::event_id.eq(event_id),
                    ))
                    .on_conflict_do_nothing()
                    .execute(&mut crate::data::db())
                    .await?;
            }
            diesel::insert_into(event_backward_extremities::table)
                .values((
                    event_backward_extremities::room_id.eq(&pdu.room_id),
                    event_backward_extremities::event_id.eq(&pdu.event_id),
                ))
                .on_conflict_do_nothing()
                .execute(&mut crate::data::db())
                .await?;
            diesel::insert_into(timeline_gaps::table)
                .values(NewDbTimelineGap {
                    room_id: pdu.room_id.clone(),
                    event_id: pdu.event_id.clone(),
                    event_sn: pdu.event_sn,
                })
                // Promotion and backfill can revisit the same still-missing
                // predecessor. Keep the existing gap when they race or retry.
                .on_conflict((timeline_gaps::room_id, timeline_gaps::event_sn))
                .do_nothing()
                .execute(&mut crate::data::db())
                .await?;
        }
    }

    let existing_ids = events::table
        .filter(events::id.eq_any(&pdu.prev_events))
        .select(events::id)
        .load::<OwnedEventId>(&mut crate::data::db())
        .await?;
    let missing_ids: Vec<OwnedEventId> = pdu
        .prev_events
        .iter()
        .filter(|id| !existing_ids.contains(id))
        .cloned()
        .collect();

    for missing_id in missing_ids {
        diesel::insert_into(event_missings::table)
            .values(NewDbEventMissing {
                room_id: pdu.room_id.clone(),
                event_id: pdu.event_id.clone(),
                event_sn: pdu.event_sn,
                missing_id: missing_id.clone(),
            })
            .on_conflict_do_nothing()
            .execute(&mut crate::data::db())
            .await?;
    }

    Ok(())
}

/// Look up the single `CompressedEvent` for `field_id` in $O(\log S)$ memory.
///
/// `CompressedEvent([u8; 16])` derives `Ord` over unsigned big-endian bytes
/// (`0..8` = `field_id.to_be_bytes()`, `8..16` = `event_sn.to_be_bytes()`). In
/// unsigned byte order, `0_i64` (`[0x00; 8]`) is the minimum suffix and
/// `-1_i64` (`[0xff; 8]`) is the maximum suffix, covering all positive and
/// negative (backfilled) `Seqnum`s.
pub(crate) fn find_compressed_event(
    state: &CompressedState,
    field_id: i64,
) -> Option<CompressedEvent> {
    state
        .range(CompressedEvent::new(field_id, 0)..=CompressedEvent::new(field_id, -1))
        .next()
        .copied()
}

/// This fetches auth events from the current state.
#[tracing::instrument]
pub async fn get_auth_events(
    room_id: &RoomId,
    kind: &TimelineEventType,
    sender: &UserId,
    state_key: Option<&str>,
    content: &serde_json::value::RawValue,
    auth_rules: &AuthorizationRules,
) -> AppResult<StateMap<SnPduEvent>> {
    let frame_id = if let Ok(current_frame_id) = get_room_frame_id(room_id, None).await {
        current_frame_id
    } else {
        return Ok(HashMap::new());
    };

    let auth_types =
        crate::core::state::auth_types_for_event(kind, sender, state_key, content, auth_rules)?;
    if auth_types.is_empty() {
        return Ok(HashMap::new());
    }

    let mut sauth_events = HashMap::with_capacity(auth_types.len());
    for (event_type, state_key) in auth_types {
        match get_field_id(&event_type, &state_key).await {
            Ok(field_id) => {
                sauth_events.insert(field_id, (event_type, state_key));
            }
            Err(e) if e.is_not_found() => {}
            Err(e) => return Err(e),
        }
    }
    if sauth_events.is_empty() {
        return Ok(HashMap::new());
    }

    let layers = load_frame_info_arc(frame_id).await?;
    let full_state = Arc::clone(&layers.last().expect("there is always one layer").full_state);

    let mut matched = Vec::with_capacity(sauth_events.len());
    for (field_id, key) in sauth_events {
        if let Some(compressed) = find_compressed_event(&full_state, field_id) {
            matched.push((compressed.event_sn(), key));
        }
    }
    if matched.is_empty() {
        return Ok(HashMap::new());
    }

    let matched_sns: Vec<Seqnum> = matched.iter().map(|(sn, _)| *sn).collect();
    let sn_to_id: HashMap<Seqnum, OwnedEventId> = event_points::table
        .filter(event_points::event_sn.eq_any(&matched_sns))
        .select((event_points::event_sn, event_points::event_id))
        .load::<(Seqnum, OwnedEventId)>(&mut crate::data::db())
        .await?
        .into_iter()
        .collect();

    let mut resolved = Vec::with_capacity(matched.len());
    let mut event_ids = Vec::with_capacity(matched.len());
    for (sn, key) in matched {
        let event_id = sn_to_id
            .get(&sn)
            .cloned()
            .ok_or(diesel::result::Error::NotFound)?;
        event_ids.push(event_id.clone());
        resolved.push((event_id, key));
    }

    let pdus: HashMap<OwnedEventId, SnPduEvent> = timeline::get_pdus(&event_ids)
        .await?
        .into_iter()
        .map(|pdu| (pdu.event_id.clone(), pdu))
        .collect();
    let mut state_map = StateMap::with_capacity(resolved.len());
    for (event_id, key) in resolved {
        if let Some(pdu) = pdus.get(&event_id) {
            state_map.insert(key, pdu.clone());
        } else {
            tracing::warn!("pdu is not found: {}", event_id);
        }
    }
    Ok(state_map)
}

/// Builds a StateMap by iterating over all keys that start
/// with state_hash, this gives the full state for the given state_hash.
pub async fn get_full_state_ids(frame_id: i64) -> AppResult<IndexMap<i64, OwnedEventId>> {
    let layers = load_frame_info_arc(frame_id).await?;
    let full_state = Arc::clone(&layers.last().expect("there is always one layer").full_state);
    let mut map = IndexMap::with_capacity(full_state.len());
    let mut events = full_state.iter();
    loop {
        let batch: Vec<_> = events.by_ref().take(512).collect();
        if batch.is_empty() {
            break;
        }
        let ids: HashMap<_, _> = event_points::table
            .filter(event_points::event_sn.eq_any(batch.iter().map(|event| event.event_sn())))
            .select((event_points::event_sn, event_points::event_id))
            .load::<(Seqnum, OwnedEventId)>(&mut crate::data::db())
            .await?
            .into_iter()
            .collect();
        // SQL does not order an IN query. Preserve frame order and fail on a missing point.
        for event in batch {
            let id = ids
                .get(&event.event_sn())
                .ok_or(diesel::result::Error::NotFound)?;
            map.insert(event.field_id(), id.clone());
        }
    }
    Ok(map)
}

/// Select all keys of the requested types from one captured frame. Resolve
/// event IDs/bodies only after filtering, avoiding one read per room member.
#[cfg(feature = "unstable-msc4560")]
pub(crate) async fn get_state_for_types(
    frame_id: i64,
    types: &std::collections::BTreeSet<StateEventType>,
    max_events: usize,
) -> AppResult<Vec<SnPduEvent>> {
    if types.is_empty() {
        return Ok(Vec::new());
    }
    let layers = load_frame_info_arc(frame_id).await?;
    let frame = layers.last().expect("one state layer");
    let fields = room_state_fields::table
        .filter(
            room_state_fields::id.eq_any(
                frame
                    .full_state
                    .iter()
                    .map(|e| e.field_id())
                    .collect::<Vec<_>>(),
            ),
        )
        .filter(
            room_state_fields::event_ty
                .eq_any(types.iter().map(ToString::to_string).collect::<Vec<_>>()),
        )
        .select(room_state_fields::id)
        .load::<i64>(&mut crate::data::db())
        .await?
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    let selected = frame
        .full_state
        .iter()
        .filter(|e| fields.contains(&e.field_id()))
        .collect::<Vec<_>>();
    if selected.len() > max_events {
        return Err(MatrixError::too_large("Stripped-state selection exceeds event limit").into());
    }
    let mut events = Vec::with_capacity(selected.len());
    for event in selected {
        let (_, id) = event.split().await?;
        events.push(timeline::get_pdu(&id).await?);
    }
    Ok(events)
}

pub async fn get_full_state(
    frame_id: i64,
) -> AppResult<IndexMap<(StateEventType, String), SnPduEvent>> {
    let layers = load_frame_info_arc(frame_id).await?;
    let full_state = Arc::clone(&layers.last().expect("there is always one layer").full_state);

    let mut result = IndexMap::new();
    for compressed in full_state.iter() {
        let (_, event_id) = compressed.split().await?;
        if let Ok(pdu) = timeline::get_pdu(&event_id).await {
            result.insert(
                (
                    pdu.event_ty.to_string().into(),
                    pdu.state_key
                        .as_ref()
                        .ok_or_else(|| {
                            error!("state event has no state key: {:?}", pdu);
                            AppError::public("state event has no state key")
                        })?
                        .clone(),
                ),
                pdu,
            );
        }
    }

    Ok(result)
}

/// Returns a single PDU from `room_id` with key (`event_type`, `state_key`).
pub async fn get_state_event_id(
    frame_id: i64,
    event_type: &StateEventType,
    state_key: &str,
) -> AppResult<OwnedEventId> {
    let state_key_id = get_field_id(event_type, state_key).await?;
    let layers = load_frame_info_arc(frame_id).await?;
    let full_state = Arc::clone(&layers.last().expect("there is always one layer").full_state);
    let compressed = find_compressed_event(&full_state, state_key_id);
    let event_id = if let Some(compressed) = compressed {
        compressed.split().await.ok().map(|(_, id)| id)
    } else {
        None
    };
    event_id.ok_or(MatrixError::not_found("state event not found").into())
}

/// Returns a single PDU from `room_id` with key (`event_type`, `state_key`).
pub async fn get_state(
    frame_id: i64,
    event_type: &StateEventType,
    state_key: &str,
) -> AppResult<SnPduEvent> {
    let event_id = get_state_event_id(frame_id, event_type, state_key).await?;
    timeline::get_pdu(&event_id).await
}
pub async fn get_state_content<T>(
    frame_id: i64,
    event_type: &StateEventType,
    state_key: &str,
) -> AppResult<T>
where
    T: DeserializeOwned,
{
    Ok(get_state(frame_id, event_type, state_key)
        .await?
        .get_content()?)
}

/// Get membership for given user in state
pub async fn user_membership(frame_id: i64, user_id: &UserId) -> AppResult<MembershipState> {
    get_state_content::<RoomMemberEventContent>(
        frame_id,
        &StateEventType::RoomMember,
        user_id.as_str(),
    )
    .await
    .map(|c: RoomMemberEventContent| c.membership)
}

pub(crate) fn uses_shared_history_visibility(visibility: &HistoryVisibility) -> bool {
    !matches!(
        visibility,
        HistoryVisibility::WorldReadable | HistoryVisibility::Invited | HistoryVisibility::Joined
    )
}

pub(crate) fn history_visibility_allows(
    visibility: &HistoryVisibility,
    membership: Option<&MembershipState>,
    joined_after: bool,
) -> bool {
    if visibility == &HistoryVisibility::WorldReadable || membership == Some(&MembershipState::Join)
    {
        return true;
    }

    if uses_shared_history_visibility(visibility) {
        return joined_after;
    }

    visibility == &HistoryVisibility::Invited && membership == Some(&MembershipState::Invite)
}

pub(crate) enum StateBefore<T> {
    Resolved(T),
    Unavailable,
}

async fn state_event_before(
    event: &SnPduEvent,
    frame_id: i64,
    event_ty: &StateEventType,
    state_key: &str,
) -> AppResult<StateBefore<Option<SnPduEvent>>> {
    let state_event = match get_state(frame_id, event_ty, state_key).await {
        Ok(state_event) => Some(state_event),
        Err(e) if e.is_not_found() => None,
        Err(e) => return Err(e),
    };

    if state_event
        .as_ref()
        .is_none_or(|state_event| state_event.event_id != event.event_id)
    {
        return Ok(StateBefore::Resolved(state_event));
    }

    let room_version = room::get_version(&event.room_id).await?;
    let version_rules = room::get_version_rules(&room_version)?;
    let Some(state_ids) =
        crate::event::resolver::resolve_state_at_incoming(event, &version_rules).await?
    else {
        return Ok(StateBefore::Unavailable);
    };
    let field_id = match get_field_id(event_ty, state_key).await {
        Ok(field_id) => field_id,
        Err(e) if e.is_not_found() => return Ok(StateBefore::Resolved(None)),
        Err(e) => return Err(e),
    };

    match state_ids.get(&field_id) {
        Some(event_id) => timeline::get_pdu(event_id)
            .await
            .map(Some)
            .map(StateBefore::Resolved),
        None => Ok(StateBefore::Resolved(None)),
    }
}

pub(crate) async fn history_visibility_before(
    event: &SnPduEvent,
    frame_id: i64,
) -> AppResult<StateBefore<HistoryVisibility>> {
    Ok(
        match state_event_before(event, frame_id, &StateEventType::RoomHistoryVisibility, "")
            .await?
        {
            StateBefore::Resolved(event) => StateBefore::Resolved(
                event
                    .and_then(|event| {
                        event
                            .get_content::<RoomHistoryVisibilityEventContent>()
                            .ok()
                    })
                    .map(|content| content.history_visibility)
                    .unwrap_or(HistoryVisibility::Shared),
            ),
            StateBefore::Unavailable => StateBefore::Unavailable,
        },
    )
}

pub(crate) async fn user_membership_before(
    event: &SnPduEvent,
    frame_id: i64,
    user_id: &UserId,
) -> AppResult<StateBefore<Option<MembershipState>>> {
    Ok(
        match state_event_before(
            event,
            frame_id,
            &StateEventType::RoomMember,
            user_id.as_str(),
        )
        .await?
        {
            StateBefore::Resolved(event) => StateBefore::Resolved(
                event
                    .map(|event| {
                        event
                            .get_content::<RoomMemberEventContent>()
                            .map(|content| content.membership)
                    })
                    .transpose()?,
            ),
            StateBefore::Unavailable => StateBefore::Unavailable,
        },
    )
}

async fn server_memberships_at(
    event: &SnPduEvent,
    frame_id: i64,
    server_name: &ServerName,
) -> AppResult<StateBefore<Vec<MembershipState>>> {
    let mut state_ids = get_full_state_ids(frame_id).await?;
    if event.event_ty == TimelineEventType::RoomMember
        && let Some(state_key) = event.state_key.as_deref()
        && UserId::parse(state_key).is_ok_and(|user_id| user_id.server_name() == server_name)
    {
        let field_id = match get_field_id(&StateEventType::RoomMember, state_key).await {
            Ok(field_id) => Some(field_id),
            Err(e) if e.is_not_found() => None,
            Err(e) => return Err(e),
        };
        if let Some(field_id) = field_id
            && state_ids.get(&field_id) == Some(&event.event_id)
        {
            match state_event_before(event, frame_id, &StateEventType::RoomMember, state_key)
                .await?
            {
                StateBefore::Resolved(Some(previous_event)) => {
                    state_ids.insert(field_id, previous_event.event_id.clone());
                }
                StateBefore::Resolved(None) => {
                    state_ids.shift_remove(&field_id);
                }
                StateBefore::Unavailable => return Ok(StateBefore::Unavailable),
            }
        }
    }
    let field_ids = state_ids.keys().copied().collect::<Vec<_>>();
    let member_fields = room_state_fields::table
        .filter(room_state_fields::id.eq_any(field_ids))
        .filter(room_state_fields::event_ty.eq(StateEventType::RoomMember))
        .select((room_state_fields::id, room_state_fields::state_key))
        .load::<(i64, String)>(&mut crate::data::db())
        .await?;
    let event_ids = member_fields
        .into_iter()
        .filter_map(|(field_id, state_key)| {
            UserId::parse(state_key)
                .ok()
                .filter(|user_id| user_id.server_name() == server_name)
                .and_then(|_| state_ids.get(&field_id).cloned())
        })
        .collect::<Vec<_>>();

    #[derive(Deserialize)]
    struct MembershipEvent {
        content: MembershipEventContent,
    }

    #[derive(Deserialize)]
    struct MembershipEventContent {
        membership: MembershipState,
    }

    event_datas::table
        .filter(event_datas::event_id.eq_any(event_ids))
        .select(event_datas::json_data)
        .load::<JsonValue>(&mut crate::data::db())
        .await
        .map(|events| {
            StateBefore::Resolved(
                events
                    .into_iter()
                    .filter_map(|event| serde_json::from_value::<MembershipEvent>(event).ok())
                    .map(|event| event.content.membership)
                    .collect(),
            )
        })
        .map_err(Into::into)
}

/// The user was a joined member at this state (potentially in the past)
pub async fn user_was_joined(frame_id: i64, user_id: &UserId) -> bool {
    user_membership(frame_id, user_id)
        .await
        .map(|s| s == MembershipState::Join)
        .unwrap_or_default() // Return sensible default, i.e. false
}

/// The user was an invited or joined room member at this state (potentially
/// in the past)
pub async fn user_was_invited(frame_id: i64, user_id: &UserId) -> bool {
    user_membership(frame_id, user_id)
        .await
        .map(|s| s == MembershipState::Join || s == MembershipState::Invite)
        .unwrap_or_default() // Return sensible default, i.e. false
}

/// Checks if a given user can redact a given event
///
/// If federation is true, it allows redaction events from any user of the
/// same server as the original event sender
pub async fn user_can_redact(
    redacts: &EventId,
    sender: &UserId,
    room_id: &RoomId,
    federation: bool,
) -> AppResult<bool> {
    let redacting_event = match timeline::get_pdu(redacts).await {
        Ok(pdu) => Some(pdu),
        Err(e) if e.is_not_found() => None,
        Err(e) => return Err(e),
    };

    if let Some(pdu) = &redacting_event {
        if pdu.room_id != room_id {
            return Ok(false);
        }

        if pdu.event_ty == TimelineEventType::RoomCreate {
            return Err(MatrixError::forbidden(
                "Redacting m.room.create is not safe, forbidding.",
                None,
            )
            .into());
        }

        if pdu.event_ty == TimelineEventType::RoomServerAcl {
            return Err(MatrixError::forbidden(
                "Redacting m.room.server_acl will result in the room being inaccessible for \
    			 everyone (empty allow key), forbidding.",
                None,
            )
            .into());
        }
    }

    if let Ok(power_levels) = super::get_power_levels(room_id).await {
        Ok(power_levels.user_can_redact_event_of_other(sender)
            || power_levels.user_can_redact_own_event(sender)
                && if let Some(redacting_event) = redacting_event {
                    if federation {
                        redacting_event.sender.server_name() == sender.server_name()
                    } else {
                        redacting_event.sender == sender
                    }
                } else {
                    false
                })
    } else {
        // Falling back on m.room.create to judge power level
        if let Ok(room_create) = super::get_create(room_id).await {
            let is_creator = room_create
                .creators()
                .map(|creators| creators.contains(sender))
                .unwrap_or_else(|_| room_create.sender == sender);
            Ok(is_creator
                || redacting_event.as_ref().is_some_and(|redacting_event| {
                    if federation {
                        redacting_event.sender.server_name() == sender.server_name()
                    } else {
                        redacting_event.sender == sender
                    }
                }))
        } else {
            Err(AppError::public(
                "No m.room.power_levels or m.room.create events in database for room",
            ))
        }
    }
}

/// Whether a server is allowed to see an event through federation, based on
/// the room's history_visibility at that event's state.
#[tracing::instrument(skip(origin, room_id, event_id))]
pub async fn server_can_see_event(
    origin: &ServerName,
    room_id: &RoomId,
    event_id: &EventId,
) -> AppResult<bool> {
    let pdu = timeline::get_pdu(event_id).await?;
    if pdu.room_id != room_id {
        return Ok(false);
    }
    // MSC4354: any joined server may see an event while it is sticky, regardless of
    // history visibility.
    if crate::event::sticky::server_can_see_while_sticky(&pdu, origin).await? {
        return Ok(true);
    }
    let frame_id = match get_pdu_before_frame_id(event_id).await {
        Ok(frame_id) => frame_id,
        Err(e) if e.is_not_found() && pdu.state_key.is_none() => {
            match get_pdu_frame_id(event_id).await {
                Ok(frame_id) => frame_id,
                Err(e) if e.is_not_found() => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        Err(e) if e.is_not_found() => return Ok(false),
        Err(e) => return Err(e),
    };
    let StateBefore::Resolved(history_visibility) =
        history_visibility_before(&pdu, frame_id).await?
    else {
        return Ok(false);
    };
    let after_history_visibility =
        (pdu.event_ty == TimelineEventType::RoomHistoryVisibility).then(|| {
            pdu.get_content::<RoomHistoryVisibilityEventContent>()
                .map(|content| content.history_visibility)
                .unwrap_or(HistoryVisibility::Shared)
        });
    if history_visibility == HistoryVisibility::WorldReadable
        || after_history_visibility == Some(HistoryVisibility::WorldReadable)
    {
        return Ok(true);
    }
    let uses_shared_visibility = uses_shared_history_visibility(&history_visibility)
        || after_history_visibility
            .as_ref()
            .is_some_and(uses_shared_history_visibility);
    let StateBefore::Resolved(memberships) = server_memberships_at(&pdu, frame_id, origin).await?
    else {
        return Ok(false);
    };
    // Most federation requests come from a server that was already represented by a
    // joined member at this event. Do not walk the event DAG for that common case.
    if memberships.contains(&MembershipState::Join) {
        return Ok(true);
    }
    let joined_after = uses_shared_visibility
        && room::user::server_user_joined_after(origin, room_id, &pdu.event_id, pdu.depth).await?;

    let mut visible = history_visibility_allows(&history_visibility, None, joined_after)
        || memberships.iter().any(|membership| {
            history_visibility_allows(&history_visibility, Some(membership), joined_after)
        });

    if let Some(after_history_visibility) = after_history_visibility {
        visible |= history_visibility_allows(&after_history_visibility, None, joined_after)
            || memberships.iter().any(|membership| {
                history_visibility_allows(&after_history_visibility, Some(membership), joined_after)
            });
    }

    if pdu.event_ty == TimelineEventType::RoomMember
        && let Some(state_key) = &pdu.state_key
        && let Ok(user_id) = UserId::parse(state_key)
        && user_id.server_name() == origin
        && let Ok(content) = pdu.get_content::<RoomMemberEventContent>()
    {
        visible |=
            history_visibility_allows(&history_visibility, Some(&content.membership), joined_after);
    }

    Ok(visible)
}

#[tracing::instrument(skip(origin, user_id))]
pub async fn server_can_see_user(origin: &ServerName, user_id: &UserId) -> AppResult<bool> {
    for room_id in server_joined_rooms(origin).await? {
        if super::user::is_joined(user_id, &room_id)
            .await
            .unwrap_or(false)
        {
            return Ok(true);
        }
    }
    Ok(false)
}
#[tracing::instrument(skip(sender_id, user_id))]
pub async fn user_can_see_user(sender_id: &UserId, user_id: &UserId) -> AppResult<bool> {
    if sender_id == user_id {
        return Ok(true);
    }
    super::user::shared_rooms(vec![sender_id.to_owned(), user_id.to_owned()])
        .await
        .map(|rooms| !rooms.is_empty())
}

/// Whether a user is allowed to see an event, based on
/// the room's history_visibility at that event's state.
#[tracing::instrument(skip(user_id, event_id))]
pub async fn user_can_see_event(user_id: &UserId, event_id: &EventId) -> AppResult<bool> {
    let pdu = timeline::get_pdu(event_id).await?;
    pdu.user_can_see(user_id).await
}

/// Whether a user is allowed to see an event, based on
/// the room's history_visibility at that event's state.
#[tracing::instrument(skip(user_id, room_id))]
pub async fn user_can_see_events(user_id: &UserId, room_id: &RoomId) -> AppResult<bool> {
    if super::user::is_joined(user_id, room_id).await? {
        return Ok(true);
    }

    let history_visibility = super::get_history_visibility(room_id).await?;
    match history_visibility {
        HistoryVisibility::Invited => super::user::is_invited(user_id, room_id).await,
        HistoryVisibility::WorldReadable => Ok(true),
        _ => Ok(false),
    }
}

/// Returns the new state_hash, and the state diff from the previous room state
pub async fn save_state(
    room_id: &RoomId,
    new_compressed_events: Arc<CompressedState>,
) -> AppResult<DeltaInfo> {
    let prev_frame_id = frame_if_present(get_room_frame_id(room_id, None).await)?;

    let hash_data = utils::hash_keys(new_compressed_events.iter().map(|bytes| &bytes[..]));

    let existing = frame_if_present(get_frame_id(room_id, &hash_data).await)?;
    let new_frame_id = match existing {
        Some(frame_id) => frame_id,
        None => ensure_frame(room_id, hash_data).await?,
    };

    if Some(new_frame_id) == prev_frame_id {
        return Ok(DeltaInfo {
            frame_id: new_frame_id,
            appended: Arc::new(CompressedState::new()),
            disposed: Arc::new(CompressedState::new()),
        });
    }
    let candidate_sns: Vec<Seqnum> = new_compressed_events
        .iter()
        .map(CompressedEvent::event_sn)
        .collect();
    for chunk in candidate_sns.chunks(4_096) {
        // Retained events keep the frame published at their original position.
        // Rebinding them here would make a pre-join sync cursor see the join.
        diesel::update(
            event_points::table
                .filter(event_points::event_sn.eq_any(chunk))
                .filter(event_points::frame_id.is_null()),
        )
        .set(event_points::frame_id.eq(Some(new_frame_id)))
        .execute(&mut crate::data::db())
        .await?;
    }

    let states_parents = if let Some(prev_frame_id) = prev_frame_id {
        load_frame_info(prev_frame_id).await?
    } else {
        Vec::new()
    };

    let (appended, disposed) = if let Some(parent_state_info) = states_parents.last() {
        let appended: CompressedState = new_compressed_events
            .difference(&parent_state_info.full_state)
            .copied()
            .collect();

        let disposed: CompressedState = parent_state_info
            .full_state
            .difference(&new_compressed_events)
            .copied()
            .collect();

        (Arc::new(appended), Arc::new(disposed))
    } else {
        (new_compressed_events, Arc::new(CompressedState::new()))
    };

    if existing.is_none() {
        calc_and_save_state_delta(
            room_id,
            new_frame_id,
            appended.clone(),
            disposed.clone(),
            2, // every state change is 2 event changes on average
            states_parents,
        )
        .await?;
    };

    Ok(DeltaInfo {
        frame_id: new_frame_id,
        appended,
        disposed,
    })
}

#[tracing::instrument]
pub async fn get_user_state(
    user_id: &UserId,
    room_id: &RoomId,
) -> AppResult<Option<Vec<RawJson<AnyStrippedStateEvent>>>> {
    if let Some(state) = room_users::table
        .filter(room_users::user_id.eq(user_id))
        .filter(room_users::room_id.eq(room_id))
        .select(room_users::state_data)
        .first::<Option<JsonValue>>(&mut crate::data::db())
        .await
        .optional()?
        .flatten()
    {
        Ok(Some(serde_json::from_value(state)?))
    } else {
        Ok(None)
    }
}

/// Gets up to five servers that are likely to be in the room in the
/// distant future.
///
/// See <https://spec.matrix.org/latest/appendices/#routing>
#[tracing::instrument(level = "trace")]
pub async fn servers_route_via(room_id: &RoomId) -> AppResult<Vec<OwnedServerName>> {
    let Ok(pdu) = super::get_state(room_id, &StateEventType::RoomPowerLevels, "", None).await
    else {
        return Ok(Vec::new());
    };

    let most_powerful_user_server = pdu
        .get_content::<RoomPowerLevelsEventContent>()?
        .users
        .iter()
        .max_by_key(|(_, power)| *power)
        .and_then(|x| (*x.1 >= 50).then_some(x))
        .map(|(user, _power)| user.server_name().to_owned());

    let mut servers: Vec<OwnedServerName> = super::joined_servers(room_id)
        .await?
        .into_iter()
        .take(5)
        .collect();

    if let Some(server) = most_powerful_user_server {
        servers.insert(0, server);
        servers.truncate(5);
    }

    Ok(servers)
}

/// Returns an empty vec if not a restricted room
pub fn allowed_room_ids(join_rule: JoinRule) -> Vec<OwnedRoomId> {
    let mut room_ids = Vec::with_capacity(1);
    if let JoinRule::Restricted(r) | JoinRule::KnockRestricted(r) = join_rule {
        for rule in r.allow {
            if let AllowRule::RoomMembership(RoomMembership {
                room_id: membership,
            }) = rule
            {
                room_ids.push(membership.clone());
            }
        }
    }
    room_ids
}

#[cfg(test)]
#[path = "state/auth_batch_review_tests.rs"]
mod auth_batch_review_tests;

#[cfg(test)]
#[path = "state/gap_tests.rs"]
mod gap_tests;

#[cfg(test)]
mod invite_state_tests {
    use super::federation_invite_state_cells;
    use crate::core::events::StateEventType;

    #[test]
    fn federation_invite_state_carries_the_policy_configuration() {
        let cells = federation_invite_state_cells("@inviter:example.org");

        assert_eq!(cells[0], (StateEventType::RoomCreate, ""));
        assert!(cells.contains(&(StateEventType::RoomPowerLevels, "")));
        assert!(
            cells.contains(&(StateEventType::RoomPolicy, "")),
            "the invitee needs m.room.policy to verify the invite's policy signature"
        );
    }
}

#[cfg(test)]
mod history_visibility_tests {
    use super::{history_visibility_allows, uses_shared_history_visibility};
    use crate::core::events::room::history_visibility::HistoryVisibility;
    use crate::core::events::room::member::MembershipState;

    #[test]
    fn world_readable_allows_non_members() {
        assert!(history_visibility_allows(
            &HistoryVisibility::WorldReadable,
            None,
            false
        ));
    }

    #[test]
    fn shared_requires_a_join_at_or_after_the_event() {
        assert!(history_visibility_allows(
            &HistoryVisibility::Shared,
            Some(&MembershipState::Join),
            false
        ));
        assert!(history_visibility_allows(
            &HistoryVisibility::Shared,
            None,
            true
        ));
        assert!(!history_visibility_allows(
            &HistoryVisibility::Shared,
            None,
            false
        ));
    }

    #[test]
    fn invited_requires_invite_or_join_membership_at_the_event() {
        assert!(history_visibility_allows(
            &HistoryVisibility::Invited,
            Some(&MembershipState::Invite),
            false
        ));
        assert!(history_visibility_allows(
            &HistoryVisibility::Invited,
            Some(&MembershipState::Join),
            false
        ));
        assert!(!history_visibility_allows(
            &HistoryVisibility::Invited,
            Some(&MembershipState::Leave),
            true
        ));
    }

    #[test]
    fn joined_requires_join_membership_at_the_event() {
        assert!(history_visibility_allows(
            &HistoryVisibility::Joined,
            Some(&MembershipState::Join),
            false
        ));
        assert!(!history_visibility_allows(
            &HistoryVisibility::Joined,
            Some(&MembershipState::Invite),
            true
        ));
        assert!(!history_visibility_allows(
            &HistoryVisibility::Joined,
            Some(&MembershipState::Leave),
            true
        ));
    }

    #[test]
    fn unknown_visibility_uses_shared_semantics() {
        let visibility: HistoryVisibility = serde_json::from_str("\"future_visibility\"").unwrap();

        assert!(uses_shared_history_visibility(&visibility));
        assert!(history_visibility_allows(&visibility, None, true));
        assert!(!history_visibility_allows(&visibility, None, false));
    }
}
