//! Synapse Admin API - User Management
//!
//! Phase 1 (MAS Critical):
//! - GET/PUT /_synapse/admin/v2/users/{user_id}
//! - GET /_synapse/admin/v2/users
//! - GET /_synapse/admin/v3/users
//! - POST /_synapse/admin/v1/users/{user_id}/_allow_cross_signing_replacement_without_uia
//!
//! Phase 2 (User Management):
//! - POST /_synapse/admin/v1/deactivate/{user_id}
//! - POST /_synapse/admin/v1/reset_password/{user_id}
//! - GET/PUT /_synapse/admin/v1/users/{user_id}/admin
//! - POST/DELETE /_synapse/admin/v1/users/{user_id}/shadow_ban
//! - POST /_palpo/admin/v1/users/{user_id}/login_token (Palpo extension, also available under
//!   /_synapse/admin for existing admin clients)

use salvo::extract::*;
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

use crate::core::identifiers::*;
use crate::exts::*;
use crate::{
    AppResult, EmptyResult, JsonResult, MatrixError, TOKEN_LENGTH, config, data, empty_ok, json_ok,
    user, utils,
};

#[cfg(test)]
mod list_tests;

// ============================================================================
// Response/Request Types
// ============================================================================

/// User info for admin API v2
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct UserInfoV2 {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub displayname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threepids: Option<Vec<ThreepidInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    pub is_guest: bool,
    pub admin: bool,
    pub deactivated: bool,
    pub shadow_banned: bool,
    pub suspended: bool,
    pub locked: bool,
    pub creation_ts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub appservice_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consent_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consent_ts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consent_server_notice_sent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_ids: Option<Vec<ExternalIdInfo>>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize, Deserialize)]
pub struct ThreepidInfo {
    pub medium: String,
    pub address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validated_at: Option<i64>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize, Deserialize)]
pub struct ExternalIdInfo {
    pub auth_provider: String,
    pub external_id: String,
}

/// Keep explicit null distinct from an omitted profile field.
fn present_profile_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(Some)
}

/// Request body for PUT /v2/users/{user_id}
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct PutUserReqBody {
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub logout_devices: Option<bool>,
    #[serde(default, deserialize_with = "present_profile_string")]
    pub displayname: Option<Option<String>>,
    #[serde(default, deserialize_with = "present_profile_string")]
    pub avatar_url: Option<Option<String>>,
    #[serde(default)]
    pub threepids: Option<Vec<ThreepidInfo>>,
    #[serde(default)]
    pub external_ids: Option<Vec<ExternalIdInfo>>,
    #[serde(default)]
    pub admin: Option<bool>,
    #[serde(default)]
    pub deactivated: Option<bool>,
    #[serde(default)]
    pub locked: Option<bool>,
    #[serde(default)]
    pub user_type: Option<String>,
}

/// Response for user list
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct UsersListResponse {
    pub users: Vec<UserInfoV2>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_token: Option<String>,
    pub total: i64,
}

/// Request for deactivate
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct DeactivateReqBody {
    #[serde(default)]
    pub erase: Option<bool>,
}

/// Request for reset password
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct ResetPasswordReqBody {
    pub new_password: String,
    #[serde(default)]
    pub logout_devices: Option<bool>,
}

/// Request for suspend
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct SuspendReqBody {
    pub suspend: bool,
}

/// Response for suspend
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct SuspendResponse {
    pub user_id: String,
    pub suspended: bool,
}

/// Request for login token
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Default, Deserialize)]
pub struct LoginTokenReqBody {
    /// Requested lifetime of the token in milliseconds.
    ///
    /// Defaults to the server's `login_token_ttl` and is clamped to
    /// [`MIN_LOGIN_TOKEN_TTL_MS`, `MAX_LOGIN_TOKEN_TTL_MS`].
    #[serde(default)]
    pub expires_in_ms: Option<u64>,
}

