/// `GET /_matrix/client/*/profile/{user_id}/avatar_url`
///
/// Get the avatar URL of a user.
/// `/v3/` ([spec])
///
/// [spec]: https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3profileuser_idavatar_url
#[cfg(feature = "openapi")]
use salvo::prelude::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::OwnedMxcUri;
#[cfg(feature = "unstable-msc4466")]
use crate::PrivOwnedStr;
#[cfg(feature = "unstable-msc4466")]
use crate::macros::StringEnum;

mod profile_field_serde;
#[cfg(feature = "unstable-msc4536")]
pub mod query;
pub use crate::profile::{ProfileFieldName, ProfileFieldValue};

/// Controls which rooms the server should send an updated `m.room.member` event in
/// when changing `displayname` or `avatar_url` in a user's profile. Defined by [MSC4466][1].
///
/// [1]: https://github.com/matrix-org/matrix-spec-proposals/pull/4466
#[cfg(feature = "unstable-msc4466")]
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc/string_enum.md"))]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Default, StringEnum)]
#[palpo_enum(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PropagateTo {
    /// The server must send a `m.room.member` event in all of the user's joined rooms.
    #[default]
    All,

    /// The server must only send a `m.room.member` event in rooms where the profile field
    /// being updated does _not_ differ from its value in the user's global profile data.
    Unchanged,

    /// The server must not send a `m.room.member` event to any rooms.
    None,

    #[doc(hidden)]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = String)))]
    _Custom(PrivOwnedStr),
}

// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: false,
//     authentication: None,
//     history: {
//         1.0 => "/_matrix/client/r0/profile/:user_id/avatar_url",
//         1.1 => "/_matrix/client/v3/profile/:user_id/avatar_url",
//     }
// };

// /// Request type for the `get_avatar_url` endpoint.

// pub struct Requexst {
//     /// The user whose avatar URL will be retrieved.
//     #[salvo(parameter(parameter_in = Path))]
//     pub user_id: OwnedUserId,
// }

/// Response type for the `get_avatar_url` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Deserialize, Debug)]
pub struct AvatarUrlResBody {
    /// The user's avatar URL, if set.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "crate::serde::empty_string_as_none"
    )]
    pub avatar_url: Option<OwnedMxcUri>,

    /// The [BlurHash](https://blurha.sh) for the avatar pointed to by `avatar_url`.
    ///
    /// This uses the unstable prefix in
    /// [MSC2448](https://github.com/matrix-org/matrix-spec-proposals/pull/2448).
    #[serde(
        default,
        rename = "xyz.amorgan.blurhash",
        skip_serializing_if = "Option::is_none"
    )]
    pub blurhash: Option<String>,
}
impl AvatarUrlResBody {
    /// Creates a new `Response` with the given avatar URL.
    pub fn new(avatar_url: Option<OwnedMxcUri>) -> Self {
        Self {
            avatar_url,
            blurhash: None,
        }
    }
}

/// `GET /_matrix/client/*/profile/{user_id}/display_name`
///
/// Get the display name of a user.
/// `/v3/` ([spec])
///
/// [spec]: https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3profileuser_iddisplay_name
// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: false,
//     authentication: None,
//     history: {
//         1.0 => "/_matrix/client/r0/profile/:user_id/display_name",
//         1.1 => "/_matrix/client/v3/profile/:user_id/display_name",
//     }
// };
/// Response type for the `get_display_name` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Deserialize, Debug)]
pub struct DisplayNameResBody {
    /// The user's display name, if set.
    #[serde(
        default,
        rename = "displayname",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<String>,
}

impl DisplayNameResBody {
    /// Creates a new `Response` with the given display name.
    pub fn new(display_name: Option<String>) -> Self {
        Self { display_name }
    }
}

// /// `PUT /_matrix/client/*/profile/{user_id}/avatar_url`
// ///
// /// Set the avatar URL of the user.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#put_matrixclientv3profileuser_idavatar_url
// const METADATA: Metadata = metadata! {
//     method: PUT,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         1.0 => "/_matrix/client/r0/profile/:user_id/avatar_url",
//         1.1 => "/_matrix/client/v3/profile/:user_id/avatar_url",
//     }
// };

