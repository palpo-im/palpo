use std::collections::{BTreeSet, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use lru_cache::LruCache;
use serde::{Deserialize, Serialize};

use crate::core::client::space::SpaceHierarchyRoomsChunk;
use crate::core::events::StateEventType;
use crate::core::events::room::join_rule::RoomJoinRulesEventContent;
use crate::core::events::space::child::{HierarchySpaceChildEvent, SpaceChildEventContent};
use crate::core::federation::space::{
    HierarchyReqArgs, HierarchyResBody, SpaceHierarchyChildSummary, SpaceHierarchyParentSummary,
    hierarchy_request,
};
use crate::core::identifiers::*;
use crate::core::room::{JoinRule, RoomType};
use crate::core::serde::RawJson;
use crate::core::space::SpaceRoomJoinRule;
use crate::core::{self, OwnedRoomId, RoomId, UserId};
use crate::event::handler;
use crate::room::state;
use crate::{AppResult, GetUrlOrigin, MatrixError};

mod pagination_token;
pub use pagination_token::PaginationToken;

use super::state::get_full_state;

const SPACE_CHUNK_CACHE_CAPACITY: usize = 512;
pub(crate) const REMOTE_SPACE_SUMMARY_TTL: Duration = Duration::from_secs(300);

type CacheItem = LruCache<(OwnedRoomId, bool), Option<CachedSpaceHierarchySummary>>;
pub static ROOM_ID_SPACE_CHUNK_CACHE: LazyLock<Mutex<CacheItem>> =
    LazyLock::new(|| Mutex::new(LruCache::new(SPACE_CHUNK_CACHE_CAPACITY)));

pub struct CachedSpaceHierarchySummary {
    summary: SpaceHierarchyParentSummary,
    state_frame_id: Option<i64>,
    cached_at: Instant,
}

impl CachedSpaceHierarchySummary {
    fn is_fresh_for(&self, current_frame_id: Option<i64>) -> bool {
        match current_frame_id {
            Some(frame_id) => self.state_frame_id == Some(frame_id),
            None => {
                self.state_frame_id.is_none() && self.cached_at.elapsed() < REMOTE_SPACE_SUMMARY_TTL
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn insert_cached_summary_for_test(
    room_id: OwnedRoomId,
    suggested_only: bool,
    summary: SpaceHierarchyParentSummary,
    state_frame_id: Option<i64>,
    age: Duration,
) {
    let cached_at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
    ROOM_ID_SPACE_CHUNK_CACHE.lock().unwrap().insert(
        (room_id, suggested_only),
        Some(CachedSpaceHierarchySummary {
            summary,
            state_frame_id,
            cached_at,
        }),
    );
}

#[derive(Clone, Debug)]
pub enum SummaryAccessibility {
    Accessible(SpaceHierarchyParentSummary),
    Inaccessible,
}

/// Identifier used to check if rooms are accessible.
#[derive(Debug)]
pub enum Identifier<'a> {
    UserId(&'a UserId),
    ServerName(&'a ServerName),
}

#[derive(Debug, Serialize, Deserialize)]
struct HierarchyCursor {
    root_room_id: OwnedRoomId,
    returned_rooms: BTreeSet<OwnedRoomId>,
    max_depth: Option<usize>,
    suggested_only: bool,
}

impl HierarchyCursor {
    fn encode(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("HierarchyCursor serializes to JSON");
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn decode(token: &str) -> Result<Self, MatrixError> {
        if token.is_empty() {
            return Err(MatrixError::invalid_param("Invalid pagination token."));
        }
        let bytes = URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|_| MatrixError::invalid_param("Invalid pagination token."))?;
        let cursor: Self = serde_json::from_slice(&bytes)
            .map_err(|_| MatrixError::invalid_param("Invalid pagination token."))?;
        if cursor.returned_rooms.is_empty() {
            return Err(MatrixError::invalid_param("Invalid pagination token."));
        }
        Ok(cursor)
    }
}

fn valid_space_child_order(order: Option<&str>) -> Option<&str> {
    order.filter(|s| s.len() <= 50 && s.bytes().all(|b| (0x20..=0x7E).contains(&b)))
}

async fn check_summary_accessibility(
    current_room: &RoomId,
    summary: SpaceHierarchyParentSummary,
    identifier: &Identifier<'_>,
) -> SummaryAccessibility {
    if is_accessible_child(
        current_room,
        &summary.join_rule,
        summary.world_readable,
        identifier,
        &summary.allowed_room_ids,
    )
    .await
    {
        SummaryAccessibility::Accessible(summary)
    } else {
        SummaryAccessibility::Inaccessible
    }
}

/// Gets the summary of a space using solely local information
pub async fn get_summary_and_children_local(
    current_room: &RoomId,
    identifier: &Identifier<'_>,
    suggested_only: bool,
) -> AppResult<Option<SummaryAccessibility>> {
    if matches!(identifier, Identifier::ServerName(_))
        && !crate::room::room_exists(current_room).await?
    {
        return Ok(None);
    }

    let current_frame_id = super::get_current_frame_id(current_room).await?;

    // Snapshot the cache entry and drop the guard before any `.await` so the
    // `MutexGuard` is never held across an await point.
    enum CacheLookup {
        Miss,
        Negative,
        Hit(SpaceHierarchyParentSummary),
    }
    let cache_key = (current_room.to_owned(), suggested_only);
    let lookup = {
        let mut cache = ROOM_ID_SPACE_CHUNK_CACHE.lock().unwrap();
        match cache.get_mut(&cache_key) {
            None => CacheLookup::Miss,
            Some(None) => CacheLookup::Negative,
            Some(Some(cached)) if cached.is_fresh_for(current_frame_id) => {
                CacheLookup::Hit(cached.summary.clone())
            }
            Some(_) => {
                cache.remove(&cache_key);
                CacheLookup::Miss
            }
        }
    };
    match lookup {
        CacheLookup::Miss => (),
        CacheLookup::Negative => return Ok(None),
        CacheLookup::Hit(cached_summary) => {
            let summary = if current_frame_id.is_some() {
                build_local_room_summary(current_room, cached_summary.children_state).await
            } else {
                cached_summary
            };
            return Ok(Some(
                check_summary_accessibility(current_room, summary, identifier).await,
            ));
        }
    }

    let Some(frame_id) = current_frame_id else {
        return Ok(None);
    };
    let children_pdus =
        get_stripped_space_child_events_from_frame(frame_id, suggested_only).await?;
    let summary = build_local_room_summary(current_room, children_pdus).await;

    ROOM_ID_SPACE_CHUNK_CACHE.lock().unwrap().insert(
        cache_key,
        Some(CachedSpaceHierarchySummary {
            summary: summary.clone(),
            state_frame_id: Some(frame_id),
            cached_at: Instant::now(),
        }),
    );

    Ok(Some(
        check_summary_accessibility(current_room, summary, identifier).await,
    ))
}

/// Gets the summary of a space using solely federation
#[tracing::instrument(level = "debug")]
async fn get_summary_and_children_federation(
    current_room: &RoomId,
    suggested_only: bool,
    user_id: &UserId,
    via: &[OwnedServerName],
) -> AppResult<Option<SummaryAccessibility>> {
    let mut res_body = None;
    for server in via {
        if server == crate::config::server_name() {
            continue;
        }
        let request = hierarchy_request(
            &server.origin().await,
            HierarchyReqArgs {
                room_id: current_room.to_owned(),
                suggested_only,
            },
        )?
        .into_inner();

        if let Ok(response) = crate::sending::send_federation_request(server, request, None).await
            && let Ok(body) = response.json::<HierarchyResBody>().await
        {
            let current_frame_id = super::get_current_frame_id(current_room)
                .await
                .ok()
                .flatten();
            ROOM_ID_SPACE_CHUNK_CACHE.lock().unwrap().insert(
                (current_room.to_owned(), suggested_only),
                Some(CachedSpaceHierarchySummary {
                    summary: body.room.clone(),
                    state_frame_id: current_frame_id,
                    cached_at: Instant::now(),
                }),
            );
            res_body = Some(body);
        }
        if res_body.is_some() {
            break;
        }
    }
    let Some(res_body) = res_body else {
        return Ok(None);
    };

    for child in res_body.children {
        let child_frame_id = super::get_current_frame_id(&child.room_id)
            .await
            .ok()
            .flatten();
        // Check (and short-circuit) without holding the guard across the await.
        let should_insert = match ROOM_ID_SPACE_CHUNK_CACHE.lock() {
            Ok(mut cache) => !cache
                .get_mut(&(child.room_id.clone(), suggested_only))
                .and_then(|entry| entry.as_ref())
                .is_some_and(|cached| cached.is_fresh_for(child_frame_id)),
            Err(_) => false,
        };
        if should_insert {
            cache_insert(child, suggested_only).await;
        }
    }

    let identifier = Identifier::UserId(user_id);
    Ok(Some(
        check_summary_accessibility(current_room, res_body.room, &identifier).await,
    ))
}

/// Simply returns the stripped m.space.child events of a room
async fn get_stripped_space_child_events(
    room_id: &RoomId,
    suggested_only: bool,
) -> AppResult<Vec<RawJson<HierarchySpaceChildEvent>>> {
    let frame_id = super::get_frame_id(room_id, None).await?;
    get_stripped_space_child_events_from_frame(frame_id, suggested_only).await
}

async fn get_stripped_space_child_events_from_frame(
    frame_id: i64,
    suggested_only: bool,
) -> AppResult<Vec<RawJson<HierarchySpaceChildEvent>>> {
    let mut candidates = Vec::new();
    for ((state_event_type, state_key), pdu) in get_full_state(frame_id).await? {
        if state_event_type != StateEventType::SpaceChild {
            continue;
        }
        let Ok(content) = pdu.get_content::<SpaceChildEventContent>() else {
            continue;
        };
        if content.via.is_empty() || (suggested_only && !content.suggested) {
            continue;
        }
        let Ok(child_room_id) = RoomId::parse(&state_key) else {
            continue;
        };
        let order = valid_space_child_order(content.order.as_deref()).map(ToOwned::to_owned);
        let create_ts = super::get_state(&child_room_id, &StateEventType::RoomCreate, "", None)
            .await
            .ok()
            .map(|create_pdu| create_pdu.origin_server_ts)
            .unwrap_or(pdu.origin_server_ts);
        candidates.push((
            order,
            create_ts,
            child_room_id,
            pdu.to_stripped_space_child_event(),
        ));
    }

    candidates.sort_by(|(ord_a, ts_a, id_a, _), (ord_b, ts_b, id_b, _)| {
        ord_a
            .is_none()
            .cmp(&ord_b.is_none())
            .then_with(|| ord_a.cmp(ord_b))
            .then_with(|| ts_a.cmp(ts_b))
            .then_with(|| id_a.cmp(id_b))
    });

    Ok(candidates.into_iter().map(|(_, _, _, ev)| ev).collect())
}

/// Gets the summary of a space using either local or remote (federation)
/// sources
pub async fn get_summary_and_children_client(
    current_room: &OwnedRoomId,
    suggested_only: bool,
    user_id: &UserId,
    via: &[OwnedServerName],
) -> AppResult<Option<SummaryAccessibility>> {
    let identifier = Identifier::UserId(user_id);

    if let Ok(Some(response)) =
        get_summary_and_children_local(current_room, &identifier, suggested_only).await
    {
        return Ok(Some(response));
    }

    get_summary_and_children_federation(current_room, suggested_only, user_id, via).await
}

async fn build_local_room_summary(
    room_id: &RoomId,
    children_state: Vec<RawJson<HierarchySpaceChildEvent>>,
) -> SpaceHierarchyParentSummary {
    let join_rule = super::get_state_content::<RoomJoinRulesEventContent>(
        room_id,
        &StateEventType::RoomJoinRules,
        "",
        None,
    )
    .await
    .map_or(JoinRule::Invite, |c: RoomJoinRulesEventContent| c.join_rule);

    let allowed_room_ids = state::allowed_room_ids(join_rule.clone());
    let join_rule: SpaceRoomJoinRule = join_rule.into();

    let name = super::get_name(room_id).await.ok();
    let topic = super::get_topic(room_id).await.ok();
    let room_type = super::get_room_type(room_id).await.ok().flatten();
    let world_readable = super::is_world_readable(room_id).await;
    let guest_can_join = super::guest_can_join(room_id).await;
    let num_joined_members = super::joined_member_count(room_id).await.unwrap_or(0);
    let canonical_alias = super::get_canonical_alias(room_id).await.ok().flatten();
    let avatar_url = super::get_avatar_url(room_id).await.ok().flatten();
    let room_version = super::get_version(room_id).await.ok();
    let encryption = super::get_encryption(room_id).await.ok();

    let children_state = if room_type.as_ref() == Some(&RoomType::Space) {
        children_state
    } else {
        Vec::new()
    };

    SpaceHierarchyParentSummary {
        canonical_alias,
        name,
        topic,
        world_readable,
        guest_can_join,
        avatar_url,
        room_type,
        children_state,
        allowed_room_ids,
        join_rule,
        room_id: room_id.to_owned(),
        num_joined_members,
        room_version,
        encryption,
    }
}

pub(crate) async fn traverse_room_hierarchy_with<F, Fut>(
    args: &core::client::space::HierarchyReqArgs,
    root_via: Vec<OwnedServerName>,
    mut fetch_summary: F,
) -> AppResult<core::client::space::HierarchyResBody>
where
    F: FnMut(OwnedRoomId, bool, Vec<OwnedServerName>) -> Fut,
    Fut: std::future::Future<Output = AppResult<Option<SummaryAccessibility>>>,
{
    type QueueEntry = (OwnedRoomId, Vec<OwnedServerName>, usize);

    if args.limit == Some(0) {
        return Err(MatrixError::invalid_param("limit must be greater than zero").into());
    }
    let limit = args.limit.unwrap_or(50).min(50);
    let max_depth = args.max_depth.unwrap_or(usize::MAX);
    let room_id = &args.room_id;
    let suggested_only = args.suggested_only;

    let mut returned_rooms = BTreeSet::new();
    if let Some(from) = &args.from {
        let cursor = HierarchyCursor::decode(from)?;
        if &cursor.root_room_id != room_id {
            return Err(MatrixError::invalid_param("Invalid pagination token.").into());
        }
        if cursor.suggested_only != suggested_only || cursor.max_depth != args.max_depth {
            return Err(MatrixError::invalid_param(
                "suggested_only and max_depth cannot change on paginated requests",
            )
            .into());
        }
        returned_rooms = cursor.returned_rooms;
    }

    let mut queue: VecDeque<QueueEntry> = VecDeque::from([(room_id.to_owned(), root_via, 0)]);
    let mut rooms = Vec::with_capacity(limit);
    let mut resolved = BTreeSet::new();
    let mut failed_vias: BTreeSet<(OwnedRoomId, BTreeSet<OwnedServerName>)> = BTreeSet::new();

    while let Some((current_room, via, depth)) = queue.pop_front() {
        if resolved.contains(&current_room) {
            continue;
        }
        let via_key: BTreeSet<OwnedServerName> = via.iter().cloned().collect();
        if failed_vias.contains(&(current_room.clone(), via_key.clone())) {
            continue;
        }

        let summary = match fetch_summary(current_room.clone(), suggested_only, via).await {
            Ok(summary) => summary,
            Err(e) => {
                error!("failed to get space summary for {}: {}", current_room, e);
                None
            }
        };

        match (summary, &current_room == room_id) {
            (None, false) => {
                // Keep `current_room` out of `resolved` so later links with alternate `via`
                // servers can still fetch its summary and traverse its subtree.
                failed_vias.insert((current_room, via_key));
            }
            (Some(SummaryAccessibility::Inaccessible), false) => {
                resolved.insert(current_room);
            }
            (None, true) => {
                return Err(
                    MatrixError::forbidden("the requested room was not found", None).into(),
                );
            }
            (Some(SummaryAccessibility::Inaccessible), true) => {
                return Err(
                    MatrixError::forbidden("the requested room is inaccessible", None).into(),
                );
            }
            (Some(SummaryAccessibility::Accessible(summary)), _) => {
                resolved.insert(current_room.clone());

                if depth < max_depth && summary.room_type.as_ref() == Some(&RoomType::Space) {
                    let children = get_parent_children_via(&summary, suggested_only);
                    for (child_room, child_via) in children.into_iter().rev() {
                        if !resolved.contains(&child_room) {
                            queue.push_front((child_room, child_via, depth + 1));
                        }
                    }
                }

                if returned_rooms.insert(current_room) {
                    rooms.push(summary_to_chunk(summary));
                }

                if rooms.len() >= limit {
                    break;
                }
            }
        }
    }

    while queue.front().is_some_and(|(r, v, _)| {
        resolved.contains(r) || failed_vias.contains(&(r.clone(), v.iter().cloned().collect()))
    }) {
        queue.pop_front();
    }

    let next_batch = (!queue.is_empty()).then(|| {
        HierarchyCursor {
            root_room_id: room_id.to_owned(),
            returned_rooms,
            max_depth: args.max_depth,
            suggested_only,
        }
        .encode()
    });

    Ok(core::client::space::HierarchyResBody { next_batch, rooms })
}

pub async fn get_room_hierarchy(
    sender_id: &UserId,
    args: &core::client::space::HierarchyReqArgs,
) -> AppResult<core::client::space::HierarchyResBody> {
    let room_id = &args.room_id;
    let mut root_via = crate::room::participating_servers(room_id, false)
        .await
        .unwrap_or_default();
    if let Ok(sn) = crate::room::server_name(room_id).await
        && sn != crate::config::server_name()
        && !root_via.contains(&sn)
    {
        root_via.push(sn);
    }

    traverse_room_hierarchy_with(
        args,
        root_via,
        |current_room, suggested_only, via| async move {
            crate::room::space::get_summary_and_children_client(
                &current_room,
                suggested_only,
                sender_id,
                &via,
            )
            .await
        },
    )
    .await
}

/// With the given identifier, checks if a room is accessible
async fn is_accessible_child(
    current_room: &RoomId,
    join_rule: &SpaceRoomJoinRule,
    world_readable: bool,
    identifier: &Identifier<'_>,
    allowed_room_ids: &[OwnedRoomId],
) -> bool {
    // Checks if ACLs allow for the server to participate
    if let Identifier::ServerName(server_name) = identifier
        && handler::acl_check(server_name, current_room).await.is_err()
    {
        return false;
    }

    if world_readable {
        return true;
    }

    if let Identifier::UserId(user_id) = identifier
        && (crate::room::user::is_joined(user_id, current_room)
            .await
            .unwrap_or(false)
            || crate::room::user::is_invited(user_id, current_room)
                .await
                .unwrap_or(false))
    {
        return true;
    }

    match join_rule {
        SpaceRoomJoinRule::Public
        | SpaceRoomJoinRule::Knock
        | SpaceRoomJoinRule::KnockRestricted => true,
        SpaceRoomJoinRule::Restricted => {
            for room in allowed_room_ids {
                let accessible = match identifier {
                    Identifier::UserId(user) => crate::room::user::is_joined(user, room)
                        .await
                        .unwrap_or(false),
                    Identifier::ServerName(server) => crate::room::is_server_joined(server, room)
                        .await
                        .unwrap_or(false),
                };
                if accessible {
                    return true;
                }
            }
            false
        }

        // Invite only, Private, or Custom join rule
        _ => false,
    }
}

/// Returns the children of a SpaceHierarchyParentSummary, making use of the
/// children_state field
pub fn get_parent_children_via(
    parent: &SpaceHierarchyParentSummary,
    suggested_only: bool,
) -> Vec<(OwnedRoomId, Vec<OwnedServerName>)> {
    let mut children: Vec<(Option<String>, usize, OwnedRoomId, Vec<OwnedServerName>)> = parent
        .children_state
        .iter()
        .enumerate()
        .filter_map(|(idx, state)| {
            let ce = RawJson::deserialize(state).ok()?;
            if ce.content.via.is_empty() || (suggested_only && !ce.content.suggested) {
                return None;
            }
            let order = valid_space_child_order(ce.content.order.as_deref()).map(ToOwned::to_owned);
            Some((order, idx, ce.state_key, ce.content.via))
        })
        .collect();

    children.sort_by(|(ord_a, idx_a, ..), (ord_b, idx_b, ..)| {
        ord_a
            .is_none()
            .cmp(&ord_b.is_none())
            .then_with(|| ord_a.cmp(ord_b))
            .then_with(|| idx_a.cmp(idx_b))
    });

    children
        .into_iter()
        .map(|(_, _, room_id, via)| (room_id, via))
        .collect()
}

async fn cache_insert(child: SpaceHierarchyChildSummary, suggested_only: bool) {
    let SpaceHierarchyChildSummary {
        canonical_alias,
        name,
        num_joined_members,
        room_id,
        topic,
        world_readable,
        guest_can_join,
        avatar_url,
        join_rule,
        room_type,
        allowed_room_ids,
        room_version,
        encryption,
    } = child;

    // A remote SpaceHierarchyChildSummary omits children_state. For child
    // subspaces we don't host locally, avoid caching an empty children_state so
    // visiting the subspace fetches its full hierarchy over federation.
    let current_frame_id = super::get_current_frame_id(&room_id).await.ok().flatten();
    let children_state = if room_type.as_ref() == Some(&RoomType::Space) {
        let Some(frame_id) = current_frame_id else {
            return;
        };
        let Ok(children_state) =
            get_stripped_space_child_events_from_frame(frame_id, suggested_only).await
        else {
            return;
        };
        children_state
    } else {
        Vec::new()
    };

    let summary = SpaceHierarchyParentSummary {
        canonical_alias,
        name,
        num_joined_members,
        topic,
        world_readable,
        guest_can_join,
        avatar_url,
        join_rule,
        room_type,
        allowed_room_ids,
        room_id: room_id.clone(),
        children_state,
        room_version,
        encryption,
    };

    if let Ok(mut cache) = ROOM_ID_SPACE_CHUNK_CACHE.lock() {
        cache.insert(
            (room_id, suggested_only),
            Some(CachedSpaceHierarchySummary {
                summary,
                state_frame_id: current_frame_id,
                cached_at: Instant::now(),
            }),
        );
    }
}

// Here because cannot implement `From` across palpo-federation-api and
// palpo-client-api types
impl From<CachedSpaceHierarchySummary> for SpaceHierarchyRoomsChunk {
    fn from(value: CachedSpaceHierarchySummary) -> Self {
        summary_to_chunk(value.summary)
    }
}

/// Here because cannot implement `From` across palpo-federation-api and
/// palpo-client-api types
#[must_use]
pub fn summary_to_chunk(summary: SpaceHierarchyParentSummary) -> SpaceHierarchyRoomsChunk {
    let SpaceHierarchyParentSummary {
        canonical_alias,
        name,
        num_joined_members,
        room_id,
        topic,
        world_readable,
        guest_can_join,
        avatar_url,
        join_rule,
        room_type,
        children_state,
        encryption,
        room_version,
        allowed_room_ids,
    } = summary;

    SpaceHierarchyRoomsChunk {
        canonical_alias,
        name,
        num_joined_members,
        room_id,
        topic,
        world_readable,
        guest_can_join,
        avatar_url,
        join_rule,
        room_type,
        children_state,
        encryption,
        room_version,
        allowed_room_ids,
    }
}

#[cfg(test)]
mod hierarchy_via_tests {
    use serde_json::json;

    use super::{SummaryAccessibility, traverse_room_hierarchy_with};
    use crate::core::client::space::HierarchyReqArgs;
    use crate::core::events::space::child::HierarchySpaceChildEvent;
    use crate::core::federation::space::SpaceHierarchyParentSummary;
    use crate::core::identifiers::*;
    use crate::core::room::RoomType;
    use crate::core::serde::RawJson;
    use crate::core::space::SpaceRoomJoinRule;

    fn child_event(child: &RoomId, via: &[&str], order: &str) -> RawJson<HierarchySpaceChildEvent> {
        serde_json::from_value(json!({
            "type": "m.space.child",
            "state_key": child,
            "sender": "@bob:local.example",
            "origin_server_ts": 1_000,
            "content": {
                "via": via,
                "order": order,
                "suggested": true
            }
        }))
        .unwrap()
    }

    fn space_summary(
        room_id: &RoomId,
        room_type: Option<RoomType>,
        children_state: Vec<RawJson<HierarchySpaceChildEvent>>,
    ) -> SpaceHierarchyParentSummary {
        SpaceHierarchyParentSummary {
            canonical_alias: None,
            name: Some(room_id.as_str().to_owned()),
            num_joined_members: 1,
            room_id: room_id.to_owned(),
            topic: None,
            world_readable: true,
            guest_can_join: false,
            avatar_url: None,
            join_rule: SpaceRoomJoinRule::Public,
            room_type,
            children_state,
            allowed_room_ids: Vec::new(),
            encryption: None,
            room_version: None,
        }
    }

    #[tokio::test]
    async fn alternate_via_link_recovers_remote_subspace_after_failed_lookup() {
        let root: OwnedRoomId = "!root:local.example".try_into().unwrap();
        let sub_a: OwnedRoomId = "!sub_a:local.example".try_into().unwrap();
        let sub_b: OwnedRoomId = "!sub_b:local.example".try_into().unwrap();
        let shared_remote: OwnedRoomId = "!shared:remote.example".try_into().unwrap();
        let remote_leaf: OwnedRoomId = "!leaf:remote.example".try_into().unwrap();
        let live_server: OwnedServerName = "live.remote.example".try_into().unwrap();

        let fetch = |room: OwnedRoomId, _suggested: bool, via: Vec<OwnedServerName>| {
            let root = root.clone();
            let sub_a = sub_a.clone();
            let sub_b = sub_b.clone();
            let shared_remote = shared_remote.clone();
            let remote_leaf = remote_leaf.clone();
            let live_server = live_server.clone();
            async move {
                let summary = if room == root {
                    Some(space_summary(
                        &root,
                        Some(RoomType::Space),
                        vec![
                            child_event(&sub_a, &["local.example"], "01"),
                            child_event(&sub_b, &["local.example"], "02"),
                        ],
                    ))
                } else if room == sub_a {
                    Some(space_summary(
                        &sub_a,
                        Some(RoomType::Space),
                        vec![child_event(&shared_remote, &["dead.remote.example"], "01")],
                    ))
                } else if room == sub_b {
                    Some(space_summary(
                        &sub_b,
                        Some(RoomType::Space),
                        vec![child_event(&shared_remote, &["live.remote.example"], "01")],
                    ))
                } else if room == shared_remote {
                    if via.contains(&live_server) {
                        Some(space_summary(
                            &shared_remote,
                            Some(RoomType::Space),
                            vec![child_event(&remote_leaf, &["live.remote.example"], "01")],
                        ))
                    } else {
                        None
                    }
                } else if room == remote_leaf && via.contains(&live_server) {
                    Some(space_summary(&remote_leaf, None, Vec::new()))
                } else {
                    None
                };
                Ok(summary.map(SummaryAccessibility::Accessible))
            }
        };

        let full = traverse_room_hierarchy_with(
            &HierarchyReqArgs {
                room_id: root.clone(),
                from: None,
                limit: None,
                max_depth: None,
                suggested_only: false,
            },
            vec!["local.example".try_into().unwrap()],
            fetch,
        )
        .await
        .unwrap();
        let ids: Vec<OwnedRoomId> = full.rooms.iter().map(|r| r.room_id.clone()).collect();
        assert_eq!(
            ids,
            vec![
                root.clone(),
                sub_a.clone(),
                sub_b.clone(),
                shared_remote.clone(),
                remote_leaf.clone(),
            ]
        );
        assert!(full.next_batch.is_none());

        // Also verify `limit=1` pagination recovers `shared_remote` and `remote_leaf` via `sub_b`.
        let mut paged = Vec::new();
        let mut from = None;
        loop {
            let res = traverse_room_hierarchy_with(
                &HierarchyReqArgs {
                    room_id: root.clone(),
                    from: from.clone(),
                    limit: Some(1),
                    max_depth: None,
                    suggested_only: false,
                },
                vec!["local.example".try_into().unwrap()],
                fetch,
            )
            .await
            .unwrap();
            assert_eq!(res.rooms.len(), 1);
            paged.push(res.rooms[0].room_id.clone());
            from = res.next_batch;
            if from.is_none() {
                break;
            }
        }
        assert_eq!(paged, ids);
    }
}
