//! `GET /_matrix/client/*/capabilities`
//!
//! Get information about the server's supported feature set and other relevant capabilities
//! ([spec]).
//!
//! [spec]: https://spec.matrix.org/latest/client-server-api/#capabilities-negotiation

// The `SetDisplayNameCapability` and `SetAvatarUrlCapability` types are deprecated since
// Matrix 1.16 in favor of `ProfileFieldsCapability`, but we still keep them around for
// backwards compatibility with older clients.
#![allow(deprecated)]

use std::borrow::Cow;
use std::collections::BTreeMap;

use maplit::btreemap;
#[cfg(feature = "openapi")]
use salvo::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, from_value as from_json_value, to_value as to_json_value};

use crate::profile::ProfileFieldName;
use crate::serde::StringEnum;
use crate::{PrivOwnedStr, RoomVersionId};

// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3capabilities
// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         1.0 => "/_matrix/client/r0/capabilities",
//         1.1 => "/_matrix/client/v3/capabilities",
//     }
// };

/// Response type for the `get_capabilities` endpoint.

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Debug)]
pub struct CapabilitiesResBody {
    /// The capabilities the server supports
    pub capabilities: Capabilities,
}

impl CapabilitiesResBody {
    /// Creates a new `Response` with the given capabilities.
    pub fn new(capabilities: Capabilities) -> Self {
        Self { capabilities }
    }
}

/// Contains information about all the capabilities that the server supports.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize)]
pub struct Capabilities {
    /// Capability to indicate if the user can change their password.
    #[serde(rename = "m.change_password", default)]
    pub change_password: ChangePasswordCapability,

    /// The room versions the server supports.
    #[serde(rename = "m.room_versions", default)]
    pub room_versions: RoomVersionsCapability,

    /// Capability to indicate if the user can change their display name.
    #[serde(rename = "m.set_displayname", alias = "m.set_display_name", default)]
    #[deprecated = "Since Matrix 1.16, prefer profile_fields if it is set."]
    pub set_display_name: SetDisplayNameCapability,

    /// Capability to indicate if the user can change their avatar.
    #[serde(rename = "m.set_avatar_url", default)]
    #[deprecated = "Since Matrix 1.16, prefer profile_fields if it is set."]
    pub set_avatar_url: SetAvatarUrlCapability,

    /// Capability to indicate if the user can change the third-party
    /// identifiers associated with their account.
    #[serde(rename = "m.3pid_changes", default)]
    pub thirdparty_id_changes: ThirdPartyIdChangesCapability,

    /// Capability to indicate if the user can set extended profile fields.
    #[serde(
        rename = "m.profile_fields",
        alias = "uk.tcpip.msc4133.profile_fields",
        skip_serializing_if = "Option::is_none"
    )]
    pub profile_fields: Option<ProfileFieldsCapability>,

    /// Capability to indicate if the server automatically forgets rooms that the user leaves.
    #[serde(
        rename = "m.forget_forced_upon_leave",
        default,
        skip_serializing_if = "ForgetForcedUponLeaveCapability::is_default"
    )]
    pub forget_forced_upon_leave: ForgetForcedUponLeaveCapability,

    /// Capability to indicate if the user can perform account moderation actions via server
    /// administration endpoints.
    #[serde(
        rename = "m.account_moderation",
        default,
        skip_serializing_if = "AccountModerationCapability::is_default"
    )]
    pub account_moderation: AccountModerationCapability,

    /// Administrative scopes this user may request, independently of the current token's grants.
    #[cfg(feature = "unstable-msc4540")]
    #[serde(
        rename = "org.continuwuity.msc4540.admin",
        skip_serializing_if = "Option::is_none"
    )]
    pub admin: Option<AdminCapability>,

    /// Any other custom capabilities that the server supports outside of the
    /// specification, labeled using the Java package naming convention and
    /// stored as arbitrary JSON values.
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", salvo(schema(skip)))]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub custom_capabilities: BTreeMap<String, JsonValue>,
}

