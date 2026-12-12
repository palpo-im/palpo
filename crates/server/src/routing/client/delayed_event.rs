//! Client endpoints for MSC4140 delayed events.

use salvo::extract::*;
use salvo::prelude::*;

use crate::core::client::delayed_events::{
    DelayedEventData, SendDelayedEventReqArgs, SendDelayedEventReqBody, SendDelayedEventResBody,
    UpdateDelayedEventReqArgs,
};
use crate::core::error::ErrorKind;
use crate::routing::prelude::*;

pub(super) fn authed_router() -> Router {
    Router::with_path("org.matrix.msc4140")
        .push(ScheduleDelayedEvent::Unstable.router())
        .push(management_router())
}

pub(super) fn management_router() -> Router {
    Router::with_path("delayed_events/{delay_id}")
        .get(get_delayed_event)
        .push(Router::with_path("{action}").post(update_delayed_event))
}

pub(super) enum ScheduleDelayedEvent {
    V3,
    Unstable,
}

impl ScheduleDelayedEvent {
    pub(super) fn router(self) -> Router {
        Router::with_path("rooms/{room_id}/delayed_event/{event_type}/{txn_id}").put(self)
    }
}

/// Schedule a delayed message or state event.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
impl ScheduleDelayedEvent {
    async fn handle(
        &self,
        _aa: AuthArgs,
        args: SendDelayedEventReqArgs,
        body: JsonBody<SendDelayedEventReqBody>,
        depot: &mut Depot,
    ) -> JsonResult<SendDelayedEventResBody> {
        let authed = depot.authed_info()?;
        let delay_id = crate::delayed_event::schedule(
            authed.user_id(),
            authed.device_id(),
            authed.appservice().is_some(),
            &args.room_id,
            &args.event_type,
            &args.txn_id,
            args.timestamp,
            sticky_duration(body.sticky_duration_ms, args.sticky_duration_ms)?,
            body.delay,
            body.state_key.clone(),
            body.content.clone(),
        )
        .await
        .map_err(|mut err| {
            if matches!(self, Self::Unstable)
                && let AppError::Matrix(error) = &mut err
                && error.kind == ErrorKind::DelayTooLarge
            {
                error.kind = ErrorKind::UnstableDelayTooLarge;
            }
            err
        })?;
        json_ok(SendDelayedEventResBody::new(delay_id))
    }
}

/// `GET /_matrix/client/v1/delayed_events/{delay_id}`
///
/// Get the details of one of the requesting user's delayed events, whether
/// still scheduled or already finalized.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn get_delayed_event(
    _aa: AuthArgs,
    delay_id: PathParam<String>,
    depot: &mut Depot,
) -> JsonResult<DelayedEventData> {
    let authed = depot.authed_info()?;
    let delayed_event = crate::delayed_event::get(authed.user_id(), &delay_id.into_inner()).await?;
    json_ok(delayed_event)
}

/// `POST /_matrix/client/v1/delayed_events/{delay_id}/{action}`
///
/// Restart, send, or cancel a scheduled delayed event.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn update_delayed_event(
    _aa: AuthArgs,
    args: UpdateDelayedEventReqArgs,
    depot: &mut Depot,
) -> EmptyResult {
    let authed = depot.authed_info()?;
    crate::delayed_event::update(authed.user_id(), &args.delay_id, &args.action).await?;
    empty_ok()
}

/// Retain the historical query form while rejecting ambiguous requests.
fn sticky_duration(
    body: Option<crate::core::events::sticky::StickyDurationMs>,
    query: Option<crate::core::events::sticky::StickyDurationMs>,
) -> Result<Option<crate::core::events::sticky::StickyDurationMs>, crate::core::MatrixError> {
    if let (Some(body), Some(query)) = (body, query)
        && body != query
    {
        return Err(crate::core::MatrixError::invalid_param(
            "Conflicting sticky durations in request body and query",
        ));
    }
    Ok(body.or(query))
}

#[cfg(test)]
#[path = "delayed_event_tests.rs"]
mod tests;
