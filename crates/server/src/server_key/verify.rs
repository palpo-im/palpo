use serde_json::value::RawValue as RawJsonValue;

use super::{get_event_keys, get_event_keys_for_server};
use crate::core::identifiers::*;
use crate::core::serde::canonical_json::{CanonicalJsonObject, CanonicalJsonValue};
use crate::core::signatures::{self, Verified};
use crate::event::gen_event_id_canonical_json;
use crate::{AppError, AppResult};

pub async fn validate_and_add_event_id(
    pdu: &RawJsonValue,
    room_version: &RoomVersionId,
) -> AppResult<(OwnedEventId, CanonicalJsonObject)> {
    let (event_id, mut value) = gen_event_id_canonical_json(pdu, room_version)?;
    if let Err(e) = verify_event(&value, room_version).await {
        return Err(AppError::public(format!(
            "Event {event_id} failed verification: {e:?}"
        )));
    }

    value.insert(
        "event_id".into(),
        CanonicalJsonValue::String(event_id.as_str().into()),
    );

    Ok((event_id, value))
}

pub async fn validate_and_add_event_id_no_fetch(
    pdu: &RawJsonValue,
    room_version: &RoomVersionId,
) -> AppResult<(OwnedEventId, CanonicalJsonObject)> {
    let (event_id, mut value) = gen_event_id_canonical_json(pdu, room_version)?;

    if let Err(e) = verify_event(&value, room_version).await {
        return Err(AppError::public(format!(
            "Event {event_id} failed verification: {e:?}"
        )));
    }

    value.insert(
        "event_id".into(),
        CanonicalJsonValue::String(event_id.as_str().into()),
    );

    Ok((event_id, value))
}

pub async fn verify_event(
    event: &CanonicalJsonObject,
    room_version: &RoomVersionId,
) -> AppResult<Verified> {
    let version_rules = crate::room::get_version_rules(room_version)?;
    let keys = get_event_keys(event, &version_rules).await?;
    signatures::verify_event(&keys, event, &version_rules).map_err(Into::into)
}

pub async fn verify_json(
    event: &CanonicalJsonObject,
    room_version: &RoomVersionId,
) -> AppResult<()> {
    let version_rules = crate::room::get_version_rules(room_version)?;
    let keys = get_event_keys(event, &version_rules).await?;
    signatures::verify_json(&keys, event).map_err(Into::into)
}

pub async fn verify_event_for_server(
    event: &CanonicalJsonObject,
    room_version: &RoomVersionId,
    server: &ServerName,
) -> AppResult<()> {
    let version_rules = crate::room::get_version_rules(room_version)?;
    let keys = get_event_keys_for_server(event, server, &version_rules).await?;
    let mut redacted = crate::core::serde::canonical_json::redact(
        event.clone(),
        &version_rules.redaction,
        None,
    )
    .map_err(|e| AppError::public(format!("failed to redact event for verification: {e}")))?;
    retain_only_server_signatures(&mut redacted, server)?;
    signatures::verify_json(&keys, &redacted).map_err(Into::into)
}

fn retain_only_server_signatures(
    event: &mut CanonicalJsonObject,
    server: &ServerName,
) -> AppResult<()> {
    let Some(server_sigs) = event
        .get("signatures")
        .and_then(|v| v.as_object())
        .and_then(|sigs| sigs.get(server.as_str()))
        .cloned()
    else {
        return Err(AppError::public(format!(
            "event has no signatures for server {server}"
        )));
    };
    let mut scoped = CanonicalJsonObject::new();
    scoped.insert(server.as_str().to_owned(), server_sigs);
    event.insert("signatures".into(), CanonicalJsonValue::Object(scoped));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::core::serde::Base64;
    use crate::core::signatures::{Ed25519KeyPair, PublicKeyMap, sign_json};

    #[test]
    fn countersigned_invite_verification_checks_only_target_server() {
        let hs1_key =
            Ed25519KeyPair::from_der(&Ed25519KeyPair::generate().unwrap(), "1".into()).unwrap();
        let hs2_key =
            Ed25519KeyPair::from_der(&Ed25519KeyPair::generate().unwrap(), "2".into()).unwrap();

        let mut invite: CanonicalJsonObject = serde_json::from_value(serde_json::json!({
            "content": {"membership": "invite"},
            "depth": 2,
            "origin_server_ts": 1000,
            "room_id": "!room:hs1.example",
            "sender": "@alice:hs1.example",
            "state_key": "@bob:hs2.example",
            "type": "m.room.member",
        }))
        .unwrap();
        sign_json("hs1.example", &hs1_key, &mut invite).unwrap();
        sign_json("hs2.example", &hs2_key, &mut invite).unwrap();

        // Key map contains ONLY hs2.example's public key, mirroring get_event_keys_for_server.
        let mut hs2_keys = BTreeMap::new();
        hs2_keys.insert(
            "ed25519:2".to_owned(),
            Base64::new(hs2_key.public_key().to_vec()),
        );
        let mut key_map = PublicKeyMap::new();
        key_map.insert("hs2.example".to_owned(), hs2_keys);

        // Unscoped verify_json fails because hs1.example has no entry in key_map.
        assert!(signatures::verify_json(&key_map, &invite).is_err());

        let hs2 = ServerName::parse("hs2.example").unwrap();
        let mut scoped = invite.clone();
        retain_only_server_signatures(&mut scoped, &hs2).unwrap();
        signatures::verify_json(&key_map, &scoped).unwrap();

        // Missing countersignature for another server is rejected.
        let hs3 = ServerName::parse("hs3.example").unwrap();
        assert!(retain_only_server_signatures(&mut invite.clone(), &hs3).is_err());
    }
}
