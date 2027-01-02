mod password;
use palpo_data::user::set_display_name;
pub use password::*;
pub(crate) mod device_lists;
pub mod key;
pub mod pusher;
pub use key::*;
pub mod presence;
pub mod profile;
pub mod session;
use std::collections::BTreeSet;
use std::mem;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use diesel::prelude::*;
use horme::RunQueryDsl;
use indexmap::IndexSet;
pub use presence::*;
use serde::de::DeserializeOwned;

use crate::core::UnixMillis;
use crate::core::events::GlobalAccountDataEventType;
use crate::core::events::ignored_user_list::IgnoredUserListEvent;
use crate::core::events::push_rules::{PushRulesEvent, PushRulesEventContent};
use crate::core::events::room::power_levels::RoomPowerLevelsEventContent;
use crate::core::identifiers::*;
use crate::core::push::{ConditionalPushRule, PushCondition, Ruleset};
use crate::core::serde::JsonValue;
use crate::data::DataResult;
use crate::data::user::device::DeviceSelection;
use crate::data::user::{DbUser, DbUserData, NewDbUser};
use crate::room::timeline;
use crate::{AppError, AppResult, IsRemoteOrLocal, MatrixError, PduBuilder, config, data, room};

pub async fn is_username_available(username: &str) -> AppResult<bool> {
    let user_id = UserId::parse(format!("@{}:{}", username, config::server_name()))
        .map_err(|_| AppError::internal("invalid username format"))?;
    user_id.validate_strict()?;
    let available = !data::user::user_exists(&user_id).await?;
    Ok(available)
}

pub async fn create_user(
    user_id: impl Into<OwnedUserId>,
    password: Option<&str>,
) -> AppResult<DbUser> {
    create_user_inner(user_id, password, false).await
}

pub async fn create_guest_user(user_id: impl Into<OwnedUserId>) -> AppResult<DbUser> {
    create_user_inner(user_id, None, true).await
}

async fn create_user_inner(
    user_id: impl Into<OwnedUserId>,
    password: Option<&str>,
    is_guest: bool,
) -> AppResult<DbUser> {
    let user_id = user_id.into();
    let new_user = NewDbUser {
        id: user_id.clone(),
        ty: None,
        is_admin: false,
        is_guest,
        is_local: user_id.is_local(),
        localpart: user_id.localpart().to_owned(),
        server_name: user_id.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    };
    let user = data::user::create_user(&new_user).await?;
    // Default to pretty display_name
    let display_name = user_id.localpart().to_owned();
    // // If enabled append lightning bolt to display name (default true)
    // if config::enable_lightning_bolt() {
    //     display_name.push_str(" ⚡️");
    // }
    data::user::create_profile(&data::user::NewDbProfile {
        user_id: user_id.clone(),
        room_id: None,
        display_name: Some(display_name.clone()),
        avatar_url: None,
        blurhash: None,
    })
    .await?;
    if let Some(password) = password {
        crate::user::set_password(&user.id, password).await?;
    }
    if let Err(e) = set_display_name(&user.id, &display_name).await {
        tracing::warn!("failed to set profile for new user (non-fatal): {}", e);
    }
    Ok(user)
}

pub async fn list_local_users() -> AppResult<Vec<OwnedUserId>> {
    Ok(data::user::list_local_users().await?)
}
/// Ensure that a user only sees signatures from themselves and the target user
pub fn clean_signatures<F: Fn(&UserId) -> bool>(
    cross_signing_key: &mut serde_json::Value,
    sender_id: Option<&UserId>,
    user_id: &UserId,
    allowed_signatures: F,
) -> AppResult<()> {
    if let Some(signatures) = cross_signing_key
        .get_mut("signatures")
        .and_then(|v| v.as_object_mut())
    {
        // Don't allocate for the full size of the current signatures, but require
        // at most one resize if nothing is dropped
        let new_capacity = signatures.len() / 2;
        for (user, signature) in
            mem::replace(signatures, serde_json::Map::with_capacity(new_capacity))
        {
            let sid = <&UserId>::try_from(user.as_str())
                .map_err(|_| AppError::internal("Invalid user ID in database."))?;
            // Keep a signature only if it was made by the requesting user, by the
            // target user themselves, or by an otherwise allowed origin. Comparing
            // against `Some(sid)` (rather than `Some(user_id)`) prevents a self-query
            // from leaking third-party cross-signing signatures stored over the
            // target's keys.
            if sender_id == Some(sid) || sid == user_id || allowed_signatures(sid) {
                signatures.insert(user, signature);
            }
        }
    }

    Ok(())
}

/// Returns true/false based on whether the recipient/receiving user has
/// blocked the sender
pub async fn user_is_ignored(sender_id: &UserId, recipient_id: &UserId) -> bool {
    ignored_users(recipient_id)
        .await
        .iter()
        .any(|blocked_user| blocked_user == sender_id)
}

pub async fn ignored_users(recipient_id: &UserId) -> BTreeSet<OwnedUserId> {
    let ignored_user_ids = data::user::ignored_users(recipient_id)
        .await
        .unwrap_or_default();
    if !ignored_user_ids.is_empty() {
        return ignored_user_ids.into_iter().collect();
    }

    if let Ok(Some(ignored)) = data::user::get_global_data::<IgnoredUserListEvent>(
        recipient_id,
        &GlobalAccountDataEventType::IgnoredUserList.to_string(),
    )
    .await
    {
        ignored.content.ignored_users.keys().cloned().collect()
    } else {
        BTreeSet::new()
    }
}

