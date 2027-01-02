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
    let redacted = crate::core::serde::canonical_json::redact(
        event.clone(),
        &version_rules.redaction,
        None,
    )
    .map_err(|e| AppError::public(format!("failed to redact event for verification: {e}")))?;
    signatures::verify_json(&keys, &redacted).map_err(Into::into)
}
