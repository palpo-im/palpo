use salvo::extract::{JsonBody, PathParam};
use salvo::prelude::*;

use crate::core::client::room::{AliasResBody, SetAliasReqBody};
use crate::core::identifiers::*;
use crate::exts::*;
use crate::{AuthArgs, EmptyResult, JsonResult, MatrixError, data, empty_ok, json_ok};

/// #GET /_matrix/client/r0/directory/room/{room_alias}
/// Resolve an alias locally or over federation.
///
/// - TODO: Suggest more servers to join via
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn get_alias(
    _aa: AuthArgs,
    room_alias: PathParam<OwnedRoomAliasId>,
) -> JsonResult<AliasResBody> {
    let room_alias = room_alias.into_inner();
    let (room_id, servers) = match crate::room::resolve_alias(&room_alias, None).await {
        Ok(resolved) => resolved,
        // A genuinely unknown alias is reported as a clean `M_NOT_FOUND`, but any other
        // failure (federation transport, signature rejection, internal error, ...) is
        // propagated as-is so it stays visible to the client and in the logs instead of
        // being masked as "room does not exist".
        Err(e) if e.is_not_found() => {
            return Err(MatrixError::not_found("Room with alias not found.").into());
        }
        Err(e) => return Err(e),
    };
    let servers = crate::room::room_available_servers(&room_id, &room_alias, servers).await?;
    debug!(?room_alias, ?room_id, "available servers: {servers:?}");
    json_ok(AliasResBody::new(room_id, servers))
}

/// #PUT /_matrix/client/r0/directory/room/{room_alias}
/// Creates a new room alias on this server.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn upsert_alias(
    _aa: AuthArgs,
    room_alias: PathParam<OwnedRoomAliasId>,
    body: JsonBody<SetAliasReqBody>,
    depot: &mut Depot,
) -> EmptyResult {
    let authed = depot.authed_info()?;
    let alias_id = room_alias.into_inner();
    if alias_id.is_remote() {
        return Err(MatrixError::invalid_param("alias is from another server").into());
    }

    if authed.appservice().is_none()
        && !authed.is_admin()
        && (crate::config::get()
            .forbidden_alias_names
            .is_match(alias_id.alias())
            || crate::config::get()
                .forbidden_alias_names
                .is_match(alias_id.as_str()))
    {
        return Err(MatrixError::forbidden("Room alias is forbidden.", None).into());
    }

    crate::room::alias::check_client_alias_namespace(&alias_id, authed.appservice()).await?;

    if data::room::get_alias(&alias_id).await?.is_some() {
        return Err(crate::room::alias::alias_conflict(
            "Room alias already exists",
        ));
    }

    crate::room::alias::ensure_can_claim_alias(&alias_id, authed.user_id()).await?;
    if authed.appservice().is_none()
        && !authed.is_admin()
        && !crate::room::user::is_joined(authed.user_id(), &body.room_id).await?
    {
        return Err(MatrixError::forbidden(
            "You must be joined to the room to create an alias for it.",
            None,
        )
        .into());
    }

    crate::room::set_alias(body.room_id.clone(), alias_id, authed.user_id()).await?;

    empty_ok()
}

/// #DELETE /_matrix/client/r0/directory/room/{room_alias}
/// Deletes a room alias from this server.
///
/// - TODO: additional access control checks
/// - TODO: Update canonical alias event
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn delete_alias(
    _aa: AuthArgs,
    room_alias: PathParam<OwnedRoomAliasId>,
    depot: &mut Depot,
) -> EmptyResult {
    let authed = depot.authed_info()?;

    let alias = room_alias.into_inner();
    if alias.is_remote() {
        return Err(MatrixError::invalid_param("Alias is from another server.").into());
    }

    crate::room::alias::remove_alias_as_client(&alias, authed.user(), authed.appservice()).await?;

    // TODO: update alt_aliases?

    empty_ok()
}
