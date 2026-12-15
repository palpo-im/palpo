//! MAS (Matrix Authentication Service) Modern API Endpoints
//!
//! - GET  _synapse/mas/query_user
//! - POST _synapse/mas/provision_user
//! - GET  _synapse/mas/is_localpart_available
//! - POST _synapse/mas/upsert_device
//! - POST _synapse/mas/update_device_display_name
//! - POST _synapse/mas/delete_device
//! - POST _synapse/mas/sync_devices
//! - POST _synapse/mas/delete_user
//! - POST _synapse/mas/reactivate_user
//! - POST _synapse/mas/set_displayname
//! - POST _synapse/mas/unset_displayname
//! - POST _synapse/mas/allow_cross_signing_reset

use std::collections::HashSet;

use salvo::extract::*;
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

use crate::core::identifiers::*;
use crate::{EmptyResult, JsonResult, MatrixError, config, data, empty_ok, json_ok, user, utils};

fn localpart_to_user_id(localpart: &str) -> crate::AppResult<OwnedUserId> {
    let s = format!("@{}:{}", localpart, config::server_name());
    UserId::parse(&s).map_err(|_| MatrixError::invalid_param("Invalid localpart").into())
}

pub fn router() -> Router {
    Router::new()
        .push(Router::with_path("query_user").get(query_user))
        .push(Router::with_path("provision_user").post(provision_user))
        .push(Router::with_path("is_localpart_available").get(is_localpart_available))
        .push(Router::with_path("upsert_device").post(upsert_device))
        .push(Router::with_path("update_device_display_name").post(update_device_display_name))
        .push(Router::with_path("delete_device").post(mas_delete_device))
        .push(Router::with_path("sync_devices").post(sync_devices))
        .push(Router::with_path("delete_user").post(delete_user))
        .push(Router::with_path("reactivate_user").post(reactivate_user))
        .push(Router::with_path("set_displayname").post(set_displayname))
        .push(Router::with_path("unset_displayname").post(unset_displayname))
        .push(Router::with_path("allow_cross_signing_reset").post(allow_cross_signing_reset))
}

