use salvo::http::header::AUTHORIZATION;
use salvo::http::headers::authorization::Credentials;

use crate::core::error::{AuthenticateError, ErrorKind};
use crate::core::federation::authentication::XMatrix;
use crate::core::identifiers::*;
use crate::core::room::{AllowRule, JoinRule};
use crate::core::serde::{CanonicalJsonObject, CanonicalJsonValue, JsonValue};
use crate::core::{MatrixError, signatures};
use crate::{AppError, AppResult, config, room, sending};

mod access_check;
pub mod membership;
pub mod peek;
pub use access_check::access_check;

// Errors are parsed before callers (including media downloads) can enforce their
// own body budgets. Keep both buffering and diagnostics bounded here.
const MAX_ERROR_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_ERROR_LOG_BYTES: usize = 2048;

#[tracing::instrument(skip(request))]
pub(crate) async fn send_request(
    destination: &ServerName,
    mut request: reqwest::Request,
) -> AppResult<reqwest::Response> {
    if crate::config::get().enabled_federation().is_none() {
        return Err(AppError::public("Federation is disabled."));
    }

    if destination == config::get().server_name {
        return Err(AppError::public(
            "won't send federation request to ourselves",
        ));
    }

    // Delegation can produce literal destinations, which bypass DNS filtering.
    // Redirects are checked separately by the federation transport policy.
    crate::utils::url_guard::ensure_safe_outbound_url(request.url())?;

    debug!("preparing to send request to {destination}");
    let mut request_map = serde_json::Map::new();

    if let Some(body) = request.body() {
        request_map.insert(
            "content".to_owned(),
            serde_json::from_slice(body.as_bytes().unwrap_or_default())
                .expect("body is valid json, we just created it"),
        );
    };

    request_map.insert("method".to_owned(), request.method().to_string().into());
    request_map.insert(
        "uri".to_owned(),
        format!(
            "{}{}",
            request.url().path(),
            request
                .url()
                .query()
                .map(|q| format!("?{q}"))
                .unwrap_or_default()
        )
        .into(),
    );
    request_map.insert(
        "origin".to_owned(),
        config::get().server_name.as_str().into(),
    );
    request_map.insert("destination".to_owned(), destination.as_str().into());

    let mut request_json =
        serde_json::from_value(request_map.into()).expect("valid JSON is valid BTreeMap");

    signatures::sign_json(
        config::get().server_name.as_str(),
        config::keypair(),
        &mut request_json,
    )
    .expect("our request json is what palpo expects");

    let request_json: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&serde_json::to_vec(&request_json).unwrap()).unwrap();

    let signatures = request_json["signatures"]
        .as_object()
        .unwrap()
        .values()
        .map(|v| {
            v.as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k, v.as_str().unwrap()))
        });

    for signature_server in signatures {
        for s in signature_server {
            request.headers_mut().insert(
                AUTHORIZATION,
                XMatrix::parse(format!(
                    "X-Matrix origin=\"{}\",destination=\"{}\",key=\"{}\",sig=\"{}\"",
                    config::get().server_name,
                    destination,
                    s.0,
                    s.1
                ))
                .expect("When signs JSON, it produces a valid base64 signature. All other types are valid ServerNames or OwnedKeyId")
                .encode(),
            );
        }
    }

    let url = request.url().clone();

    debug!("sending request to {destination} at {url}");
    let response = sending::execute_federation_request(destination, request).await;

    match response {
        Ok(response) => {
            let status = response.status();
            if status == 200 {
                Ok(response)
            } else {
                Err(error_response(destination, &url, response).await.into())
            }
        }
        Err(e) => {
            warn!(
                "could not send request to {} at {}: {}",
                destination, url, e
            );
            Err(e.into())
        }
    }
}

async fn error_response(
    destination: &ServerName,
    url: &url::Url,
    response: reqwest::Response,
) -> MatrixError {
    let status = response.status();
    let authenticate = response
        .headers()
        .get("WWW-Authenticate")
        .and_then(|header| header.to_str().ok())
        .and_then(AuthenticateError::from_str);
    let body = crate::utils::read_response_limited(response, MAX_ERROR_RESPONSE_BYTES).await;
    let mut extra = match body {
        Ok(body) => {
            let text = String::from_utf8_lossy(&body);
            let prefix = &text[..text.floor_char_boundary(MAX_ERROR_LOG_BYTES.min(text.len()))];
            warn!(%destination, %url, %status, body = %prefix, truncated = (prefix.len() < text.len()), "federation error response");
            serde_json::from_slice::<serde_json::Map<String, JsonValue>>(&body).unwrap_or_default()
        }
        Err(error) => {
            warn!(%destination, %url, %status, %error, "federation error body rejected");
            serde_json::Map::new()
        }
    };
    let message = extra
        .remove("error")
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "Could not read a bounded remote error response".to_owned());
    MatrixError {
        status_code: Some(status),
        authenticate,
        kind: serde_json::from_value(JsonValue::Object(extra)).unwrap_or(ErrorKind::Unknown),
        body: message.into(),
    }
}

