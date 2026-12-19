use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{LazyLock, Mutex, OnceLock};

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use lru_cache::LruCache;
use serde::de::DeserializeOwned;

use crate::appservice::RegistrationInfo;
use crate::core::directory::RoomTypeFilter;
use crate::core::events::StateEventType;
use crate::core::events::room::avatar::RoomAvatarEventContent;
use crate::core::events::room::canonical_alias::RoomCanonicalAliasEventContent;
use crate::core::events::room::create::RoomCreateEventContent;
use crate::core::events::room::encryption::RoomEncryptionEventContent;
use crate::core::events::room::guest_access::{GuestAccess, RoomGuestAccessEventContent};
use crate::core::events::room::history_visibility::{
    HistoryVisibility, RoomHistoryVisibilityEventContent,
};
use crate::core::events::room::join_rule::RoomJoinRulesEventContent;
use crate::core::events::room::member::{MembershipState, RoomMemberEventContent};
use crate::core::events::room::name::RoomNameEventContent;
use crate::core::events::room::power_levels::{RoomPowerLevels, RoomPowerLevelsEventContent};
use crate::core::events::room::topic::RoomTopicEventContent;
use crate::core::identifiers::*;
use crate::core::room::{JoinRule, RoomType};
use crate::core::room_version_rules::RoomVersionRules;
use crate::core::state::events::RoomCreateEvent;
use crate::core::{Seqnum, UnixMillis};
use crate::data::diesel_exists;
use crate::data::room::{DbRoomCurrent, NewDbRoom};
use crate::data::schema::*;
use crate::{
    AppError, AppResult, IsRemoteOrLocal, RoomMutexGuard, RoomMutexMap, SnPduEvent, config, data,
    membership, room, utils,
};

pub mod alias;
pub use alias::*;
pub mod auth_chain;
mod current;
pub mod directory;
pub mod lazy_loading;
pub mod pdu_metadata;
pub mod policy;
pub mod receipt;
pub mod space;
pub mod state;
pub mod timeline;
pub mod typing;
pub mod user;
pub use current::*;
pub mod push_action;
pub mod thread;
pub use state::get_room_frame_id as get_frame_id;

pub async fn lock_state(room_id: &RoomId) -> RoomMutexGuard {
    static ROOM_STATE_MUTEX: OnceLock<RoomMutexMap> = OnceLock::new();
    ROOM_STATE_MUTEX
        .get_or_init(Default::default)
        .lock(room_id)
        .await
}

pub async fn create_room(new_room: NewDbRoom) -> AppResult<OwnedRoomId> {
    diesel::insert_into(rooms::table)
        .values(&new_room)
        .execute(&mut crate::data::db())
        .await?;
    Ok(new_room.id)
}

pub async fn ensure_room(id: &RoomId, room_version_id: &RoomVersionId) -> AppResult<OwnedRoomId> {
    if room_exists(id).await? {
        Ok(id.to_owned())
    } else {
        create_room(NewDbRoom {
            id: id.to_owned(),
            version: room_version_id.to_string(),
            is_public: false,
            min_depth: 0,
            has_auth_chain_index: false,
            created_at: UnixMillis::now(),
        })
        .await
    }
}

/// Checks if a room exists.
pub async fn room_exists(room_id: &RoomId) -> AppResult<bool> {
    diesel_exists!(
        rooms::table.filter(rooms::id.eq(room_id)),
        &mut crate::data::db()
    )
    .map_err(Into::into)
}

pub async fn get_room_sn(room_id: &RoomId) -> AppResult<Seqnum> {
    let room_sn = rooms::table
        .filter(rooms::id.eq(room_id))
        .select(rooms::sn)
        .first::<Seqnum>(&mut crate::data::db())
        .await?;
    Ok(room_sn)
}

/// Returns the room's version.
pub async fn get_version(room_id: &RoomId) -> AppResult<RoomVersionId> {
    if let Some(room_version) = rooms::table
        .find(room_id)
        .select(rooms::version)
        .first::<String>(&mut crate::data::db())
        .await
        .optional()?
    {
        return Ok(RoomVersionId::try_from(&*room_version)?);
    }
    let create_event_content =
        get_state_content::<RoomCreateEventContent>(room_id, &StateEventType::RoomCreate, "", None)
            .await?;
    Ok(create_event_content.room_version)
}

pub async fn get_current_frame_id(room_id: &RoomId) -> AppResult<Option<i64>> {
    rooms::table
        .find(room_id)
        .select(rooms::state_frame_id)
        .first(&mut crate::data::db())
        .await
        .optional()
        .map(|v| v.flatten())
        .map_err(Into::into)
}

