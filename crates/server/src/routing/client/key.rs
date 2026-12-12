mod device_signing;
mod signature;

use std::collections::HashSet;

use salvo::extract::*;
use salvo::prelude::*;

use crate::core::DeviceKeyAlgorithm;
use crate::core::client::key::{
    ClaimKeysReqBody, ClaimKeysResBody, KeyChangesReqArgs, KeyChangesResBody, KeysReqBody,
    KeysResBody, UploadKeysReqBody, UploadKeysResBody,
};
use crate::core::encryption::DeviceKeys;
use crate::core::identifiers::{DeviceId, DeviceKeyId, UserId};
use crate::core::serde::{Base64, CanonicalJsonObject, JsonValue};
use crate::core::signatures::{self, PublicKeyMap, PublicKeySet};
use crate::event::BatchToken;
use crate::user::key;
use crate::{AuthArgs, CjsonResult, DepotExt, JsonResult, cjson_ok, data, hoops, json_ok};

pub fn authed_router() -> Router {
    Router::with_path("keys")
        .hoop(hoops::limit_rate)
        .push(Router::with_path("claim").post(claim_keys))
        .push(Router::with_path("query").post(query_keys))
        .push(Router::with_path("upload").post(upload_keys))
        .push(Router::with_path("changes").get(get_key_changes))
        .push(Router::with_path("signatures/upload").post(signature::upload))
        .push(Router::with_path("device_signing/upload").post(device_signing::upload))
}

/// #POST /_matrix/client/r0/keys/claim
/// Claims one-time keys
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn claim_keys(
    _aa: AuthArgs,
    body: JsonBody<ClaimKeysReqBody>,
) -> CjsonResult<ClaimKeysResBody> {
    cjson_ok(key::claim_one_time_keys(&body.one_time_keys).await?)
}

/// #POST /_matrix/client/r0/keys/query
/// Get end-to-end encryption keys for the given users.
///
/// - Always fetches users from other servers over federation
/// - Gets master keys, self-signing keys, user signing keys and device keys.
/// - The master and self-signing keys contain signatures that the user is allowed to see
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn query_keys(
    _aa: AuthArgs,
    body: JsonBody<KeysReqBody>,
    depot: &mut Depot,
) -> CjsonResult<KeysResBody> {
    let authed = depot.authed_info()?;
    cjson_ok(
        key::query_keys(
            Some(authed.user_id()),
            &body.device_keys,
            |u| u == authed.user_id(),
            false,
        )
        .await?,
    )
}

/// #POST /_matrix/client/r0/keys/upload
/// Publish end-to-end encryption keys for the sender device.
///
/// - Adds one time keys
/// - Validates ownership and signatures of uploaded device keys before mutating state
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn upload_keys(
    _aa: AuthArgs,
    body: JsonBody<UploadKeysReqBody>,
    req: &mut Request,
    depot: &mut Depot,
) -> JsonResult<UploadKeysResBody> {
    let authed = depot.authed_info()?;
    let user_id = authed.user_id();
    let device_id = authed.require_device_id()?;
    let raw_body: Option<JsonValue> = req
        .payload()
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice(bytes).ok());

    let mut fallback_algorithms = HashSet::new();
    for key_id in body.fallback_keys.keys() {
        if !fallback_algorithms.insert(key_id.algorithm().to_string()) {
            return Err(crate::MatrixError::invalid_param(
                "Only one fallback key per algorithm may be uploaded.",
            )
            .into());
        }
    }

    let raw_device_keys = if let Some(device_keys) = &body.device_keys {
        let mut raw =
            match raw_body.and_then(|mut body| body.as_object_mut()?.remove("device_keys")) {
                Some(raw) => raw,
                None => serde_json::to_value(device_keys)?,
            };
        validate_uploaded_device_keys(user_id, device_id, device_keys, &mut raw).await?;
        Some(raw)
    } else {
        None
    };

    for (key_id, one_time_key) in &body.one_time_keys {
        crate::user::add_one_time_key(user_id, device_id, key_id, one_time_key).await?;
    }

    if let Some(device_keys) = &body.device_keys {
        data::user::key::add_device_keys_with_raw(
            user_id,
            device_id,
            device_keys,
            raw_device_keys.as_ref(),
        )
        .await?;
        key::mark_device_key_update(user_id, device_id).await?;
        key::send_device_key_update(user_id, device_id).await?;
    }

    for (key_id, fallback_key) in &body.fallback_keys {
        crate::user::add_fallback_key(user_id, device_id, key_id, fallback_key).await?;
    }

    json_ok(UploadKeysResBody {
        one_time_key_counts: data::user::count_one_time_keys(user_id, device_id).await?,
    })
}

