use std::collections::BTreeMap;

use salvo::extract::{JsonBody, PathParam};
use salvo::prelude::*;

use crate::core::client::admin::{
    IsUserLockedResBody, IsUserSuspendedResBody, LockUserReqBody, LockUserResBody,
    SuspendUserReqBody, SuspendUserResBody,
};
use crate::core::client::server::{ConnectionInfo, DeviceInfo, SessionInfo, UserInfoResBody};
use crate::core::identifiers::*;
use crate::{AppResult, AuthArgs, DepotExt, JsonResult, MatrixError, config, data, json_ok};

pub fn authed_router() -> Router {
    Router::new()
        .hoop(crate::hoops::auth_by_admin_access_token)
        .push(Router::with_path("admin/whois/{user_id}").get(whois))
        .push(
            Router::with_path("admin/lock/{user_id}")
                .get(is_user_locked)
                .put(lock_user),
        )
        .push(
            Router::with_path("admin/suspend/{user_id}")
                .get(is_user_suspended)
                .put(suspend_user),
        )
}

pub(super) fn unstable_authed_router() -> Router {
    Router::new()
        .hoop(crate::hoops::auth_by_admin_access_token)
        .hoop(crate::hoops::limit_rate)
        .push(
            Router::with_path("uk.timedout.msc4323/admin/lock/{user_id}")
                .get(is_user_locked)
                .put(lock_user),
        )
        .push(
            Router::with_path("uk.timedout.msc4323/admin/suspend/{user_id}")
                .get(is_user_suspended)
                .put(suspend_user),
        )
}

/// Get information about a particular user.
///
/// This endpoint requires the user to be a server admin, or to be requesting
/// information about themselves.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn whois(
    _aa: AuthArgs,
    user_id: PathParam<OwnedUserId>,
    depot: &mut Depot,
) -> JsonResult<UserInfoResBody> {
    let authed = depot.authed_info()?;
    let target_user_id = user_id.into_inner();

    // Check if the user is an admin or requesting their own info
    let is_admin = data::user::is_admin(authed.user_id())
        .await
        .unwrap_or(false);
    if !is_admin && authed.user_id() != target_user_id {
        return Err(MatrixError::forbidden(
            "Only admins can query other users' information.",
            None,
        )
        .into());
    }

    // Verify user exists
    if !data::user::user_exists(&target_user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    // Get user's devices and session info
    let user_devices = data::user::device::get_devices(&target_user_id).await?;
    let mut devices = BTreeMap::new();

    for device in user_devices {
        let connection = ConnectionInfo {
            ip: device.last_seen_ip,
            last_seen: device.last_seen_at,
            user_agent: device.user_agent,
        };

        let session = SessionInfo {
            connections: vec![connection],
        };

        devices.insert(
            device.device_id.to_string(),
            DeviceInfo {
                sessions: vec![session],
            },
        );
    }

    json_ok(UserInfoResBody {
        user_id: Some(target_user_id),
        devices,
    })
}

fn require_admin(depot: &mut Depot) -> AppResult<OwnedUserId> {
    let authed = depot.authed_info()?;
    if !authed.is_admin() {
        return Err(MatrixError::forbidden("Requires server admin privileges", None).into());
    }

    Ok(authed.user_id().to_owned())
}

async fn get_local_user(user_id: &UserId) -> AppResult<data::user::DbUser> {
    if user_id.server_name() != config::server_name() {
        return Err(MatrixError::not_found("User not found").into());
    }

    data::user::get_user(user_id)
        .await
        .map_err(|_| MatrixError::not_found("User not found").into())
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn is_user_locked(
    _aa: AuthArgs,
    user_id: PathParam<OwnedUserId>,
    depot: &mut Depot,
) -> JsonResult<IsUserLockedResBody> {
    require_admin(depot)?;
    let target_user_id = user_id.into_inner();
    let user = get_local_user(&target_user_id).await?;

    json_ok(IsUserLockedResBody::new(user.is_locked()))
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn lock_user(
    _aa: AuthArgs,
    user_id: PathParam<OwnedUserId>,
    body: JsonBody<LockUserReqBody>,
    depot: &mut Depot,
) -> JsonResult<LockUserResBody> {
    let admin_user_id = require_admin(depot)?;
    let target_user_id = user_id.into_inner();
    get_local_user(&target_user_id).await?;

    data::user::set_locked(&target_user_id, body.locked, Some(&admin_user_id)).await?;

    json_ok(LockUserResBody::new(body.locked))
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn is_user_suspended(
    _aa: AuthArgs,
    user_id: PathParam<OwnedUserId>,
    depot: &mut Depot,
) -> JsonResult<IsUserSuspendedResBody> {
    require_admin(depot)?;
    let target_user_id = user_id.into_inner();
    let user = get_local_user(&target_user_id).await?;

    json_ok(IsUserSuspendedResBody::new(user.is_suspended()))
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn suspend_user(
    _aa: AuthArgs,
    user_id: PathParam<OwnedUserId>,
    body: JsonBody<SuspendUserReqBody>,
    depot: &mut Depot,
) -> JsonResult<SuspendUserResBody> {
    require_admin(depot)?;
    let target_user_id = user_id.into_inner();
    get_local_user(&target_user_id).await?;

    data::user::set_suspended(&target_user_id, body.suspended).await?;

    json_ok(SuspendUserResBody::new(body.suspended))
}
