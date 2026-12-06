use std::collections::{BTreeSet, VecDeque};
use std::sync::{LazyLock, Mutex};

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

type CacheItem = LruCache<(OwnedRoomId, bool), Option<CachedSpaceHierarchySummary>>;
pub static ROOM_ID_SPACE_CHUNK_CACHE: LazyLock<Mutex<CacheItem>> =
    LazyLock::new(|| Mutex::new(LruCache::new(100)));

pub struct CachedSpaceHierarchySummary {
    summary: SpaceHierarchyParentSummary,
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

    // Snapshot the cache entry and drop the guard before any `.await` so the
    // `MutexGuard` is never held across an await point.
    enum CacheLookup {
        Miss,
        Negative,
        Hit(SpaceHierarchyParentSummary),
    }
    let lookup = {
        let mut cache = ROOM_ID_SPACE_CHUNK_CACHE.lock().unwrap();
        match cache
            .get_mut(&(current_room.to_owned(), suggested_only))
            .as_ref()
        {
            None => CacheLookup::Miss,
            Some(None) => CacheLookup::Negative,
            Some(Some(cached)) => CacheLookup::Hit(cached.summary.clone()),
        }
    };
    match lookup {
        CacheLookup::Miss => (),
        CacheLookup::Negative => return Ok(None),
        CacheLookup::Hit(cached_summary) => {
            let summary = if super::get_frame_id(current_room, None).await.is_ok() {
                build_local_room_summary(current_room, cached_summary.children_state).await
            } else {
                cached_summary
            };
            return Ok(Some(
                check_summary_accessibility(current_room, summary, identifier).await,
            ));
        }
    }

    let Ok(frame_id) = super::get_frame_id(current_room, None).await else {
        return Ok(None);
    };
    let children_pdus =
        get_stripped_space_child_events_from_frame(frame_id, suggested_only).await?;
    let summary = build_local_room_summary(current_room, children_pdus).await;

    ROOM_ID_SPACE_CHUNK_CACHE.lock().unwrap().insert(
        (current_room.to_owned(), suggested_only),
        Some(CachedSpaceHierarchySummary {
            summary: summary.clone(),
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
            ROOM_ID_SPACE_CHUNK_CACHE.lock().unwrap().insert(
                (current_room.to_owned(), suggested_only),
                Some(CachedSpaceHierarchySummary {
                    summary: body.room.clone(),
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
        // Check (and short-circuit) without holding the guard across the await.
        let should_insert = match ROOM_ID_SPACE_CHUNK_CACHE.lock() {
            Ok(mut cache) => !cache.contains_key(&(child.room_id.clone(), suggested_only)),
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

pub async fn get_room_hierarchy(
    sender_id: &UserId,
    args: &core::client::space::HierarchyReqArgs,
) -> AppResult<core::client::space::HierarchyResBody> {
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

    let mut root_via = crate::room::participating_servers(room_id, false)
        .await
        .unwrap_or_default();
    if let Ok(sn) = crate::room::server_name(room_id).await
        && sn != crate::config::server_name()
        && !root_via.contains(&sn)
    {
        root_via.push(sn);
    }

    let mut queue: VecDeque<QueueEntry> = VecDeque::from([(room_id.to_owned(), root_via, 0)]);
    let mut rooms = Vec::with_capacity(limit);
    let mut visited = BTreeSet::new();

    while let Some((current_room, via, depth)) = queue.pop_front() {
        if !visited.insert(current_room.clone()) {
            continue;
        }

        let summary = match crate::room::space::get_summary_and_children_client(
            &current_room,
            suggested_only,
            sender_id,
            &via,
        )
        .await
        {
            Ok(summary) => summary,
            Err(e) => {
                error!("failed to get space summary for {}: {}", current_room, e);
                None
            }
        };

        match (summary, &current_room == room_id) {
            (None | Some(SummaryAccessibility::Inaccessible), false) => {
                // Just ignore other unavailable or inaccessible rooms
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
                if depth < max_depth && summary.room_type.as_ref() == Some(&RoomType::Space) {
                    let children = get_parent_children_via(&summary, suggested_only);
                    for (child_room, child_via) in children.into_iter().rev() {
                        if !visited.contains(&child_room) {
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

    while queue.front().is_some_and(|(r, ..)| visited.contains(r)) {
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
    let children_state = if room_type.as_ref() == Some(&RoomType::Space) {
        let Ok(children_state) = get_stripped_space_child_events(&room_id, suggested_only).await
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
            Some(CachedSpaceHierarchySummary { summary }),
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