// Types

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct QueryUserResponse {
    pub user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    pub is_deactivated: bool,
    pub is_suspended: bool,
    /// An explicit grant is required before Pasion may attach a login.
    pub can_link_account: bool,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct ProvisionUserReqBody {
    pub localpart: String,
    #[serde(default)]
    pub set_displayname: Option<String>,
    #[serde(default)]
    pub unset_displayname: bool,
    #[serde(default)]
    pub set_avatar_url: Option<String>,
    #[serde(default)]
    pub unset_avatar_url: bool,
    #[serde(default)]
    pub set_emails: Option<Vec<String>>,
    #[serde(default)]
    pub unset_emails: bool,
    /// Mirror of the auth server's admin flag: `true` grants, `false` revokes,
    /// absent leaves the current value untouched.
    #[serde(default)]
    pub admin: Option<bool>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct UpsertDeviceReqBody {
    pub localpart: String,
    pub device_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct UpdateDeviceDisplayNameReqBody {
    pub localpart: String,
    pub device_id: String,
    pub display_name: String,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct DeleteDeviceReqBody {
    pub localpart: String,
    pub device_id: String,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct SyncDevicesReqBody {
    pub localpart: String,
    pub devices: HashSet<String>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct DeleteUserReqBody {
    pub localpart: String,
    #[serde(default)]
    pub erase: bool,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct LocalpartReqBody {
    pub localpart: String,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct SetDisplaynameReqBody {
    pub localpart: String,
    pub displayname: String,
}

fn eligible_member(user: &data::user::DbUser) -> bool {
    user.is_local
        && !user.is_admin
        && !user.is_guest
        && !user.shadow_banned
        && user.ty.is_none()
        && user.appservice_id.is_none()
        && user.deactivated_at.is_none()
        && user.suspended_at.is_none()
        && user.locked_at.is_none()
}

fn check_available(exists: bool) -> Result<(), MatrixError> {
    if exists {
        return Err(MatrixError::user_in_use("User ID already taken."));
    }
    Ok(())
}

// Endpoints

/// GET _synapse/mas/query_user?localpart=X
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn query_user(localpart: QueryParam<String, true>) -> JsonResult<QueryUserResponse> {
    let user_id = localpart_to_user_id(&localpart.into_inner())?;
    let db_user = match data::user::get_user(&user_id).await {
        Ok(user) => user,
        Err(e) if e.is_not_found() => return Err(MatrixError::not_found("User not found").into()),
        Err(e) => return Err(e.into()),
    };
    let can_link_account = eligible_member(&db_user)
        && &*user_id != config::server_user_id()
        && !crate::appservice::is_exclusive_user_id(&user_id).await?;
    let display_name = data::user::display_name(&user_id).await.ok().flatten();
    let avatar_url = data::user::avatar_url(&user_id).await.ok().flatten();
    json_ok(QueryUserResponse {
        user_id: user_id.to_string(),
        display_name,
        avatar_url: avatar_url.map(|u| u.to_string()),
        is_deactivated: db_user.deactivated_at.is_some(),
        is_suspended: db_user.suspended_at.is_some(),
        can_link_account,
    })
}

/// POST _synapse/mas/provision_user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn provision_user(
    body: JsonBody<ProvisionUserReqBody>,
    res: &mut salvo::Response,
) -> EmptyResult {
    let body = body.into_inner();
    let user_id = localpart_to_user_id(&body.localpart)?;
    let exists = data::user::user_exists(&user_id).await?;
    if !exists {
        user::create_user(user_id.clone(), None).await?;
        res.status_code(salvo::http::StatusCode::CREATED);
    } else {
        data::user::set_guest(&user_id, false).await?;
    }
    if let Some(displayname) = &body.set_displayname {
        user::profile::set_display_name(&user_id, Some(displayname)).await?;
    } else if body.unset_displayname {
        user::profile::set_display_name(&user_id, None).await?;
    }
    if let Some(avatar_url) = &body.set_avatar_url {
        user::profile::set_admin_avatar(&user_id, avatar_url).await?;
    } else if body.unset_avatar_url {
        user::profile::set_avatar(&user_id, None, None).await?;
    }
    if let Some(emails) = body.set_emails {
        let entries: Vec<(String, String, Option<i64>, Option<i64>)> = emails
            .into_iter()
            .map(|email| ("email".to_string(), email, None, None))
            .collect();
        data::user::replace_threepids(&user_id, &entries).await?;
    } else if body.unset_emails {
        data::user::replace_threepids(&user_id, &[]).await?;
    }
    if let Some(admin) = body.admin {
        data::user::set_admin(&user_id, admin).await?;
    }
    empty_ok()
}

/// GET _synapse/mas/is_localpart_available?localpart=X
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn is_localpart_available(localpart: QueryParam<String, true>) -> EmptyResult {
    let localpart = localpart.into_inner();
    let user_id = localpart_to_user_id(&localpart)
        .map_err(|_| MatrixError::invalid_username("Invalid username"))?;
    if user_id.is_historical() || user_id.localpart() != localpart {
        return Err(MatrixError::invalid_username("Invalid username").into());
    }
    check_available(data::user::user_exists(&user_id).await?)?;
    if crate::appservice::is_exclusive_user_id(&user_id).await? {
        return Err(MatrixError::exclusive("Username reserved by an application service.").into());
    }
    empty_ok()
}

/// POST _synapse/mas/upsert_device
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn upsert_device(body: JsonBody<UpsertDeviceReqBody>) -> EmptyResult {
    let body = body.into_inner();
    let user_id = localpart_to_user_id(&body.localpart)?;
    let device_id: OwnedDeviceId = body.device_id.into();
    let mut changed = false;
    if data::user::device::is_device_exists(&user_id, &device_id).await? {
        if let Some(display_name) = body.display_name {
            data::user::device::update_device(
                &user_id,
                &device_id,
                data::user::device::DeviceUpdate {
                    display_name: Some(Some(display_name)),
                    user_agent: None,
                    last_seen_ip: None,
                    last_seen_at: None,
                },
            )
            .await?;
            changed = true;
        }
    } else {
        let token = utils::random_string(64);
        data::user::device::create_device(&user_id, &device_id, &token, body.display_name, None)
            .await?;
        changed = true;
    }
    if changed {
        user::mark_device_key_update(&user_id, &device_id).await?;
        let _ = user::send_device_key_update(&user_id, &device_id).await;
    }
    empty_ok()
}

/// POST _synapse/mas/update_device_display_name
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn update_device_display_name(
    body: JsonBody<UpdateDeviceDisplayNameReqBody>,
) -> EmptyResult {
    let body = body.into_inner();
    let user_id = localpart_to_user_id(&body.localpart)?;
    let device_id: OwnedDeviceId = body.device_id.into();
    data::user::device::update_device(
        &user_id,
        &device_id,
        data::user::device::DeviceUpdate {
            display_name: Some(Some(body.display_name)),
            user_agent: None,
            last_seen_ip: None,
            last_seen_at: None,
        },
    )
    .await?;
    user::mark_device_key_update(&user_id, &device_id).await?;
    let _ = user::send_device_key_update(&user_id, &device_id).await;
    empty_ok()
}

/// POST _synapse/mas/delete_device
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn mas_delete_device(body: JsonBody<DeleteDeviceReqBody>) -> EmptyResult {
    let body = body.into_inner();
    let user_id = localpart_to_user_id(&body.localpart)?;
    let device_id: OwnedDeviceId = body.device_id.into();
    user::remove_device(&user_id, &device_id).await?;
    empty_ok()
}

/// POST _synapse/mas/sync_devices
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn sync_devices(body: JsonBody<SyncDevicesReqBody>) -> EmptyResult {
    let body = body.into_inner();
    let user_id = localpart_to_user_id(&body.localpart)?;
    let current_devices = data::user::device::get_devices(&user_id).await?;
    let current_ids: HashSet<String> = current_devices
        .iter()
        .map(|d| d.device_id.to_string())
        .collect();
    let removed: Vec<_> = current_devices
        .iter()
        .filter(|device| !body.devices.contains(device.device_id.as_str()))
        .map(|device| device.device_id.clone())
        .collect();
    user::remove_devices(&user_id, &removed).await?;
    let mut added = Vec::new();
    for device_id_str in &body.devices {
        if !current_ids.contains(device_id_str) {
            let device_id: OwnedDeviceId = device_id_str.as_str().into();
            let token = utils::random_string(64);
            data::user::device::create_device(&user_id, &device_id, &token, None, None).await?;
            added.push(device_id);
        }
    }
    if let Some(first_added) = added.first() {
        user::mark_device_key_update(&user_id, first_added).await?;
        for device_id in &added {
            let _ = user::send_device_key_update(&user_id, device_id).await;
        }
    }
    empty_ok()
}

/// POST _synapse/mas/delete_user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn delete_user(body: JsonBody<DeleteUserReqBody>) -> EmptyResult {
    let body = body.into_inner();
    let user_id = localpart_to_user_id(&body.localpart)?;
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }
    let joined_rooms = data::user::joined_rooms(&user_id).await?;
    user::full_user_deactivate(&user_id, &joined_rooms).await?;
    if body.erase {
        user::delete_all_media(&user_id).await?;
    }
    empty_ok()
}

/// POST _synapse/mas/reactivate_user
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn reactivate_user(body: JsonBody<LocalpartReqBody>) -> EmptyResult {
    let user_id = localpart_to_user_id(&body.into_inner().localpart)?;
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }
    data::user::reactivate(&user_id).await?;
    empty_ok()
}

/// POST _synapse/mas/set_displayname
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn set_displayname(body: JsonBody<SetDisplaynameReqBody>) -> EmptyResult {
    let body = body.into_inner();
    let user_id = localpart_to_user_id(&body.localpart)?;
    user::profile::set_display_name(&user_id, Some(&body.displayname)).await?;
    empty_ok()
}

/// POST _synapse/mas/unset_displayname
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn unset_displayname(body: JsonBody<LocalpartReqBody>) -> EmptyResult {
    let user_id = localpart_to_user_id(&body.into_inner().localpart)?;
    user::profile::set_display_name(&user_id, None).await?;
    empty_ok()
}

/// POST _synapse/mas/allow_cross_signing_reset
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn allow_cross_signing_reset(body: JsonBody<LocalpartReqBody>) -> EmptyResult {
    let user_id = localpart_to_user_id(&body.into_inner().localpart)?;
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }
    if !data::user::key::has_master_cross_signing_key(&user_id).await? {
        return Err(MatrixError::not_found("User has no master cross-signing key").into());
    }
    let now_ms = crate::core::UnixMillis::now().get() as i64;
    let expires_ts = now_ms + 10 * 60 * 1000;
    data::user::key::set_cross_signing_replacement_allowed(&user_id, expires_ts).await?;
    empty_ok()
}

#[cfg(test)]
mod tests {
    use super::ProvisionUserReqBody;

    #[test]
    fn occupied_localpart_is_a_matrix_conflict_not_a_server_error() {
        use salvo::prelude::{Response, Scribe};
        assert!(super::check_available(false).is_ok());
        let error = super::check_available(true).unwrap_err();
        assert_eq!(error.kind.code().to_string(), "M_USER_IN_USE");
        let mut response = Response::new();
        error.render(&mut response);
        assert_eq!(response.status_code.unwrap().as_u16(), 400);
    }

    #[test]
    fn link_only_active_local_members() {
        let user = super::data::user::DbUser {
            id: "@louise:example.org".try_into().unwrap(),
            server_name: "example.org".try_into().unwrap(),
            localpart: "louise".into(),
            ty: None,
            is_admin: false,
            is_guest: false,
            is_local: true,
            appservice_id: None,
            shadow_banned: false,
            consent_at: None,
            consent_version: None,
            consent_server_notice_sent: None,
            approved_at: None,
            approved_by: None,
            deactivated_at: None,
            deactivated_by: None,
            locked_at: None,
            locked_by: None,
            created_at: crate::core::UnixMillis::now(),
            suspended_at: None,
        };
        assert!(super::eligible_member(&user));
        for mutate in [
            (|u: &mut super::data::user::DbUser| u.is_admin = true)
                as fn(&mut super::data::user::DbUser),
            |u| u.is_guest = true,
            |u| u.is_local = false,
            |u| u.appservice_id = Some("bridge".into()),
            |u| u.ty = Some("bot".into()),
            |u| u.locked_at = Some(u.created_at),
            |u| u.suspended_at = Some(u.created_at),
            |u| u.deactivated_at = Some(u.created_at),
            |u| u.shadow_banned = true,
        ] {
            let mut candidate = user.clone();
            mutate(&mut candidate);
            assert!(!super::eligible_member(&candidate));
        }
    }

    #[test]
    fn provision_admin_flag_is_tri_state() {
        let parse = |json: &str| serde_json::from_str::<ProvisionUserReqBody>(json).unwrap();
        assert_eq!(parse(r#"{"localpart":"alice"}"#).admin, None);
        assert_eq!(
            parse(r#"{"localpart":"alice","admin":true}"#).admin,
            Some(true)
        );
        assert_eq!(
            parse(r#"{"localpart":"alice","admin":false}"#).admin,
            Some(false)
        );
    }
}
