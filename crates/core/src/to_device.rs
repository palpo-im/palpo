use std::collections::BTreeMap;
/// Common types for the Send-To-Device Messaging
///
/// [send-to-device]: https://spec.matrix.org/latest/client-server-api/#send-to-device-messaging
use std::fmt::{Display, Formatter, Result as FmtResult};

#[cfg(feature = "openapi")]
use salvo::prelude::*;
use serde::de::{self, Unexpected};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::events::{AnyToDeviceEventContent, ToDeviceEventType};
use crate::serde::RawJson;
use crate::{OwnedDeviceId, OwnedTransactionId, OwnedUserId};

/// Represents one or all of a user's devices.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[allow(clippy::exhaustive_enums)]
pub enum DeviceIdOrAllDevices {
    /// Represents a device Id for one of a user's devices.
    DeviceId(OwnedDeviceId),

    /// Represents all devices for a user.
    AllDevices,
}

impl Display for DeviceIdOrAllDevices {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        match self {
            DeviceIdOrAllDevices::DeviceId(device_id) => write!(f, "{device_id}"),
            DeviceIdOrAllDevices::AllDevices => write!(f, "*"),
        }
    }
}

impl From<OwnedDeviceId> for DeviceIdOrAllDevices {
    fn from(d: OwnedDeviceId) -> Self {
        DeviceIdOrAllDevices::DeviceId(d)
    }
}

impl TryFrom<&str> for DeviceIdOrAllDevices {
    type Error = &'static str;

    fn try_from(device_id_or_all_devices: &str) -> Result<Self, Self::Error> {
        device_id_or_all_devices.parse()
    }
}

impl std::str::FromStr for DeviceIdOrAllDevices {
    type Err = &'static str;

    fn from_str(device_id_or_all_devices: &str) -> Result<Self, Self::Err> {
        if device_id_or_all_devices.is_empty() {
            Err("Device identifier cannot be empty")
        } else if "*" == device_id_or_all_devices {
            Ok(DeviceIdOrAllDevices::AllDevices)
        } else {
            Ok(DeviceIdOrAllDevices::DeviceId(
                device_id_or_all_devices.into(),
            ))
        }
    }
}

impl Serialize for DeviceIdOrAllDevices {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::DeviceId(device_id) => device_id.serialize(serializer),
            Self::AllDevices => serializer.serialize_str("*"),
        }
    }
}

impl<'de> Deserialize<'de> for DeviceIdOrAllDevices {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = crate::serde::deserialize_cow_str(deserializer)?;
        DeviceIdOrAllDevices::try_from(s.as_ref()).map_err(|_| {
            de::Error::invalid_value(Unexpected::Str(&s), &"a valid device identifier or '*'")
        })
    }
}
/// `PUT /_matrix/client/*/sendToDevice/{eventType}/{txn_id}`
///
/// Send an event to a device or devices.
/// `/v3/` ([spec])
///
/// [spec]: https://spec.matrix.org/latest/client-server-api/#put_matrixclientv3sendtodeviceeventtypetxnid
// const METADATA: Metadata = metadata! {
//     method: PUT,
//     rate_limited: false,
//     authentication: AccessToken,
//     history: {
//         1.0 => "/_matrix/client/r0/sendToDevice/:event_type/:txn_id",
//         1.1 => "/_matrix/client/v3/sendToDevice/:event_type/:txn_id",
//     }
// };
#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Deserialize, Debug)]
pub struct SendEventToDeviceReqArgs {
    /// Type of event being sent to each device.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub event_type: ToDeviceEventType,

    /// The transaction ID for this event.
    ///
    /// Clients should generate a unique ID across requests within the
    /// same session. A session is identified by an access token, and
    /// persists when the [access token is refreshed].
    ///
    /// It will be used by the server to ensure idempotency of requests.
    ///
    /// [access token is refreshed]: https://spec.matrix.org/latest/client-server-api/#refreshing-access-tokens
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub txn_id: OwnedTransactionId,
}

/// Request type for the `send_event_to_device` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Debug)]
pub struct SendEventToDeviceReqBody {
    /// Messages to send.
    ///
    /// Different message events can be sent to different devices in the same
    /// request, but all events within one request must be of the same type.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object)))]
    pub messages: Messages,
}

/// Messages to send in a send-to-device request.
///
/// Represented as a map of `{ user-ids => { device-ids => message-content } }`.
pub type Messages =
    BTreeMap<OwnedUserId, BTreeMap<DeviceIdOrAllDevices, RawJson<AnyToDeviceEventContent>>>;

#[cfg(test)]
mod tests {
    use super::DeviceIdOrAllDevices;

    #[test]
    fn parse_device_target_preserves_existing_conversions() {
        use DeviceIdOrAllDevices::{AllDevices, DeviceId};

        for (input, expected) in [
            ("*", Ok(AllDevices)),
            ("MYDEVICE", Ok(DeviceId("MYDEVICE".into()))),
            ("", Err("Device identifier cannot be empty")),
        ] {
            assert_eq!(input.parse::<DeviceIdOrAllDevices>(), expected);
            assert_eq!(DeviceIdOrAllDevices::try_from(input), expected);
            let decoded = serde_json::from_value::<DeviceIdOrAllDevices>(serde_json::json!(input));
            assert_eq!(decoded.ok(), expected.ok());
        }
    }
}
