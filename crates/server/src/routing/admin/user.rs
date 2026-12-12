use salvo::extract::*;
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

use crate::core::identifiers::*;
use crate::{EmptyResult, JsonResult, MatrixError, data, empty_ok, json_ok, utils};

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct UpdateDeviceReqBody {
    #[serde(default)]
    pub display_name: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct CreateDeviceReqBody {
    pub device_id: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct DeleteDevicesReqBody {
    pub devices: Vec<String>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct AdminDeviceResponse {
    pub device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_ts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_user_agent: Option<String>,
    pub user_id: String,
    pub dehydrated: bool,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct AdminDevicesListResponse {
    pub devices: Vec<AdminDeviceResponse>,
    pub total: i64,
}

pub fn router() -> Router {
    Router::with_path("v2").push(
        Router::with_path("users/{user_id}")
            .push(
                Router::with_path("devices")
                    .get(list_devices)
                    .post(create_device)
                    .push(
                        Router::with_path("{device_id}")
                            .get(get_device)
                            .put(put_device)
                            .delete(delete_device),
                    ),
            )
            .push(Router::with_path("delete_devices").post(delete_devices)),
    )
}

fn to_admin_device_response(device: data::user::device::DbUserDevice) -> AdminDeviceResponse {
    AdminDeviceResponse {
        device_id: device.device_id.to_string(),
        display_name: device.display_name,
        last_seen_ip: device.last_seen_ip,
        last_seen_ts: device.last_seen_at.map(|t| t.get() as i64),
        last_seen_user_agent: device.user_agent,
        user_id: device.user_id.to_string(),
        dehydrated: false,
    }
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn list_devices(user_id: PathParam<OwnedUserId>) -> JsonResult<AdminDevicesListResponse> {
    let user_id = user_id.into_inner();

    let devices = data::user::device::get_devices(&user_id).await?;
    let total = devices.len() as i64;
    let devices = devices.into_iter().map(to_admin_device_response).collect();

    json_ok(AdminDevicesListResponse { devices, total })
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn create_device(
    user_id: PathParam<OwnedUserId>,
    body: JsonBody<CreateDeviceReqBody>,
) -> EmptyResult {
    let user_id = user_id.into_inner();
    let body = body.into_inner();

    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    let Some(device_id_str) = body.device_id else {
        return Err(MatrixError::missing_param("Missing device_id").into());
    };

    let device_id = OwnedDeviceId::from(device_id_str.as_str());

    if data::user::device::is_device_exists(&user_id, &device_id).await? {
        return empty_ok();
    }

    let token = utils::random_string(64);

    data::user::device::create_device(&user_id, &device_id, &token, body.display_name, None)
        .await?;
    crate::user::mark_device_key_update(&user_id, &device_id).await?;
    let _ = crate::user::send_device_key_update(&user_id, &device_id).await;

    empty_ok()
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_device(
    user_id: PathParam<OwnedUserId>,
    device_id: PathParam<OwnedDeviceId>,
) -> JsonResult<AdminDeviceResponse> {
    let Ok(device) = data::user::device::get_device(&user_id, &device_id).await else {
        return Err(MatrixError::not_found("device is not found.").into());
    };
    json_ok(to_admin_device_response(device))
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn put_device(
    user_id: PathParam<OwnedUserId>,
    device_id: PathParam<OwnedDeviceId>,
    body: JsonBody<UpdateDeviceReqBody>,
) -> JsonResult<AdminDeviceResponse> {
    let body = body.into_inner();
    let update = data::user::device::DeviceUpdate {
        display_name: Some(body.display_name),
        user_agent: None,
        last_seen_ip: None,
        last_seen_at: None,
    };
    let Ok(device) = data::user::device::update_device(&user_id, &device_id, update).await else {
        return Err(MatrixError::not_found("device is not found.").into());
    };
    crate::user::mark_device_key_update(&user_id, &device_id).await?;
    let _ = crate::user::send_device_key_update(&user_id, &device_id).await;
    json_ok(to_admin_device_response(device))
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn delete_device(
    user_id: PathParam<OwnedUserId>,
    device_id: PathParam<OwnedDeviceId>,
) -> EmptyResult {
    crate::user::remove_device(&user_id, &device_id).await?;
    empty_ok()
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn delete_devices(
    user_id: PathParam<OwnedUserId>,
    body: JsonBody<DeleteDevicesReqBody>,
) -> EmptyResult {
    let user_id = user_id.into_inner();
    let body = body.into_inner();

    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found").into());
    }

    let devices: Vec<OwnedDeviceId> = body.devices.into_iter().map(Into::into).collect();
    crate::user::remove_devices(&user_id, &devices).await?;

    empty_ok()
}
