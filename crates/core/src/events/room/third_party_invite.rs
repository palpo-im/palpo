//! Types for the [`m.room.third_party_invite`] event.
//!
//! [`m.room.third_party_invite`]: https://spec.matrix.org/latest/client-server-api/#mroomthird_party_invite
#[cfg(feature = "openapi")]
use salvo::oapi::ToSchema;
use serde::{Deserialize, Serialize};

use crate::macros::EventContent;
use crate::serde::Base64;
use crate::third_party_invite::IdentityServerBase64PublicKey;

/// The content of an `m.room.third_party_invite` event.
///
/// An invitation to a room issued to a third party identifier, rather than a
/// matrix user ID.
///
/// Acts as an `m.room.member` invite event, where there isn't a target user_id
/// to invite. This event contains a token and a public key whose private key
/// must be used to sign the token. Any user who can present that signature may
/// use this invitation to join the target room.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, EventContent)]
#[palpo_event(type = "m.room.third_party_invite", kind = State, state_key_type = String)]
pub struct RoomThirdPartyInviteEventContent {
    /// A user-readable string which represents the user who has been invited.
    #[serde(default)]
    pub display_name: String,

    /// A URL which can be fetched to validate whether the key has been revoked.
    #[serde(default)]
    pub key_validity_url: String,

    /// A base64-encoded Ed25519 key with which the token must be signed.
    #[serde(default = "empty_identity_server_base64_public_key")]
    pub public_key: IdentityServerBase64PublicKey,

    /// Keys with which the token may be signed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_keys: Option<Vec<PublicKey>>,
}

impl RoomThirdPartyInviteEventContent {
    /// Creates a new `RoomThirdPartyInviteEventContent` with the given display
    /// name, key validity url and public key.
    pub fn new(
        display_name: String,
        key_validity_url: String,
        public_key: IdentityServerBase64PublicKey,
    ) -> Self {
        Self {
            display_name,
            key_validity_url,
            public_key,
            public_keys: None,
        }
    }
}

/// A public key for signing a third party invite token.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct PublicKey {
    /// An optional URL which can be fetched to validate whether the key has
    /// been revoked.
    ///
    /// The URL must return a JSON object containing a boolean property named
    /// 'valid'. If this URL is absent, the key must be considered valid
    /// indefinitely.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_validity_url: Option<String>,

    /// A base64-encoded Ed25519 key with which the token must be signed.
    pub public_key: Base64,
}

impl PublicKey {
    /// Creates a new `PublicKey` with the given base64-encoded ed25519 key.
    pub fn new(public_key: Base64) -> Self {
        Self {
            key_validity_url: None,
            public_key,
        }
    }
}

/// Generate an empty [`IdentityServerBase64PublicKey`].
fn empty_identity_server_base64_public_key() -> IdentityServerBase64PublicKey {
    IdentityServerBase64PublicKey(String::new())
}
