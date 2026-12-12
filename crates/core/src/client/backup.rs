/// Endpoints for server-side key backups.
use std::borrow::Cow;
use std::collections::BTreeMap;

#[cfg(feature = "openapi")]
use salvo::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::OwnedRoomId;
use crate::identifiers::CrossSigningOrDeviceSignatures;
use crate::serde::{Base64, JsonObject, RawJson, RawJsonValue};

/// A wrapper around a mapping of session IDs to key data.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomKeyBackup {
    /// A map of session IDs to key data.
    pub sessions: BTreeMap<String, KeyBackupData>,
}

impl RoomKeyBackup {
    /// Creates a new `RoomKeyBackup` with the given sessions.
    pub fn new(sessions: BTreeMap<String, KeyBackupData>) -> Self {
        Self { sessions }
    }
}

/// The algorithm used for storing backups.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "algorithm", content = "auth_data")]
pub enum BackupAlgorithm {
    /// `m.megolm_backup.v1.curve25519-aes-sha2` backup algorithm.
    #[serde(rename = "m.megolm_backup.v1.curve25519-aes-sha2")]
    MegolmBackupV1Curve25519AesSha2(MegolmBackupV1Curve25519AesSha2AuthData),

    #[doc(hidden)]
    #[serde(untagged)]
    _Custom(CustomBackupAlgorithm),
}

impl BackupAlgorithm {
    /// Returns a reference to the `algorithm` string.
    pub fn algorithm(&self) -> &str {
        match self {
            Self::MegolmBackupV1Curve25519AesSha2(_) => "m.megolm_backup.v1.curve25519-aes-sha2",
            Self::_Custom(c) => &c.algorithm,
        }
    }

    /// Returns the data of the algorithm.
    ///
    /// Prefer to use the public variants of `BackupAlgorithm` where possible; this method is
    /// meant to be used for custom algorithms only.
    pub fn auth_data(&self) -> Cow<'_, JsonObject> {
        fn serialize<T: Serialize>(obj: &T) -> JsonObject {
            match serde_json::to_value(obj).expect("backup data serialization to succeed") {
                JsonValue::Object(obj) => obj,
                _ => panic!("all backup data types must serialize to objects"),
            }
        }

        match self {
            Self::MegolmBackupV1Curve25519AesSha2(d) => Cow::Owned(serialize(d)),
            Self::_Custom(c) => Cow::Borrowed(&c.auth_data),
        }
    }
}

impl From<MegolmBackupV1Curve25519AesSha2AuthData> for BackupAlgorithm {
    fn from(value: MegolmBackupV1Curve25519AesSha2AuthData) -> Self {
        Self::MegolmBackupV1Curve25519AesSha2(value)
    }
}

/// The data for the `m.megolm_backup.v1.curve25519-aes-sha2` backup algorithm.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MegolmBackupV1Curve25519AesSha2AuthData {
    /// The curve25519 public key used to encrypt the backups, encoded in
    /// unpadded base64.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = String)))]
    pub public_key: Base64,

    /// Signatures of the auth_data as Signed JSON.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub signatures: CrossSigningOrDeviceSignatures,
}

impl MegolmBackupV1Curve25519AesSha2AuthData {
    /// Construct a new `MegolmBackupV1Curve25519AesSha2AuthData` using the given public key.
    pub fn new(public_key: Base64) -> Self {
        Self {
            public_key,
            signatures: Default::default(),
        }
    }
}

/// The payload for a custom backup algorithm.
#[doc(hidden)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CustomBackupAlgorithm {
    /// The backup algorithm.
    pub algorithm: String,

    /// The data of the algorithm.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub auth_data: JsonObject,
}

/// Information about the backup key.
///
/// To create an instance of this type.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyBackupData {
    /// The index of the first message in the session that the key can decrypt.
    pub first_message_index: u64,

    /// The number of times this key has been forwarded via key-sharing between
    /// devices.
    pub forwarded_count: u64,

    /// Whether the device backing up the key verified the device that the key
    /// is from.
    pub is_verified: bool,

    /// Encrypted data about the session.
    pub session_data: RawJson<EncryptedSessionData>,
}

/// The encrypted algorithm-dependent data for backups.
///
/// To create an instance of this type.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EncryptedSessionData {
    /// Unpadded base64-encoded public half of the ephemeral key.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = String)))]
    pub ephemeral: Base64,

    /// Ciphertext, encrypted using AES-CBC-256 with PKCS#7 padding, encoded in
    /// base64.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = String)))]
    pub ciphertext: Base64,

    /// First 8 bytes of MAC key, encoded in base64.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = String)))]
    pub mac: Base64,
}

