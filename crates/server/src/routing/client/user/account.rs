use salvo::extract::*;
use salvo::prelude::*;
use serde::Deserialize;

use crate::core::client::account::data::{GlobalAccountDataResBody, RoomAccountDataResBody};
#[cfg(feature = "unstable-msc4495")]
use crate::core::events::StaticEventContent;
use crate::core::events::{AnyGlobalAccountDataEventContent, GlobalAccountDataEventType};
use crate::core::identifiers::*;
use crate::core::serde::{JsonValue, RawJson};
use crate::core::user::{UserEventTypeReqArgs, UserRoomEventTypeReqArgs};
use crate::{AuthArgs, DepotExt, EmptyResult, JsonResult, MatrixError, data, empty_ok, json_ok};

#[derive(Deserialize)]
struct ExtractGlobalEventContent {
    content: RawJson<AnyGlobalAccountDataEventContent>,
}

/// #GET /_matrix/client/r0/user/{user_id}/account_data/{event_type}
/// Gets some account data for the sender user.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn get_global_data(
    _aa: AuthArgs,
    args: UserEventTypeReqArgs,
    depot: &mut Depot,
) -> JsonResult<GlobalAccountDataResBody> {
    let authed = depot.authed_info()?;

    let event_type = args.event_type.to_string();
    let content = if event_type == GlobalAccountDataEventType::PushRules.to_string() {
        // Refresh parseable server defaults first, then return the actual
        // stored record. This generic account-data endpoint must round-trip
        // client extensions exactly, including fields newer than this server.
        crate::user::get_push_rules(authed.user_id()).await?;
        data::user::get_data::<JsonValue>(authed.user_id(), None, &event_type)
            .await
            .map_err(|_| MatrixError::not_found("user data not found"))?
    } else {
        data::user::get_data::<JsonValue>(authed.user_id(), None, &event_type)
            .await
            .map_err(|_| MatrixError::not_found("user data not found"))?
    };

    json_ok(GlobalAccountDataResBody(RawJson::from_value(&content)?))
}

/// #PUT /_matrix/client/r0/user/{user_id}/account_data/{event_type}
/// Sets some account data for the sender user.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn set_global_data(
    _aa: AuthArgs,
    args: UserEventTypeReqArgs,
    body: JsonBody<JsonValue>,
    depot: &mut Depot,
) -> EmptyResult {
    let authed = depot.authed_info()?;
    let event_type = args.event_type.to_string();
    let body = body.into_inner();

    #[cfg(feature = "unstable-msc4532")]
    if event_type == crate::core::presence::revised::PERSISTENT {
        serde_json::from_value::<crate::core::presence::revised::Persistent>(body.clone())
            .map_err(|_| MatrixError::invalid_param("Invalid persistent presence"))?;
    }

    if event_type == "m.ignored_user_list" {
        let ignored_ids: Vec<OwnedUserId> = body
            .get("ignored_users")
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(id, _)| OwnedUserId::try_from(id).ok())
            .collect();

        data::user::set_ignored_users(authed.user_id(), &ignored_ids).await?;
    }

    // `{}` is ordinary content (as Synapse stores it), not a delete: clients
    // clear a secret by writing `{}` and wait for that exact `{}` to come
    // back through sync, which a delete never produces. Deletion is the
    // separate MSC3391 DELETE endpoint.
    data::user::set_data(authed.user_id(), None, &event_type, body).await?;
    crate::watcher::notify_scope(authed.user_id().as_str());
    #[cfg(feature = "unstable-msc4532")]
    if event_type == crate::core::presence::revised::PERSISTENT {
        crate::user::presence::revised::refresh(authed.user_id()).await?;
    }

    // MSC4495: the recipient set is derived from this event, and deltas are only computed
    // when the user's presence row moves. Without this, removing a recipient would not
    // reach their server until the user next changed presence, and until then that server
    // would go on showing the presence it already had.
    #[cfg(feature = "unstable-msc4495")]
    if event_type == crate::core::events::presence::sharing::PresenceSharingEventContent::TYPE {
        crate::user::presence::recipients::mark_recipients_changed(authed.user_id()).await?;
    }

    empty_ok()
}

/// #GET /_matrix/client/r0/user/{user_id}/rooms/{roomId}/account_data/{event_type}
/// Gets some account data for the sender user.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn get_room_data(
    _aa: AuthArgs,
    args: UserRoomEventTypeReqArgs,
    depot: &mut Depot,
) -> JsonResult<RoomAccountDataResBody> {
    let authed = depot.authed_info()?;

    let content = data::user::get_data::<JsonValue>(
        authed.user_id(),
        Some(&*args.room_id),
        &args.event_type.to_string(),
    )
    .await
    .map_err(|_| MatrixError::not_found("user data not found"))?;

    json_ok(RoomAccountDataResBody(RawJson::from_value(&content)?))
}

/// #PUT /_matrix/client/r0/user/{user_id}/account_data/{event_type}
/// Sets some room account data for the sender user.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn set_room_data(
    _aa: AuthArgs,
    args: UserRoomEventTypeReqArgs,
    body: JsonBody<JsonValue>,
    depot: &mut Depot,
) -> EmptyResult {
    let authed = depot.authed_info()?;

    let event_type = args.event_type.to_string();

    data::user::set_data(
        authed.user_id(),
        Some(args.room_id),
        &event_type,
        body.into_inner(),
    )
    .await?;
    crate::watcher::notify_scope(authed.user_id().as_str());
    empty_ok()
}