async fn validate_uploaded_device_keys(
    user_id: &UserId,
    device_id: &DeviceId,
    device_keys: &DeviceKeys,
    raw_value: &mut JsonValue,
) -> crate::AppResult<()> {
    if device_keys.user_id != user_id {
        return Err(crate::MatrixError::invalid_param(
            "Device keys user_id does not match the authenticated user.",
        )
        .into());
    }
    if device_keys.device_id != device_id {
        return Err(crate::MatrixError::invalid_param(
            "Device keys device_id does not match the authenticated device.",
        )
        .into());
    }

    for (key_id, public_key) in &device_keys.keys {
        if key_id.key_name() != device_id {
            return Err(crate::MatrixError::invalid_param(
                "Device key ID does not match the authenticated device.",
            )
            .into());
        }
        let _: Base64 = Base64::parse(public_key).map_err(|_| {
            crate::MatrixError::invalid_param("Device key contained an invalid public key.")
        })?;
    }

    if device_keys.keys.is_empty() && device_keys.signatures.is_empty() {
        return Ok(());
    }

    if device_keys
        .signatures
        .keys()
        .any(|signer| signer != user_id)
    {
        return Err(crate::MatrixError::invalid_param(
            "Device keys may only contain signatures from the authenticated user.",
        )
        .into());
    }

    let ed25519_key_id = DeviceKeyId::from_parts(DeviceKeyAlgorithm::Ed25519, device_id);
    let ed25519_pub_key = device_keys.keys.get(&ed25519_key_id).ok_or_else(|| {
        crate::MatrixError::invalid_param("Device keys must include an ed25519 identity key.")
    })?;
    let user_sigs = device_keys.signatures.get(user_id).ok_or_else(|| {
        crate::MatrixError::invalid_param("Device keys must be signed by the authenticated user.")
    })?;
    if !user_sigs.contains_key(&ed25519_key_id) {
        return Err(crate::MatrixError::invalid_param(
            "Device keys must include an ed25519 self-signature.",
        )
        .into());
    }

    verify_single_device_key_signature(raw_value, user_id, &ed25519_key_id, ed25519_pub_key)?;

    if user_sigs.len() > 1 {
        let extra_key_ids: Vec<String> = user_sigs
            .keys()
            .filter(|key_id| *key_id != &ed25519_key_id)
            .map(ToString::to_string)
            .collect();
        let known_signing_pubs = signature::signing_public_keys(user_id, &extra_key_ids).await?;
        let mut lacks_cross_signing_keys = None;

        for sig_key_id in user_sigs.keys() {
            if sig_key_id == &ed25519_key_id {
                continue;
            }
            if sig_key_id.algorithm() == DeviceKeyAlgorithm::Ed25519
                && let Some(dev_pub) = device_keys.keys.get(sig_key_id)
            {
                verify_single_device_key_signature(raw_value, user_id, sig_key_id, dev_pub)?;
            } else if let Some(known_pub) = known_signing_pubs.get(sig_key_id.as_str()) {
                verify_single_device_key_signature(
                    raw_value,
                    user_id,
                    sig_key_id,
                    known_pub.encode().as_str(),
                )?;
            } else if sig_key_id.algorithm() == DeviceKeyAlgorithm::Ed25519
                && is_ed25519_public_key_b64(sig_key_id.key_name().as_str())
                && user_lacks_cross_signing_keys(user_id, &mut lacks_cross_signing_keys).await?
            {
                // During initial cross-signing bootstrap (before any cross-signing keys exist for
                // the user), `matrix-sdk` signs `device_keys` with its newly generated
                // `ed25519:<base64_public_key>` self-signing key and sends `/keys/upload` ahead of
                // `/keys/device_signing/upload`. Check the signature for compatibility, then
                // discard it. The client publishes it via /keys/signatures/upload after
                // the self-signing key is registered.
                verify_single_device_key_signature(
                    raw_value,
                    user_id,
                    sig_key_id,
                    sig_key_id.key_name().as_str(),
                )?;
                raw_value
                    .get_mut("signatures")
                    .and_then(|sigs| sigs.get_mut(user_id.as_str()))
                    .and_then(JsonValue::as_object_mut)
                    .ok_or_else(|| {
                        crate::MatrixError::invalid_param("Missing device key signatures.")
                    })?
                    .remove(sig_key_id.as_str());
            } else {
                return Err(crate::MatrixError::invalid_param(
                    "Unknown signing key in uploaded device keys.",
                )
                .into());
            }
        }
    }

    Ok(())
}

