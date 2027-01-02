//! Endpoints for the [Matrix Application Service API][appservice-api].
//!
//! [appservice-api]: https://spec.matrix.org/latest/application-service-api/
mod third_party;
mod transaction;

use salvo::extract::*;
use salvo::prelude::*;
use subtle::ConstantTimeEq;

use crate::core::appservice::ping::SendPingReqBody;
use crate::{AuthArgs, EmptyResult, MatrixError, appservice, empty_ok};

pub fn router() -> Router {
    crate::routing::tagged(Router::with_path("app"), "appservice").push(
        Router::with_path("v1")
            .push(Router::with_path("ping").post(ping))
            .push(Router::with_path("rooms/{room_alias}").get(query_rooms))
            .push(Router::with_path("users/{user_id}").get(query_users))
            .push(third_party::router())
            .push(transaction::router()),
    )
}

pub(super) async fn verify_hs_token(
    aa: &AuthArgs,
) -> Result<crate::appservice::RegistrationInfo, crate::AppError> {
    let token = aa.require_access_token()?;
    let presented_digest = crate::utils::hash_secret_token(token);
    crate::appservices().await;
    let registrations = appservice::all().await?;
    let mut matched = None;
    for info in registrations.values() {
        let expected_digest = crate::utils::hash_secret_token(&info.registration.hs_token);
        if bool::from(
            expected_digest
                .as_bytes()
                .ct_eq(presented_digest.as_bytes()),
        ) && matched.is_none()
        {
            matched = Some(info.clone());
        }
    }
    matched.ok_or_else(|| MatrixError::forbidden("Invalid hs_token", None).into())
}

/// # `POST /_matrix/app/v1/ping`
///
/// Ping the application service to check it is alive.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn ping(aa: AuthArgs, body: JsonBody<SendPingReqBody>) -> EmptyResult {
    verify_hs_token(&aa).await?;
    let body = body.into_inner();
    debug!(
        "Appservice ping received, transaction_id: {:?}",
        body.transaction_id
    );
    empty_ok()
}

/// # `GET /_matrix/app/v1/rooms/{roomAlias}`
///
/// Query the existence of a room alias on the application service.
/// Returns 200 if the alias is known, 404 otherwise.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn query_rooms(aa: AuthArgs, room_alias: PathParam<String>) -> EmptyResult {
    verify_hs_token(&aa).await?;

    let room_alias = room_alias.into_inner();

    // Check if any registered appservice has a namespace that matches this alias.
    // Use pre-compiled RegexSet from RegistrationInfo to prevent ReDoS attacks
    // and avoid re-compiling regex patterns on every request.
    let appservices = appservice::all().await?;
    for (id, info) in appservices.iter() {
        if info.aliases.is_match(&room_alias) {
            debug!("Appservice '{}' claims room alias {}", id, room_alias);
            return empty_ok();
        }
    }

    Err(MatrixError::not_found("Room alias not found").into())
}

/// # `GET /_matrix/app/v1/users/{userId}`
///
/// Query the existence of a user ID on the application service.
/// Returns 200 if the user is known, 404 otherwise.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn query_users(aa: AuthArgs, user_id: PathParam<String>) -> EmptyResult {
    verify_hs_token(&aa).await?;

    let user_id = user_id.into_inner();

    // Check if any registered appservice has a namespace that matches this user ID.
    // Use pre-compiled RegexSet from RegistrationInfo to prevent ReDoS attacks
    // and avoid re-compiling regex patterns on every request.
    let appservices = appservice::all().await?;
    for (id, info) in appservices.iter() {
        if info.users.is_match(&user_id) {
            debug!("Appservice '{}' claims user {}", id, user_id);
            return empty_ok();
        }
    }

    Err(MatrixError::not_found("User not found").into())
}