/// Response for login token
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct LoginTokenResponse {
    /// The single-use token to send as `token` in an `m.login.token` login.
    pub login_token: String,
    /// The lifetime of the token in milliseconds.
    pub expires_in_ms: u64,
}

/// Response for admin status
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct AdminStatusResponse {
    pub admin: bool,
}

/// Request for admin status
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct AdminStatusReqBody {
    pub admin: bool,
}

/// Response for cross signing
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct CrossSigningResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updatable_without_uia_before_ms: Option<i64>,
}

// ============================================================================
// Phase 2 Types
// ============================================================================

/// Response for whois
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct WhoisResponse {
    pub user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<std::collections::HashMap<String, WhoisDeviceInfo>>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct WhoisDeviceInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<WhoisSessionInfo>>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct WhoisSessionInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connections: Option<Vec<WhoisConnectionInfo>>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct WhoisConnectionInfo {
    pub ip: Option<String>,
    pub last_seen: Option<i64>,
    pub user_agent: Option<String>,
}

/// Response for joined_rooms
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct JoinedRoomsResponse {
    pub joined_rooms: Vec<String>,
    pub total: i64,
}

/// Response for pushers
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct PushersResponse {
    pub pushers: Vec<serde_json::Value>,
    pub total: i64,
}

/// Response for account data
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct AccountDataResponse {
    pub account_data: AccountDataContent,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct AccountDataContent {
    pub global: std::collections::HashMap<String, serde_json::Value>,
    pub rooms:
        std::collections::HashMap<String, std::collections::HashMap<String, serde_json::Value>>,
}

/// Request for ratelimit
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct RateLimitReqBody {
    #[serde(default)]
    pub messages_per_second: Option<i32>,
    #[serde(default)]
    pub burst_count: Option<i32>,
}

/// Response for ratelimit
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct RateLimitResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_per_second: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub burst_count: Option<i32>,
}

// ============================================================================
// Helper functions
// ============================================================================

/// Reject a user ID that does not belong to this server.
///
/// Accounts on other homeservers are owned by those servers: this server cannot
/// create, deactivate or otherwise manage them. Without this check a write for
/// a remote ID would create a placeholder `users` row that affects nothing.
fn ensure_local_user(user_id: &UserId) -> AppResult<()> {
    if user_id.is_local() {
        Ok(())
    } else {
        Err(MatrixError::invalid_param("This endpoint can only be used with local users").into())
    }
}

async fn build_user_info(user_id: &UserId) -> crate::AppResult<UserInfoV2> {
    let db_user = data::user::get_user(user_id)
        .await
        .map_err(|_| MatrixError::not_found("User not found"))?;

    let display_name = data::user::display_name(user_id).await.ok().flatten();
    let avatar_url = data::user::avatar_url(user_id).await.ok().flatten();
    let threepids = data::user::get_threepids(user_id).await.ok().map(|tps| {
        tps.into_iter()
            .map(|tp| ThreepidInfo {
                medium: tp.medium,
                address: tp.address,
                added_at: Some(tp.added_at.get() as i64),
                validated_at: Some(tp.validated_at.get() as i64),
            })
            .collect()
    });
    let external_ids = data::user::get_external_ids_by_user(user_id)
        .await
        .ok()
        .map(|eids| {
            eids.into_iter()
                .map(|eid| ExternalIdInfo {
                    auth_provider: eid.auth_provider,
                    external_id: eid.external_id,
                })
                .collect()
        });

    Ok(UserInfoV2 {
        name: user_id.to_string(),
        displayname: display_name,
        threepids,
        avatar_url: avatar_url.map(|u| u.to_string()),
        is_guest: db_user.is_guest,
        admin: db_user.is_admin,
        deactivated: db_user.deactivated_at.is_some(),
        shadow_banned: db_user.shadow_banned,
        suspended: db_user.suspended_at.is_some(),
        locked: db_user.locked_at.is_some(),
        creation_ts: db_user.created_at.get() as i64,
        appservice_id: db_user.appservice_id,
        consent_version: db_user.consent_version,
        consent_ts: db_user.consent_at.map(|t| t.get() as i64),
        consent_server_notice_sent: db_user.consent_server_notice_sent,
        user_type: db_user.ty,
        external_ids,
    })
}

async fn build_users_list(
    filter: &data::user::ListUsersFilter,
) -> crate::AppResult<UsersListResponse> {
    let (from, _) = filter.pagination()?;
    let (users, total) = data::user::list_users(filter).await?;

    let mut user_infos: Vec<UserInfoV2> = Vec::new();
    for db_user in users.into_iter() {
        let uid = &db_user.id;
        let display_name = data::user::display_name(uid).await.ok().flatten();
        let avatar_url = data::user::avatar_url(uid).await.ok().flatten();

        user_infos.push(UserInfoV2 {
            name: uid.to_string(),
            displayname: display_name,
            threepids: None, // Not included in list response for performance
            avatar_url: avatar_url.map(|u| u.to_string()),
            is_guest: db_user.is_guest,
            admin: db_user.is_admin,
            deactivated: db_user.deactivated_at.is_some(),
            shadow_banned: db_user.shadow_banned,
            suspended: db_user.suspended_at.is_some(),
            locked: db_user.locked_at.is_some(),
            creation_ts: db_user.created_at.get() as i64,
            appservice_id: db_user.appservice_id,
            consent_version: db_user.consent_version,
            consent_ts: db_user.consent_at.map(|t| t.get() as i64),
            consent_server_notice_sent: db_user.consent_server_notice_sent,
            user_type: db_user.ty,
            external_ids: None,
        });
    }

    let next = from.saturating_add(user_infos.len() as i64);
    let next_token = if !user_infos.is_empty() && next < total {
        Some(next.to_string())
    } else {
        None
    };

    Ok(UsersListResponse {
        users: user_infos,
        next_token,
        total,
    })
}

// ============================================================================
// Phase 1: MAS Critical Endpoints
// ============================================================================

/// GET /_synapse/admin/v2/users/{user_id}
///
/// Get details of a single user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_user_v2(user_id: PathParam<OwnedUserId>) -> JsonResult<UserInfoV2> {
    let user_id = user_id.into_inner();
    json_ok(build_user_info(&user_id).await?)
}

