use salvo::extract::JsonBody;
use salvo::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::data::room_creation_policy::{self, Policy};
use crate::{JsonResult, MatrixError, json_ok};

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    mode: String,
    revision: i64,
}

fn snapshot(policy: Policy) -> Value {
    let config = crate::config::get();
    json!({
        "mode": match policy.private_only {
            None => "inherit",
            Some(true) => "private",
            Some(false) => "standard",
        },
        "private_room_creation": policy.effective(config.private_room_creation),
        "configured_private_room_creation": config.private_room_creation,
        "allow_encryption": config.allow_encryption,
        "revision": policy.revision
    })
}

#[cfg_attr(
    feature = "openapi",
    endpoint(operation_id = "get_room_creation_policy")
)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn get() -> JsonResult<Value> {
    json_ok(snapshot(room_creation_policy::read().await?))
}

#[cfg_attr(
    feature = "openapi",
    endpoint(operation_id = "update_room_creation_policy")
)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn put(body: JsonBody<Update>) -> JsonResult<Value> {
    let body = body.into_inner();
    let private = match body.mode.as_str() {
        "inherit" => None,
        "standard" => Some(false),
        "private" => Some(true),
        _ => return Err(MatrixError::invalid_param("Unknown room creation mode").into()),
    };
    let config = crate::config::get();
    if private.unwrap_or(config.private_room_creation) && !config.allow_encryption {
        return Err(MatrixError::invalid_param("Private chats require encryption support").into());
    }
    let Some(policy) = room_creation_policy::update(private, body.revision).await? else {
        let mut error =
            MatrixError::invalid_param("Room creation policy changed. Reload before saving.");
        error.status_code = Some(StatusCode::CONFLICT);
        return Err(error.into());
    };
    json_ok(snapshot(policy))
}