// /// `PUT /_matrix/client/*/room_keys/keys/{room_id}`
// ///
// /// Store keys in the backup for a room.
//
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#put_matrixclientv3room_keyskeysroomid

// const METADATA: Metadata = metadata! {
//     method: PUT,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/keys/:room_id",
//         1.0 => "/_matrix/client/r0/room_keys/keys/:room_id",
//         1.1 => "/_matrix/client/v3/room_keys/keys/:room_id",
//     }
// };
/// Response type for the `add_backup_keys_for_room` endpoint.

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Debug)]
pub struct ModifyKeysResBody {
    /// An opaque string representing stored keys in the backup.
    ///
    /// Clients can compare it with the etag value they received in the request
    /// of their last key storage request.
    pub etag: String,

    /// The number of keys stored in the backup.
    pub count: u64,
}

impl ModifyKeysResBody {
    /// Creates an new `Response` with the given etag and count.
    pub fn new(etag: String, count: u64) -> Self {
        Self { etag, count }
    }
}

// /// `PUT /_matrix/client/*/room_keys/keys/{room_id}/{sessionId}`
// ///
// /// Store keys in the backup for a session.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#put_matrixclientv3room_keyskeysroomidsessionid

// const METADATA: Metadata = metadata! {
//     method: PUT,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/keys/:room_id/:session_id",
//         1.0 => "/_matrix/client/r0/room_keys/keys/:room_id/:session_id",
//         1.1 => "/_matrix/client/v3/room_keys/keys/:room_id/:session_id",
//     }
// };

/// Request type for the `add_backup_keys_for_session` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Debug)]
pub struct AddKeysForSessionReqBody(
    /// The key information to store.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub KeyBackupData,
);

// /// `POST /_matrix/client/*/room_keys/version`
// ///
// /// Create a new backup version.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#post_matrixclientv3room_keysversion

// const METADATA: Metadata = metadata! {
//     method: POST,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/version",
//         1.1 => "/_matrix/client/v3/room_keys/version",
//     }
// };

/// Request type for the `create_backup_version` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Debug)]
pub struct CreateVersionReqBody(
    /// The algorithm used for storing backups.
    pub RawJson<BackupAlgorithm>,
);

/// Response type for the `create_backup_version` endpoint.

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Debug)]
pub struct CreateVersionResBody {
    /// The backup version.
    pub version: String,
}
impl CreateVersionResBody {
    /// Creates a new `Response` with the given version.
    pub fn new(version: String) -> Self {
        Self { version }
    }
}

// /// `PUT /_matrix/client/*/room_keys/keys`
// ///
// /// Store keys in the backup.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#put_matrixclientv3room_keyskeys
// const METADATA: Metadata = metadata! {
//     method: PUT,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/keys",
//         1.1 => "/_matrix/client/v3/room_keys/keys",
//     }
// };

/// Request type for the `add_backup_keys` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Debug)]
pub struct AddKeysReqBody {
    /// A map of room IDs to session IDs to key data to store.
    pub rooms: BTreeMap<OwnedRoomId, RoomKeyBackup>,
}

// /// `DELETE /_matrix/client/*/room_keys/keys/{room_id}`
// ///
// /// Delete keys from a backup for a given room.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#delete_matrixclientv3room_keyskeysroomid
// const METADATA: Metadata = metadata! {
//     method: DELETE,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/keys/:room_id",
//         1.0 => "/_matrix/client/r0/room_keys/keys/:room_id",
//         1.1 => "/_matrix/client/v3/room_keys/keys/:room_id",
//     }
// };

/// Request type for the `delete_backup_keys_for_room` endpoint.
#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Deserialize, Debug)]
pub struct KeysForRoomReqArgs {
    /// The backup version from which to delete keys.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    pub version: i64,

    /// The ID of the room to delete keys from.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub room_id: OwnedRoomId,
}

// /// `DELETE /_matrix/client/*/room_keys/keys/{room_id}/{session_id}`
// ///
// /// Delete keys from a backup for a given session.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#delete_matrixclientv3room_keyskeysroomidsessionid

// const METADATA: Metadata = metadata! {
//     method: DELETE,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/keys/:room_id/:session_id",
//         1.0 => "/_matrix/client/r0/room_keys/keys/:room_id/:session_id",
//         1.1 => "/_matrix/client/v3/room_keys/keys/:room_id/:session_id",
//     }
// };