/// PUT /_synapse/admin/v2/users/{user_id}
///
/// Create or modify a user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn put_user_v2(
    user_id: PathParam<OwnedUserId>,
    body: JsonBody<PutUserReqBody>,
    res: &mut salvo::Response,
) -> JsonResult<UserInfoV2> {
    let user_id = user_id.into_inner();
    ensure_local_user(&user_id)?;
    let body = body.into_inner();

    // Refuse before touching anything so the request is all-or-nothing.
    let write_admin = match body.admin {
        Some(admin) => user::ensure_local_admin_change_allowed(&user_id, admin).await?,
        None => false,
    };

    // Check if user exists
    let user_exists = data::user::user_exists(&user_id).await.unwrap_or(false);

    if !user_exists {
        // Create new user
        user::create_user(user_id.clone(), body.password.as_deref()).await?;
        res.status_code(salvo::http::StatusCode::CREATED);
    } else {
        // Update password if provided
        if let Some(password) = &body.password {
            crate::user::set_password(&user_id, password).await?;

            // Logout devices if requested
            if body.logout_devices.unwrap_or(true) {
                user::remove_all_devices(&user_id).await?;
            }
        }
    }

    // Update display name
    if let Some(display_name) = &body.displayname {
        user::profile::set_display_name(
            &user_id,
            display_name.as_deref().filter(|name| !name.is_empty()),
        )
        .await?;
    }

    // Update threepids
    if let Some(threepids) = body.threepids {
        let entries: Vec<(String, String, Option<i64>, Option<i64>)> = threepids
            .into_iter()
            .map(|tp| (tp.medium, tp.address, tp.added_at, tp.validated_at))
            .collect();
        data::user::replace_threepids(&user_id, &entries).await?;
    }

    // Update avatar
    if let Some(avatar_url) = &body.avatar_url {
        user::profile::set_admin_avatar(&user_id, avatar_url.as_deref().unwrap_or_default())
            .await?;
    }

    // Update admin status
    if let Some(admin) = body.admin
        && write_admin
    {
        data::user::set_admin(&user_id, admin).await?;
    }

    // Update deactivated status
    if let Some(deactivated) = body.deactivated {
        if deactivated {
            data::user::deactivate(&user_id).await?;
            user::remove_all_devices(&user_id).await?;
        } else {
            data::user::reactivate(&user_id).await?;
        }
    }

    // Update locked status
    if let Some(locked) = body.locked {
        data::user::set_locked(&user_id, locked, None).await?;
    }

    // Update user type
    if let Some(user_type) = body.user_type {
        data::user::set_user_type(&user_id, Some(user_type.as_str())).await?;
    }

    // Update external IDs if provided
    if let Some(external_ids) = body.external_ids {
        let ids: Vec<(String, String)> = external_ids
            .into_iter()
            .map(|eid| (eid.auth_provider, eid.external_id))
            .collect();
        data::user::replace_external_ids(&user_id, &ids).await?;
    }

    // Return updated user info
    json_ok(build_user_info(&user_id).await?)
}

