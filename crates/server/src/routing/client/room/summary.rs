use std::collections::HashSet;

use futures_util::StreamExt;
use salvo::prelude::*;

use crate::core::client::room::{RoomSummaryResBody, SummaryMsc3266ReqArgs, SummaryMsc3266ResBody};
use crate::core::events::room::member::MembershipState;
use crate::core::federation::space::{
    HierarchyReqArgs, HierarchyResBody, SpaceHierarchyParentSummary, hierarchy_request,
};
use crate::core::identifiers::*;
use crate::core::space::SpaceRoomJoinRule;
use crate::room::state;
use crate::routing::prelude::*;
use crate::{GetUrlOrigin, config, data, room, sending};

/// # `GET /_matrix/client/unstable/im.nheko.summary/summary/{roomIdOrAlias}`
///
/// Returns a short description of the state of a room.
///
/// An implementation of [MSC3266](https://github.com/matrix-org/matrix-spec-proposals/pull/3266)
#[handler]
pub async fn get_summary_msc_3266(
    _aa: AuthArgs,
    args: SummaryMsc3266ReqArgs,
    depot: &mut Depot,
) -> JsonResult<SummaryMsc3266ResBody> {
    json_ok(room_summary(args, depot).await?)
}

/// # `GET /_matrix/client/v1/room_summary/{roomIdOrAlias}`
///
/// Returns a short description of the state of a room.
#[handler]
pub async fn get_summary(
    _aa: AuthArgs,
    args: SummaryMsc3266ReqArgs,
    depot: &mut Depot,
) -> JsonResult<RoomSummaryResBody> {
    json_ok(room_summary(args, depot).await?.into())
}

async fn room_summary(
    args: SummaryMsc3266ReqArgs,
    depot: &mut Depot,
) -> AppResult<SummaryMsc3266ResBody> {
    let authed = depot.authed_info().ok();
    let sender_id = authed.map(|a| a.user_id());

    let (room_id, servers) =
        room::alias::resolve_with_servers(&args.room_id_or_alias, Some(args.via.clone())).await?;

    if data::room::is_disabled(&room_id).await? {
        return Err(MatrixError::forbidden("This room is banned on this homeserver.", None).into());
    }

    if room::is_server_joined(&config::get().server_name, &room_id).await? {
        local_room_summary(&room_id, sender_id).await
    } else {
        let room = remote_room_summary_hierarchy(&room_id, &servers, sender_id).await?;

        Ok(SummaryMsc3266ResBody {
            room_id: room_id.to_owned(),
            canonical_alias: room.canonical_alias,
            avatar_url: room.avatar_url,
            guest_can_join: room.guest_can_join,
            name: room.name,
            num_joined_members: room.num_joined_members,
            topic: room.topic,
            world_readable: room.world_readable,
            join_rule: room.join_rule,
            room_type: room.room_type,
            room_version: room.room_version,
            encryption: room.encryption,
            allowed_room_ids: room.allowed_room_ids,
            membership: sender_id.is_some().then_some(MembershipState::Leave),
        })
    }
}

async fn local_room_summary(
    room_id: &RoomId,
    sender_id: Option<&UserId>,
) -> AppResult<SummaryMsc3266ResBody> {
    trace!(
        ?sender_id,
        "Sending local room summary response for {room_id:?}"
    );
    let join_rule = room::get_join_rule(room_id).await?;
    let world_readable = room::is_world_readable(room_id).await;
    let guest_can_join = room::guest_can_join(room_id).await;

    trace!("{join_rule:?}, {world_readable:?}, {guest_can_join:?}");

    require_user_can_see_summary(
        room_id,
        &join_rule.clone().into(),
        guest_can_join,
        world_readable,
        join_rule.allowed_rooms(),
        sender_id,
    )
    .await?;

    let canonical_alias = room::get_canonical_alias(room_id).await.ok().flatten();
    let name = room::get_name(room_id).await.ok();
    let topic = room::get_topic(room_id).await.ok();
    let room_type = room::get_room_type(room_id).await.ok().flatten();
    let avatar_url = room::get_avatar_url(room_id).await.ok().flatten();
    let room_version = room::get_version(room_id).await.ok();
    let encryption = room::get_encryption(room_id).await.ok();
    let num_joined_members = room::joined_member_count(room_id).await.unwrap_or(0);
    let membership = match sender_id {
        Some(sender_id) => Some(
            room::get_member(room_id, sender_id, None)
                .await
                .map_or(MembershipState::Leave, |content| content.membership),
        ),
        None => None,
    };

    Ok(SummaryMsc3266ResBody {
        room_id: room_id.to_owned(),
        canonical_alias,
        avatar_url,
        guest_can_join,
        name,
        num_joined_members,
        topic,
        world_readable,
        room_type,
        room_version,
        encryption,
        membership,
        allowed_room_ids: join_rule.allowed_rooms().map(Into::into).collect(),
        join_rule: join_rule.into(),
    })
}

