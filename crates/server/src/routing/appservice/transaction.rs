use salvo::extract::*;
use salvo::prelude::*;

use crate::core::appservice::event::PushEventsReqBody;
use crate::{AuthArgs, EmptyResult, empty_ok};

pub fn router() -> Router {
    Router::with_path("transactions/{txn_id}").put(send_event)
}

/// # `PUT /_matrix/app/v1/transactions/{txnId}`
///
/// This API is called by the homeserver when it wants to push an event
/// (or batch of events) to the application service.
///
/// Note: The application service should respond with a `200 OK` status code.
/// The homeserver will retry the request if it does not receive a `200 OK`.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn send_event(
    aa: AuthArgs,
    txn_id: PathParam<String>,
    body: JsonBody<PushEventsReqBody>,
) -> EmptyResult {
    let appservice = super::verify_hs_token(&aa).await?;

    let txn_id = txn_id.into_inner();
    let body = body.into_inner();

    debug!(
        "Received appservice transaction {txn_id} for '{}' with {} events",
        appservice.registration.id,
        body.events.len(),
    );

    for event in &body.events {
        trace!("Appservice transaction event: {:?}", event);
    }

    empty_ok()
}