pub async fn is_disabled(room_id: &RoomId) -> AppResult<bool> {
    rooms::table
        .filter(rooms::id.eq(room_id))
        .select(rooms::disabled)
        .first(&mut crate::data::db())
        .await
        .map_err(Into::into)
}

pub async fn disable_room(room_id: &RoomId, disabled: bool) -> AppResult<()> {
    diesel::update(rooms::table.filter(rooms::id.eq(room_id)))
        .set(rooms::disabled.eq(disabled))
        .execute(&mut crate::data::db())
        .await
        .map(|_| ())
        .map_err(Into::into)
}

pub async fn update_currents(room_id: &RoomId) -> AppResult<()> {
    let state_events = match get_current_frame_id(room_id).await? {
        Some(frame_id) => state::load_frame_info(frame_id)
            .await?
            .last()
            .map(|info| utils::usize_to_i64(info.full_state.len()))
            .unwrap_or_default(),
        None => 0,
    };

    let mut conn = crate::data::db();
    let membership_counts = room_users::table
        .filter(room_users::room_id.eq(room_id))
        .group_by((room_users::membership, room_users::user_server_id))
        .select((
            room_users::membership,
            room_users::user_server_id,
            diesel::dsl::count_star(),
        ))
        .load::<(String, OwnedServerName, i64)>(&mut conn)
        .await?;
    let membership_count = |membership: &str| {
        membership_counts
            .iter()
            .filter_map(|(state, _, count)| (state == membership).then_some(*count))
            .sum()
    };

    let local_users_in_room = membership_counts
        .iter()
        .find_map(|(state, server_name, count)| {
            (state == MembershipState::Join.as_str() && server_name == &config::get().server_name)
                .then_some(*count)
        })
        .unwrap_or_default();
    let completed_delta_stream_id = data::curr_sn().await?;

    let current = DbRoomCurrent {
        room_id: room_id.to_owned(),
        state_events,
        joined_members: membership_count(MembershipState::Join.as_str()),
        invited_members: membership_count(MembershipState::Invite.as_str()),
        left_members: membership_count(MembershipState::Leave.as_str()),
        banned_members: membership_count(MembershipState::Ban.as_str()),
        knocked_members: membership_count(MembershipState::Knock.as_str()),
        local_users_in_room,
        completed_delta_stream_id,
    };
    diesel::insert_into(stats_room_currents::table)
        .values(&current)
        .on_conflict(stats_room_currents::room_id)
        .do_update()
        .set(&current)
        .execute(&mut conn)
        .await?;

    Ok(())
}

pub async fn update_joined_servers(room_id: &RoomId) -> AppResult<()> {
    let joined_servers = room_users::table
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::membership.eq("join"))
        .select(room_users::user_id)
        .distinct()
        .load::<OwnedUserId>(&mut crate::data::db())
        .await?
        .into_iter()
        .map(|user_id| user_id.server_name().to_owned())
        .collect::<HashSet<OwnedServerName>>()
        .into_iter()
        .collect::<Vec<_>>();

    diesel::delete(
        room_joined_servers::table
            .filter(room_joined_servers::room_id.eq(room_id))
            .filter(room_joined_servers::server_id.ne_all(&joined_servers)),
    )
    .execute(&mut crate::data::db())
    .await?;

    for joined_server in joined_servers {
        if data::room::add_joined_server(room_id, &joined_server).await?
            && joined_server != config::get().server_name
        {
            // MSC4354: a newly joined server must be sent our own unexpired sticky events.
            // They are queued durably, so a failure here is only a failure to enqueue.
            if let Err(e) =
                crate::event::sticky::push_own_to_new_server(room_id, &joined_server).await
            {
                warn!(%room_id, server = %joined_server, error = ?e, "failed to queue sticky events for newly joined server");
            }
        }
    }
    Ok(())
}
pub async fn get_our_real_users(room_id: &RoomId) -> AppResult<Vec<OwnedUserId>> {
    room_users::table
        .inner_join(users::table.on(users::id.eq(room_users::user_id)))
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::membership.eq("join"))
        .filter(users::is_local.eq(true))
        .filter(users::server_name.eq(config::server_name()))
        .filter(users::deactivated_at.is_null())
        .filter(users::locked_at.is_null())
        .filter(users::suspended_at.is_null())
        .select(room_users::user_id)
        .load::<OwnedUserId>(&mut crate::data::db())
        .await
        .map_err(Into::into)
}

const APPSERVICE_IN_ROOM_CACHE_CAPACITY: usize = 8192;

#[derive(Clone, Copy, Debug)]
struct CachedAppserviceMembership {
    state_frame_id: i64,
    in_room: bool,
}

static FRAME_APPSERVICE_IN_ROOM_CACHE: LazyLock<
    Mutex<LruCache<(OwnedRoomId, String), CachedAppserviceMembership>>,
