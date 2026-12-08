use std::collections::HashSet;

use diesel::prelude::*;
use horme::RunQueryDsl;
use palpo_core::Seqnum;
use serde::Deserialize;

use crate::core::Direction;
use crate::core::client::relation::RelationEventsResBody;
use crate::core::events::TimelineEventType;
use crate::core::events::relation::RelationType;
use crate::core::identifiers::*;
use crate::data::room::{DbEventRelation, NewDbEventRelation};
use crate::data::schema::{event_points, event_relations, events};
use crate::event::{BatchToken, SnPduEvent};
use crate::room::timeline;
use crate::{AppResult, data};

#[derive(Clone, Debug, Deserialize)]
struct ExtractRelType {
    rel_type: RelationType,
}
#[derive(Clone, Debug, Deserialize)]
struct ExtractRelatesToEventId {
    #[serde(rename = "m.relates_to")]
    relates_to: ExtractRelType,
}

#[tracing::instrument]
pub async fn add_relation(
    room_id: &RoomId,
    event_id: &EventId,
    child_id: &EventId,
    rel_type: Option<RelationType>,
) -> AppResult<()> {
    let (event_sn, event_ty) = crate::event::get_event_sn_and_ty(event_id).await?;
    let (child_sn, child_ty) = crate::event::get_event_sn_and_ty(child_id).await?;
    data::room::add_event_relation(&NewDbEventRelation {
        room_id: room_id.to_owned(),
        event_id: event_id.to_owned(),
        event_sn,
        event_ty,
        child_id: child_id.to_owned(),
        child_sn,
        child_ty,
        rel_type: rel_type.map(|v| v.to_string()),
    })
    .await?;
    Ok(())
}

