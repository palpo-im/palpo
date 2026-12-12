//! `GET /.well-known/matrix/client` ([spec])
//!
//! [spec]: https://spec.matrix.org/latest/client-server-api/#getwell-knownmatrixclient
//!
//! Get discovery information about the domain.

#[cfg(feature = "unstable-msc4143")]
use std::borrow::Cow;

#[cfg(feature = "openapi")]
use salvo::prelude::*;
#[cfg(feature = "unstable-msc4143")]
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
#[cfg(feature = "unstable-msc4143")]
use serde_json::Value as JsonValue;

#[cfg(feature = "unstable-msc4143")]
use crate::serde::JsonObject;

// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: false,
//     authentication: None,
//     history: {
//         1.0 => "/.well-known/matrix/client",
//     }
// };

/// Authentication information for OIDC discovery (MSC3861).
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Deserialize, Hash, Serialize)]
pub struct AuthenticationInfo {
    /// The issuer URL of the authorization server (e.g. external MAS).
    pub issuer: String,
}

/// Response type for the `client_well_known` endpoint.

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Debug)]
pub struct ClientResBody {
    /// Information about the homeserver to connect to.
    #[serde(rename = "m.homeserver")]
    pub homeserver: HomeServerInfo,

    /// Information about the authorization server (MSC3861 OIDC).
    #[serde(
        default,
        rename = "m.authentication",
        skip_serializing_if = "Option::is_none"
    )]
    pub authentication: Option<AuthenticationInfo>,

    /// Information about the identity server to connect to.
    #[serde(
        default,
        rename = "m.identity_server",
        skip_serializing_if = "Option::is_none"
    )]
    pub identity_server: Option<IdentityServerInfo>,

    /// Information about the tile server to use to display location data.
    #[cfg(feature = "unstable-msc3488")]
    #[serde(
        default,
        rename = "org.matrix.msc3488.tile_server",
        alias = "m.tile_server",
        skip_serializing_if = "Option::is_none"
    )]
    pub tile_server: Option<TileServerInfo>,

    /// A list of the available MatrixRTC foci, ordered by priority.
    #[cfg(feature = "unstable-msc4143")]
    #[serde(
        rename = "org.matrix.msc4143.rtc_foci",
        alias = "m.rtc_foci",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub rtc_foci: Vec<RtcFocusInfo>,
}

impl ClientResBody {
    /// Creates a new `Response` with the given `HomeServerInfo`.
    pub fn new(homeserver: HomeServerInfo) -> Self {
        Self {
            homeserver,
            authentication: None,
            identity_server: None,
            #[cfg(feature = "unstable-msc3488")]
            tile_server: None,
            #[cfg(feature = "unstable-msc4143")]
            rtc_foci: Default::default(),
        }
    }
}

/// Information about a discovered homeserver.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Deserialize, Hash, Serialize)]
pub struct HomeServerInfo {
    /// The base URL for the homeserver for client-server connections.
    pub base_url: String,
}

impl HomeServerInfo {
    /// Creates a new `HomeServerInfo` with the given `base_url`.
    pub fn new(base_url: String) -> Self {
        Self { base_url }
    }
}

/// Information about a discovered identity server.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Deserialize, Hash, Serialize)]
pub struct IdentityServerInfo {
    /// The base URL for the identity server for client-server connections.
    pub base_url: String,
}

impl IdentityServerInfo {
    /// Creates an `IdentityServerInfo` with the given `base_url`.
    pub fn new(base_url: String) -> Self {
        Self { base_url }
    }
}

/// Information about a discovered map tile server.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Deserialize, Hash, Serialize)]
pub struct TileServerInfo {
    /// The URL of a map tile server's `style.json` file.
    ///
    /// See the [Mapbox Style Specification](https://docs.mapbox.com/mapbox-gl-js/style-spec/) for more details.
    pub map_style_url: String,
}

impl TileServerInfo {
    /// Creates a `TileServerInfo` with the given map style URL.
    pub fn new(map_style_url: String) -> Self {
        Self { map_style_url }
    }
}

/// Information about a specific MatrixRTC focus.
#[cfg(feature = "unstable-msc4143")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum RtcFocusInfo {
    /// A LiveKit RTC focus.
    #[serde(rename = "livekit")]
    LiveKit(LiveKitRtcFocusInfo),

    /// A custom RTC focus.
    #[doc(hidden)]
    #[serde(untagged)]
    _Custom(CustomRtcFocusInfo),
}

#[cfg(feature = "unstable-msc4143")]
impl RtcFocusInfo {
    /// A constructor to create a custom RTC focus.
    ///
    /// Prefer to use the public variants of `RtcFocusInfo` where possible; this constructor is
    /// meant to be used for unsupported focus types only and does not allow setting arbitrary data
    /// for supported ones.
    ///
    /// # Errors
    ///
    /// Returns an error if the `focus_type` is known and serialization of `data` to the
    /// corresponding `RtcFocusInfo` variant fails.
    pub fn new(focus_type: &str, data: JsonObject) -> serde_json::Result<Self> {
        fn deserialize_variant<T: DeserializeOwned>(obj: JsonObject) -> serde_json::Result<T> {
            serde_json::from_value(JsonValue::Object(obj))
        }

        Ok(match focus_type {
            "livekit" => Self::LiveKit(deserialize_variant(data)?),
            _ => Self::_Custom(CustomRtcFocusInfo {
                focus_type: focus_type.to_owned(),
                data,
            }),
        })
    }