> = LazyLock::new(|| Mutex::new(LruCache::new(APPSERVICE_IN_ROOM_CACHE_CAPACITY)));

pub async fn appservice_in_room(
    room_id: &RoomId,
    appservice: &RegistrationInfo,
) -> AppResult<bool> {
    AppserviceRoom::new(room_id).includes(appservice).await
}

/// Single-append snapshot. Never share this across events, since aliases and
/// membership can change independently.
struct AppserviceRoom<'a> {
    room_id: &'a RoomId,
    frame: tokio::sync::OnceCell<Option<i64>>,
    users: tokio::sync::OnceCell<Vec<String>>,
    aliases: tokio::sync::OnceCell<Vec<OwnedRoomAliasId>>,
}

impl<'a> AppserviceRoom<'a> {
    fn new(room_id: &'a RoomId) -> Self {
        Self {
            room_id,
            frame: Default::default(),
            users: Default::default(),
            aliases: Default::default(),
        }
    }

    async fn matches_alias(&self, appservice: &RegistrationInfo) -> bool {
        self.aliases
            .get_or_init(|| async {
                let mut aliases = local_aliases_for_room(self.room_id)
                    .await
                    .unwrap_or_default();
                if let Ok(&Some(frame)) = self
                    .frame
                    .get_or_try_init(|| get_current_frame_id(self.room_id))
                    .await
                    && let Ok(content) = state::get_state_content::<RoomCanonicalAliasEventContent>(
                        frame,
                        &StateEventType::RoomCanonicalAlias,
                        "",
                    )
                    .await
                {
                    aliases.extend(content.alias);
                    aliases.extend(content.alt_aliases);
                }
                aliases
            })
            .await
            .iter()
            .any(|alias| appservice.aliases.is_match(alias.as_str()))
    }

    async fn includes(&self, appservice: &RegistrationInfo) -> AppResult<bool> {
        let room_id = self.room_id;
        let current_frame_id = *self
            .frame
            .get_or_try_init(|| get_current_frame_id(room_id))
            .await?;
        if let Some(frame_id) = current_frame_id {
            let cached = FRAME_APPSERVICE_IN_ROOM_CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&(room_id.to_owned(), appservice.registration.id.clone()))
                .copied();
            if let Some(entry) = cached
                && entry.state_frame_id == frame_id
            {
                return Ok(entry.in_room);
            }
        }

        let bridge_user_id = UserId::parse_with_server_name(
            appservice.registration.sender_localpart.as_str(),
            &config::get().server_name,
        )
        .ok();

        let bridge_user_joined = match bridge_user_id.as_ref() {
            Some(id) => user::is_joined(id, room_id).await.unwrap_or(false),
            None => false,
        };

        let in_room = bridge_user_joined || {
            let user_ids = self
                .users
                .get_or_try_init(|| async {
                    room_users::table
                        .filter(room_users::room_id.eq(room_id))
                        .filter(room_users::membership.eq("join"))
                        .select(room_users::user_id)
                        .load::<String>(&mut crate::data::db())
                        .await
                })
                .await?;
            user_ids
                .iter()
                .any(|user_id| appservice.users.is_match(user_id.as_str()))
        };

        if let Some(frame_id) = current_frame_id {
            FRAME_APPSERVICE_IN_ROOM_CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    (room_id.to_owned(), appservice.registration.id.clone()),
                    CachedAppserviceMembership {
                        state_frame_id: frame_id,
                        in_room,
                    },
                );
        }

        Ok(in_room)
    }
}