fn is_ed25519_public_key_b64(key_name: &str) -> bool {
    Base64::parse(key_name).is_ok_and(|decoded: Base64| decoded.as_bytes().len() == 32)
}

async fn user_lacks_cross_signing_keys(
    user_id: &UserId,
    cached: &mut Option<bool>,
) -> crate::AppResult<bool> {
    if let Some(allowed) = *cached {
        return Ok(allowed);
    }
    let allowed = crate::user::get_master_key(user_id).await?.is_none()
        && crate::user::get_self_signing_key(user_id).await?.is_none()
        && crate::user::get_user_signing_key(user_id).await?.is_none();
    *cached = Some(allowed);
    Ok(allowed)
}

fn verify_single_device_key_signature(
    raw_value: &JsonValue,
    user_id: &UserId,
    key_id: &DeviceKeyId,
    public_key: &str,
) -> crate::AppResult<()> {
    let mut value = raw_value.clone();
    let object = value
        .as_object_mut()
        .ok_or_else(|| crate::MatrixError::invalid_param("Invalid device keys object."))?;
    let sig_value = object
        .get("signatures")
        .and_then(JsonValue::as_object)
        .and_then(|sigs| sigs.get(user_id.as_str()))
        .and_then(JsonValue::as_object)
        .and_then(|user_sigs| user_sigs.get(key_id.as_str()))
        .cloned()
        .ok_or_else(|| crate::MatrixError::invalid_param("Missing device key signature."))?;

    let mut single_user_sigs = serde_json::Map::new();
    single_user_sigs.insert(key_id.to_string(), sig_value);
    let mut signatures = serde_json::Map::new();
    signatures.insert(user_id.to_string(), JsonValue::Object(single_user_sigs));
    object.insert("signatures".to_owned(), JsonValue::Object(signatures));

    let canonical: CanonicalJsonObject = serde_json::from_value(value).map_err(|_| {
        crate::MatrixError::invalid_param("Invalid canonical JSON in uploaded device keys.")
    })?;

    let mut public_keys = PublicKeySet::new();
    public_keys.insert(
        key_id.to_string(),
        Base64::parse(public_key).map_err(|_| {
            crate::MatrixError::invalid_param("Invalid public key in uploaded device keys.")
        })?,
    );
    let mut public_key_map = PublicKeyMap::new();
    public_key_map.insert(user_id.to_string(), public_keys);
    signatures::verify_json(&public_key_map, &canonical).map_err(|_| {
        crate::MatrixError::invalid_param("Invalid signature on uploaded device keys.")
    })?;
    Ok(())
}

/// #GET /_matrix/client/v3/keys/changes
/// Gets a list of users who have updated their device identity keys since the previous sync token.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn get_key_changes(
    _aa: AuthArgs,
    args: KeyChangesReqArgs,
    depot: &mut Depot,
) -> JsonResult<KeyChangesResBody> {
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();

    let from_tk: BatchToken = args.from.parse()?;
    let to_tk: BatchToken = args.to.parse()?;
    if matches!(
        from_tk,
        BatchToken::PublicationPage { .. } | BatchToken::Historic { .. }
    ) || matches!(
        to_tk,
        BatchToken::PublicationPage { .. } | BatchToken::Historic { .. }
    ) {
        return Err(crate::MatrixError::invalid_param(
            "message page cursor is not a sync position",
        )
        .into());
    }
    let lists = crate::user::device_lists::changes(
        sender_id,
        from_tk.stream_ordering(),
        to_tk.stream_ordering(),
    )
    .await?;
    json_ok(KeyChangesResBody {
        changed: lists.changed,
        left: lists.left,
    })
}

