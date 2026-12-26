use std::borrow::Cow;
use std::collections::BTreeSet;

use diesel::prelude::*;
use horme::RunQueryDsl;
use indexmap::IndexMap;

use super::batch::{CHUNK_SIZE, PduBatch};
use crate::core::client::filter::{RoomEventFilter, UrlFilter};
use crate::core::identifiers::*;
use crate::core::{Direction, Seqnum};
use crate::data::schema::*;
use crate::event::BatchToken;
use crate::{AppResult, SnPduEvent, data, utils};

/// Returns an iterator over all PDUs in a room.
pub async fn load_all_pdus(
    user_id: Option<&UserId>,
    room_id: &RoomId,
    until_tk: Option<BatchToken>,
) -> AppResult<IndexMap<i64, SnPduEvent>> {
    load_pdus_forward(user_id, room_id, None, until_tk, None, usize::MAX).await
}

pub async fn load_pdus_forward(
    user_id: Option<&UserId>,
    room_id: &RoomId,
    since_tk: Option<BatchToken>,
    until_tk: Option<BatchToken>,
    filter: Option<&RoomEventFilter>,
    limit: usize,
) -> AppResult<IndexMap<i64, SnPduEvent>> {
    load_pdus(
        user_id,
        room_id,
        since_tk,
        until_tk,
        limit,
        filter,
        Direction::Forward,
    )
    .await
}
pub async fn load_pdus_backward(
    user_id: Option<&UserId>,
    room_id: &RoomId,
    since_tk: Option<BatchToken>,
    until_tk: Option<BatchToken>,
    filter: Option<&RoomEventFilter>,
    limit: usize,
) -> AppResult<IndexMap<i64, SnPduEvent>> {
    load_pdus(
        user_id,
        room_id,
        since_tk,
        until_tk,
        limit,
        filter,
        Direction::Backward,
    )
    .await
}

/// Select and seek a live sync window by publication. Historical backfill uses
/// the separate topological reader; event identities remain unchanged.
pub async fn load_pdus_backward_captured(
    user_id: Option<&UserId>,
    room_id: &RoomId,
    since_tk: Option<BatchToken>,
    until_tk: Option<BatchToken>,
    filter: Option<&RoomEventFilter>,
    limit: usize,
) -> AppResult<IndexMap<i64, SnPduEvent>> {
    load_pdus_backward_captured_with_ignored(
        user_id, room_id, since_tk, until_tk, filter, limit, None,
    )
    .await
}

pub async fn load_pdus_backward_captured_with_ignored(
    user_id: Option<&UserId>,
    room_id: &RoomId,
    since_tk: Option<BatchToken>,
    until_tk: Option<BatchToken>,
    filter: Option<&RoomEventFilter>,
    limit: usize,
    ignored_users: Option<&BTreeSet<OwnedUserId>>,
) -> AppResult<IndexMap<i64, SnPduEvent>> {
    load_pdus_with_publication_bound(
        user_id,
        room_id,
        since_tk,
        until_tk,
        limit,
        filter,
        (
            Direction::Backward,
            Some(
                until_tk.map_or(Seqnum::MIN, |token| token.stream_ordering())
                    ..since_tk.map_or(Seqnum::MAX, |token| token.stream_ordering()),
            ),
        ),
        ignored_users,
    )
    .await
}