impl<'de> Deserialize<'de> for Capabilities {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Helper {
            #[serde(rename = "m.change_password", default)]
            change_password: ChangePasswordCapability,
            #[serde(rename = "m.room_versions", default)]
            room_versions: RoomVersionsCapability,
            #[serde(rename = "m.set_displayname", alias = "m.set_display_name", default)]
            set_display_name: SetDisplayNameCapability,
            #[serde(rename = "m.set_avatar_url", default)]
            set_avatar_url: SetAvatarUrlCapability,
            #[serde(rename = "m.3pid_changes", default)]
            thirdparty_id_changes: ThirdPartyIdChangesCapability,
            #[serde(rename = "m.profile_fields", alias = "uk.tcpip.msc4133.profile_fields")]
            profile_fields: Option<ProfileFieldsCapability>,
            #[serde(rename = "m.forget_forced_upon_leave", default)]
            forget_forced_upon_leave: ForgetForcedUponLeaveCapability,
            #[serde(rename = "m.account_moderation", default)]
            account_moderation: AccountModerationCapability,
            #[cfg(feature = "unstable-msc4540")]
            #[serde(rename = "org.continuwuity.msc4540.admin")]
            admin: Option<AdminCapability>,
            #[serde(flatten)]
            custom_capabilities: BTreeMap<String, JsonValue>,
        }

        let mut map = serde_json::Map::deserialize(deserializer)?;
        // A server can advertise both names during the transition to the stable capability.
        if map.contains_key("m.profile_fields") {
            map.remove("uk.tcpip.msc4133.profile_fields");
        }
        let helper =
            Helper::deserialize(JsonValue::Object(map)).map_err(serde::de::Error::custom)?;
        Ok(Self {
            change_password: helper.change_password,
            room_versions: helper.room_versions,
            set_display_name: helper.set_display_name,
            set_avatar_url: helper.set_avatar_url,
            thirdparty_id_changes: helper.thirdparty_id_changes,
            profile_fields: helper.profile_fields,
            forget_forced_upon_leave: helper.forget_forced_upon_leave,
            account_moderation: helper.account_moderation,
            #[cfg(feature = "unstable-msc4540")]
            admin: helper.admin,
            custom_capabilities: helper.custom_capabilities,
        })
    }
}

#[cfg(test)]
mod profile_alias_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn stable_profile_fields_win_and_custom_capabilities_survive() {
        for stable in [json!({"enabled": true}), JsonValue::Null] {
            let caps: Capabilities = from_json_value(json!({
                "m.profile_fields": stable,
                "uk.tcpip.msc4133.profile_fields": {"enabled": false},
                "org.example.custom": {"value": 42}
            }))
            .unwrap();
            assert_eq!(
                caps.profile_fields.as_ref().map(|v| v.enabled),
                if stable.is_null() { None } else { Some(true) }
            );
            assert_eq!(caps.custom_capabilities.len(), 1);
            let serialized = to_json_value(&caps).unwrap();
            let copy: Capabilities = from_json_value(serialized.clone()).unwrap();
            assert_eq!(to_json_value(copy).unwrap(), serialized);
        }
    }

    #[test]
    fn unstable_only_is_accepted_and_invalid_stable_is_rejected() {
        let caps: Capabilities = from_json_value(json!({
            "uk.tcpip.msc4133.profile_fields": {"enabled": true}
        }))
        .unwrap();
        assert!(caps.profile_fields.unwrap().enabled);
        assert!(
            from_json_value::<Capabilities>(json!({
                "m.profile_fields": {"enabled": "invalid"},
                "uk.tcpip.msc4133.profile_fields": {"enabled": true}
            }))
            .is_err()
        );
    }
}

impl Capabilities {
    /// Creates empty `Capabilities`.
    pub fn new() -> Self {
        Default::default()
    }

    /// Returns the value of the given capability.
    ///
    /// Prefer to use the public fields of `Capabilities` where possible; this
    /// method is meant to be used for unsupported capabilities only.
    pub fn get(&self, capability: &str) -> Option<Cow<'_, JsonValue>> {
        fn serialize<T: Serialize>(cap: &T) -> JsonValue {
            to_json_value(cap).expect("capability serialization to succeed")
        }