/// GET /_synapse/admin/v2/users
///
/// List all users with pagination and filtering
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn list_users_v2(
    from: QueryParam<i64, false>,
    limit: QueryParam<i64, false>,
    user_id: QueryParam<String, false>,
    name: QueryParam<String, false>,
    guests: QueryParam<bool, false>,
    deactivated: QueryParam<bool, false>,
    admins: QueryParam<bool, false>,
    order_by: QueryParam<String, false>,
    dir: QueryParam<String, false>,
) -> JsonResult<UsersListResponse> {
    let name_filter = name.into_inner().or(user_id.into_inner());
    let filter = data::user::ListUsersFilter {
        server_name: Some(config::get().server_name.to_string()),
        from: from.into_inner(),
        limit: limit.into_inner(),
        name: name_filter,
        guests: guests.into_inner(),
        // V2's flag includes deactivated users, rather than selecting only them.
        deactivated: if deactivated.into_inner().unwrap_or(false) {
            None
        } else {
            Some(false)
        },
        admins: admins.into_inner(),
        user_types: None,
        order_by: order_by.into_inner(),
        dir: dir.into_inner(),
    };

    json_ok(build_users_list(&filter).await?)
}

/// GET /_synapse/admin/v3/users
///
/// V3 uses a three-way deactivated filter (absent means both states).
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn list_users_v3(
    from: QueryParam<i64, false>,
    limit: QueryParam<i64, false>,
    user_id: QueryParam<String, false>,
    name: QueryParam<String, false>,
    guests: QueryParam<bool, false>,
    deactivated: QueryParam<bool, false>,
    not_deactivated: QueryParam<bool, false>,
    admins: QueryParam<bool, false>,
    order_by: QueryParam<String, false>,
    dir: QueryParam<String, false>,
) -> JsonResult<UsersListResponse> {
    let name_filter = name.into_inner().or(user_id.into_inner());
    // Preserve the old Palpo alias; the documented parameter wins if both occur.
    let deactivated = deactivated
        .into_inner()
        .or_else(|| not_deactivated.into_inner().map(|val| !val));
    let filter = data::user::ListUsersFilter {
        server_name: Some(config::get().server_name.to_string()),
        from: from.into_inner(),
        limit: limit.into_inner(),
        name: name_filter,
        guests: guests.into_inner(),
        deactivated,
        admins: admins.into_inner(),
        user_types: None,
        order_by: order_by.into_inner(),
        dir: dir.into_inner(),
    };

    json_ok(build_users_list(&filter).await?)
}