#[cfg(test)]
mod fallback_tests {
    use salvo::test::{ResponseExt, TestClient};
    use serde_json::{Value, json};

    use super::*;

    async fn post(service: &Service, path: &str, body: Value) -> (Option<StatusCode>, Value) {
        let mut response = TestClient::post(format!("http://localhost/keys/{path}"))
            .add_header("authorization", "Bearer fallback-upload", true)
            .json(&body)
            .send(service)
            .await;
        (response.status_code, response.take_json().await.unwrap())
    }

    #[test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    fn database_normal_fallback_upload_claim_and_sync_lifecycle() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(normal_fallback_upload_claim_and_sync_lifecycle());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    async fn normal_fallback_upload_claim_and_sync_lifecycle() {
        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(json!({
                "server_name":"fallback.example", "db":{"url":"unused-test-config"}
            }))
            .unwrap()
        });
        let user =
            crate::core::UserId::parse(format!("@fallbackupload:{}", crate::config::server_name()))
                .unwrap();
        crate::data::user::create_user(&crate::data::user::NewDbUser {
            id: user.clone(),
            ty: None,
            is_admin: false,
            is_guest: false,
            is_local: true,
            localpart: user.localpart().into(),
            server_name: user.server_name().to_owned(),
            appservice_id: None,
            created_at: crate::core::UnixMillis::now(),
        })
        .await
        .unwrap();
        let device: crate::core::OwnedDeviceId = "FALLBACK_UPLOAD".into();
        crate::data::user::device::create_device(&user, &device, "fallback-upload", None, None)
            .await
            .unwrap();
        let service = Service::new(
            Router::new()
                .hoop(crate::hoops::auth_by_access_token)
                .push(authed_router())
                .push(
                    Router::with_path("sync").get(crate::routing::client::sync_v3::sync_events_v3),
                ),
        );
        let upload = json!({"fallback_keys":{"signed_curve25519:first":{"key":"ZmFsbGJhY2s","fallback":true,"signatures":{}}},
            "one_time_keys":{"signed_curve25519:once":"b25jZQ"}});
        assert_eq!(
            post(&service, "upload", upload.clone()).await.0,
            Some(StatusCode::OK)
        );
        let args = serde_json::from_value(json!({})).unwrap();
        let sync = crate::sync_v3::sync_events(&user, &device, &args)
            .await
            .unwrap();
        assert_eq!(
            sync.device_unused_fallback_key_types,
            Some(vec![crate::core::DeviceKeyAlgorithm::SignedCurve25519])
        );
        assert_eq!(
            sync.device_one_time_keys_count
                .get(&crate::core::DeviceKeyAlgorithm::SignedCurve25519),
            Some(&1)
        );
        // Force the idle fast path under both MSC4494 configurations. The
        // response must preserve this cursor while still reporting key state.
        let idle_since = format!("p{}", data::curr_sn().await.unwrap() + 100);
        let idle_args = serde_json::from_value(json!({"since":idle_since})).unwrap();
        let mut response = TestClient::get(format!(
            "http://localhost/sync?since={idle_since}&timeout=0"
        ))
        .add_header("authorization", "Bearer fallback-upload", true)
        .send(&service)
        .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        let body: Value = response.take_json().await.unwrap();
        assert_eq!(body["next_batch"], idle_since);
        assert_eq!(body["device_one_time_keys_count"]["signed_curve25519"], 1);

        let stream_before_claim = data::curr_sn().await.unwrap();
        let claim = json!({"one_time_keys":{user.as_str():{device.as_str():"signed_curve25519"}}});
        let (status, keys) = post(&service, "claim", claim.clone()).await;
        assert_eq!(status, Some(StatusCode::OK), "{keys}");
        assert!(
            keys["one_time_keys"][user.as_str()][device.as_str()]
                .get("signed_curve25519:once")
                .is_some()
        );
        for _ in 0..2 {
            let (status, keys) = post(&service, "claim", claim.clone()).await;
            assert_eq!(status, Some(StatusCode::OK), "{keys}");
            assert!(
                keys["one_time_keys"][user.as_str()][device.as_str()]
                    .get("signed_curve25519:first")
                    .is_some()
            );
        }
        assert_eq!(data::curr_sn().await.unwrap(), stream_before_claim);
        let idle_sync = crate::sync_v3::sync_events(&user, &device, &idle_args)
            .await
            .unwrap();
        assert!(
            idle_sync.device_one_time_keys_count.is_empty(),
            "claimed one-time keys must disappear from idle sync counts"
        );
        assert_eq!(
            idle_sync.device_unused_fallback_key_types,
            Some(vec![]),
            "a claimed fallback key must be reported on an idle incremental sync"
        );
        let sync = crate::sync_v3::sync_events(&user, &device, &args)
            .await
            .unwrap();
        assert_eq!(sync.device_unused_fallback_key_types, Some(vec![]));
        let retry = json!({"fallback_keys":upload["fallback_keys"]});
        assert_eq!(
            post(&service, "upload", retry).await.0,
            Some(StatusCode::OK)
        );
        assert!(
            data::user::key::unused_fallback_key_types(&user, &device)
                .await
                .unwrap()
                .is_empty()
        );
        let changed_material = json!({"fallback_keys":{"signed_curve25519:first":{"key":"ZGlmZmVyZW50","fallback":true,"signatures":{}}}});
        let (status, rejected) = post(&service, "upload", changed_material).await;
        assert_eq!(status, Some(StatusCode::BAD_REQUEST), "{rejected}");
        let (_, retained) = post(&service, "claim", claim.clone()).await;
        assert_eq!(
            retained["one_time_keys"][user.as_str()][device.as_str()]["signed_curve25519:first"]["key"],
            "ZmFsbGJhY2s"
        );
        assert!(
            data::user::key::unused_fallback_key_types(&user, &device)
                .await
                .unwrap()
                .is_empty()
        );
        let replacement = json!({"fallback_keys":{"signed_curve25519:second":{"key":"bmV3","fallback":true,"signatures":{}}}});
        let (first, second) = tokio::join!(
            post(&service, "upload", replacement.clone()),
            post(&service, "upload", replacement)
        );
        assert_eq!(first.0, Some(StatusCode::OK), "{:?}", first.1);
        assert_eq!(second.0, Some(StatusCode::OK), "{:?}", second.1);
        assert_eq!(
            data::user::key::unused_fallback_key_types(&user, &device)
                .await
                .unwrap(),
            vec![crate::core::DeviceKeyAlgorithm::SignedCurve25519]
        );
        let (_, keys) = post(&service, "claim", claim).await;
        assert!(
            keys["one_time_keys"][user.as_str()][device.as_str()]
                .get("signed_curve25519:second")
                .is_some()
        );
        let invalid =
            json!({"fallback_keys":{"signed_curve25519:a":"YQ", "signed_curve25519:b":"Yg"}});
        let (status, _) = post(&service, "upload", invalid).await;
        assert_eq!(status, Some(StatusCode::BAD_REQUEST));
        // Uploading keys need not publish a room event: reusing the same idle
        // cursor must report newly available keys, scoped to this device.
        assert_eq!(
            post(
                &service,
                "upload",
                json!({
                    "one_time_keys":{"signed_curve25519:replenished":"bmV3"}
                })
            )
            .await
            .0,
            Some(StatusCode::OK)
        );
        let replenished = crate::sync_v3::sync_events(&user, &device, &idle_args)
            .await
            .unwrap();
        assert_eq!(
            replenished
                .device_one_time_keys_count
                .get(&crate::core::DeviceKeyAlgorithm::SignedCurve25519),
            Some(&1)
        );
        let other: crate::core::OwnedDeviceId = "OTHER_DEVICE".into();
        crate::data::user::device::create_device(&user, &other, "other-upload", None, None)
            .await
            .unwrap();
        let other_sync = crate::sync_v3::sync_events(&user, &other, &idle_args)
            .await
            .unwrap();
        assert!(other_sync.device_one_time_keys_count.is_empty());
        // Storage failure must not look like a successful zero-key response.
        use horme::RunQueryDsl;
        diesel::sql_query("ALTER TABLE e2e_one_time_keys RENAME TO review_unavailable_otks")
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        let failed_idle = crate::sync_v3::sync_events(&user, &device, &idle_args).await;
        let failed_full = crate::sync_v3::sync_events(&user, &device, &args).await;
        diesel::sql_query("ALTER TABLE review_unavailable_otks RENAME TO e2e_one_time_keys")
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        assert!(failed_idle.is_err());
        assert!(failed_full.is_err());
        assert!(
            crate::sync_v3::sync_events(&user, &device, &idle_args)
                .await
                .is_ok()
        );
    }
}