pub async fn paginate_relations_with_filter(
    user_id: &UserId,
    device_id: Option<&DeviceId>,
    room_id: &RoomId,
    target: &EventId,
    filter_event_type: Option<TimelineEventType>,
    filter_rel_type: Option<RelationType>,
    from: Option<&str>,
    to: Option<&str>,
    limit: Option<usize>,
    recurse: bool,
    dir: Direction,
) -> AppResult<RelationEventsResBody> {
    let prev_batch = from.map(|from| from.to_string());
    let raw_from_token: Option<BatchToken> = from.map(|from| from.parse()).transpose()?;
    let from = raw_from_token.unwrap_or(match dir {
        Direction::Forward => BatchToken::LIVE_MIN,
        Direction::Backward => BatchToken::LIVE_MAX,
    });
    let to: Option<BatchToken> = to.map(|to| to.parse()).transpose()?;

    // Use limit or else 10, with maximum 100
    let limit = limit
        .and_then(|u| u32::try_from(u).ok())
        .map_or(10_usize, |u| u as usize)
        .min(100);

    // Spec (v1.10) recommends depth of at least 3
    let depth: u8 = if recurse { 3 } else { 1 };

    let publication = timeline::publication::uses_publication(from)
        || to.is_some_and(timeline::publication::uses_publication);
    let (events, next_token) = if publication {
        get_publication_relations(
            user_id,
            room_id,
            target,
            filter_event_type.as_ref(),
            filter_rel_type.as_ref(),
            raw_from_token,
            from,
            to,
            dir,
            limit,
            depth,
            recurse,
        )
        .await?
    } else {
        let (events, has_more) = get_relations_paged(
            user_id,
            room_id,
            target,
            filter_event_type.as_ref(),
            filter_rel_type.as_ref(),
            from.event_sn(),
            to.map(|t| t.event_sn()),
            dir,
            limit,
            depth,
        )
        .await?;

        let legacy_max_probe = !recurse
            && (raw_from_token.is_some_and(|t| t.event_sn() == Seqnum::MAX)
                || to.is_some_and(|t| t.event_sn() == Seqnum::MAX));
        let next_token = if has_more || legacy_max_probe {
            match dir {
                Direction::Forward => events
                    .last()
                    .and_then(|(_, pdu)| pdu.event_sn.checked_add(1))
                    .map(BatchToken::new_live),
                Direction::Backward => events
                    .last()
                    .and_then(|(_, pdu)| pdu.event_sn.checked_sub(1))
                    .map(BatchToken::new_live),
            }
        } else {
            None
        };
        (events, next_token)
    };

    let mut chunk = Vec::with_capacity(events.len());
    for (_, mut pdu) in events {
        pdu.load_thread_summary_for(user_id).await;
        chunk.push(pdu.to_message_like_event_for(user_id, device_id));
    }

    Ok(RelationEventsResBody {
        chunk,
        next_batch: next_token.map(|t| t.to_string()),
        prev_batch,
        recursion_depth: if recurse { Some(depth.into()) } else { None },
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn get_relations(
    user_id: &UserId,
    room_id: &RoomId,
    event_id: &EventId,
    child_ty: Option<&TimelineEventType>,
    rel_type: Option<&RelationType>,
    from: Seqnum,
    to: Option<Seqnum>,
    dir: Direction,
    limit: usize,
) -> AppResult<Vec<(Seqnum, SnPduEvent)>> {
    let (events, _) = get_relations_paged(
        user_id, room_id, event_id, child_ty, rel_type, from, to, dir, limit, 1,
    )
    .await?;
    Ok(events)
}

/// Collect transitive child relations up to `depth` within `room_id`, preventing cycles.
/// Per Matrix v1.10 spec, traversal expands all relation types up to `depth`; callers
/// then filter the returned events by `rel_type`, `child_ty`, pagination bounds, and visibility.
async fn collect_transitive_relations(
    room_id: &RoomId,
    target: &EventId,
    depth: u8,
) -> AppResult<Vec<DbEventRelation>> {
    let mut visited: HashSet<OwnedEventId> = HashSet::from([target.to_owned()]);
    let mut frontier: Vec<OwnedEventId> = vec![target.to_owned()];
    let mut collected: Vec<DbEventRelation> = Vec::new();

    for _ in 0..depth {
        if frontier.is_empty() {
            break;
        }
        let mut level_rows: Vec<DbEventRelation> = Vec::new();
        for chunk in frontier.chunks(512) {
            let rows = event_relations::table
                .filter(event_relations::room_id.eq(room_id))
                .filter(event_relations::event_id.eq_any(chunk))
                .order_by((
                    event_relations::child_sn.asc(),
                    event_relations::child_id.asc(),
                ))
                .load::<DbEventRelation>(&mut data::db())
                .await?;
            level_rows.extend(rows);
        }
        level_rows.sort_by(|a, b| {
            a.child_sn
                .cmp(&b.child_sn)
                .then_with(|| a.child_id.cmp(&b.child_id))
        });

        let mut next_frontier = Vec::new();
        for row in level_rows {
            if visited.insert(row.child_id.clone()) {
                next_frontier.push(row.child_id.clone());
                collected.push(row);
            }
        }
        frontier = next_frontier;
    }

    Ok(collected)
}

#[allow(clippy::too_many_arguments)]
async fn get_relations_paged(
    user_id: &UserId,
    room_id: &RoomId,
    event_id: &EventId,
    child_ty: Option<&TimelineEventType>,
    rel_type: Option<&RelationType>,
    from: Seqnum,
    to: Option<Seqnum>,
    dir: Direction,
    limit: usize,
    depth: u8,
) -> AppResult<(Vec<(Seqnum, SnPduEvent)>, bool)> {
    if limit == 0 {
        return Ok((Vec::new(), false));
    }
    let child_ty_str = child_ty.map(|t| t.to_string());
    let rel_type_str = rel_type.map(|t| t.to_string());
    let forward = matches!(dir, Direction::Forward);
    let target_visible = limit.saturating_add(1);

    if depth <= 1 {
        let mut pdus = Vec::with_capacity(target_visible);
        let batch_limit = target_visible.max(32);
        let mut cursor_from = Some(from);
        let mut seen_children = HashSet::new();

        while let Some(current_from) = cursor_from {
            if (forward && to.is_some_and(|t| current_from > t))
                || (!forward && to.is_some_and(|t| current_from < t))
            {
                break;
            }
            let relations = data::room::get_event_relations(
                room_id,
                event_id,
                child_ty_str.as_deref(),
                rel_type_str.as_deref(),
                current_from,
                to,
                forward,
                batch_limit,
            )
            .await?;
            let exhausted_db = relations.len() < batch_limit;
            let last_sn = relations.last().map(|r| r.child_sn);

            for relation in relations {
                if !seen_children.insert(relation.child_id.clone()) {
                    continue;
                }
                if let Ok(mut pdu) = timeline::get_pdu(&relation.child_id).await {
                    if pdu.room_id != room_id || pdu.is_outlier || pdu.soft_failed {
                        continue;
                    }
                    if pdu.sender != user_id {
                        pdu.remove_sender_only_unsigned()?;
                    }
                    if pdu.user_can_see(user_id).await.unwrap_or(false) {
                        pdus.push((relation.child_sn, pdu));
                        if pdus.len() >= target_visible {
                            break;
                        }
                    }
                }
            }

            if pdus.len() >= target_visible || exhausted_db {
                break;
            }
            cursor_from = last_sn.and_then(|sn| {
                if forward {
                    sn.checked_add(1)
                } else {
                    sn.checked_sub(1)
                }
            });
        }

        let has_more = pdus.len() > limit;
        pdus.truncate(limit);
        return Ok((pdus, has_more));
    }

    let mut relations = collect_transitive_relations(room_id, event_id, depth).await?;
    relations.retain(|rel| {
        if let Some(expected_ty) = child_ty_str.as_deref()
            && rel.child_ty != expected_ty
        {
            return false;
        }
        if let Some(expected_rel) = rel_type_str.as_deref()
            && rel.rel_type.as_deref() != Some(expected_rel)
        {
            return false;
        }
        if forward {
            rel.child_sn >= from && to.is_none_or(|t| rel.child_sn <= t)
        } else {
            rel.child_sn <= from && to.is_none_or(|t| rel.child_sn >= t)
        }
    });

    if forward {
        relations.sort_by(|a, b| {
            a.child_sn
                .cmp(&b.child_sn)
                .then_with(|| a.child_id.cmp(&b.child_id))
        });
    } else {
        relations.sort_by(|a, b| {
            b.child_sn
                .cmp(&a.child_sn)
                .then_with(|| b.child_id.cmp(&a.child_id))
        });
    }

    let mut pdus = Vec::with_capacity(target_visible.min(relations.len()));
    for relation in relations {
        if let Ok(mut pdu) = timeline::get_pdu(&relation.child_id).await {
            if pdu.room_id != room_id || pdu.is_outlier || pdu.soft_failed {
                continue;
            }
            if pdu.sender != user_id {
                pdu.remove_sender_only_unsigned()?;
            }
            if pdu.user_can_see(user_id).await.unwrap_or(false) {
                pdus.push((relation.child_sn, pdu));
                if pdus.len() >= target_visible {
                    break;
                }
            }
        }
    }

    let has_more = pdus.len() > limit;
    pdus.truncate(limit);
    Ok((pdus, has_more))
}

/// Legacy relation tokens name absolute child identities with inclusive
/// endpoints. Keep that axis distinct from a /messages q page's signed stream.
fn relation_bound(
    token: BatchToken,
    from: bool,
    direction: Direction,
    window: &mut timeline::publication::Window,
) -> AppResult<Option<BatchToken>> {
    if let BatchToken::Live { stream_ordering } = token {
        let identity = stream_ordering.checked_abs().ok_or_else(|| {
            crate::MatrixError::invalid_param("relation identity is out of range")
        })?;
        if (direction == Direction::Forward) == from {
            window.child_lower = window.child_lower.into_iter().chain(Some(identity)).max();
        } else {
            // MAX is an inclusive last identity, hence no finite exclusive cap.
            window.child_upper = window
                .child_upper
                .into_iter()
                .chain(identity.checked_add(1))
                .min();
        }
        Ok(None)
    } else {
        timeline::publication::bound(token, from, direction, window)
    }
}

#[allow(clippy::too_many_arguments)]
async fn get_publication_relations(
    user_id: &UserId,
    room_id: &RoomId,
    target: &EventId,
    child_ty: Option<&TimelineEventType>,
    rel_type: Option<&RelationType>,
    raw_from_token: Option<BatchToken>,
    from: BatchToken,
    to: Option<BatchToken>,
    dir: Direction,
    limit: usize,
    depth: u8,
    recurse: bool,
) -> AppResult<(Vec<(Seqnum, SnPduEvent)>, Option<BatchToken>)> {
    if limit == 0 {
        return Ok((Vec::new(), None));
    }
    let mut window = timeline::publication::Window::default();
    let from = relation_bound(from, true, dir, &mut window)?;
    let to = to
        .map(|token| relation_bound(token, false, dir, &mut window))
        .transpose()?
        .flatten();
    let seek = |token: BatchToken| {
        (
            token
                .topological_ordering()
                .expect("normalized historic relation cursor"),
            token.stream_ordering(),
        )
    };
    let child_ty = child_ty.map(ToString::to_string);
    let rel_type = rel_type.map(ToString::to_string);
    let forward = matches!(dir, Direction::Forward);
    let mut pub_window = data::room::RelationPublicationWindow {
        lower: window.lower,
        upper: window.upper,
        identity_lower: window.identity_lower,
        identity_upper: window.identity_upper,
        child_lower: window.child_lower,
        child_upper: window.child_upper,
        from: from.map(seek),
        to: to.map(seek),
    };
    let target_visible = limit.saturating_add(1);

    let mut events = Vec::with_capacity(target_visible);
    let mut seen_children = HashSet::new();
    let batch_size = target_visible.max(32);
    loop {
        let (relations, next_from) = if depth <= 1 {
            let rows = data::room::get_event_relations_publication(
                room_id,
                target,
                child_ty.as_deref(),
                rel_type.as_deref(),
                pub_window,
                forward,
                batch_size,
            )
            .await?;
            let next = if rows.len() == batch_size {
                rows.last().and_then(|(_, depth, sn)| {
                    if forward {
                        Some((*depth, *sn))
                    } else if let Some(previous) = sn.checked_sub(1) {
                        Some((*depth, previous))
                    } else {
                        depth.checked_sub(1).map(|d| (d, i64::MAX))
                    }
                })
            } else {
                None
            };
            (rows.into_iter().map(|(rel, ..)| rel).collect(), next)
        } else {
            (
                filter_transitive_publication_relations(
                    room_id,
                    target,
                    depth,
                    child_ty.as_deref(),
                    rel_type.as_deref(),
                    pub_window,
                    forward,
                )
                .await?,
                None,
            )
        };

        for relation in relations {
            if !seen_children.insert(relation.child_id.clone()) {
                continue;
            }
            let mut pdu = match timeline::get_pdu(&relation.child_id).await {
                Ok(pdu) => pdu,
                Err(error) if error.is_not_found() => continue,
                Err(error) => return Err(error),
            };
            if !pdu.user_can_see(user_id).await? {
                continue;
            }
            if pdu.sender != user_id {
                pdu.remove_sender_only_unsigned()?;
            }
            events.push((relation.child_sn, pdu));
            if events.len() >= target_visible {
                break;
            }
        }

        if events.len() == target_visible {
            break;
        }
        let Some(next) = next_from else { break };
        pub_window.from = Some(next);
    }

    let has_more = events.len() > limit;
    events.truncate(limit);

    let preserve_page_cursor = !recurse
        && matches!(raw_from_token, Some(BatchToken::PublicationPage { .. }))
        && events.len() == limit;
    let next = if has_more || preserve_page_cursor {
        events.last().map(|(_, pdu)| {
            let historic = if dir == Direction::Forward {
                pdu.historic_token()
            } else {
                pdu.prev_historic_token()
            };
            BatchToken::new_publication_page_with_bounds(
                window.lower,
                window.upper,
                historic
                    .topological_ordering()
                    .expect("historic relation cursor"),
                historic.stream_ordering(),
                window.identity_lower,
                window.identity_upper,
                window.child_lower,
                window.child_upper,
            )
        })
    } else {
        None
    };
    Ok((events, next))
}

async fn filter_transitive_publication_relations(
    room_id: &RoomId,
    target: &EventId,
    depth: u8,
    child_ty: Option<&str>,
    rel_type: Option<&str>,
    window: data::room::RelationPublicationWindow,
    forward: bool,
) -> AppResult<Vec<DbEventRelation>> {
    if window
        .lower
        .zip(window.upper)
        .is_some_and(|(lower, upper)| lower >= upper)
        || window
            .identity_lower
            .zip(window.identity_upper)
            .is_some_and(|(lower, upper)| lower >= upper)
        || window
            .child_lower
            .zip(window.child_upper)
            .is_some_and(|(lower, upper)| lower >= upper)
    {
        return Ok(Vec::new());
    }

    let mut candidates = collect_transitive_relations(room_id, target, depth).await?;
    candidates.retain(|rel| {
        if let Some(expected_ty) = child_ty
            && rel.child_ty != expected_ty
        {
            return false;
        }
        if let Some(expected_rel) = rel_type
            && rel.rel_type.as_deref() != Some(expected_rel)
        {
            return false;
        }
        if let Some(lower) = window.child_lower
            && rel.child_sn < lower
        {
            return false;
        }
        if let Some(upper) = window.child_upper
            && rel.child_sn >= upper
        {
            return false;
        }
        true
    });
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let candidate_ids: Vec<OwnedEventId> = candidates.iter().map(|r| r.child_id.clone()).collect();
    let by_child_id: std::collections::HashMap<OwnedEventId, DbEventRelation> = candidates
        .into_iter()
        .map(|r| (r.child_id.clone(), r))
        .collect();

    let mut ordered_ids: Vec<(OwnedEventId, i64, Seqnum)> = Vec::new();
    for chunk in candidate_ids.chunks(512) {
        let mut query = events::table
            .filter(events::room_id.eq(room_id))
            .filter(events::id.eq_any(chunk))
            .filter(events::is_outlier.eq(false))
            .filter(events::is_rejected.eq(false))
            .filter(events::soft_failed.eq(false))
            .into_boxed();

        let mut published = event_points::table
            .filter(event_points::room_id.eq(room_id))
            .filter(event_points::live_published_sn.is_not_null())
            .select(event_points::event_id)
            .into_boxed();
        if let Some(lower) = window.lower {
            published = published.filter(event_points::live_published_sn.ge(lower));
        }
        if let Some(upper) = window.upper {
            published = published.filter(event_points::live_published_sn.lt(upper));
        }
        let live = events::stream_ordering
            .ge(0)
            .and(events::id.eq_any(published));
        if window.lower.is_none() {
            query = query.filter(live.or(events::stream_ordering.lt(0)));
        } else {
            query = query.filter(live);
        }
        if let Some(lower) = window.identity_lower {
            query = query.filter(events::stream_ordering.ge(lower));
        }
        if let Some(upper) = window.identity_upper {
            query = query.filter(events::stream_ordering.lt(upper));
        }
        if forward {
            if let Some((topo, stream)) = window.from {
                query = query.filter(
                    events::topological_ordering
                        .gt(topo)
                        .or(events::topological_ordering
                            .eq(topo)
                            .and(events::stream_ordering.gt(stream))),
                );
            }
            if let Some((topo, stream)) = window.to {
                query = query.filter(
                    events::topological_ordering
                        .lt(topo)
                        .or(events::topological_ordering
                            .eq(topo)
                            .and(events::stream_ordering.le(stream))),
                );
            }
        } else {
            if let Some((topo, stream)) = window.from {
                query = query.filter(
                    events::topological_ordering
                        .lt(topo)
                        .or(events::topological_ordering
                            .eq(topo)
                            .and(events::stream_ordering.le(stream))),
                );
            }
            if let Some((topo, stream)) = window.to {
                query = query.filter(
                    events::topological_ordering
                        .gt(topo)
                        .or(events::topological_ordering
                            .eq(topo)
                            .and(events::stream_ordering.gt(stream))),
                );
            }
        }

        let rows = query
            .select((
                events::id,
                events::topological_ordering,
                events::stream_ordering,
            ))
            .load::<(OwnedEventId, i64, Seqnum)>(&mut data::db())
            .await?;
        ordered_ids.extend(rows);
    }

    if forward {
        ordered_ids.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
    } else {
        ordered_ids.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
    }

    Ok(ordered_ids
        .into_iter()
        .filter_map(|(id, ..)| by_child_id.get(&id).cloned())
        .collect())
}

#[cfg(test)]
mod publication_tests;

// #[tracing::instrument(skip(room_id, event_ids))]
// pub fn mark_as_referenced(room_id: &RoomId, event_ids: &[OwnedEventId]) -> AppResult<()> {
// for prev in event_ids {
//     let mut key = room_id.as_bytes().to_vec();
//     key.extend_from_slice(prev.as_bytes());
//     self.referencedevents.insert(&key, &[])?;
// }

//     Ok(())
// }

// pub fn is_event_referenced(room_id: &RoomId, event_id: &EventId) -> AppResult<bool> {
// let mut key = room_id.as_bytes().to_vec();
// key.extend_from_slice(event_id.as_bytes());
// Ok(self.referencedevents.get(&key)?.is_some())
// }

#[tracing::instrument(skip(event_id))]
pub async fn mark_event_soft_failed(event_id: &EventId) -> AppResult<()> {
    data::room::set_event_soft_failed(event_id).await?;
    Ok(())
}

pub async fn is_event_soft_failed(event_id: &EventId) -> AppResult<bool> {
    Ok(data::room::is_event_soft_failed(event_id).await?)
}