/// POST /_synapse/admin/v1/users/{user_id}/_allow_cross_signing_replacement_without_uia
///
/// Allow a user to replace cross-signing keys without UIA
/// This replacement is permitted for 10 minutes
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn allow_cross_signing_replacement(
    user_id: PathParam<OwnedUserId>,
) -> JsonResult<CrossSigningResponse> {
    let user_id = user_id.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    // Check if user has a master cross-signing key
    if !data::user::key::has_master_cross_signing_key(&user_id).await? {
        return Err(MatrixError::not_found("User has no master cross-signing key").into());
    }

    // Allow replacement for 10 minutes
    let now_ms = crate::core::UnixMillis::now().get() as i64;
    let expires_ts = now_ms + 10 * 60 * 1000;
    data::user::key::set_cross_signing_replacement_allowed(&user_id, expires_ts).await?;

    json_ok(CrossSigningResponse {
        updatable_without_uia_before_ms: Some(expires_ts),
    })
}

// ============================================================================
// Phase 2: User Management Endpoints
// ============================================================================

/// POST /_synapse/admin/v1/deactivate/{user_id}
///
/// Deactivate a user account
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn deactivate_user(
    user_id: PathParam<OwnedUserId>,
    body: JsonBody<DeactivateReqBody>,
) -> EmptyResult {
    let user_id = user_id.into_inner();
    ensure_local_user(&user_id)?;
    let body = body.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    // Get all joined rooms before deactivation
    let joined_rooms = data::user::joined_rooms(&user_id).await?;

    // Perform full deactivation
    user::full_user_deactivate(&user_id, &joined_rooms).await?;

    // Erase user data if requested
    if body.erase.unwrap_or(false) {
        // Delete all media
        user::delete_all_media(&user_id).await?;
    }

    empty_ok()
}

/// POST /_synapse/admin/v1/reset_password/{user_id}
///
/// Reset a user's password
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn reset_password(
    user_id: PathParam<OwnedUserId>,
    body: JsonBody<ResetPasswordReqBody>,
) -> EmptyResult {
    let user_id = user_id.into_inner();
    ensure_local_user(&user_id)?;
    let body = body.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    // Hash and set new password
    crate::user::set_password(&user_id, &body.new_password).await?;

    // Logout all devices if requested (default true)
    if body.logout_devices.unwrap_or(true) {
        user::remove_all_devices(&user_id).await?;
    }

    empty_ok()
}

/// GET /_synapse/admin/v1/users/{user_id}/admin
///
/// Get admin status of a user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_admin_status(user_id: PathParam<OwnedUserId>) -> JsonResult<AdminStatusResponse> {
    let user_id = user_id.into_inner();

    let is_admin = data::user::is_admin(&user_id)
        .await
        .map_err(|_| MatrixError::not_found("User not found"))?;

    json_ok(AdminStatusResponse { admin: is_admin })
}

/// PUT /_synapse/admin/v1/users/{user_id}/admin
///
/// Set admin status of a user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn set_admin_status(
    user_id: PathParam<OwnedUserId>,
    body: JsonBody<AdminStatusReqBody>,
) -> EmptyResult {
    let user_id = user_id.into_inner();
    ensure_local_user(&user_id)?;
    let body = body.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    if user::ensure_local_admin_change_allowed(&user_id, body.admin).await? {
        data::user::set_admin(&user_id, body.admin).await?;
    }

    empty_ok()
}

/// POST /_synapse/admin/v1/users/{user_id}/shadow_ban
///
/// Shadow ban a user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn shadow_ban_user(user_id: PathParam<OwnedUserId>) -> EmptyResult {
    let user_id = user_id.into_inner();
    ensure_local_user(&user_id)?;

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    data::user::set_shadow_banned(&user_id, true).await?;

    empty_ok()
}