// /// `DELETE /_matrix/client/*/room_keys/keys`
// ///
// /// Delete all keys from a backup.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#delete_matrixclientv3room_keyskeys
// ///
// /// This deletes keys from a backup version, but not the version itself.

// const METADATA: Metadata = metadata! {
//     method: DELETE,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/keys",
//         1.0 => "/_matrix/client/r0/room_keys/keys",
//         1.1 => "/_matrix/client/v3/room_keys/keys",
//     }
// };

// /// Request type for the `delete_backup_keys` endpoint.
// #[derive(ToSchema, Deserialize, Debug)]
// pub struct DeleteKeysReqBody {
//     /// The backup version from which to delete keys.
//     #[salvo(parameter(parameter_in = Query))]
//     pub version: String,
// }

// /// `GET /_matrix/client/*/room_keys/version/{version}`
// ///
// /// Get information about a specific backup.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3room_keysversionversion

// https://github.com/rust-lang/rust/issues/112615

// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/version/:version",
//         1.1 => "/_matrix/client/v3/room_keys/version/:version",
//     }
// };

/// Response type for the `get_backup_info` endpoint.

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Debug)]
pub struct VersionResBody {
    /// The algorithm used for storing backups.
    #[serde(flatten)]
    pub algorithm: BackupAlgorithm,

    /// The number of keys stored in the backup.
    pub count: u64,

    /// An opaque string representing stored keys in the backup.
    ///
    /// Clients can compare it with the etag value they received in the request
    /// of their last key storage request.
    pub etag: String,

    /// The backup version.
    pub version: String,
}
impl VersionResBody {
    /// Creates a new `Response` with the given algorithm, key count, etag and
    /// version.
    pub fn new(algorithm: BackupAlgorithm, count: u64, etag: String, version: String) -> Self {
        Self {
            algorithm,
            count,
            etag,
            version,
        }
    }
}

// #[derive(Deserialize)]
// pub(crate) struct ResponseBodyRepr {
//     pub algorithm: Box<RawJsonValue>,
//     pub auth_data: Box<RawJsonValue>,
//     pub count: u64,
//     pub etag: String,
//     pub version: String,
// }

// #[derive(Serialize)]
// pub(crate) struct RefResponseBodyRepr<'a> {
//     pub algorithm: &'a RawJsonValue,
//     pub auth_data: &'a RawJsonValue,
//     pub count: u64,
//     pub etag: &'a str,
//     pub version: &'a str,
// }

#[derive(Deserialize, Serialize)]
pub(crate) struct AlgorithmWithData {
    pub algorithm: Box<RawJsonValue>,
    pub auth_data: Box<RawJsonValue>,
}

// impl<'de> Deserialize<'de> for ResponseBody {
//     fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
//     where
//         D: Deserializer<'de>,
//     {
//         let ResponseBodyRepr {
//             algorithm,
//             auth_data,
//             count,
//             etag,
//             version,
//         } = ResponseBodyRepr::deserialize(deserializer)?;

//         let algorithm =
// RawJson::from_json(to_raw_json_value(&AlgorithmWithData { algorithm,
// auth_data }).unwrap());

//         Ok(Self {
//             algorithm,
//             count,
//             etag,
//             version,
//         })
//     }
// }

// impl Serialize for ResponseBody {
//     fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
//     where
//         S: serde::Serializer,
//     {
//         let ResponseBody {
//             algorithm,
//             count,
//             etag,
//             version,
//         } = self;
//         let AlgorithmWithData { algorithm, auth_data } =
// algorithm.deserialize_as().map_err(ser::Error::custom)?;

//         let repr = RefResponseBodyRepr {
//             algorithm: &algorithm,
//             auth_data: &auth_data,
//             count: *count,
//             etag,
//             version,
//         };

//         repr.serialize(serializer)
//     }
// }

// /// `GET /_matrix/client/*/room_keys/keys/{room_id}`
// ///
// /// Retrieve sessions from the backup for a given room.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3room_keyskeysroomid

// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/keys/:room_id",
//         1.0 => "/_matrix/client/r0/room_keys/keys/:room_id",
//         1.1 => "/_matrix/client/v3/room_keys/keys/:room_id",
//     }
// };

/// Request type for the `get_backup_keys_for_room` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Debug)]
pub struct AddKeysForRoomReqBody {
    /// A map of session IDs to key data.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub sessions: BTreeMap<String, KeyBackupData>,
}

impl AddKeysForRoomReqBody {
    /// Creates a new `Response` with the given sessions.
    pub fn new(sessions: BTreeMap<String, KeyBackupData>) -> Self {
        Self { sessions }
    }
}