#[cfg(test)]
#[path = "federation/error_response_tests.rs"]
mod error_response_tests;

/// Checks whether the given user can join the given room via a restricted join.
pub(crate) async fn user_can_perform_restricted_join(
    user_id: &UserId,
    room_id: &RoomId,
    room_version_id: &RoomVersionId,
    join_rule: Option<&JoinRule>,
) -> AppResult<bool> {
    use RoomVersionId::*;

    // restricted rooms are not supported on <=v7
    if matches!(room_version_id, V1 | V2 | V3 | V4 | V5 | V6 | V7) {
        return Ok(false);
    }

    if room::user::is_joined(user_id, room_id).await? {
        // joining user is already joined, there is nothing we need to do
        return Ok(true);
    }

    if room::user::is_invited(user_id, room_id).await? {
        return Ok(true);
    }

    let join_rule = match join_rule {
        Some(rule) => rule.to_owned(),
        None => {
            // If no join rule is provided, we need to fetch it from the room state
            let Ok(join_rule) = room::get_join_rule(room_id).await else {
                return Ok(false);
            };
            join_rule
        }
    };

    let (JoinRule::Restricted(r) | JoinRule::KnockRestricted(r)) = join_rule else {
        return Ok(false);
    };

    if r.allow.is_empty() {
        tracing::info!("`{room_id}` is restricted but the allow key is empty");
        return Err(
            MatrixError::forbidden("restricted room has no valid allow rules", None).into(),
        );
    }

    let mut authorized = false;
    let mut unknown_room = false;
    for m in r.allow.iter().filter_map(|rule| {
        if let AllowRule::RoomMembership(membership) = rule {
            Some(membership)
        } else {
            None
        }
    }) {
        if !room::is_server_joined(&config::get().server_name, &m.room_id).await? {
            unknown_room = true;
        } else if room::user::is_joined(user_id, &m.room_id).await? {
            authorized = true;
            break;
        }
    }
    if authorized {
        Ok(true)
    } else if unknown_room {
        Err(MatrixError::unable_to_authorize_join(
            "joining user is not known to be in any required room",
        )
        .into())
    } else {
        Err(MatrixError::forbidden("joining user is not in any required room", None).into())
    }
}

pub(crate) fn maybe_strip_event_id(
    pdu_json: &mut CanonicalJsonObject,
    room_version_id: &RoomVersionId,
) -> bool {
    match room_version_id {
        RoomVersionId::V1 | RoomVersionId::V2 => false,
        _ => {
            pdu_json.remove("event_id");
            true
        }
    }
}

/// Merge signatures added by a federation membership endpoint into our original PDU.
///
/// The caller must first verify that the returned PDU has the expected event ID, valid
/// sender signatures, and a valid content hash. Signatures are excluded from both the
/// content and reference hashes, so supplementary signatures can then be copied without
/// changing the event. Existing signatures always win: a resident server must never be
/// able to replace the signature made by the event's origin.
pub(crate) fn merge_supplementary_signatures(
    target: &mut CanonicalJsonObject,
    returned: &CanonicalJsonObject,
) -> AppResult<()> {
    let returned_signatures = returned
        .get("signatures")
        .and_then(CanonicalJsonValue::as_object)
        .ok_or_else(|| MatrixError::invalid_param("server returned invalid signatures"))?;
    let target_signatures = target
        .get_mut("signatures")
        .and_then(CanonicalJsonValue::as_object_mut)
        .ok_or_else(|| MatrixError::invalid_param("local event has invalid signatures"))?;

    for (server, returned_set) in returned_signatures {
        let returned_set = returned_set.as_object().ok_or_else(|| {
            MatrixError::invalid_param("server returned an invalid signature set")
        })?;
        let target_set = target_signatures
            .entry(server.clone())
            .or_insert_with(|| CanonicalJsonValue::Object(Default::default()))
            .as_object_mut()
            .ok_or_else(|| {
                MatrixError::invalid_param("local event has an invalid signature set")
            })?;
        for (key_id, signature) in returned_set {
            target_set
                .entry(key_id.clone())
                .or_insert_with(|| signature.clone());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::merge_supplementary_signatures;
    use crate::core::serde::CanonicalJsonObject;

    #[test]
    fn supplementary_signatures_never_replace_origin_signatures() {
        let mut target: CanonicalJsonObject = serde_json::from_value(json!({
            "signatures": { "origin.example": { "ed25519:one": "original" } }
        }))
        .unwrap();
        let returned: CanonicalJsonObject = serde_json::from_value(json!({
            "signatures": {
                "origin.example": { "ed25519:one": "replacement" },
                "policy.example": { "ed25519:policy_server": "policy" }
            }
        }))
        .unwrap();

        merge_supplementary_signatures(&mut target, &returned).unwrap();

        let signatures = target["signatures"].as_object().unwrap();
        let origin = signatures["origin.example"].as_object().unwrap();
        let policy = signatures["policy.example"].as_object().unwrap();
        assert_eq!(origin["ed25519:one"].as_str(), Some("original"));
        assert_eq!(policy["ed25519:policy_server"].as_str(), Some("policy"));
    }
}