/// DELETE /_synapse/admin/v1/users/{user_id}/shadow_ban
///
/// Remove shadow ban from a user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn unshadow_ban_user(user_id: PathParam<OwnedUserId>) -> EmptyResult {
    let user_id = user_id.into_inner();
    ensure_local_user(&user_id)?;

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    data::user::set_shadow_banned(&user_id, false).await?;

    empty_ok()
}

/// PUT /_synapse/admin/v1/suspend/{user_id}
///
/// Suspend or unsuspend a user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn suspend_user(
    user_id: PathParam<OwnedUserId>,
    body: JsonBody<SuspendReqBody>,
) -> JsonResult<SuspendResponse> {
    let user_id = user_id.into_inner();
    ensure_local_user(&user_id)?;
    let body = body.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    data::user::set_suspended(&user_id, body.suspend).await?;

    json_ok(SuspendResponse {
        user_id: user_id.to_string(),
        suspended: body.suspend,
    })
}

/// Smallest lifetime an admin may request for a login token, in milliseconds.
const MIN_LOGIN_TOKEN_TTL_MS: u64 = 1_000;
/// Largest lifetime an admin may request for a login token, in milliseconds.
const MAX_LOGIN_TOKEN_TTL_MS: u64 = 900_000;

/// POST /_palpo/admin/v1/users/{user_id}/login_token
///
/// Mint a single-use `m.login.token` for a local user, so that a trusted
/// control panel can log a freshly provisioned device in without ever handling
/// the user's password.
/// This is a Palpo extension, not Synapse's `/users/{user_id}/login` endpoint:
/// that endpoint returns an access token directly and does not create a device.
/// The shared admin router also exposes this path under `/_synapse/admin`.
///
/// The token is redeemed with the standard `m.login.token` flow of
/// `POST /_matrix/client/v3/login`, is invalidated on first use, and expires
/// after `expires_in_ms`.
///
/// The request body is optional: `{"expires_in_ms": <u64>}` overrides the
/// server's `login_token_ttl`, clamped to
/// [`MIN_LOGIN_TOKEN_TTL_MS`, `MAX_LOGIN_TOKEN_TTL_MS`].
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn create_user_login_token(
    user_id: PathParam<OwnedUserId>,
    req: &mut Request,
) -> JsonResult<LoginTokenResponse> {
    let user_id = user_id.into_inner();

    // Login tokens are only meaningful for accounts this server authenticates.
    if !user_id.is_local() {
        return Err(
            MatrixError::invalid_param("Can only create login tokens for local users").into(),
        );
    }

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    let target_user = data::user::get_user(&user_id).await?;
    user::ensure_account_usable(&target_user)?;

    let expires_in_ms = requested_login_token_ttl(read_login_token_req_body(req).await?);

    let login_token = utils::random_string(TOKEN_LENGTH);
    user::create_login_token_with_ttl(&user_id, &login_token, expires_in_ms).await?;

    json_ok(LoginTokenResponse {
        login_token,
        expires_in_ms,
    })
}

/// Parse the optional JSON body of the login token endpoint.
async fn read_login_token_req_body(req: &mut Request) -> AppResult<LoginTokenReqBody> {
    let payload = req.payload().await?;
    if payload.is_empty() {
        return Ok(LoginTokenReqBody::default());
    }

    serde_json::from_slice::<LoginTokenReqBody>(payload)
        .map_err(|e| MatrixError::bad_json(e.to_string()).into())
}

/// Resolve the requested lifetime against the server default and the allowed
/// bounds.
fn requested_login_token_ttl(body: LoginTokenReqBody) -> u64 {
    body.expires_in_ms
        .unwrap_or_else(|| config::get().login_token_ttl)
        .clamp(MIN_LOGIN_TOKEN_TTL_MS, MAX_LOGIN_TOKEN_TTL_MS)
}