pub async fn is_room_exists(room_id: &RoomId) -> AppResult<bool> {
    diesel_exists!(
        rooms::table.filter(rooms::id.eq(room_id)).select(rooms::id),
        &mut crate::data::db()
    )
    .map_err(Into::into)
}
pub async fn should_join_on_remote_servers(
    sender_id: &UserId,
    room_id: &RoomId,
    servers: &[OwnedServerName],
) -> AppResult<(bool, Vec<OwnedServerName>)> {
    if room_id.is_local() {
        return Ok((false, vec![]));
    }
    if !is_server_joined(&config::get().server_name, room_id)
        .await
        .unwrap_or(false)
    {
        return Ok((true, servers.to_vec()));
    }
    let Ok(join_rule) = room::get_join_rule(room_id).await else {
        return Ok((true, servers.to_vec()));
    };

    if !join_rule.is_restricted() {
        return Ok((false, servers.to_vec()));
    }
    // For restricted rooms: if any LOCAL user on this server can authorize the join,
    // we can do the join locally. Otherwise we need to delegate to remote servers
    // that have a user who can authorize.
    let local_users =
        membership::get_users_can_issue_invite(room_id, sender_id, &join_rule.restriction_rooms())
            .await?;
    let local_server = &config::get().server_name;
    let has_local_authorizer = local_users.iter().any(|u| u.server_name() == local_server);
    if has_local_authorizer {
        return Ok((false, vec![]));
    }
    // No local authorizer — find remote servers that have users who could authorize.
    // Look at ALL joined users (not just local ones) to find candidate servers.
    let mut allowed_servers: Vec<OwnedServerName> = Vec::new();
    if let Ok(joined) = room::joined_users(room_id, None).await {
        for u in joined {
            let server = u.server_name();
            if server == local_server {
                continue;
            }
            if !allowed_servers
                .iter()
                .any(|s| s.as_str() == server.as_str())
            {
                allowed_servers.push(server.to_owned());
            }
        }
    }
    if let Ok(room_server) = room_id.server_name() {
        let room_server = room_server.to_owned();
        if !allowed_servers.contains(&room_server) {
            allowed_servers.push(room_server);
        }
    }
    // Also include any servers passed in by the caller (e.g., from `via` query).
    for s in servers {
        if s.as_str() != local_server.as_str()
            && !allowed_servers.iter().any(|x| x.as_str() == s.as_str())
        {
            allowed_servers.push(s.clone());
        }
    }
    Ok((true, allowed_servers))
}
pub async fn is_server_joined(server: &ServerName, room_id: &RoomId) -> AppResult<bool> {
    let query = room_joined_servers::table
        .filter(room_joined_servers::room_id.eq(room_id))
        .filter(room_joined_servers::server_id.eq(server));
    diesel_exists!(query, &mut crate::data::db()).map_err(Into::into)
}
pub async fn joined_servers(room_id: &RoomId) -> AppResult<Vec<OwnedServerName>> {
    room_joined_servers::table
        .filter(room_joined_servers::room_id.eq(room_id))
        .select(room_joined_servers::server_id)
        .load::<OwnedServerName>(&mut crate::data::db())
        .await
        .map_err(Into::into)
}
pub async fn has_any_other_server(room_id: &RoomId, server: &ServerName) -> AppResult<bool> {
    let query = room_joined_servers::table
        .filter(room_joined_servers::room_id.eq(room_id))
        .filter(room_joined_servers::server_id.ne(server));
    diesel_exists!(query, &mut crate::data::db()).map_err(Into::into)
}

#[tracing::instrument(level = "trace")]
pub async fn lookup_servers(room_id: &RoomId) -> AppResult<Vec<OwnedServerName>> {
    room_lookup_servers::table
        .filter(room_lookup_servers::room_id.eq(room_id))
        .select(room_lookup_servers::server_id)
        .load::<OwnedServerName>(&mut crate::data::db())
        .await
        .map_err(Into::into)
}

pub async fn joined_member_count(room_id: &RoomId) -> AppResult<u64> {
    let mut conn = crate::data::db();
    let count = stats_room_currents::table
        .find(room_id)
        .select(stats_room_currents::joined_members)
        .first::<i64>(&mut conn)
        .await
        .optional()?;
    // Rooms whose state has not changed since statistics were introduced have no row yet;
    // count their members directly rather than reporting an empty room.
    let count = match count {
        Some(count) => count,
        None => {
            room_users::table
                .filter(room_users::room_id.eq(room_id))
                .filter(room_users::membership.eq(MembershipState::Join.as_str()))
                .count()
                .get_result::<i64>(&mut conn)
                .await?
        }
    };
    Ok(count.max(0) as u64)
}

#[tracing::instrument]
pub async fn invited_member_count(room_id: &RoomId) -> AppResult<u64> {
    stats_room_currents::table
        .find(room_id)
        .select(stats_room_currents::invited_members)
        .first::<i64>(&mut crate::data::db())
        .await
        .optional()
        .map(|c| c.unwrap_or_default() as u64)
        .map_err(Into::into)
}

pub async fn joined_users(room_id: &RoomId, until_sn: Option<i64>) -> AppResult<Vec<OwnedUserId>> {
    get_state_users(room_id, &MembershipState::Join, until_sn).await
}
pub async fn invited_users(room_id: &RoomId, until_sn: Option<i64>) -> AppResult<Vec<OwnedUserId>> {
    get_state_users(room_id, &MembershipState::Invite, until_sn).await
}
pub async fn active_local_users_in_room(room_id: &RoomId) -> AppResult<Vec<OwnedUserId>> {
    // TODO: only active user?
    Ok(get_state_users(room_id, &MembershipState::Join, None)
        .await?
        .into_iter()
        .filter(|user_id| user_id.is_local())
        .collect())
}

pub async fn list_banned_rooms() -> AppResult<Vec<OwnedRoomId>> {
    let room_ids = banned_rooms::table
        .select(banned_rooms::room_id)
        .load(&mut crate::data::db())
        .await?;
    Ok(room_ids)
}

