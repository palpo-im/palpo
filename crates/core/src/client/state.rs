#[cfg(feature = "openapi")]
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

#[cfg(feature = "unstable-msc4560")]
pub mod stripped_state;

#[cfg(feature = "unstable-msc4354")]
use crate::events::sticky::StickyDurationMs;
use crate::events::{AnyStateEvent, AnyStateEventContent, StateEventType};
use crate::serde::{RawJson, StringEnum};
use crate::{OwnedEventId, OwnedRoomId, PrivOwnedStr, UnixMillis};

// /// `GET /_matrix/client/*/rooms/{room_id}/state/{eventType}/{stateKey}`
// ///
// /// Get state events associated with a given key.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3roomsroomidstateeventtypestatekey

// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: false,
//     authentication: AccessToken,
//     history: {
//         1.0 => "/_matrix/client/r0/rooms/:room_id/state/:event_type/:state_key",
//         1.1 => "/_matrix/client/v3/rooms/:room_id/state/:event_type/:state_key",
//     }
// };

/// Request type for the `get_state_events_for_key` endpoint.
#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Deserialize, Debug)]
pub struct StateEventsForKeyReqArgs {
    /// The room to look up the state for.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub room_id: OwnedRoomId,

    /// The type of state to look up.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub event_type: StateEventType,

    /// The key of the state to look up.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub state_key: String,

    /// Optional parameter to return the event content
    /// or the full state event.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    pub format: Option<StateEventFormat>,
}

/// The format to use for the returned data.
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc/string_enum.md"))]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Default, Clone, StringEnum)]
#[palpo_enum(rename_all = "lowercase")]
#[non_exhaustive]
pub enum StateEventFormat {
    /// Will return only the content of the state event.
    ///
    /// This is the default value if the format is unspecified in the request.
    #[default]
    Content,

    /// Will return the entire event in the usual format suitable for clients, including fields
    /// like event ID, sender and timestamp.
    Event,

    #[doc(hidden)]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = String)))]
    _Custom(PrivOwnedStr),
}

#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Deserialize, Debug)]
pub struct StateEventsForEmptyKeyReqArgs {
    /// The room to look up the state for.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub room_id: OwnedRoomId,

    /// The type of state to look up.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub event_type: StateEventType,

    /// Optional parameter to return the event content
    /// or the full state event.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    pub format: Option<String>,
}

/// Response type for the `get_state_events_for_key` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Debug)]

pub struct StateEventsForKeyResBody {
    /// The content of the state event.
    ///
    /// This is `serde_json::Value` due to complexity issues with returning only
    /// the actual JSON content without a top level key.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub content: Option<serde_json::Value>,

    /// The full state event
    ///
    /// This is `serde_json::Value` due to complexity issues with returning only
    /// the actual JSON content without a top level key.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub event: Option<serde_json::Value>,
}
impl StateEventsForKeyResBody {
    /// Creates a new `Response` with the given content.
    pub fn new(content: serde_json::Value, event: serde_json::Value) -> Self {
        Self {
            content: Some(content),
            event: Some(event),
        }
    }
}

// /// `GET /_matrix/client/*/rooms/{room_id}/state`
// ///
// /// Get state events for a room.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3roomsroomidstate

// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: false,
//     authentication: AccessToken,
//     history: {
//         1.0 => "/_matrix/client/r0/rooms/:room_id/state",
//         1.1 => "/_matrix/client/v3/rooms/:room_id/state",
//     }
// };

// /// Request type for the `get_state_events` endpoint.

// pub struct StateEventsReqBody {
//     /// The room to look up the state for.
//     #[salvo(parameter(parameter_in = Path))]
//     pub room_id: OwnedRoomId,
// }

/// Response type for the `get_state_events` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Debug)]

pub struct StateEventsResBody(
    /// If the user is a member of the room this will be the current state of
    /// the room as a list of events.
    ///
    /// If the user has left the room then this will be the state of the room
    /// when they left as a list of events.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Vec<Object>, additional_properties = true)))]
    Vec<RawJson<AnyStateEvent>>,
);
impl StateEventsResBody {
    /// Creates a new `Response` with the given room state.
    pub fn new(room_state: Vec<RawJson<AnyStateEvent>>) -> Self {
        Self(room_state)
    }
}

