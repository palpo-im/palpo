//! Endpoints to retrieve the complete auth chain for a given event.
//! `GET /_matrix/federation/*/event_auth/{room_id}/{event_id}`
//!
//! Get the complete auth chain for a given event.
//! `/v1/` ([spec])
//!
//! [spec]: https://spec.matrix.org/latest/server-server-api/#get_matrixfederationv1event_authroomideventid

#[cfg(feature = "openapi")]
use salvo::prelude::*;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::identifiers::*;
use crate::sending::{SendRequest, SendResult};
use crate::serde::RawJsonValue;

// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: false,
//     authentication: ServerSignatures,
//     history: {
//         1.0 => "/_matrix/federation/v1/event_auth/:room_id/:event_id",
//     }
// };

pub fn event_auth_request(
    origin: &str,
    room_id: &RoomId,
    event_id: &EventId,
) -> SendResult<SendRequest> {
    let url = Url::parse(&format!(
        "{origin}/_matrix/federation/v1/event_auth/{room_id}/{event_id}"
    ))?;
    Ok(crate::sending::get(url))
}

/// Request type for the `get_event_authorization` endpoint.
#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Deserialize, Debug)]
pub struct EventAuthReqArgs {
    /// The room ID to get the auth chain for.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub room_id: OwnedRoomId,

    /// The event ID to get the auth chain for.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub event_id: OwnedEventId,
}

/// Response type for the `get_event_authorization` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Serialize, Debug)]

pub struct EventAuthResBody {
    /// The full set of authorization events that make up the state of the room,
    /// and their authorization events, recursively.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Vec<Object>)))]
    pub auth_chain: Vec<Box<RawJsonValue>>,
}
impl EventAuthResBody {
    /// Creates a new `Response` with the given auth chain.
    pub fn new(auth_chain: Vec<Box<RawJsonValue>>) -> Self {
        Self { auth_chain }
    }
}