pub async fn get_state_users(
    room_id: &RoomId,
    state: &MembershipState,
    until_sn: Option<i64>,
) -> AppResult<Vec<OwnedUserId>> {
    if let Some(until_sn) = until_sn {
        room_users::table
            .filter(room_users::event_sn.le(until_sn))
            .filter(room_users::room_id.eq(room_id))
            .filter(room_users::membership.eq(state.to_string()))
            .select(room_users::user_id)
            .load(&mut crate::data::db())
            .await
            .map_err(Into::into)
    } else {
        room_users::table
            .filter(room_users::room_id.eq(room_id))
            .filter(room_users::membership.eq(state.to_string()))
            .select(room_users::user_id)
            .load(&mut crate::data::db())
            .await
            .map_err(Into::into)
    }
}
pub async fn server_name(room_id: &RoomId) -> AppResult<OwnedServerName> {
    if let Ok(server_name) = room_id.server_name() {
        return Ok(server_name.to_owned());
    }
    let create_event = get_create(room_id).await?;
    Ok(create_event.creator()?.server_name().to_owned())
}

/// Returns an list of all servers participating in this room.
pub async fn participating_servers(
    room_id: &RoomId,
    include_self_server: bool,
) -> AppResult<Vec<OwnedServerName>> {
    if include_self_server {
        room_joined_servers::table
            .filter(room_joined_servers::room_id.eq(room_id))
            .select(room_joined_servers::server_id)
            .load(&mut crate::data::db())
            .await
            .map_err(Into::into)
    } else {
        room_joined_servers::table
            .filter(room_joined_servers::room_id.eq(room_id))
            .filter(room_joined_servers::server_id.ne(config::server_name()))
            .select(room_joined_servers::server_id)
            .load(&mut crate::data::db())
            .await
            .map_err(Into::into)
    }
}

pub async fn admin_servers(
    room_id: &RoomId,
    include_self_server: bool,
) -> AppResult<Vec<OwnedServerName>> {
    let power_levels = get_state_content::<RoomPowerLevelsEventContent>(
        room_id,
        &StateEventType::RoomPowerLevels,
        "",
        None,
    )
    .await?;
    let mut admin_servers = power_levels
        .users
        .iter()
        .filter(|(_, level)| **level > power_levels.users_default)
        .map(|(user_id, _)| user_id.server_name())
        .collect::<HashSet<_>>();
    if !include_self_server {
        admin_servers.remove(config::server_name());
    }
    Ok(admin_servers.into_iter().map(|s| s.to_owned()).collect())
}

pub async fn public_room_ids() -> AppResult<Vec<OwnedRoomId>> {
    rooms::table
        .filter(rooms::is_public.eq(true))
        .select(rooms::id)
        .order_by(rooms::sn.desc())
        .load(&mut crate::data::db())
        .await
        .map_err(Into::into)
}
pub async fn all_room_ids() -> AppResult<Vec<OwnedRoomId>> {
    rooms::table
        .select(rooms::id)
        .load(&mut crate::data::db())
        .await
        .map_err(Into::into)
}

pub async fn filter_rooms<'a>(
    rooms: &[&'a RoomId],
    filter: &[RoomTypeFilter],
    negate: bool,
) -> Vec<&'a RoomId> {
    let mut result = Vec::new();
    for r in rooms {
        let r = *r;
        let Ok(room_type) = get_room_type(r).await else {
            continue;
        };
        let room_type_filter = RoomTypeFilter::from(room_type);

        let include = if negate {
            !filter.contains(&room_type_filter)
        } else {
            filter.is_empty() || filter.contains(&room_type_filter)
        };

        if include {
            result.push(r);
        }
    }
    result
}

pub async fn room_available_servers(
    room_id: &RoomId,
    room_alias: &RoomAliasId,
    pre_servers: Vec<OwnedServerName>,
) -> AppResult<Vec<OwnedServerName>> {
    // find active servers in room state cache to suggest
    let mut servers: Vec<OwnedServerName> = joined_servers(room_id).await?;

    // push any servers we want in the list already (e.g. responded remote alias
    // servers, room alias server itself)
    servers.extend(pre_servers);

    servers.sort_unstable();
    servers.dedup();

    // shuffle list of servers randomly after sort and dedup
    utils::shuffle(&mut servers);

    // insert our server as the very first choice if in list, else check if we can
    // prefer the room alias server first
    match servers
        .iter()
        .position(|server_name| server_name.is_local())
    {
        Some(server_index) => {
            servers.swap_remove(server_index);
            servers.insert(0, config::get().server_name.to_owned());
        }
        _ => {
            if let Some(alias_server_index) = servers
                .iter()
                .position(|server| server == room_alias.server_name())
            {
                servers.swap_remove(alias_server_index);
                servers.insert(0, room_alias.server_name().into());
            }
        }
    }

    Ok(servers)
}