        match capability {
            "m.change_password" => Some(Cow::Owned(serialize(&self.change_password))),
            "m.room_versions" => Some(Cow::Owned(serialize(&self.room_versions))),
            "m.set_displayname" | "m.set_display_name" => {
                Some(Cow::Owned(serialize(&self.set_display_name)))
            }
            "m.set_avatar_url" => Some(Cow::Owned(serialize(&self.set_avatar_url))),
            "m.3pid_changes" => Some(Cow::Owned(serialize(&self.thirdparty_id_changes))),
            "m.profile_fields" | "uk.tcpip.msc4133.profile_fields" => self
                .profile_fields
                .as_ref()
                .map(|cap| Cow::Owned(serialize(cap))),
            "m.forget_forced_upon_leave" => {
                Some(Cow::Owned(serialize(&self.forget_forced_upon_leave)))
            }
            "m.account_moderation" => Some(Cow::Owned(serialize(&self.account_moderation))),
            #[cfg(feature = "unstable-msc4540")]
            "org.continuwuity.msc4540.admin" => {
                self.admin.as_ref().map(|cap| Cow::Owned(serialize(cap)))
            }
            _ => self.custom_capabilities.get(capability).map(Cow::Borrowed),
        }
    }

    /// Sets a capability to the given value.
    ///
    /// Prefer to use the public fields of `Capabilities` where possible; this
    /// method is meant to be used for unsupported capabilities only and
    /// does not allow setting arbitrary data for supported ones.
    pub fn set(&mut self, capability: &str, value: JsonValue) -> serde_json::Result<()> {
        match capability {
            "m.change_password" => self.change_password = from_json_value(value)?,
            "m.room_versions" => self.room_versions = from_json_value(value)?,
            "m.set_displayname" | "m.set_display_name" => {
                self.set_display_name = from_json_value(value)?;
            }
            "m.set_avatar_url" => self.set_avatar_url = from_json_value(value)?,
            "m.3pid_changes" => self.thirdparty_id_changes = from_json_value(value)?,
            "m.profile_fields" | "uk.tcpip.msc4133.profile_fields" => {
                self.profile_fields = from_json_value(value)?;
            }
            "m.forget_forced_upon_leave" => {
                self.forget_forced_upon_leave = from_json_value(value)?;
            }
            "m.account_moderation" => {
                self.account_moderation = from_json_value(value)?;
            }
            #[cfg(feature = "unstable-msc4540")]
            "org.continuwuity.msc4540.admin" => {
                self.admin = from_json_value(value)?;
            }
            _ => {
                self.custom_capabilities
                    .insert(capability.to_owned(), value);
            }
        }

        Ok(())
    }
}

/// Information about the m.change_password capability
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangePasswordCapability {
    /// `true` if the user can change their password, `false` otherwise.
    pub enabled: bool,
}

impl ChangePasswordCapability {
    /// Creates a new `ChangePasswordCapability` with the given enabled flag.
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    /// Returns whether all fields have their default value.
    pub fn is_default(&self) -> bool {
        self.enabled
    }
}

impl Default for ChangePasswordCapability {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Information about the m.room_versions capability
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomVersionsCapability {
    /// The default room version the server is using for new rooms.
    pub default: RoomVersionId,

    /// A detailed description of the room versions the server supports.
    pub available: BTreeMap<RoomVersionId, RoomVersionStability>,
}

impl RoomVersionsCapability {
    /// Creates a new `RoomVersionsCapability` with the given default room
    /// version ID and room version descriptions.
    pub fn new(
        default: RoomVersionId,
        available: BTreeMap<RoomVersionId, RoomVersionStability>,
    ) -> Self {
        Self { default, available }
    }

    /// Returns whether all fields have their default value.
    pub fn is_default(&self) -> bool {
        self.default == RoomVersionId::V1
            && self.available.len() == 1
            && self
                .available
                .get(&RoomVersionId::V1)
                .map(|stability| *stability == RoomVersionStability::Stable)
                .unwrap_or(false)
    }
}

impl Default for RoomVersionsCapability {
    fn default() -> Self {
        Self {
            default: RoomVersionId::V1,
            available: btreemap! { RoomVersionId::V1 => RoomVersionStability::Stable },
        }
    }
}

/// The stability of a room version.
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc/string_enum.md"))]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, StringEnum)]
#[palpo_enum(rename_all = "lowercase")]
#[non_exhaustive]
pub enum RoomVersionStability {
    /// Support for the given version is stable.
    Stable,

    /// Support for the given version is unstable.
    Unstable,