// ============================================================================
// Phase 2: Extended User Management
// ============================================================================

/// GET /_synapse/admin/v1/whois/{user_id}
///
/// Get information about a user's sessions
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn whois_user(user_id: PathParam<OwnedUserId>) -> JsonResult<WhoisResponse> {
    let user_id = user_id.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    // Get user's devices and session info
    let devices = data::user::device::get_devices(&user_id).await?;
    let mut device_map = std::collections::HashMap::new();

    for device in devices {
        let connections = vec![WhoisConnectionInfo {
            ip: device.last_seen_ip,
            last_seen: device.last_seen_at.map(|t| t.get() as i64),
            user_agent: device.user_agent,
        }];

        device_map.insert(
            device.device_id.to_string(),
            WhoisDeviceInfo {
                sessions: Some(vec![WhoisSessionInfo {
                    connections: Some(connections),
                }]),
            },
        );
    }

    json_ok(WhoisResponse {
        user_id: user_id.to_string(),
        devices: if device_map.is_empty() {
            None
        } else {
            Some(device_map)
        },
    })
}

/// GET /_synapse/admin/v1/users/{user_id}/joined_rooms
///
/// Get list of rooms a user has joined
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn user_joined_rooms(user_id: PathParam<OwnedUserId>) -> JsonResult<JoinedRoomsResponse> {
    let user_id = user_id.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    let rooms = data::user::joined_rooms(&user_id).await?;
    let total = rooms.len() as i64;

    json_ok(JoinedRoomsResponse {
        joined_rooms: rooms.into_iter().map(|r| r.to_string()).collect(),
        total,
    })
}

/// GET /_synapse/admin/v1/users/{user_id}/pushers
///
/// Get all pushers for a user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn user_pushers(user_id: PathParam<OwnedUserId>) -> JsonResult<PushersResponse> {
    let user_id = user_id.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    let pushers = data::user::pusher::get_pushers(&user_id).await?;
    let total = pushers.len() as i64;

    let pusher_list: Vec<serde_json::Value> = pushers
        .into_iter()
        .map(|p| {
            serde_json::json!({
                "app_display_name": p.app_display_name,
                "app_id": p.app_id,
                "device_display_name": p.device_display_name,
                "kind": p.kind,
                "lang": p.lang,
                "pushkey": p.pushkey,
            })
        })
        .collect();

    json_ok(PushersResponse {
        pushers: pusher_list,
        total,
    })
}

/// GET /_synapse/admin/v1/users/{user_id}/accountdata
///
/// Get all account data for a user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn user_account_data(user_id: PathParam<OwnedUserId>) -> JsonResult<AccountDataResponse> {
    let user_id = user_id.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    let global_data = data::user::get_global_account_data(&user_id).await?;
    let room_data = data::user::get_room_account_data(&user_id).await?;

    json_ok(AccountDataResponse {
        account_data: AccountDataContent {
            global: global_data,
            rooms: room_data,
        },
    })
}

/// GET /_synapse/admin/v1/users/{user_id}/override_ratelimit
///
/// Get ratelimit override for a user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_user_ratelimit(user_id: PathParam<OwnedUserId>) -> JsonResult<RateLimitResponse> {
    let user_id = user_id.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    let ratelimit = data::user::get_ratelimit(&user_id).await?;

    json_ok(RateLimitResponse {
        messages_per_second: ratelimit.as_ref().and_then(|r| r.messages_per_second),
        burst_count: ratelimit.as_ref().and_then(|r| r.burst_count),
    })
}

/// POST /_synapse/admin/v1/users/{user_id}/override_ratelimit
///
/// Set ratelimit override for a user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn set_user_ratelimit(
    user_id: PathParam<OwnedUserId>,
    body: JsonBody<RateLimitReqBody>,
) -> JsonResult<RateLimitResponse> {
    let user_id = user_id.into_inner();
    let body = body.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    data::user::set_ratelimit(&user_id, body.messages_per_second, body.burst_count).await?;

    json_ok(RateLimitResponse {
        messages_per_second: body.messages_per_second,
        burst_count: body.burst_count,
    })
}