pub async fn get_state(
    room_id: &RoomId,
    event_type: &StateEventType,
    state_key: &str,
    until_sn: Option<Seqnum>,
) -> AppResult<SnPduEvent> {
    let frame_id = get_frame_id(room_id, until_sn).await?;
    state::get_state(frame_id, event_type, state_key).await
}

pub async fn get_state_content<T>(
    room_id: &RoomId,
    event_type: &StateEventType,
    state_key: &str,
    until_sn: Option<Seqnum>,
) -> AppResult<T>
where
    T: DeserializeOwned,
{
    let frame_id = get_frame_id(room_id, until_sn).await?;
    state::get_state_content(frame_id, event_type, state_key).await
}

pub async fn get_create(room_id: &RoomId) -> AppResult<RoomCreateEvent<SnPduEvent>> {
    get_state(room_id, &StateEventType::RoomCreate, "", None)
        .await
        .map(RoomCreateEvent::new)
}

pub async fn get_name(room_id: &RoomId) -> AppResult<String> {
    get_state_content::<RoomNameEventContent>(room_id, &StateEventType::RoomName, "", None)
        .await
        .map(|c| c.name)
}

pub async fn get_avatar_url(room_id: &RoomId) -> AppResult<Option<OwnedMxcUri>> {
    get_state_content::<RoomAvatarEventContent>(room_id, &StateEventType::RoomAvatar, "", None)
        .await
        .map(|c| c.url)
}

pub async fn get_member(
    room_id: &RoomId,
    user_id: &UserId,
    until_sn: Option<Seqnum>,
) -> AppResult<RoomMemberEventContent> {
    get_state_content::<RoomMemberEventContent>(
        room_id,
        &StateEventType::RoomMember,
        user_id.as_str(),
        until_sn,
    )
    .await
}
pub async fn get_topic(room_id: &RoomId) -> AppResult<String> {
    get_topic_content(room_id).await.map(|c| c.topic)
}
pub async fn get_topic_content(room_id: &RoomId) -> AppResult<RoomTopicEventContent> {
    get_state_content::<RoomTopicEventContent>(room_id, &StateEventType::RoomTopic, "", None).await
}
pub async fn get_canonical_alias(room_id: &RoomId) -> AppResult<Option<OwnedRoomAliasId>> {
    get_state_content::<RoomCanonicalAliasEventContent>(
        room_id,
        &StateEventType::RoomCanonicalAlias,
        "",
        None,
    )
    .await
    .map(|c| c.alias)
}
pub async fn get_join_rule(room_id: &RoomId) -> AppResult<JoinRule> {
    get_state_content::<RoomJoinRulesEventContent>(
        room_id,
        &StateEventType::RoomJoinRules,
        "",
        None,
    )
    .await
    .map(|c| c.join_rule)
}
pub async fn get_power_levels(room_id: &RoomId) -> AppResult<RoomPowerLevels> {
    let create = get_create(room_id).await?;
    let room_version = create.room_version()?;
    let version_rules = crate::room::get_version_rules(&room_version)?;
    let creators = create.creators()?;

    let content = match get_power_levels_event_content(room_id).await {
        Ok(content) => Some(content),
        Err(error) if error.is_not_found() => None,
        Err(error) => return Err(error),
    };
    let power_levels = RoomPowerLevels::new(content.into(), &version_rules.authorization, creators);
    Ok(power_levels)
}
pub async fn get_power_levels_event_content(
    room_id: &RoomId,
) -> AppResult<RoomPowerLevelsEventContent> {
    get_state_content::<RoomPowerLevelsEventContent>(
        room_id,
        &StateEventType::RoomPowerLevels,
        "",
        None,
    )
    .await
}

const ROOM_META_CACHE_SHARDS: usize = 16;

#[inline]
fn room_id_shard_index(room_id: &RoomId) -> usize {
    let mut hasher = DefaultHasher::new();
    room_id.hash(&mut hasher);
    (hasher.finish() as usize) & (ROOM_META_CACHE_SHARDS - 1)
}

pub struct ShardedRoomTypeCache {
    shards: [Mutex<LruCache<OwnedRoomId, Option<RoomType>>>; ROOM_META_CACHE_SHARDS],
}

impl ShardedRoomTypeCache {
    pub fn new(total_capacity: usize) -> Self {
        let per_shard = total_capacity.div_ceil(ROOM_META_CACHE_SHARDS).max(1);
        Self {
            shards: std::array::from_fn(|_| Mutex::new(LruCache::new(per_shard))),
        }
    }