// /// `GET /_matrix/client/*/room_keys/keys/{room_id}/{session_id}`
// ///
// /// Retrieve a key from the backup for a given session.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3room_keyskeysroomidsessionid

// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/keys/:room_id/:session_id",
//         1.0 => "/_matrix/client/r0/room_keys/keys/:room_id/:session_id",
//         1.1 => "/_matrix/client/v3/room_keys/keys/:room_id/:session_id",
//     }
// };

/// Request type for the `get_backup_keys_for_session` endpoint.

#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Deserialize, Debug)]
pub struct KeysForSessionReqArgs {
    /// The backup version to retrieve keys from.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    pub version: i64,

    /// The ID of the room that the requested key is for.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub room_id: OwnedRoomId,

    /// The ID of the megolm session whose key is requested.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub session_id: String,
}

// /// Response type for the `get_backup_keys_for_session` endpoint.
// #[derive(ToSchema, Serialize, Debug)]
// pub struct KeysForSessionResBody (
//     /// Information about the requested backup key.
//     pub RawJson<KeyBackupData>,
// );
// impl KeysForSessionResBody {
//     /// Creates a new `Response` with the given key_data.
//     pub fn new(key_data: RawJson<KeyBackupData>) -> Self {
//         Self (key_data)
//     }
// }

// /// `GET /_matrix/client/*/room_keys/keys`
// ///
// /// Retrieve all keys from a backup version.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3room_keyskeys

// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/keys",
//         1.0 => "/_matrix/client/r0/room_keys/keys",
//         1.1 => "/_matrix/client/v3/room_keys/keys",
//     }
// };

// /// Request type for the `get_backup_keys` endpoint.

// pub struct Requxest {
//     /// The backup version to retrieve keys from.
//     #[salvo(parameter(parameter_in = Query))]
//     pub version: String,
// }

/// Response type for the `get_backup_keys` endpoint.

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Debug)]
pub struct KeysResBody {
    /// A map from room IDs to session IDs to key data.
    pub rooms: BTreeMap<OwnedRoomId, RawJson<RoomKeyBackup>>,
}
impl KeysResBody {
    /// Creates a new `Response` with the given room key backups.
    pub fn new(rooms: BTreeMap<OwnedRoomId, RawJson<RoomKeyBackup>>) -> Self {
        Self { rooms }
    }
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Debug)]
pub struct KeysForRoomResBody {
    /// A map from session IDs to key data for the requested room.
    pub sessions: BTreeMap<String, KeyBackupData>,
}
impl KeysForRoomResBody {
    /// Creates a new `Response` with the given session key backups.
    pub fn new(sessions: BTreeMap<String, KeyBackupData>) -> Self {
        Self { sessions }
    }
}

// /// `PUT /_matrix/client/*/room_keys/version/{version}`
// ///
// /// Update information about an existing backup.
// /// `/v3/` ([spec])
// ///
// /// [spec]: https://spec.matrix.org/latest/client-server-api/#put_matrixclientv3room_keysversionversion

// const METADATA: Metadata = metadata! {
//     method: PUT,
//     rate_limited: true,
//     authentication: AccessToken,
//     history: {
//         unstable => "/_matrix/client/unstable/room_keys/version/:version",
//         1.1 => "/_matrix/client/v3/room_keys/version/:version",
//     }
// };

/// Request type for the `update_backup_version` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Debug)]
pub struct UpdateVersionReqBody(
    /// The algorithm used for storing backups.
    pub BackupAlgorithm,
);

#[cfg(test)]
mod room_backup_response_tests {
    use super::*;

    #[test]
    fn room_backup_response_is_keyed_by_session_not_room_id() {
        let key: KeyBackupData = serde_json::from_value(serde_json::json!({
            "first_message_index": 4, "forwarded_count": 0, "is_verified": true,
            "session_data": {"ciphertext":"ciphertext", "ephemeral":"ephemeral", "mac":"mac"}
        }))
        .unwrap();
        let response = KeysForRoomResBody::new(BTreeMap::from([("session-one".to_owned(), key)]));
        let body = serde_json::to_value(response).unwrap();
        assert_eq!(body["sessions"]["session-one"]["first_message_index"], 4);
        assert!(body["sessions"]["session-one"].get("sessions").is_none());
        assert_eq!(
            serde_json::to_value(KeysForRoomResBody::new(BTreeMap::new())).unwrap(),
            serde_json::json!({"sessions":{}})
        );
    }
}