/// DELETE /_synapse/admin/v1/users/{user_id}/override_ratelimit
///
/// Delete ratelimit override for a user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn delete_user_ratelimit(user_id: PathParam<OwnedUserId>) -> EmptyResult {
    let user_id = user_id.into_inner();

    // Verify user exists
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    data::user::delete_ratelimit(&user_id).await?;

    empty_ok()
}

// ============================================================================
// Router
// ============================================================================

pub fn router() -> Router {
    Router::new()
        // Phase 1: MAS Critical
        // v2/users (list)
        .push(Router::with_path("v2/users").get(list_users_v2))
        // v3/users (list)
        .push(Router::with_path("v3/users").get(list_users_v3))
        // v2/users/{user_id}
        .push(
            Router::with_path("v2/users/{user_id}")
                .get(get_user_v2)
                .put(put_user_v2),
        )
        // v1/users/{user_id}/_allow_cross_signing_replacement_without_uia
        .push(
            Router::with_path("v1/users/{user_id}/_allow_cross_signing_replacement_without_uia")
                .post(allow_cross_signing_replacement),
        )
        // Phase 2: User Management
        // v1/deactivate/{user_id}
        .push(Router::with_path("v1/deactivate/{user_id}").post(deactivate_user))
        // v1/reset_password/{user_id}
        .push(Router::with_path("v1/reset_password/{user_id}").post(reset_password))
        // v1/users/{user_id}/admin
        .push(
            Router::with_path("v1/users/{user_id}/admin")
                .get(get_admin_status)
                .put(set_admin_status),
        )
        // v1/users/{user_id}/shadow_ban
        .push(
            Router::with_path("v1/users/{user_id}/shadow_ban")
                .post(shadow_ban_user)
                .delete(unshadow_ban_user),
        )
        // v1/suspend/{user_id}
        .push(Router::with_path("v1/suspend/{user_id}").put(suspend_user))
        // v1/users/{user_id}/login_token
        .push(Router::with_path("v1/users/{user_id}/login_token").post(create_user_login_token))
        // Phase 2: Extended User Management
        // v1/whois/{user_id}
        .push(Router::with_path("v1/whois/{user_id}").get(whois_user))
        // v1/users/{user_id}/joined_rooms
        .push(Router::with_path("v1/users/{user_id}/joined_rooms").get(user_joined_rooms))
        // v1/users/{user_id}/pushers
        .push(Router::with_path("v1/users/{user_id}/pushers").get(user_pushers))
        // v1/users/{user_id}/accountdata
        .push(Router::with_path("v1/users/{user_id}/accountdata").get(user_account_data))
        // v1/users/{user_id}/override_ratelimit
        .push(
            Router::with_path("v1/users/{user_id}/override_ratelimit")
                .get(get_user_ratelimit)
                .post(set_user_ratelimit)
                .delete(delete_user_ratelimit),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_login_token_ttl_uses_the_requested_lifetime() {
        assert_eq!(
            requested_login_token_ttl(LoginTokenReqBody {
                expires_in_ms: Some(300_000),
            }),
            300_000
        );
    }

    #[test]
    fn requested_login_token_ttl_clamps_to_the_allowed_range() {
        assert_eq!(
            requested_login_token_ttl(LoginTokenReqBody {
                expires_in_ms: Some(0),
            }),
            MIN_LOGIN_TOKEN_TTL_MS
        );
        assert_eq!(
            requested_login_token_ttl(LoginTokenReqBody {
                expires_in_ms: Some(u64::MAX),
            }),
            MAX_LOGIN_TOKEN_TTL_MS
        );
    }
}