/// Runs through all the deactivation steps:
///
/// - Mark as deactivated
/// - Removing display name
/// - Removing avatar URL and blurhash
/// - Removing all profile data
/// - Leaving all rooms (and forgets all of them)
pub async fn full_user_deactivate(
    user_id: &UserId,
    all_joined_rooms: &[OwnedRoomId],
) -> AppResult<()> {
    full_user_deactivate_with_erase(user_id, all_joined_rooms, false).await
}

pub const PENDING_ERASURE_SESSION_TYPE: &str = "pending_account_erasure";
pub const PENDING_ERASURE_SESSION_ID: &str = "__pending_account_erasure__";

static PENDING_ERASURE_SWEEPER_ACTIVE: AtomicBool = AtomicBool::new(false);
static STARTUP_ERASURE_SWEEP_INIT: OnceLock<()> = OnceLock::new();

/// Called during server startup so unfinished `erase: true` deactivations persisted before a
/// crash or restart resume automatically without waiting for another client request.
pub fn start_pending_erasure_recovery() {
    STARTUP_ERASURE_SWEEP_INIT.get_or_init(|| {
        spawn_pending_erasure_retry_loop(true);
    });
}

fn spawn_pending_erasure_retry_loop(run_immediately: bool) {
    if PENDING_ERASURE_SWEEPER_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        PENDING_ERASURE_SWEEPER_ACTIVE.store(false, Ordering::Release);
        return;
    };
    handle.spawn(async move {
        let mut first_pass = run_immediately;
        loop {
            if crate::SHUTDOWN.load(Ordering::Acquire) {
                break;
            }
            if !first_pass {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            first_pass = false;
            match pending_erasure_users().await {
                // Remain available for later requests. Stopping on an empty
                // snapshot races with a new marker and can lose its retry.
                Ok(users) if users.is_empty() => continue,
                Ok(_) => {
                    if let Err(e) = retry_pending_account_erasures().await {
                        tracing::warn!("background account erasure retry incomplete: {e}");
                    }
                }
                Err(e) => {
                    tracing::warn!("failed to query pending account erasures: {e}");
                }
            }
        }
        PENDING_ERASURE_SWEEPER_ACTIVE.store(false, Ordering::Release);
    });
}

async fn persist_pending_account_erasure(user_id: &UserId) -> AppResult<()> {
    use crate::data::schema::user_sessions;

    diesel::insert_into(user_sessions::table)
        .values((
            user_sessions::user_id.eq(user_id),
            user_sessions::session_id.eq(PENDING_ERASURE_SESSION_ID),
            user_sessions::session_type.eq(PENDING_ERASURE_SESSION_TYPE),
            user_sessions::value.eq(serde_json::json!({ "pending": true })),
            user_sessions::expires_at.eq(i64::MAX),
            user_sessions::created_at.eq(UnixMillis::now()),
        ))
        .on_conflict((user_sessions::user_id, user_sessions::session_id))
        .do_nothing()
        .execute(&mut data::db())
        .await?;
    // Register recovery before any subsequent fallible work (or cancellation),
    // including room-version lookup and power-level preparation.
    spawn_pending_erasure_retry_loop(false);
    Ok(())
}

async fn has_pending_account_erasure(user_id: &UserId) -> bool {
    use crate::data::schema::user_sessions;

    user_sessions::table
        .filter(user_sessions::user_id.eq(user_id))
        .filter(user_sessions::session_id.eq(PENDING_ERASURE_SESSION_ID))
        .filter(user_sessions::session_type.eq(PENDING_ERASURE_SESSION_TYPE))
        .select(user_sessions::id)
        .first::<i64>(&mut data::db())
        .await
        .is_ok()
}

async fn pending_erasure_users() -> AppResult<Vec<OwnedUserId>> {
    use crate::data::schema::user_sessions;

    Ok(user_sessions::table
        .filter(user_sessions::session_id.eq(PENDING_ERASURE_SESSION_ID))
        .filter(user_sessions::session_type.eq(PENDING_ERASURE_SESSION_TYPE))
        .select(user_sessions::user_id)
        .distinct()
        .load::<OwnedUserId>(&mut data::db())
        .await?)
}