/// Used by MSC3266 to fetch a room's info if we do not know about it
async fn remote_room_summary_hierarchy(
    room_id: &RoomId,
    servers: &[OwnedServerName],
    sender_id: Option<&UserId>,
) -> AppResult<SpaceHierarchyParentSummary> {
    trace!(
        ?sender_id,
        ?servers,
        "Sending remote room summary response for {room_id:?}"
    );
    let conf = crate::config::get();
    if conf.enabled_federation().is_none() {
        return Err(MatrixError::forbidden("Federation is disabled.", None).into());
    }

    if room::is_disabled(room_id).await? {
        return Err(MatrixError::forbidden(
            "Federaton of room {room_id} is currently disabled on this server.",
            None,
        )
        .into());
    }

    const MAX_REMOTE_SUMMARY_SERVERS: usize = 5;
    const REMOTE_SUMMARY_CONCURRENCY: usize = 3;

    let candidate_servers =
        select_remote_summary_servers(servers, conf, MAX_REMOTE_SUMMARY_SERVERS);
    if let Some(room_summary) = first_valid_bounded(
        candidate_servers,
        REMOTE_SUMMARY_CONCURRENCY,
        |server| async move { fetch_remote_room_summary(room_id, &server).await },
    )
    .await
    {
        return require_user_can_see_summary(
            room_id,
            &room_summary.join_rule,
            room_summary.guest_can_join,
            room_summary.world_readable,
            room_summary.allowed_room_ids.iter().map(|r| &**r),
            sender_id,
        )
        .await
        .map(|()| room_summary);
    }

    Err(MatrixError::not_found(
        "Room is unknown to this server and was unable to fetch over federation with the \
		 provided servers available",
    )
    .into())
}

fn select_remote_summary_servers(
    servers: &[OwnedServerName],
    conf: &config::ServerConfig,
    limit: usize,
) -> Vec<OwnedServerName> {
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    for server in servers {
        if selected.len() >= limit {
            break;
        }
        if server == &conf.server_name
            || !conf.federation.is_server_allowed(server)
            || conf.forbidden_remote_server_names.is_match(server.host())
            || !seen.insert(server.clone())
        {
            continue;
        }
        selected.push(server.clone());
    }
    selected
}

async fn first_valid_bounded<I, Item, T, Fut, F>(items: I, concurrency: usize, f: F) -> Option<T>
where
    I: IntoIterator<Item = Item>,
    F: FnMut(Item) -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let mut stream = futures_util::stream::iter(items)
        .map(f)
        .buffer_unordered(concurrency.max(1));
    while let Some(item) = stream.next().await {
        if item.is_some() {
            return item;
        }
    }
    None
}

async fn fetch_remote_room_summary(
    room_id: &RoomId,
    server: &ServerName,
) -> Option<SpaceHierarchyParentSummary> {
    let request = hierarchy_request(
        &server.origin().await,
        HierarchyReqArgs {
            room_id: room_id.to_owned(),
            suggested_only: false,
        },
    )
    .ok()?;
    let response = sending::send_federation_request(server, request.into_inner(), Some(15))
        .await
        .ok()?;
    trace!("{response:?}");
    let bytes = crate::utils::read_response_limited(response, 256 * 1024)
        .await
        .ok()?;
    let res_body = serde_json::from_slice::<HierarchyResBody>(&bytes).ok()?;
    if res_body.room.room_id != room_id {
        tracing::warn!(
            "Room ID {} returned does not belong to the requested room ID {}",
            res_body.room.room_id,
            room_id
        );
        return None;
    }
    Some(res_body.room)
}

async fn require_user_can_see_summary<'a, I>(
    room_id: &RoomId,
    join_rule: &SpaceRoomJoinRule,
    _guest_can_join: bool,
    world_readable: bool,
    allowed_room_ids: I,
    sender_id: Option<&UserId>,
) -> AppResult<()>
where
    I: Iterator<Item = &'a RoomId> + Send,
{
    let is_public_room = matches!(
        join_rule,
        SpaceRoomJoinRule::Public | SpaceRoomJoinRule::Knock | SpaceRoomJoinRule::KnockRestricted
    );
    match sender_id {
        Some(sender_id) => {
            let user_can_see_events = state::user_can_see_events(sender_id, room_id).await?;
            let mut user_in_allowed_restricted_room = false;
            for room in allowed_room_ids {
                if room::user::is_joined(sender_id, room)
                    .await
                    .unwrap_or(false)
                {
                    user_in_allowed_restricted_room = true;
                    break;
                }
            }

            if user_can_see_events
                || world_readable
                || is_public_room
                || user_in_allowed_restricted_room
            {
                return Ok(());
            }

            Err(MatrixError::forbidden(
                "Room is not world readable, not publicly accessible/joinable, restricted room \
				 conditions not met, and guest access is forbidden. Not allowed to see details \
				 of this room.",
                None,
            )
            .into())
        }
        None => {
            if is_public_room || world_readable {
                return Ok(());
            }

            Err(MatrixError::forbidden(
                "Room is not world readable or publicly accessible/joinable, authentication is \
				 required",
                None,
            )
            .into())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn bounded_remote_summary_returns_fast_peer_without_exceeding_concurrency() {
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));

        let result = first_valid_bounded(0..5usize, 3, |idx| {
            let active = Arc::clone(&active);
            let max_seen = Arc::clone(&max_seen);
            async move {
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(current, Ordering::SeqCst);
                let out = match idx {
                    0 => {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        Some("slow")
                    }
                    1 => None,
                    2 => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Some("fast")
                    }
                    _ => {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        None
                    }
                };
                active.fetch_sub(1, Ordering::SeqCst);
                out
            }
        });

        let winner = tokio::time::timeout(Duration::from_millis(500), result)
            .await
            .expect("fast peer should resolve without waiting on slow peer");
        assert_eq!(winner, Some("fast"));
        assert!(max_seen.load(Ordering::SeqCst) <= 3);
    }
}