#[cfg(test)]
mod pre_bootstrap_sig_unit_tests {
    use serde_json::json;

    use super::*;
    use crate::core::signatures::{Ed25519KeyPair, sign_json};

    fn self_describing_pair() -> (Ed25519KeyPair, String) {
        let der = Ed25519KeyPair::generate().unwrap();
        let probe = Ed25519KeyPair::from_der(&der, "probe".to_owned()).unwrap();
        let pub_b64 =
            Base64::<crate::core::serde::base64::Standard, _>::new(probe.public_key()).encode();
        let pair = Ed25519KeyPair::from_der(&der, pub_b64.clone()).unwrap();
        (pair, pub_b64)
    }

    #[test]
    fn self_describing_ed25519_signature_verifies_and_rejects_forgery() {
        let user = UserId::parse("@alice:example.org").unwrap();
        let dev_der = Ed25519KeyPair::generate().unwrap();
        let dev_pair = Ed25519KeyPair::from_der(&dev_der, "DEV1".to_owned()).unwrap();
        let dev_pub =
            Base64::<crate::core::serde::base64::Standard, _>::new(dev_pair.public_key()).encode();
        let (ssk_pair, ssk_pub) = self_describing_pair();
        let (other_pair, _) = self_describing_pair();

        assert!(is_ed25519_public_key_b64(&ssk_pub));
        assert!(!is_ed25519_public_key_b64("DEV1"));
        assert!(!is_ed25519_public_key_b64("not-valid-base64!!!"));

        let mut canonical: CanonicalJsonObject = serde_json::from_value(json!({
            "user_id": user,
            "device_id": "DEV1",
            "algorithms": ["m.olm.v1.curve25519-aes-sha2", "m.megolm.v1.aes-sha2"],
            "keys": {
                "ed25519:DEV1": dev_pub,
            }
        }))
        .unwrap();
        sign_json(user.as_str(), &dev_pair, &mut canonical).unwrap();
        sign_json(user.as_str(), &ssk_pair, &mut canonical).unwrap();
        let raw = serde_json::to_value(&canonical).unwrap();

        let ssk_id_str = format!("ed25519:{ssk_pub}");
        let ssk_key_id = DeviceKeyId::parse(&ssk_id_str).expect("valid cross-signing key id");
        verify_single_device_key_signature(
            &raw,
            &user,
            &ssk_key_id,
            ssk_key_id.key_name().as_str(),
        )
        .expect("valid pre-bootstrap self-signing signature should verify");

        // Replace signature bytes with a signature produced by a different key under the claimed
        // ID.
        let mut forged_canonical = canonical;
        sign_json(user.as_str(), &other_pair, &mut forged_canonical).unwrap();
        let mut forged_raw = serde_json::to_value(&forged_canonical).unwrap();
        let wrong_sig = forged_raw["signatures"][user.as_str()]
            [format!("ed25519:{}", other_pair.version())]
        .clone();
        forged_raw["signatures"][user.as_str()][ssk_key_id.as_str()] = wrong_sig;
        assert!(
            verify_single_device_key_signature(
                &forged_raw,
                &user,
                &ssk_key_id,
                ssk_key_id.key_name().as_str(),
            )
            .is_err()
        );
    }
}

#[cfg(test)]
#[path = "key_changes_tests.rs"]
mod key_changes_tests;

#[cfg(test)]
#[path = "key_upload_review_tests.rs"]
mod key_upload_review_tests;