/// Returns an iterator over all events and their tokens in a room that happened before the
/// event with id `until` in reverse-chronological order.
/// Skips events before user joined the room.
#[tracing::instrument]
pub async fn load_pdus(
    user_id: Option<&UserId>,
    room_id: &RoomId,
    since_tk: Option<BatchToken>,
    until_tk: Option<BatchToken>,
    limit: usize,
    filter: Option<&RoomEventFilter>,
    dir: Direction,
) -> AppResult<IndexMap<Seqnum, SnPduEvent>> {
    load_pdus_with_publication_bound(
        user_id,
        room_id,
        since_tk,
        until_tk,
        limit,
        filter,
        (dir, None),
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn load_pdus_with_publication_bound(
    user_id: Option<&UserId>,
    room_id: &RoomId,
    since_tk: Option<BatchToken>,
    until_tk: Option<BatchToken>,
    limit: usize,
    filter: Option<&RoomEventFilter>,
    (dir, publication_window): (Direction, Option<std::ops::Range<Seqnum>>),
    ignored_users_override: Option<&BTreeSet<OwnedUserId>>,
) -> AppResult<IndexMap<Seqnum, SnPduEvent>> {
    let mut list: IndexMap<Seqnum, SnPduEvent> = IndexMap::with_capacity(limit.clamp(10, 100));
    let ignored_users: Option<Cow<'_, BTreeSet<OwnedUserId>>> = match ignored_users_override {
        Some(set) => Some(Cow::Borrowed(set)),
        None => match user_id {
            Some(user_id) => Some(Cow::Owned(crate::user::ignored_users(user_id).await)),
            None => None,
        },
    };
    let mut offset = 0;
    let mut start_sn = if dir == Direction::Forward {
        0
    } else {
        // Use the max sn observed in the events table for this room as a safer
        // upper bound than data::curr_sn() (which can be stale relative to writes
        // from other sessions when sequence caching is enabled).
        let max_in_room: Option<Seqnum> = if publication_window.is_some() {
            publication_window
                .as_ref()
                .map(|window| window.end.saturating_sub(1))
        } else {
            events::table
                .filter(events::room_id.eq(room_id))
                .select(diesel::dsl::max(events::sn))
                .first::<Option<Seqnum>>(&mut crate::data::db())
                .await?
        };
        match max_in_room {
            Some(sn) => sn + 1,
            None => data::curr_sn().await.unwrap_or(0) + 1,
        }
    };

    while list.len() < limit {
        let mut query = events::table
            .filter(events::room_id.eq(room_id))
            .filter(events::is_outlier.eq(false))
            .filter(events::soft_failed.eq(false))
            .into_boxed();
        if let Some(window) = &publication_window {
            // Selection and internal seeks use the same publication clock.
            // The identity column is returned unchanged for PDU metadata.
            query = query.filter(
                events::stream_ordering.ge(0).and(
                    events::id.eq_any(
                        event_points::table
                            .filter(event_points::room_id.eq(room_id))
                            .filter(event_points::live_published_sn.ge(window.start))
                            .filter(event_points::live_published_sn.lt(window.end))
                            .select(event_points::event_id),
                    ),
                ),
            );
        } else if dir == Direction::Forward {
            if let Some(since_tk) = since_tk {
                query = query.filter(events::stream_ordering.ge(since_tk.stream_ordering()));
            }
            if let Some(until_tk) = until_tk {
                query = query.filter(events::stream_ordering.lt(until_tk.stream_ordering()));
            }
        } else {
            if let Some(since_tk) = since_tk {
                query = query.filter(events::stream_ordering.lt(since_tk.stream_ordering()));
            }
            if let Some(until_tk) = until_tk {
                query = query.filter(events::stream_ordering.ge(until_tk.stream_ordering()));
            }
        }

        if let Some(filter) = filter {
            if let Some(url_filter) = &filter.url_filter {
                match url_filter {
                    UrlFilter::EventsWithUrl => query = query.filter(events::contains_url.eq(true)),
                    UrlFilter::EventsWithoutUrl => {
                        query = query.filter(events::contains_url.eq(false))
                    }
                }
            }
            if !filter.not_types.is_empty() {
                query = query.filter(
                    diesel::dsl::sql::<diesel::sql_types::Bool>("NOT (events.ty LIKE ANY(")
                        .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(
                            crate::event::search::event_type_like_patterns(&filter.not_types),
                        )
                        .sql("))"),
                );
            }
            if !filter.not_rooms.is_empty() {
                query = query.filter(events::room_id.ne_all(&filter.not_rooms));
            }
            if let Some(rooms) = &filter.rooms {
                query = query.filter(events::room_id.eq_any(rooms));
            }
            if let Some(senders) = &filter.senders {
                query = query.filter(events::sender_id.eq_any(senders));
            }
            if !filter.not_senders.is_empty() {
                query = query.filter(events::sender_id.ne_all(&filter.not_senders));
            }
            if let Some(types) = &filter.types {
                query = query.filter(
                    diesel::dsl::sql::<diesel::sql_types::Bool>("events.ty LIKE ANY(")
                        .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(
                            crate::event::search::event_type_like_patterns(types),
                        )
                        .sql(")"),
                );
            }
        }
        // Stored auth/state and events awaiting DAG recovery are not delivered
        // until they pass timeline promotion. Soft-failed events remain hidden.
        let position = diesel::dsl::sql::<diesel::sql_types::BigInt>(
            if publication_window.is_some() {
                "(SELECT live_published_sn FROM event_points WHERE event_points.event_id = events.id)"
            } else {
                "events.sn"
            },
        );
        let events: Vec<(OwnedEventId, Seqnum, Seqnum)> = if dir == Direction::Forward {
            query
                .filter(events::sn.gt(start_sn))
                .filter(events::is_rejected.eq(false))
                .order((events::stream_ordering.asc(), events::sn.asc()))
                .offset(offset)
                .limit(utils::usize_to_i64(limit))
                .select((events::id, events::sn, position))
                .load::<(OwnedEventId, Seqnum, Seqnum)>(&mut crate::data::db())
                .await?
                .into_iter()
                .collect()
        } else {
            query
                .filter(position.clone().lt(start_sn))
                .filter(events::is_rejected.eq(false))
                .order(position.clone().desc())
                .limit(utils::usize_to_i64(limit))
                .select((events::id, events::sn, position))
                .load::<(OwnedEventId, Seqnum, Seqnum)>(&mut crate::data::db())
                .await?
                .into_iter()
                .collect()
        };
        if events.is_empty() {
            break;
        }
        let count = events.len();
        if dir == Direction::Forward {
            offset += count as i64;
        } else {
            start_sn = if let Some(sn) = events.iter().map(|(_, _, position)| position).min() {
                *sn
            } else {
                break;
            };
        }
        'page: for chunk in events.chunks(CHUNK_SIZE) {
            // Preserve the ordered per-event error path if prefetch fails.
            let mut batch = PduBatch::load(chunk.iter().map(|(id, ..)| id.as_ref()))
                .await
                .ok();
            let mut viewer = super::batch::viewer_for_chunk(user_id, room_id, chunk).await;
            for (event_id, event_sn, _) in chunk {
                let loaded = match &mut batch {
                    Some(batch) => batch.take(event_id).await,
                    None => super::get_pdu(event_id).await,
                };
                match loaded {
                    Ok(mut pdu) => {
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
                        if let Some(viewer) = &mut viewer {
                            let visible = viewer.allows(&pdu).await;
                            let visible = if publication_window.is_some() {
                                visible?
                            } else {
                                visible.unwrap_or(false)
                            };
                            if !visible {
                                continue;
                            }
                        }
                        if let Some(ignored_users) = &ignored_users
                            && crate::event::is_ignored_pdu_by_ignored_users(&pdu, ignored_users)
                        {
                            continue;
                        }
                        if let Some(viewer) = &mut viewer {
                            if pdu.sender != viewer.user() {
                                pdu.remove_sender_only_unsigned()?;
                            }
                            let membership = viewer.add_membership(&mut pdu).await;
                            if publication_window.is_some() {
                                membership?;
                            }
                            pdu.load_thread_summary_for(viewer.user()).await;
                        }
                        let _ = pdu.add_age();
                        list.insert(*event_sn, pdu);
                        if list.len() >= limit {
                            break 'page;
                        }
                    }
                    Err(e) => {
                        if publication_window.is_some() && !e.is_not_found() {
                            return Err(e);
                        }
                        warn!(
                            "load_pdus: failed to get_pdu for event {} sn={} in room {}: {}",
                            event_id, event_sn, room_id, e
                        );
                    }
                }
            }
        }
        if dir == Direction::Forward && count < limit {
            break;
        }
    }
    Ok(list)
}