/// Request type for the `set_avatar_url` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct SetAvatarUrlReqBody {
    /// The new avatar URL for the user.
    ///
    /// Use DELETE on the profile field to unset the avatar.
    pub avatar_url: OwnedMxcUri,

    /// The [BlurHash](https://blurha.sh) for the avatar pointed to by `avatar_url`.
    ///
    /// This uses the unstable prefix in
    /// [MSC2448](https://github.com/matrix-org/matrix-spec-proposals/pull/2448).
    #[cfg(feature = "unstable-msc2448")]
    #[serde(
        default,
        rename = "xyz.amorgan.blurhash",
        skip_serializing_if = "Option::is_none"
    )]
    pub blurhash: Option<String>,
}

/// Query parameters for the `set_avatar_url` endpoint.
#[cfg(feature = "unstable-msc4466")]
#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Deserialize, Debug, Default)]
pub struct SetAvatarUrlReqArgs {
    /// The propagation mode to use for this profile update.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    #[serde(
        default,
        rename = "computer.gingershaped.msc4466.propagate_to",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub propagate_to: PropagateTo,
}

// /// `PUT /_matrix/client/*/profile/{user_id}/display_name`
// ///
// /// Set the display name of the user.
//
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#put_matrixclientv3profileuser_iddisplay_name
// const METADATA: Metadata = metadata! {
//     method: PUT,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         1.0 => "/_matrix/client/r0/profile/:user_id/display_name",
//         1.1 => "/_matrix/client/v3/profile/:user_id/display_name",
//     }
// };

/// Request type for the `set_display_name` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct SetDisplayNameReqBody {
    /// The new display name for the user.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "displayname"
    )]
    pub display_name: Option<String>,
}

/// Query parameters for the `set_display_name` endpoint.
#[cfg(feature = "unstable-msc4466")]
#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Deserialize, Debug, Default)]
pub struct SetDisplayNameReqArgs {
    /// The propagation mode to use for this profile update.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    #[serde(
        default,
        rename = "computer.gingershaped.msc4466.propagate_to",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub propagate_to: PropagateTo,
}

/// Trait implemented by types representing a field in a user's profile having a statically-known
/// name.
pub trait StaticProfileField {
    /// The type for the value of the field.
    type Value: Sized + Serialize + DeserializeOwned;

    /// The string representation of this field.
    const NAME: &str;
}

/// The user's avatar URL.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::exhaustive_structs)]
pub struct AvatarUrl;

impl StaticProfileField for AvatarUrl {
    type Value = OwnedMxcUri;
    const NAME: &str = "avatar_url";
}

/// The user's display name.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::exhaustive_structs)]
pub struct DisplayName;

impl StaticProfileField for DisplayName {
    type Value = String;
    const NAME: &str = "displayname";
}

// /// Endpoint version history valid only for profile fields that didn't exist before Matrix 1.16.
// const EXTENDED_PROFILE_FIELD_HISTORY: VersionHistory = VersionHistory::new(
//     &[(
//         Some("uk.tcpip.msc4133"),
//         "/_matrix/client/unstable/uk.tcpip.msc4133/profile/{user_id}/{field}",
//     )],
//     &[(
//         StablePathSelector::Version(MatrixVersion::V1_16),
//         "/_matrix/client/v3/profile/{user_id}/{field}",
//     )],
//     None,
//     None,
// );

#[cfg(test)]
mod tests {
    use super::{SetAvatarUrlReqBody, SetDisplayNameReqBody};

    #[test]
    fn profile_put_bodies_use_matrix_field_names() {
        let display: SetDisplayNameReqBody =
            serde_json::from_str(r#"{"displayname":"Alice"}"#).unwrap();
        assert_eq!(display.display_name.as_deref(), Some("Alice"));
        assert!(
            serde_json::from_str::<SetDisplayNameReqBody>(r#"{"display_name":"Alice"}"#).is_err()
        );
        assert!(
            serde_json::from_str::<SetAvatarUrlReqBody>(
                r#"{"avatar_url":"mxc://example.org/avatar","extra":1}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<SetAvatarUrlReqBody>(r#"{}"#).is_err());
        assert!(serde_json::from_str::<SetAvatarUrlReqBody>(r#"{"avatar_url":null}"#).is_err());
    }
}