    #[doc(hidden)]
    #[cfg_attr(feature = "openapi", salvo(schema(skip)))]
    _Custom(PrivOwnedStr),
}

/// Information about the `m.set_display_name` capability
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[deprecated = "Since Matrix 1.16, prefer ProfileFieldsCapability instead."]
pub struct SetDisplayNameCapability {
    /// `true` if the user can change their display name, `false` otherwise.
    pub enabled: bool,
}

impl SetDisplayNameCapability {
    /// Creates a new `SetDisplayNameCapability` with the given enabled flag.
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    /// Returns whether all fields have their default value.
    pub fn is_default(&self) -> bool {
        self.enabled
    }
}

impl Default for SetDisplayNameCapability {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Information about the `m.set_avatar_url` capability
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[deprecated = "Since Matrix 1.16, prefer ProfileFieldsCapability instead."]
pub struct SetAvatarUrlCapability {
    /// `true` if the user can change their avatar, `false` otherwise.
    pub enabled: bool,
}

impl SetAvatarUrlCapability {
    /// Creates a new `SetAvatarUrlCapability` with the given enabled flag.
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    /// Returns whether all fields have their default value.
    pub fn is_default(&self) -> bool {
        self.enabled
    }
}

impl Default for SetAvatarUrlCapability {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Information about the `m.3pid_changes` capability
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ThirdPartyIdChangesCapability {
    /// `true` if the user can change the third-party identifiers associated
    /// with their account, `false` otherwise.
    pub enabled: bool,
}

impl ThirdPartyIdChangesCapability {
    /// Creates a new `ThirdPartyIdChangesCapability` with the given enabled
    /// flag.
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    /// Returns whether all fields have their default value.
    pub fn is_default(&self) -> bool {
        self.enabled
    }
}
impl Default for ThirdPartyIdChangesCapability {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Information about the `m.get_login_token` capability.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GetLoginTokenCapability {
    /// Whether the user can request a login token.
    pub enabled: bool,
}

impl GetLoginTokenCapability {
    /// Creates a new `GetLoginTokenCapability` with the given enabled flag.
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    /// Returns whether all fields have their default value.
    pub fn is_default(&self) -> bool {
        !self.enabled
    }
}

/// Information about the `m.profile_fields` capability.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProfileFieldsCapability {
    /// Whether the user can set extended profile fields.
    pub enabled: bool,

    /// The fields that can be set by the user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed: Option<Vec<ProfileFieldName>>,

    /// The fields that cannot be set by the user.
    ///
    /// This list is ignored if `allowed` is provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disallowed: Option<Vec<ProfileFieldName>>,
}

impl ProfileFieldsCapability {
    /// Creates a new `ProfileFieldsCapability` with the given enabled flag.
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            allowed: None,
            disallowed: None,
        }
    }

    /// Whether the server advertises that the field with the given name can be set.
    pub fn can_set_field(&self, field: &ProfileFieldName) -> bool {
        if !self.enabled {
            return false;
        }

        if let Some(allowed) = &self.allowed {
            allowed.contains(field)
        } else if let Some(disallowed) = &self.disallowed {
            !disallowed.contains(field)
        } else {
            // The default is that any field is allowed.
            true
        }
    }
}

/// Information about the `m.forget_forced_upon_leave` capability.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ForgetForcedUponLeaveCapability {
    /// Whether the server will automatically forget any room that the user leaves.
    ///
    /// This behavior applies irrespective of whether the user has left the room on their own
    /// or has been kicked or banned from the room by another user.
    pub enabled: bool,
}

/// Experimental MSC4540 administration discovery. This capability does not grant privileges.
#[cfg(feature = "unstable-msc4540")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AdminCapability {
    /// Implemented administrative scopes the user is eligible to request via OAuth step-up.
    /// Legacy clients already have access to the corresponding functionality.
    pub allowed_scopes: Vec<String>,
}

/// Information about the `m.account_moderation` capability.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AccountModerationCapability {
    /// Whether the user can suspend accounts via `PUT /admin/suspend/{userId}`.
    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    pub suspend: bool,

    /// Whether the user can lock accounts via `PUT /admin/lock/{userId}`.
    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    pub lock: bool,
}

impl AccountModerationCapability {
    /// Creates a new `AccountModerationCapability` with the given suspend and lock capabilities.
    pub fn new(suspend: bool, lock: bool) -> Self {
        Self { suspend, lock }
    }

    /// Returns whether all fields have their default value.
    pub fn is_default(&self) -> bool {
        !self.suspend && !self.lock
    }
}