    /// Creates a new `RtcFocusInfo::LiveKit` with an SFU WebSocket URL.
    pub fn livekit(url: String) -> Self {
        Self::LiveKit(LiveKitRtcFocusInfo::new(url))
    }

    /// Returns a reference to the focus type of this RTC focus.
    pub fn focus_type(&self) -> &str {
        match self {
            Self::LiveKit(_) => "livekit",
            Self::_Custom(custom) => &custom.focus_type,
        }
    }

    /// Returns the associated data.
    ///
    /// The returned JSON object won't contain the `focus_type` field, please use
    /// [`.focus_type()`][Self::focus_type] to access that.
    ///
    /// Prefer to use the public variants of `RtcFocusInfo` where possible; this method is meant to
    /// be used for custom focus types only.
    pub fn data(&self) -> Cow<'_, JsonObject> {
        fn serialize<T: Serialize>(object: &T) -> JsonObject {
            match serde_json::to_value(object).expect("rtc focus type serialization to succeed") {
                JsonValue::Object(object) => object,
                _ => panic!("all rtc focus types must serialize to objects"),
            }
        }

        match self {
            Self::LiveKit(info) => Cow::Owned(serialize(info)),
            Self::_Custom(info) => Cow::Borrowed(&info.data),
        }
    }
}

/// Information about a LiveKit RTC focus.
#[cfg(feature = "unstable-msc4143")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct LiveKitRtcFocusInfo {
    /// The WebSocket URL of the LiveKit SFU.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,

    /// The URL of the legacy LiveKit JWT service.
    #[serde(
        rename = "livekit_service_url",
        skip_serializing_if = "Option::is_none"
    )]
    #[deprecated = "Use `url` unless compatibility with older MSC4195 deployments is required."]
    pub service_url: Option<String>,
}

#[cfg(feature = "unstable-msc4143")]
impl LiveKitRtcFocusInfo {
    /// Creates LiveKit focus information with an SFU WebSocket URL.
    #[allow(deprecated)]
    pub fn new(url: String) -> Self {
        Self {
            url: Some(url),
            service_url: None,
        }
    }

    /// Creates LiveKit focus information with a legacy JWT service URL.
    #[deprecated = "Use `LiveKitRtcFocusInfo::new()` unless compatibility with older MSC4195 deployments is required."]
    #[allow(deprecated)]
    pub fn with_service_url(service_url: String) -> Self {
        Self {
            url: None,
            service_url: Some(service_url),
        }
    }
}

/// Information about a custom RTC focus type.
#[doc(hidden)]
#[cfg(feature = "unstable-msc4143")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CustomRtcFocusInfo {
    /// The type of RTC focus.
    #[serde(rename = "type")]
    focus_type: String,

    /// Remaining RTC focus data.
    #[serde(flatten)]
    data: JsonObject,
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "unstable-msc4143")]
    use serde_json::{from_value as from_json_value, json, to_value as to_json_value};
    #[cfg(feature = "unstable-msc4143")]
    use strass::assert_let;

    #[cfg(feature = "unstable-msc4143")]
    use super::RtcFocusInfo;

    #[test]
    #[cfg(feature = "unstable-msc4143")]
    #[allow(deprecated)]
    fn test_livekit_rtc_focus_deserialization() {
        // Given the JSON for a LiveKit RTC focus.
        let json = json!({
            "type": "livekit",
            "livekit_service_url": "https://livekit.example.com"
        });

        // When deserializing it into an RtcFocusInfo.
        let focus: RtcFocusInfo = from_json_value(json).unwrap();

        // Then it should be recognized as a LiveKit focus with the correct service URL.
        assert_let!(RtcFocusInfo::LiveKit(info) = focus);
        assert_eq!(info.url, None);
        assert_eq!(
            info.service_url.as_deref(),
            Some("https://livekit.example.com")
        );
    }

    #[test]
    #[cfg(feature = "unstable-msc4143")]
    fn test_livekit_rtc_focus_serialization() {
        // Given a LiveKit RTC focus info.
        let focus = RtcFocusInfo::livekit("wss://livekit.example.com".to_owned());

        // When serializing it to JSON.
        let json = to_json_value(&focus).unwrap();

        // Then it should match the expected JSON structure.
        assert_eq!(
            json,
            json!({
                "type": "livekit",
                "url": "wss://livekit.example.com"
            })
        );
    }

    #[test]
    #[cfg(feature = "unstable-msc4143")]
    fn test_custom_rtc_focus_serialization() {
        // Given the JSON for a custom RTC focus type with additional fields.
        let json = json!({
            "type": "some-focus-type",
            "additional-type-specific-field": "https://my_focus.domain",
            "another-additional-type-specific-field": ["with", "Array", "type"]
        });

        // When deserializing it into an RtcFocusInfo.
        let focus: RtcFocusInfo = from_json_value(json.clone()).unwrap();

        // Then it should be recognized as a custom focus type, with all the additional fields
        // included.
        assert_eq!(focus.focus_type(), "some-focus-type");

        let data = &focus.data();
        assert_eq!(
            data["additional-type-specific-field"],
            "https://my_focus.domain"
        );

        let array_values: Vec<&str> = data["another-additional-type-specific-field"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(array_values, vec!["with", "Array", "type"]);

        assert!(!data.contains_key("type"));

        // When serializing it back to JSON.
        let serialized = to_json_value(&focus).unwrap();

        // Then it should match the original JSON.
        assert_eq!(serialized, json);
    }
}
