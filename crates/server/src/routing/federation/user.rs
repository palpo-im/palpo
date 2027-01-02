//! Endpoints for handling keys for end-to-end encryption

use diesel::prelude::*;
use horme::RunQueryDsl;
use salvo::extract::*;
use salvo::prelude::*;

use crate::core::federation::device::{Device, DevicesResBody};
use crate::core::federation::key::{
    ClaimKeysReqBody, ClaimKeysResBody, QueryKeysReqBody, QueryKeysResBody,
};
use crate::core::identifiers::*;
use crate::data::schema::*;
use crate::exts::*;
use crate::{
    AuthArgs, CjsonResult, JsonResult, MatrixError, cjson_ok, config, data, hoops, json_ok,
};

#[cfg(test)]
#[path = "user_review_tests.rs"]
mod review_tests;

pub fn router() -> Router {
    Router::with_path("user")
        .hoop(hoops::limit_rate)
        .push(
            Router::with_path("keys")
                .push(Router::with_path("claim").post(claim_keys))
                .push(Router::with_path("query").post(query_keys)),
        )
        .push(Router::with_path("devices/{user_id}").get(get_devices))
}

/// #POST /_matrix/federation/v1/user/keys/claim
/// Claims one-time keys.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn claim_keys(
    _aa: AuthArgs,
    body: JsonBody<ClaimKeysReqBody>,
    depot: &mut Depot,
) -> CjsonResult<ClaimKeysResBody> {
    let _origin = depot.origin()?;
    if body.one_time_keys.keys().any(|user_id| !user_id.is_local()) {
        return Err(MatrixError::invalid_param("User does not belong to this server.").into());
    }
    let result = crate::user::claim_one_time_keys(&body.one_time_keys).await?;

    cjson_ok(ClaimKeysResBody {
        one_time_keys: result.one_time_keys,
    })
}
/// #POST /_matrix/federation/v1/user/keys/query
/// Gets devices and identity keys for the given users.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn query_keys(
    _aa: AuthArgs,
    body: JsonBody<QueryKeysReqBody>,
    depot: &mut Depot,
) -> CjsonResult<QueryKeysResBody> {
    let origin = depot.origin()?;
    if body.device_keys.keys().any(|user_id| !user_id.is_local()) {
        return Err(MatrixError::invalid_param("User does not belong to this server.").into());
    }
    let result = crate::user::query_keys(
        None,
        &body.device_keys,
        |u| u.server_name() == origin,
        config::get().federation.allow_device_name,
    )
    .await?;

    cjson_ok(QueryKeysResBody {
        device_keys: result.device_keys,
        master_keys: result.master_keys,
        self_signing_keys: result.self_signing_keys,
    })
}

/// #GET /_matrix/federation/v1/user/devices/{user_id}
/// Gets information on all devices of the user.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn get_devices(
    _aa: AuthArgs,
    user_id: PathParam<OwnedUserId>,
    depot: &mut Depot,
) -> JsonResult<DevicesResBody> {
    let origin = depot.origin()?;
    let user_id = user_id.into_inner();
    if !user_id.is_local() {
        return Err(MatrixError::invalid_param("User does not belong to this server.").into());
    }
    if !data::user::user_exists(&user_id).await? {
        return Err(MatrixError::not_found("User not found.").into());
    }
    let stream_id = data::user::key::device_list_stream_id(&user_id).await?;

    let allow_device_name = config::get().federation.allow_device_name;
    let mut devices = vec![];
    let devices_and_names = user_devices::table
        .filter(user_devices::user_id.eq(&user_id))
        .select((user_devices::device_id, user_devices::display_name))
        .load::<(OwnedDeviceId, Option<String>)>(&mut crate::data::db())
        .await?;
    for (device_id, display_name) in devices_and_names {
        // A login creates its device before uploading identity keys. It must
        // not make the whole user's federation device list unavailable.
        let Some(mut keys) = data::user::get_device_keys_and_sigs(&user_id, &device_id).await?
        else {
            continue;
        };
        if !allow_device_name {
            keys.unsigned.device_display_name = None;
        }
        devices.push(Device {
            keys,
            device_id,
            device_display_name: if allow_device_name {
                display_name
            } else {
                None
            },
        })
    }

    // The dehydrated device is not tracked in `user_devices`, so include it
    // explicitly; otherwise a remote homeserver resyncing this user's device
    // list would drop it and never encrypt to it.
    if let Some((dehydrated_id, _)) = data::user::get_dehydrated_device(&user_id).await?
        && !devices
            .iter()
            .any(|device| device.device_id == dehydrated_id)
        && let Some(mut keys) =
            data::user::get_device_keys_and_sigs(&user_id, &dehydrated_id).await?
    {
        if !allow_device_name {
            keys.unsigned.device_display_name = None;
        }
        let device_display_name = if allow_device_name {
            keys.unsigned.device_display_name.clone()
        } else {
            None
        };
        devices.push(Device {
            keys,
            device_id: dehydrated_id,
            device_display_name,
        });
    }

    json_ok(DevicesResBody {
        stream_id: stream_id as u64,
        devices,
        master_key: crate::user::get_allowed_master_key(Some(&user_id), &user_id, &|u| {
            u.server_name() == origin
        })
        .await?,
        self_signing_key: crate::user::get_allowed_self_signing_key(
            Some(&user_id),
            &user_id,
            &|u| u.server_name() == origin,
        )
        .await?,
        user_id: user_id.to_owned(),
    })
}