impl ForgetForcedUponLeaveCapability {
    /// Creates a new `ForgetForcedUponLeaveCapability` with the given enabled flag.
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    /// Returns whether all fields have their default value.
    pub fn is_default(&self) -> bool {
        !self.enabled
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn get_and_set_cover_every_typed_field() {
        let caps = Capabilities {
            change_password: ChangePasswordCapability::new(false),
            room_versions: RoomVersionsCapability::new(
                RoomVersionId::V11,
                [(RoomVersionId::V11, RoomVersionStability::Stable)].into(),
            ),
            set_display_name: SetDisplayNameCapability::new(false),
            set_avatar_url: SetAvatarUrlCapability::new(false),
            thirdparty_id_changes: ThirdPartyIdChangesCapability::new(false),
            profile_fields: Some(ProfileFieldsCapability::new(true)),
            forget_forced_upon_leave: ForgetForcedUponLeaveCapability::new(true),
            account_moderation: AccountModerationCapability::new(true, true),
            ..Default::default()
        };
        let serialized = to_json_value(&caps).unwrap();
        let mut copy = Capabilities::new();
        for (name, value) in serialized.as_object().unwrap() {
            assert_eq!(caps.get(name).as_deref(), Some(value), "get({name})");
            copy.set(name, value.clone()).unwrap();
        }
        assert!(copy.custom_capabilities.is_empty());
        assert_eq!(to_json_value(copy).unwrap(), serialized);
        assert!(serialized.get("m.set_displayname").is_some());
        assert!(serialized.get("m.set_display_name").is_none());
    }

    #[test]
    fn profile_alias_updates_typed_field_and_serializes_canonically() {
        for name in ["m.profile_fields", "uk.tcpip.msc4133.profile_fields"] {
            let mut caps = Capabilities::new();
            assert!(caps.get(name).is_none());
            let value = json!({"enabled": true, "allowed": ["displayname"]});
            caps.set(name, value.clone()).unwrap();
            assert!(caps.profile_fields.as_ref().unwrap().enabled);
            assert_eq!(caps.get("m.profile_fields").as_deref(), Some(&value));
            assert_eq!(
                caps.get("uk.tcpip.msc4133.profile_fields").as_deref(),
                Some(&value)
            );
            assert!(caps.custom_capabilities.is_empty());
            let serialized = to_json_value(&caps).unwrap();
            assert_eq!(serialized["m.profile_fields"], value);
            assert!(serialized.get("uk.tcpip.msc4133.profile_fields").is_none());
            caps.set(name, JsonValue::Null).unwrap();
            assert!(caps.profile_fields.is_none());
            assert!(
                to_json_value(caps)
                    .unwrap()
                    .get("m.profile_fields")
                    .is_none()
            );
        }
    }

    #[test]
    fn legacy_display_name_is_accepted_but_serialized_canonically() {
        let value = json!({"enabled": false});
        let mut caps: Capabilities = from_json_value(json!({"m.set_display_name": value})).unwrap();
        assert!(!caps.set_display_name.enabled);
        assert_eq!(caps.get("m.set_display_name").as_deref(), Some(&value));
        assert_eq!(caps.get("m.set_displayname").as_deref(), Some(&value));
        caps.set("m.set_display_name", json!({"enabled": true}))
            .unwrap();
        assert!(caps.set_display_name.enabled);
        assert!(caps.custom_capabilities.is_empty());
        let serialized = to_json_value(caps).unwrap();
        assert_eq!(serialized["m.set_displayname"], json!({"enabled": true}));
        assert!(serialized.get("m.set_display_name").is_none());
    }

    #[test]
    fn malformed_typed_values_are_rejected_without_mutation() {
        let mut caps = Capabilities::new();
        caps.profile_fields = Some(ProfileFieldsCapability::new(true));
        let before = to_json_value(&caps).unwrap();
        for name in [
            "m.profile_fields",
            "uk.tcpip.msc4133.profile_fields",
            "m.set_displayname",
        ] {
            assert!(caps.set(name, json!({"enabled": "invalid"})).is_err());
            assert_eq!(to_json_value(&caps).unwrap(), before);
        }
        let custom = json!({"enabled": "custom semantics"});
        caps.set("org.example.feature", custom.clone()).unwrap();
        assert_eq!(caps.get("org.example.feature").as_deref(), Some(&custom));
    }
}

#[cfg(all(test, feature = "unstable-msc4540"))]
mod admin_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn admin_capability_roundtrips_and_uses_typed_accessors() {
        let mut capabilities = Capabilities::new();
        assert!(capabilities.get("org.continuwuity.msc4540.admin").is_none());
        assert!(
            to_json_value(&capabilities)
                .unwrap()
                .get("org.continuwuity.msc4540.admin")
                .is_none()
        );
        for value in [
            json!({"allowed_scopes": []}),
            json!({"allowed_scopes": ["urn:matrix:client:cc.c10y.msc4484.server_administration"]}),
        ] {
            capabilities
                .set("org.continuwuity.msc4540.admin", value.clone())
                .unwrap();
            assert_eq!(
                capabilities
                    .get("org.continuwuity.msc4540.admin")
                    .unwrap()
                    .as_ref(),
                &value
            );
            let decoded: Capabilities =
                from_json_value(to_json_value(&capabilities).unwrap()).unwrap();
            assert_eq!(
                decoded.admin.unwrap().allowed_scopes,
                capabilities.admin.as_ref().unwrap().allowed_scopes
            );
            assert!(
                !decoded
                    .custom_capabilities
                    .contains_key("org.continuwuity.msc4540.admin")
            );
        }
        assert!(
            capabilities
                .set(
                    "org.continuwuity.msc4540.admin",
                    json!({"allowed_scopes": "scope"})
                )
                .is_err()
        );
    }
}