pub async fn retry_pending_account_erasures() -> AppResult<usize> {
    let users = pending_erasure_users().await?;
    let mut completed = 0;
    let mut first_err: Option<AppError> = None;

    for user_id in users {
        let joined_rooms = match data::user::joined_rooms(&user_id).await {
            Ok(rooms) => rooms,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e.into());
                }
                continue;
            }
        };
        match full_user_deactivate_with_erase(&user_id, &joined_rooms, true).await {
            Ok(()) => completed += 1,
            Err(e) => {
                tracing::warn!(%user_id, "retrying pending account erasure failed: {e}");
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(completed)
}

pub async fn full_user_deactivate_with_erase(
    user_id: &UserId,
    all_joined_rooms: &[OwnedRoomId],
    erase: bool,
) -> AppResult<()> {
    let erase = erase || has_pending_account_erasure(user_id).await;
    let mut erasure_err: Option<AppError> = None;

    if !erase {
        data::user::deactivate(user_id).await?;
        if let Err(e) = remove_all_devices(user_id).await {
            tracing::warn!(%user_id, "failed to remove devices during deactivation: {e}");
        }
        data::user::delete_profile(user_id).await.ok();
    } else {
        persist_pending_account_erasure(user_id).await?;
        record_erasure_err(
            &mut erasure_err,
            user_id,
            "clear_display_name",
            profile::set_display_name(user_id, None).await,
        );
        record_erasure_err(
            &mut erasure_err,
            user_id,
            "clear_avatar",
            profile::set_avatar(user_id, None, None).await,
        );
        record_erasure_err(
            &mut erasure_err,
            user_id,
            "delete_profile",
            data::user::delete_profile(user_id).await,
        );
    }

    for room_id in all_joined_rooms {
        let state_lock = room::lock_state(room_id).await;

        let room_version = room::get_version(room_id).await?;
        let version_rules = room::get_version_rules(&room_version)?;
        let room_power_levels = room::get_power_levels(room_id).await.ok();

        let user_can_change_self = room_power_levels.as_ref().is_some_and(|power_levels| {
            power_levels.user_can_change_user_power_level(user_id, user_id)
        });

        let user_can_demote_self = user_can_change_self
            || room::get_create(room_id)
                .await
                .is_ok_and(|event| event.sender == user_id);

        if user_can_demote_self {
            let mut power_levels_content: RoomPowerLevelsEventContent = room_power_levels
                .map(TryInto::try_into)
                .transpose()?
                .unwrap_or_else(|| RoomPowerLevelsEventContent::new(&version_rules.authorization));
            power_levels_content.users.remove(user_id);

            // ignore errors so deactivation doesn't fail
            match timeline::build_and_append_pdu(
                PduBuilder::state(String::new(), &power_levels_content),
                user_id,
                room_id,
                &room_version,
                &state_lock,
            )
            .await
            {
                Err(e) => {
                    warn!(%room_id, %user_id, "Failed to demote user's own power level: {e}");
                }
                _ => {
                    info!("Demoted {user_id} in {room_id} as part of account deactivation");
                }
            }
        }
    }

    if !erase {
        if let Err(e) = crate::membership::leave_all_rooms(user_id).await {
            tracing::warn!(%user_id, "failed to leave all rooms during deactivation: {e}");
        }
    } else {
        record_erasure_err(
            &mut erasure_err,
            user_id,
            "leave_all_rooms_for_erasure",
            crate::membership::leave_all_rooms_for_erasure(user_id).await,
        );
        record_erasure_err(
            &mut erasure_err,
            user_id,
            "erase_user_data",
            erase_user_data_before_auth_revocation(user_id, all_joined_rooms).await,
        );
        if let Some(err) = erasure_err {
            spawn_pending_erasure_retry_loop(false);
            return Err(err);
        }
        if let Err(e) = data::user::deactivate(user_id).await {
            spawn_pending_erasure_retry_loop(false);
            return Err(e.into());
        }
        if let Err(e) = remove_all_devices(user_id).await {
            tracing::warn!(%user_id, "failed to remove devices during erasure: {e}");
            spawn_pending_erasure_retry_loop(false);
            return Err(e);
        }
        if let Err(e) = finalize_erased_auth_records(user_id).await {
            spawn_pending_erasure_retry_loop(false);
            return Err(e);
        }
    }

    Ok(())
}

fn record_erasure_err<T, E: Into<AppError>>(
    first_err: &mut Option<AppError>,
    user_id: &UserId,
    step: &str,
    res: Result<T, E>,
) {
    if let Err(e) = res {
        let err = e.into();
        tracing::warn!(%user_id, step, "account erasure step failed: {err}");
        if first_err.is_none() {
            *first_err = Some(err);
        }
    }
}

async fn erase_user_data_before_auth_revocation(
    user_id: &UserId,
    all_joined_rooms: &[OwnedRoomId],
) -> AppResult<()> {
    use crate::data::schema::*;

    let mut first_err: Option<AppError> = None;

    record_erasure_err(
        &mut first_err,
        user_id,
        "delete_all_media",
        delete_all_media(user_id).await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "set_ignored_users",
        data::user::set_ignored_users(user_id, &[]).await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "remove_presence",
        data::user::remove_presence(user_id).await,
    );

    let mut had_cross_signing = false;
    for role in ["master", "self_signing", "user_signing"] {
        match data::user::key::get_cross_signing_key(user_id, role).await {
            Ok(Some(_)) => had_cross_signing = true,
            Ok(None) => {}
            Err(e) => {
                record_erasure_err::<(), _>(&mut first_err, user_id, "get_cross_signing", Err(e))
            }
        }
    }

    let mut conn = data::db();
    record_erasure_err(
        &mut first_err,
        user_id,
        "user_datas",
        diesel::delete(user_datas::table.filter(user_datas::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "user_sessions_non_erasure",
        diesel::delete(
            user_sessions::table
                .filter(user_sessions::user_id.eq(user_id))
                .filter(user_sessions::session_type.ne(PENDING_ERASURE_SESSION_TYPE)),
        )
        .execute(&mut conn)
        .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "user_filters",
        diesel::delete(user_filters::table.filter(user_filters::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "room_tags",
        diesel::delete(room_tags::table.filter(room_tags::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "e2e_room_keys",
        diesel::delete(e2e_room_keys::table.filter(e2e_room_keys::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "e2e_room_keys_versions",
        diesel::delete(
            e2e_room_keys_versions::table.filter(e2e_room_keys_versions::user_id.eq(user_id)),
        )
        .execute(&mut conn)
        .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "e2e_cross_signing_keys",
        diesel::delete(
            e2e_cross_signing_keys::table.filter(e2e_cross_signing_keys::user_id.eq(user_id)),
        )
        .execute(&mut conn)
        .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "e2e_cross_signing_sigs",
        diesel::delete(
            e2e_cross_signing_sigs::table.filter(
                e2e_cross_signing_sigs::target_user_id
                    .eq(user_id)
                    .or(e2e_cross_signing_sigs::origin_user_id.eq(user_id)),
            ),
        )
        .execute(&mut conn)
        .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "e2e_cross_signing_uia_bypass",
        diesel::delete(
            e2e_cross_signing_uia_bypass::table
                .filter(e2e_cross_signing_uia_bypass::user_id.eq(user_id)),
        )
        .execute(&mut conn)
        .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "user_openid_tokens",
        diesel::delete(user_openid_tokens::table.filter(user_openid_tokens::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "user_login_tokens",
        diesel::delete(user_login_tokens::table.filter(user_login_tokens::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "sliding_sync_connections",
        diesel::delete(
            sliding_sync_connections::table.filter(sliding_sync_connections::user_id.eq(user_id)),
        )
        .execute(&mut conn)
        .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "user_presences",
        diesel::delete(user_presences::table.filter(user_presences::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "user_profiles",
        diesel::delete(user_profiles::table.filter(user_profiles::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "user_profile_changes",
        diesel::delete(
            user_profile_changes::table.filter(user_profile_changes::user_id.eq(user_id)),
        )
        .execute(&mut conn)
        .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "user_peeks",
        diesel::delete(user_peeks::table.filter(user_peeks::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "room_typings",
        diesel::delete(room_typings::table.filter(room_typings::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "delayed_events",
        diesel::delete(delayed_events::table.filter(delayed_events::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "threepid_id_servers",
        diesel::delete(threepid_id_servers::table.filter(threepid_id_servers::user_id.eq(user_id)))
            .execute(&mut conn)
            .await,
    );
    record_erasure_err(
        &mut first_err,
        user_id,
        "room_users_forgotten",
        diesel::update(
            room_users::table
                .filter(room_users::user_id.eq(user_id))
                .filter(room_users::membership.eq("leave")),
        )
        .set(room_users::forgotten.eq(true))
        .execute(&mut conn)
        .await,
    );

    if had_cross_signing {
        let _ = data::user::key::publish_key_change(user_id, all_joined_rooms, true).await;
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

async fn finalize_erased_auth_records(user_id: &UserId) -> AppResult<()> {
    use crate::data::schema::*;

    let mut conn = data::db();
    diesel::delete(user_passwords::table.filter(user_passwords::user_id.eq(user_id)))
        .execute(&mut conn)
        .await?;
    diesel::delete(user_uiaa_datas::table.filter(user_uiaa_datas::user_id.eq(user_id)))
        .execute(&mut conn)
        .await?;
    diesel::delete(user_sessions::table.filter(user_sessions::user_id.eq(user_id)))
        .execute(&mut conn)
        .await?;
    Ok(())
}

pub async fn remove_device(user_id: &UserId, device_id: &DeviceId) -> AppResult<()> {
    remove_required_devices(user_id, &[device_id.to_owned()]).await
}

pub(crate) async fn remove_required_devices(
    user_id: &UserId,
    devices: &[OwnedDeviceId],
) -> AppResult<()> {
    revoke_devices(user_id, DeviceSelection::Required(devices)).await
}

/// Admin batch reconciliation accepts already-removed devices.
pub async fn remove_devices(user_id: &UserId, devices: &[OwnedDeviceId]) -> AppResult<()> {
    revoke_devices(user_id, DeviceSelection::Existing(devices)).await
}

async fn revoke_devices(user_id: &UserId, selection: DeviceSelection<'_>) -> AppResult<()> {
    let rooms = data::user::joined_rooms(user_id).await?;
    let servers: Vec<_> = if user_id.is_local() {
        data::room::joined_servers_for_rooms(&rooms)
            .await?
            .into_iter()
            .filter(|server| {
                server != &config::get().server_name
                    && config::get().federation.is_server_allowed(server)
            })
            .collect()
    } else {
        Vec::new()
    };
    let removed =
        data::user::device::remove_devices_matching(user_id, selection, &rooms, &servers).await?;
    if !removed.is_empty() {
        // The deletion EDUs are already durable. A second Flush row is unnecessary.
        // A closed guard can recover them on restart. The client cannot retry a
        // strict deletion after commit because the device no longer exists.
        for server in servers {
            if let Err(error) = crate::sending::notify(crate::sending::OutgoingKind::Normal(server))
            {
                tracing::error!(%user_id, %error, "device deletions committed but sending guard unavailable");
                break;
            }
        }
    }
    Ok(())
}

pub async fn remove_all_devices(user_id: &UserId) -> AppResult<()> {
    let mut changed_device_ids = data::user::all_device_ids(user_id).await?;
    for device_id in data::user::key::all_device_key_ids(user_id).await? {
        if !changed_device_ids
            .iter()
            .any(|existing| existing == &device_id)
        {
            changed_device_ids.push(device_id);
        }
    }

    data::user::remove_all_devices(user_id).await?;

    if let Some(device_id) = changed_device_ids.first() {
        crate::user::key::mark_device_key_update(user_id, device_id).await?;
    }

    for device_id in changed_device_ids {
        crate::user::key::send_device_key_update(user_id, &device_id).await?;
    }

    Ok(())
}

/// Find out which user an OpenID access token belongs to.
pub async fn find_from_openid_token(token: &str) -> AppResult<OwnedUserId> {
    let Some((user_id, expires_at)) = data::user::openid_token::get_openid_token(token).await?
    else {
        return Err(MatrixError::unknown_token("OpenID token is unrecognised", false).into());
    };
    if expires_at < UnixMillis::now() {
        tracing::warn!("OpenID token is expired, removing");
        data::user::openid_token::delete_openid_token(token).await?;

        return Err(MatrixError::unknown_token("OpenID token is expired", false).into());
    }
    let user = data::user::get_user(&user_id)
        .await
        .map_err(|_| MatrixError::unknown_token("OpenID token user does not exist", false))?;
    if ensure_account_usable(&user).is_err() {
        data::user::openid_token::delete_openid_token(token).await?;
        return Err(MatrixError::unknown_token("OpenID token is no longer valid", false).into());
    }

    Ok(user_id)
}

/// Creates a short-lived login token, which can be used to log in using the
/// `m.login.token` mechanism.
pub async fn create_login_token(user_id: &UserId, token: &str) -> AppResult<u64> {
    let expires_in = crate::config::get().login_token_ttl;
    create_login_token_with_ttl(user_id, token, expires_in).await?;
    Ok(expires_in)
}

/// Creates a single-use login token with the requested lifetime in
/// milliseconds.
pub async fn create_login_token_with_ttl(
    user_id: &UserId,
    token: &str,
    expires_in: u64,
) -> AppResult<()> {
    let now = UnixMillis::now().get();
    let expires_at = now.saturating_add(expires_in).min(i64::MAX as u64) as i64;

    data::user::login_token::upsert_login_token(user_id, token, expires_at).await?;

    Ok(())
}

/// Find out which user a login token belongs to.
/// Removes the token to prevent double-use attacks.
pub async fn take_login_token(token: &str) -> AppResult<OwnedUserId> {
    let Some((user_id, expires_at)) = data::user::login_token::take_login_token(token).await?
    else {
        return Err(MatrixError::forbidden("Login token is unrecognised.", None).into());
    };

    if expires_at < UnixMillis::now() {
        trace!(?user_id, "Rejected expired login token");
        return Err(MatrixError::forbidden("Login token is expired.", None).into());
    }

    Ok(user_id)
}

pub async fn valid_refresh_token(
    user_id: &UserId,
    device_id: &DeviceId,
    token: &str,
) -> AppResult<()> {
    let Some(expires_at) =
        data::user::get_refresh_token_expires_at(user_id, device_id, token).await?
    else {
        return Err(MatrixError::unauthorized("Invalid refresh token.").into());
    };
    if expires_at < UnixMillis::now().get() as i64 {
        return Err(MatrixError::unauthorized("Refresh token expired.").into());
    }
    Ok(())
}

pub async fn make_user_admin(user_id: &UserId) -> AppResult<()> {
    if ensure_local_admin_change_allowed(user_id, true).await? {
        data::user::set_admin(user_id, true).await?;
    }
    Ok(())
}

/// With delegated auth the authentication server is the single source of
/// truth for the admin flag and mirrors it through
/// `_synapse/mas/provision_user`. Changing it locally would let the two
/// disagree (e.g. re-grant admin to a user the auth server just demoted), so
/// any change is refused and setting the current value again is accepted as a
/// no-op.
///
/// Returns whether the caller should write the flag. Under delegated auth it
/// never should: the value already matches, and writing it anyway could undo
/// a revocation that landed between this check and the write.
pub async fn ensure_local_admin_change_allowed(user_id: &UserId, admin: bool) -> AppResult<bool> {
    if crate::config::get().enabled_delegated_auth().is_none() {
        return Ok(true);
    }
    let current = match data::user::is_admin(user_id).await {
        Ok(current) => current,
        Err(e) if e.is_not_found() => false,
        Err(e) => return Err(e.into()),
    };
    if current != admin {
        return Err(MatrixError::forbidden(
            "The admin flag is managed by the authentication server",
            None,
        )
        .into());
    }
    Ok(false)
}

/// Places one event in the account data of the user and removes the previous entry.
#[tracing::instrument(skip(room_id, user_id, event_type, json_data))]
pub async fn set_data(
    user_id: &UserId,
    room_id: Option<OwnedRoomId>,
    event_type: &str,
    json_data: JsonValue,
) -> DataResult<DbUserData> {
    let user_data = data::user::set_data(user_id, room_id, event_type, json_data).await?;
    Ok(user_data)
}

pub async fn get_data<E: DeserializeOwned>(
    user_id: &UserId,
    room_id: Option<&RoomId>,
    kind: &str,
) -> DataResult<E> {
    let data = data::user::get_data::<E>(user_id, room_id, kind).await?;
    Ok(data)
}

/// A writable push-rule snapshot paired with the raw value it was loaded from.
pub struct WritablePushRules {
    pub content: PushRulesEventContent,
    expected: Option<JsonValue>,
}

impl WritablePushRules {
    /// Persist the modified rules only if no other writer changed the record
    /// since this snapshot was loaded.
    pub async fn save(self, user_id: &UserId) -> AppResult<bool> {
        let json = serde_json::to_value(self.content)?;
        Ok(data::user::set_data_if_unchanged(
            user_id,
            None,
            &GlobalAccountDataEventType::PushRules.to_string(),
            self.expected.as_ref(),
            json,
        )
        .await?)
    }
}

/// Load current push rules for a writer, including refreshed server defaults.
///
/// Unlike [`get_push_rules`], this returns `None` instead of server defaults
/// when a stored record is unparseable. Writers cannot safely persist that
/// fallback because doing so would replace the value it exists to preserve.
pub async fn get_writable_push_rules(user_id: &UserId) -> AppResult<Option<WritablePushRules>> {
    let raw = data::user::get_global_data::<JsonValue>(
        user_id,
        &GlobalAccountDataEventType::PushRules.to_string(),
    )
    .await?;
    let (stored, rewrite_shape) = match raw.clone() {
        Some(raw) => {
            let Some((content, shape)) = parse_stored_push_rules(raw) else {
                return Ok(None);
            };
            (Some(content), shape == StoredShape::Wrapped)
        }
        None => (None, false),
    };
    let (content, _) = refresh_push_rules_content(user_id, stored, rewrite_shape)?;
    Ok(Some(WritablePushRules {
        content,
        expected: raw,
    }))
}

pub async fn get_push_rules(user_id: &UserId) -> AppResult<PushRulesEventContent> {
    let raw = data::user::get_global_data::<JsonValue>(
        user_id,
        &GlobalAccountDataEventType::PushRules.to_string(),
    )
    .await?;
    let stored = raw.clone().and_then(parse_stored_push_rules);

    // A record that is present but matches neither shape must not be confused
    // with an absent one. The generic account-data PUT accepts arbitrary
    // content for `m.push_rules`, so this can be a user's own value or a shape
    // from a future version; overwriting it with defaults would destroy their
    // preferences. Serve the defaults so evaluation and sync keep working, but
    // leave the stored value alone.
    let unparseable = raw.is_some() && stored.is_none();
    if unparseable {
        tracing::warn!(
            %user_id,
            "stored m.push_rules could not be parsed; using server defaults without \
             overwriting the stored value"
        );
    }

    let was_wrapped = matches!(stored, Some((_, StoredShape::Wrapped)));
    let (content, refreshed_json) =
        refresh_push_rules_content(user_id, stored.map(|(content, _)| content), was_wrapped)?;

    if let Some(refreshed_json) = refreshed_json.filter(|_| !unparseable) {
        // Persisting the refresh is a cache update, not part of the caller's
        // result: `content` is already correct either way, and the next load
        // retries. This runs inside `append_pdu`'s per-recipient loop, so a
        // transient write failure must not fail the event append -- it would
        // turn a push-rule bookkeeping problem into a dropped message.
        match data::user::set_data_if_unchanged(
            user_id,
            None,
            &GlobalAccountDataEventType::PushRules.to_string(),
            raw.as_ref(),
            refreshed_json,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => tracing::debug!(
                %user_id,
                "push rules changed concurrently; skipped persisting refreshed defaults"
            ),
            Err(error) => tracing::warn!(
                %user_id,
                ?error,
                "failed to persist refreshed push rules; continuing with the merged rules"
            ),
        }
    }

    Ok(content)
}

/// Reads a stored `m.push_rules` record in either shape it may have been
/// written in.
///
/// The registration path stores the bare content, but accounts provisioned
/// through the admin command used to store a whole `PushRulesEvent`, with the
/// ruleset nested under `content`. Insisting on the bare shape would make
/// every load -- and so every v3 sync -- fail for those accounts. Reading both
/// lets the refresh rewrite them in the canonical shape on first load.
///
/// The shape is reported alongside the content because the refresh compares
/// bare content against bare content: a wrapped record whose rules already
/// match the current defaults would compare equal and never be rewritten,
/// leaving the database value wrapped and sync emitting a double-wrapped
/// `m.push_rules` event forever.
fn parse_stored_push_rules(stored: JsonValue) -> Option<(PushRulesEventContent, StoredShape)> {
    if let Ok(content) = serde_json::from_value::<PushRulesEventContent>(stored.clone()) {
        return Some((content, StoredShape::Bare));
    }
    serde_json::from_value::<PushRulesEvent>(stored)
        .ok()
        .map(|event| (event.content, StoredShape::Wrapped))
}

/// Which of the two historical shapes a stored `m.push_rules` record used.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StoredShape {
    /// The canonical bare `PushRulesEventContent`.
    Bare,
    /// A whole `PushRulesEvent`, as the admin command used to write.
    Wrapped,
}

/// Merges the current defaults into `stored`, returning the result and the
/// JSON to persist when the record needs rewriting.
///
/// `rewrite_shape` forces the rewrite for a record that parsed out of the
/// legacy wrapped shape. Its content may already equal the current defaults,
/// in which case the comparison below sees two identical bare values and would
/// leave the wrapped record in place.
fn refresh_push_rules_content(
    user_id: &UserId,
    stored: Option<PushRulesEventContent>,
    rewrite_shape: bool,
) -> AppResult<(PushRulesEventContent, Option<JsonValue>)> {
    let stored_json = stored.as_ref().map(serde_json::to_value).transpose()?;
    let mut content =
        stored.unwrap_or_else(|| PushRulesEventContent::new(Ruleset::server_default(user_id)));

    content
        .global
        .update_with_server_default(Ruleset::server_default(user_id));
    let refreshed_json = serde_json::to_value(&content)?;

    let changed = rewrite_shape || stored_json.as_ref() != Some(&refreshed_json);
    Ok((content, changed.then_some(refreshed_json)))
}

/// Makes the user's push rules for the room `from` apply to `to` as well.
///
/// Called when a user joins the successor of an upgraded room, so that muting and other
/// per-room notification settings carry over. Rules the user already has for `to` are kept.
pub async fn copy_room_push_rules(user_id: &UserId, from: &RoomId, to: &RoomId) -> AppResult<()> {
    // The save is a compare-and-set; retry a few times if the rules change underneath us.
    for _ in 0..3 {
        let Some(mut writable) = get_writable_push_rules(user_id).await? else {
            // Unparseable rules are preserved rather than overwritten; see `get_push_rules`.
            return Ok(());
        };
        if !copy_room_rules(&mut writable.content.global, from, to) {
            return Ok(());
        }
        if writable.save(user_id).await? {
            return Ok(());
        }
    }
    tracing::warn!(%user_id, %from, %to, "push rules kept changing; not copied to the upgraded room");
    Ok(())
}

/// Adds, next to each user-defined rule that targets room `from`, a copy targeting `to`.
///
/// Covers `room` rules, whose ID is the room ID, and `override`/`underride` rules with an
/// `event_match` condition on `room_id`. A conditional rule is copied only if its ID contains
/// the room ID, as the ones clients create for a room do, so that the copy's ID follows from
/// the original's. Returns whether anything was added.
fn copy_room_rules(ruleset: &mut Ruleset, from: &RoomId, to: &RoomId) -> bool {
    let mut copied = false;

    if let Some(rule) = ruleset.room.get(from.as_str())
        && !rule.default
        && !ruleset.room.contains(to.as_str())
    {
        let mut copy = rule.clone();
        copy.rule_id = to.to_owned();
        ruleset.room.insert(copy);
        copied = true;
    }

    for rules in [&mut ruleset.override_, &mut ruleset.underride] {
        let existing = rules
            .iter()
            .map(|rule| rule.rule_id.clone())
            .collect::<BTreeSet<_>>();
        let mut updated = IndexSet::with_capacity(rules.len());
        for rule in rules.drain(..) {
            let copy = copy_conditional_rule(&rule, from, to)
                .filter(|copy| !existing.contains(&copy.rule_id));
            updated.insert(rule);
            if let Some(copy) = copy {
                // Right after the original, so it keeps the same priority.
                updated.insert(copy);
                copied = true;
            }
        }
        *rules = updated;
    }

    copied
}

fn copy_conditional_rule(
    rule: &ConditionalPushRule,
    from: &RoomId,
    to: &RoomId,
) -> Option<ConditionalPushRule> {
    let targets_room = |condition: &PushCondition| {
        matches!(condition, PushCondition::EventMatch(data)
            if data.key == "room_id" && data.pattern == from.as_str())
    };
    if rule.default
        || !rule.rule_id.contains(from.as_str())
        || !rule.conditions.iter().any(targets_room)
    {
        return None;
    }

    let mut copy = rule.clone();
    copy.rule_id = rule.rule_id.replace(from.as_str(), to.as_str());
    for condition in &mut copy.conditions {
        if let PushCondition::EventMatch(data) = condition
            && data.key == "room_id"
            && data.pattern == from.as_str()
        {
            data.pattern = to.to_string();
        }
    }
    Some(copy)
}

pub async fn get_global_datas(user_id: &UserId) -> DataResult<Vec<DbUserData>> {
    data::user::get_global_datas(user_id).await
}

pub async fn delete_all_media(user_id: &UserId) -> AppResult<i64> {
    let medias = data::media::list_media_created_by(user_id).await?;
    let mut deleted = 0_i64;
    let mut first_err: Option<AppError> = None;

    for (origin_server, media_id) in &medias {
        match crate::media::delete_media(origin_server, media_id).await {
            Ok(()) => deleted += 1,
            Err(e) => {
                tracing::warn!(
                    %user_id,
                    %origin_server,
                    %media_id,
                    "failed to delete user media during erasure; retaining metadata for retry: {e}"
                );
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(deleted)
}

pub async fn deactivate_account(user_id: &UserId) -> AppResult<()> {
    data::user::mark_deactivated(user_id).await?;
    Ok(())
}

#[cfg(test)]
mod push_rules_tests {
    use super::refresh_push_rules_content;
    use crate::core::events::push_rules::PushRulesEventContent;
    use crate::core::push::{ConditionalPushRule, Ruleset};
    use crate::core::user_id;

    #[test]
    fn refresh_is_persisted_only_when_defaults_change() {
        let user_id = user_id!("@user:example.org");
        let stale_default = ConditionalPushRule {
            actions: vec![],
            default: true,
            enabled: true,
            rule_id: ".stale.default".to_owned(),
            conditions: vec![],
        };
        let stored = PushRulesEventContent::new(Ruleset {
            override_: [stale_default].into(),
            ..Default::default()
        });

        let (refreshed, changed_json) =
            refresh_push_rules_content(user_id, Some(stored), false).unwrap();
        assert!(changed_json.is_some());
        assert!(!refreshed.global.override_.contains(".stale.default"));

        let (_, unchanged_json) =
            refresh_push_rules_content(user_id, Some(refreshed), false).unwrap();
        assert!(unchanged_json.is_none());
    }

    /// Accounts provisioned by the admin command stored a whole
    /// `PushRulesEvent`; reading only the bare shape made every sync for them
    /// fail.
    #[test]
    fn wrapped_push_rules_records_are_still_readable() {
        let user_id = user_id!("@user:example.org");
        let wrapped = serde_json::json!({
            "type": "m.push_rules",
            "content": { "global": { "override": [], "content": [], "room": [],
                                     "sender": [], "underride": [] } }
        });

        let parsed = super::parse_stored_push_rules(wrapped).expect("wrapped record parses");
        let (content, changed_json) =
            super::refresh_push_rules_content(user_id, Some(parsed.0), true).unwrap();

        // Defaults are merged in, and the record is rewritten in the bare shape.
        assert!(!content.global.override_.is_empty());
        let rewritten = changed_json.expect("record is normalized");
        assert!(rewritten.get("global").is_some());
        assert!(rewritten.get("content").is_none());
    }

    /// A wrapped record whose rules already match the current defaults still
    /// has to be rewritten: comparing the parsed bare content finds no change,
    /// so without forcing it the database keeps the wrapped value and sync
    /// keeps emitting a double-wrapped `m.push_rules` event.
    #[test]
    fn wrapped_record_matching_defaults_is_still_normalized() {
        let user_id = user_id!("@user:example.org");
        let defaults = PushRulesEventContent::new(Ruleset::server_default(user_id));
        let wrapped = serde_json::json!({
            "type": "m.push_rules",
            "content": serde_json::to_value(&defaults).unwrap(),
        });

        let (parsed, shape) = super::parse_stored_push_rules(wrapped).expect("parses");
        assert_eq!(shape, super::StoredShape::Wrapped);

        let (_, changed_json) =
            super::refresh_push_rules_content(user_id, Some(parsed), true).unwrap();
        let rewritten = changed_json.expect("wrapped record is rewritten even when rules match");
        assert!(rewritten.get("global").is_some());
        assert!(rewritten.get("content").is_none());
    }

    /// A stored value matching neither shape must not be mistaken for a
    /// missing one, or the refresh would overwrite it with defaults.
    #[test]
    fn unparseable_push_rules_are_distinguished_from_missing() {
        let junk = serde_json::json!({ "something": "a client stored this" });
        assert!(super::parse_stored_push_rules(junk).is_none());

        // Missing and unparseable both parse to `None`; only the presence of
        // the raw value tells them apart, which is what `get_push_rules` uses
        // to decide whether persisting is safe.
        let (content, changed_json) =
            refresh_push_rules_content(user_id!("@user:example.org"), None, false).unwrap();
        assert!(!content.global.override_.is_empty());
        assert!(
            changed_json.is_some(),
            "a genuinely missing record is still created"
        );
    }

    #[test]
    fn missing_push_rules_are_created_for_sync_delivery() {
        let user_id = user_id!("@user:example.org");
        let (content, changed_json) = refresh_push_rules_content(user_id, None, false).unwrap();

        assert!(changed_json.is_some());
        assert!(!content.global.override_.is_empty());
    }

    #[test]
    fn refresh_preserves_unknown_content_and_ruleset_fields() {
        let raw = serde_json::json!({
            "global": {
                "org.example.ruleset_extension": {"enabled": true}
            },
            "org.example.content_extension": [1, 2, 3]
        });
        let (stored, shape) = super::parse_stored_push_rules(raw).expect("record parses");

        let (_, changed_json) = refresh_push_rules_content(
            user_id!("@user:example.org"),
            Some(stored),
            shape == super::StoredShape::Wrapped,
        )
        .unwrap();
        let refreshed = changed_json.expect("missing defaults trigger a refresh");

        assert_eq!(
            refreshed["org.example.content_extension"],
            serde_json::json!([1, 2, 3])
        );
        assert_eq!(
            refreshed["global"]["org.example.ruleset_extension"],
            serde_json::json!({"enabled": true})
        );
    }

    #[test]
    fn room_push_rules_are_copied_to_the_upgraded_room() {
        let old_room = crate::core::room_id!("!old:example.org");
        let new_room = crate::core::room_id!("!new:example.org");
        let room_condition = serde_json::json!([
            {"kind": "event_match", "key": "room_id", "pattern": "!old:example.org"}
        ]);
        let mut ruleset: Ruleset = serde_json::from_value(serde_json::json!({
            "override": [
                {
                    "rule_id": "!old:example.org",
                    "default": false,
                    "enabled": true,
                    "conditions": room_condition,
                    "actions": []
                },
                {
                    "rule_id": "unrelated",
                    "default": false,
                    "enabled": true,
                    "conditions": room_condition,
                    "actions": []
                }
            ],
            "room": [
                {"rule_id": "!old:example.org", "default": false, "enabled": true, "actions": []}
            ]
        }))
        .unwrap();

        assert!(super::copy_room_rules(&mut ruleset, old_room, new_room));

        let override_ids = ruleset
            .override_
            .iter()
            .map(|rule| rule.rule_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            override_ids,
            ["!old:example.org", "!new:example.org", "unrelated"],
            "the copy sits next to the original; rules without the room in their ID stay put"
        );
        let copy = ruleset.override_.get("!new:example.org").unwrap();
        let conditions = serde_json::to_value(&copy.conditions).unwrap();
        assert_eq!(conditions[0]["pattern"], "!new:example.org");
        assert!(ruleset.room.contains("!old:example.org"));
        assert!(ruleset.room.contains("!new:example.org"));

        // Running it again finds the copies already in place.
        assert!(!super::copy_room_rules(&mut ruleset, old_room, new_room));
    }

    #[test]
    fn existing_rules_for_the_upgraded_room_are_kept() {
        let old_room = crate::core::room_id!("!old:example.org");
        let new_room = crate::core::room_id!("!new:example.org");
        let mut ruleset: Ruleset = serde_json::from_value(serde_json::json!({
            "room": [
                {"rule_id": "!old:example.org", "default": false, "enabled": true, "actions": []},
                {"rule_id": "!new:example.org", "default": false, "enabled": false, "actions": []}
            ]
        }))
        .unwrap();

        assert!(!super::copy_room_rules(&mut ruleset, old_room, new_room));
        assert!(!ruleset.room.get("!new:example.org").unwrap().enabled);
    }
}