// /// `PUT /_matrix/client/*/rooms/{room_id}/state/{eventType}/{stateKey}`
// ///
// /// Send a state event to a room associated with a given state key.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#put_matrixclientv3roomsroomidstateeventtypestatekey
// const METADATA: Metadata = metadata! {
//     method: PUT,
//     rate_limited: false,
//     authentication: AccessToken,
//     history: {
//         1.0 => "/_matrix/client/r0/rooms/:room_id/state/:event_type/:state_key",
//         1.1 => "/_matrix/client/v3/rooms/:room_id/state/:event_type/:state_key",
//     }
// };

/// Request type for the `send_state_event` endpoint.
// #[derive(ToSchema, Deserialize, Debug)]
// pub struct SendStateEventReqBody {
//     // /// The room to set the state in.
//     // pub room_id: OwnedRoomId,

//     // /// The type of event to send.
//     // pub event_type: StateEventType,

//     /// The state_key for the state to send.
//     pub state_key: Option<String>,

//     /// The event content to send.
//     #[salvo(schema(value_type = Object, additional_properties = true))]
//     pub body: RawJson<AnyStateEventContent>,

//     /// Timestamp to use for the `origin_server_ts` of the event.
//     ///
//     /// This is called [timestamp massaging] and can only be used by Appservices.
//     ///
//     /// Note that this does not change the position of the event in the timeline.
//     ///
//     /// [timestamp massaging]: https://spec.matrix.org/latest/application-service-api/#timestamp-massaging
//     pub timestamp: Option<UnixMillis>,
// }
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Debug)]
pub struct SendStateEventReqBody(
    /// The event content to send.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    #[serde(deserialize_with = "crate::serde::deserialize_raw_object")]
    pub RawJson<AnyStateEventContent>,
);

/// Path and query parameters for the `send_state_event` endpoint.
#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Deserialize, Debug)]
pub struct SendStateEventReqArgs {
    /// The room to set the state in.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub room_id: OwnedRoomId,

    /// The event type to send.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub event_type: StateEventType,

    /// The state key, or the empty string when omitted from the endpoint path.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub state_key: Option<String>,

    /// Timestamp to use for the `origin_server_ts` of the event.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    #[serde(default, rename = "ts", skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<UnixMillis>,

    /// The duration for which the event should receive sticky delivery guarantees.
    #[cfg(feature = "unstable-msc4354")]
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    #[serde(
        default,
        deserialize_with = "crate::events::sticky::deserialize_query_duration",
        skip_serializing_if = "Option::is_none",
        rename = "org.matrix.msc4354.sticky_duration_ms"
    )]
    pub sticky_duration_ms: Option<StickyDurationMs>,
}

/// Response type for the `send_state_event` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Debug)]

pub struct SendStateEventResBody {
    /// A unique identifier for the event.
    pub event_id: OwnedEventId,
}
impl SendStateEventResBody {
    /// Creates a new `Response` with the given event id.
    pub fn new(event_id: OwnedEventId) -> Self {
        Self { event_id }
    }
}

#[cfg(all(test, feature = "unstable-msc4354"))]
mod sticky_tests {
    use super::SendStateEventReqArgs;

    #[test]
    fn sticky_duration_uses_msc4354_query_name() {
        let args: SendStateEventReqArgs = serde_html_form::from_str(
            "room_id=%21room%3Aexample.org&event_type=m.room.name&state_key=&\
             org.matrix.msc4354.sticky_duration_ms=1000",
        )
        .unwrap();

        assert_eq!(
            args.sticky_duration_ms.map(|duration| duration.get()),
            Some(1_000)
        );
    }
}

/// Data in the request's query string.
#[derive(Serialize, Deserialize, Debug)]
struct RequestQuery {
    /// Timestamp to use for the `origin_server_ts` of the event.
    #[serde(default, rename = "ts", skip_serializing_if = "Option::is_none")]
    timestamp: Option<UnixMillis>,
}