    pub fn get(&self, room_id: &RoomId) -> Option<Option<RoomType>> {
        self.shards[room_id_shard_index(room_id)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(room_id)
            .cloned()
    }

    pub fn insert(&self, room_id: OwnedRoomId, room_type: Option<RoomType>) {
        let shard = room_id_shard_index(&room_id);
        self.shards[shard]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(room_id, room_type);
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            shard.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }
}

/// Immutable `(room_id -> room_type)` cache fixed by the room's `m.room.create` event.
pub static ROOM_TYPE_CACHE: LazyLock<ShardedRoomTypeCache> =
    LazyLock::new(|| ShardedRoomTypeCache::new(100_000));

pub struct ShardedEncryptedRoomCache {
    shards: [Mutex<LruCache<OwnedRoomId, ()>>; ROOM_META_CACHE_SHARDS],
}

impl ShardedEncryptedRoomCache {
    pub fn new(total_capacity: usize) -> Self {
        let per_shard = total_capacity.div_ceil(ROOM_META_CACHE_SHARDS).max(1);
        Self {
            shards: std::array::from_fn(|_| Mutex::new(LruCache::new(per_shard))),
        }
    }

    pub fn contains(&self, room_id: &RoomId) -> bool {
        self.shards[room_id_shard_index(room_id)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(room_id)
            .is_some()
    }

    pub fn insert(&self, room_id: OwnedRoomId) {
        let shard = room_id_shard_index(&room_id);
        self.shards[shard]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(room_id, ());
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            shard.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }
}

/// Positive-only cache of encrypted rooms: Matrix room encryption cannot be disabled once set.
/// Negative answers are never cached because encryption may be enabled later.
pub static ENCRYPTED_ROOM_CACHE: LazyLock<ShardedEncryptedRoomCache> =
    LazyLock::new(|| ShardedEncryptedRoomCache::new(100_000));

pub async fn get_room_type(room_id: &RoomId) -> AppResult<Option<RoomType>> {
    if let Some(room_type) = ROOM_TYPE_CACHE.get(room_id) {
        return Ok(room_type);
    }
    let room_type =
        get_state_content::<RoomCreateEventContent>(room_id, &StateEventType::RoomCreate, "", None)
            .await
            .map(|c| c.room_type)?;
    ROOM_TYPE_CACHE.insert(room_id.to_owned(), room_type.clone());
    Ok(room_type)
}

pub async fn get_history_visibility(room_id: &RoomId) -> AppResult<HistoryVisibility> {
    get_state_content::<RoomHistoryVisibilityEventContent>(
        room_id,
        &StateEventType::RoomHistoryVisibility,
        "",
        None,
    )
    .await
    .map(|c| c.history_visibility)
}

pub async fn is_world_readable(room_id: &RoomId) -> bool {
    get_history_visibility(room_id)
        .await
        .map(|visibility| visibility == HistoryVisibility::WorldReadable)
        .unwrap_or(false)
}
pub async fn guest_can_join(room_id: &RoomId) -> bool {
    get_state_content::<RoomGuestAccessEventContent>(
        room_id,
        &StateEventType::RoomGuestAccess,
        "",
        None,
    )
    .await
    .map(|c| c.guest_access == GuestAccess::CanJoin)
    .unwrap_or(false)
}

pub async fn user_can_invite(room_id: &RoomId, sender_id: &UserId, _target_user: &UserId) -> bool {
    if let Ok(create_event) = crate::room::get_create(room_id).await
        && let Ok(creators) = create_event.creators()
        && creators.contains(sender_id)
    {
        return true;
    }
    if let Ok(power_levels) = get_power_levels(room_id).await {
        power_levels.user_can_invite(sender_id)
    } else {
        false
    }
}

pub async fn get_encryption(room_id: &RoomId) -> AppResult<EventEncryptionAlgorithm> {
    get_state_content(room_id, &StateEventType::RoomEncryption, "", None)
        .await
        .map(|content: RoomEncryptionEventContent| content.algorithm)
}

pub async fn is_encrypted(room_id: &RoomId) -> bool {
    if ENCRYPTED_ROOM_CACHE.contains(room_id) {
        return true;
    }
    let encrypted = get_state(room_id, &StateEventType::RoomEncryption, "", None)
        .await
        .is_ok();
    if encrypted {
        ENCRYPTED_ROOM_CACHE.insert(room_id.to_owned());
    }
    encrypted
}

/// Gets the room ID of the admin room
///
/// Errors are propagated from the database, and will have None if there is no admin room
pub async fn get_admin_room() -> AppResult<OwnedRoomId> {
    crate::room::resolve_local_alias(config::admin_alias()).await
}

pub async fn is_admin_room(room_id: &RoomId) -> AppResult<bool> {
    let result = get_admin_room().await;
    match result {
        Ok(admin_room_id) => Ok(admin_room_id == room_id),
        Err(e) => {
            if e.is_not_found() {
                Ok(false)
            } else {
                Err(e)
            }
        }
    }
}

/// Returns all joined local users in the room, including deactivated users and guests.
#[tracing::instrument(level = "debug")]
pub async fn local_users_in_room(room_id: &RoomId) -> AppResult<Vec<OwnedUserId>> {
    room_users::table
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::membership.eq(MembershipState::Join.as_str()))
        .filter(room_users::user_server_id.eq(&config::get().server_name))
        .select(room_users::user_id)
        .load::<OwnedUserId>(&mut crate::data::db())
        .await
        .map_err(Into::into)
}

/// Returns an iterator of all our local users in the room, even if they're
/// deactivated/guests
#[tracing::instrument(level = "debug")]
pub async fn get_members(room_id: &RoomId) -> AppResult<Vec<OwnedUserId>> {
    room_users::table
        .filter(room_users::room_id.eq(room_id))
        .select(room_users::user_id)
        .load::<OwnedUserId>(&mut crate::data::db())
        .await
        .map_err(Into::into)
}

/// Returns a limited number of members in the room.
/// Useful for hero calculation where only a few members are needed.
#[tracing::instrument(level = "debug")]
pub async fn get_members_limit(room_id: &RoomId, limit: i64) -> AppResult<Vec<OwnedUserId>> {
    room_users::table
        .filter(room_users::room_id.eq(room_id))
        .select(room_users::user_id)
        .limit(limit)
        .load::<OwnedUserId>(&mut crate::data::db())
        .await
        .map_err(Into::into)
}

pub async fn keys_changed_users(
    room_id: &RoomId,
    since_sn: i64,
    until_sn: Option<i64>,
) -> AppResult<Vec<OwnedUserId>> {
    if let Some(until_sn) = until_sn {
        e2e_key_changes::table
            .filter(e2e_key_changes::room_id.eq(room_id))
            .filter(e2e_key_changes::occur_sn.ge(since_sn))
            .filter(e2e_key_changes::occur_sn.le(until_sn))
            .select(e2e_key_changes::user_id)
            .load::<OwnedUserId>(&mut crate::data::db())
            .await
            .map_err(Into::into)
    } else {
        e2e_key_changes::table
            .filter(e2e_key_changes::room_id.eq(room_id.as_str()))
            .filter(e2e_key_changes::occur_sn.ge(since_sn))
            .select(e2e_key_changes::user_id)
            .load::<OwnedUserId>(&mut crate::data::db())
            .await
            .map_err(Into::into)
    }
}

pub async fn ban_room(room_id: &RoomId, banned: bool) -> AppResult<()> {
    if banned {
        diesel::insert_into(banned_rooms::table)
            .values((
                banned_rooms::room_id.eq(room_id),
                banned_rooms::created_at.eq(UnixMillis::now()),
            ))
            .on_conflict_do_nothing()
            .execute(&mut crate::data::db())
            .await
            .map(|_| ())
            .map_err(Into::into)
    } else {
        diesel::delete(banned_rooms::table.filter(banned_rooms::room_id.eq(room_id)))
            .execute(&mut crate::data::db())
            .await
            .map(|_| ())
            .map_err(Into::into)
    }
}

pub fn get_version_rules(room_version: &RoomVersionId) -> AppResult<RoomVersionRules> {
    room_version.rules().ok_or_else(|| {
        AppError::public(format!(
            "Cannot verify event for unknown room version {room_version:?}."
        ))
    })
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn sharded_room_type_and_encrypted_caches_behave_correctly() {
        let room_a = RoomId::parse("!room_a:example.org").unwrap();
        let room_b = RoomId::parse("!room_b:example.org").unwrap();

        let type_cache = ShardedRoomTypeCache::new(64);
        assert_eq!(type_cache.get(&room_a), None);
        type_cache.insert(room_a.clone(), Some(RoomType::Space));
        type_cache.insert(room_b.clone(), None);
        assert_eq!(type_cache.get(&room_a), Some(Some(RoomType::Space)));
        assert_eq!(type_cache.get(&room_b), Some(None));
        type_cache.clear();
        assert_eq!(type_cache.get(&room_a), None);

        let enc_cache = ShardedEncryptedRoomCache::new(64);
        assert!(!enc_cache.contains(&room_a));
        enc_cache.insert(room_a.clone());
        assert!(enc_cache.contains(&room_a));
        assert!(!enc_cache.contains(&room_b));
        enc_cache.clear();
        assert!(!enc_cache.contains(&room_a));
    }
}
