//! HTTP and PostgreSQL regression coverage for `/keys/upload` ownership,
//! cross-signing signature hygiene across rotations, and atomic backup reads.
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use crate::core::serde::{Base64, CanonicalJsonObject};
use crate::core::signatures::{Ed25519KeyPair, sign_json};
use crate::core::{OwnedDeviceId, OwnedUserId, RoomId, UnixMillis, UserId};
use crate::data::user::key_backup;
use crate::{config, data};

const CLIENT_V3: &str = "http://localhost/_matrix/client/v3";
const ALICE_PASSWORD: &str = "alice-review-password";

fn keypair(version: &str) -> Ed25519KeyPair {
    Ed25519KeyPair::from_der(&Ed25519KeyPair::generate().unwrap(), version.to_owned()).unwrap()
}

fn self_describing_keypair() -> (Ed25519KeyPair, String) {
    let der = Ed25519KeyPair::generate().unwrap();
    let probe = Ed25519KeyPair::from_der(&der, "probe".to_owned()).unwrap();
    let pub_b64 = public_key_b64(&probe);
    let pair = Ed25519KeyPair::from_der(&der, pub_b64.clone()).unwrap();
    (pair, pub_b64)
}

fn public_key_b64(pair: &Ed25519KeyPair) -> String {
    Base64::<crate::core::serde::base64::Standard, _>::new(pair.public_key()).encode()
}

fn sign_object(value: Value, entity: &UserId, pair: &Ed25519KeyPair) -> Value {
    let mut canonical: CanonicalJsonObject = serde_json::from_value(value.clone()).unwrap();
    sign_json(entity.as_str(), pair, &mut canonical).unwrap();
    let signed = serde_json::to_value(canonical).unwrap();
    if let Some(unsigned) = value.get("unsigned").cloned() {
        let mut obj = signed.as_object().cloned().unwrap();
        obj.insert("unsigned".to_owned(), unsigned);
        Value::Object(obj)
    } else {
        signed
    }
}

fn make_device_keys(
    user: &UserId,
    device_id: &str,
    pair: &Ed25519KeyPair,
    display_name: Option<&str>,
) -> Value {
    let ed_id = format!("ed25519:{device_id}");
    let curve_id = format!("curve25519:{device_id}");
    let mut raw = json!({
        "user_id": user,
        "device_id": device_id,
        "algorithms": ["m.olm.v1.curve25519-aes-sha2", "m.megolm.v1.aes-sha2"],
        "keys": {
            ed_id: public_key_b64(pair),
            curve_id: public_key_b64(pair),
        },
    });
    if let Some(name) = display_name {
        raw["unsigned"] = json!({ "device_display_name": name });
    }
    sign_object(raw, user, pair)
}

fn make_master_key(user: &UserId, name: &str) -> (Ed25519KeyPair, String, Value) {
    let pair = keypair(name);
    let pub_b64 = public_key_b64(&pair);
    let key_id = format!("ed25519:{name}");
    let value = json!({
        "user_id": user,
        "usage": ["master"],
        "keys": {
            key_id: pub_b64,
        },
    });
    (pair, name.to_owned(), value)
}

fn make_sub_signing_key(
    user: &UserId,
    usage: &str,
    name: &str,
    master_pair: &Ed25519KeyPair,
) -> (Ed25519KeyPair, String, Value) {
    let pair = keypair(name);
    let pub_b64 = public_key_b64(&pair);
    let key_id = format!("ed25519:{name}");
    let unsigned = json!({
        "user_id": user,
        "usage": [usage],
        "keys": {
            key_id: pub_b64,
        },
    });
    let signed = sign_object(unsigned, user, master_pair);
    (pair, name.to_owned(), signed)
}

async fn send(service: &Service, token: &str, builder: RequestBuilder) -> (StatusCode, Value) {
    let router = service.router();
    let builder = builder.add_header("authorization", format!("Bearer {token}"), true);
    let mut response = tokio::spawn(async move { builder.send(router).await })
        .await
        .unwrap();
    let body = response
        .take_json::<Value>()
        .await
        .unwrap_or_else(|_| json!({}));
    (response.status_code.unwrap(), body)
}

async fn ok(service: &Service, token: &str, builder: RequestBuilder) -> Value {
    let (status, body) = send(service, token, builder).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn provision_user(localpart: &str, password: Option<&str>) -> OwnedUserId {
    let user = UserId::parse(format!("@{localpart}:{}", config::server_name())).unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: user.clone(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: true,
        localpart: localpart.into(),
        server_name: user.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::user::ensure_profile_exists(&user).await.unwrap();
    if let Some(pw) = password {
        crate::user::set_password(&user, pw).await.unwrap();
    }
    user
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_key_upload_ownership_sig_hygiene_and_backup_version_atomicity() {
    std::thread::Builder::new()
        .name("key-upload-backup-review".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn run() {
    crate::test_database::init();
    config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": "e2ee-review.example",
                "db": { "url": "unused-test-config" },
                "ip_range_denylist": [],
                "auto_join_rooms": [],
            }))
            .unwrap(),
        )
        .unwrap();

    let alice = provision_user("alice", Some(ALICE_PASSWORD)).await;
    let bob = provision_user("bob", None).await;

    let alice_dev1: OwnedDeviceId = "ALICE_DEV1".into();
    let alice_dev2: OwnedDeviceId = "ALICE_DEV2".into();
    let bob_dev1: OwnedDeviceId = "BOB_DEV1".into();
    data::user::device::create_device(&alice, &alice_dev1, "alice-token-1", None, None)
        .await
        .unwrap();
    data::user::device::create_device(&alice, &alice_dev2, "alice-token-2", None, None)
        .await
        .unwrap();
    data::user::device::create_device(&bob, &bob_dev1, "bob-token-1", None, None)
        .await
        .unwrap();

    let service = Service::new(crate::routing::root());

    verify_key_upload_ownership_and_signatures(
        &service,
        &alice,
        &bob,
        &alice_dev1,
        &alice_dev2,
        &bob_dev1,
    )
    .await;

    verify_cross_signing_signature_hygiene(&service, &alice, &alice_dev1, &alice_dev2).await;

    verify_pre_bootstrap_self_signing_device_upload(&service).await;

    verify_backup_deletion_and_snapshot_atomicity(&service, &alice).await;
}

async fn verify_key_upload_ownership_and_signatures(
    service: &Service,
    alice: &UserId,
    bob: &UserId,
    alice_dev1: &OwnedDeviceId,
    alice_dev2: &OwnedDeviceId,
    bob_dev1: &OwnedDeviceId,
) {
    let bob_pair = keypair(bob_dev1.as_str());
    let bob_claimed = make_device_keys(bob, bob_dev1.as_str(), &bob_pair, None);
    // Attach OTKs and fallback keys to ensure pre-validation rejects atomically
    // before persisting any key material.
    let mismatched_user_body = json!({
        "device_keys": bob_claimed,
        "one_time_keys": { "signed_curve25519:otk1": "b3RrMQ" },
        "fallback_keys": {
            "signed_curve25519:fb1": {
                "key": "ZmIx",
                "fallback": true,
                "signatures": {}
            }
        }
    });
    let (status, err) = send(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload")).json(&mismatched_user_body),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["errcode"], "M_INVALID_PARAM", "{err}");

    let dev2_pair = keypair(alice_dev2.as_str());
    let mismatched_device_body = json!({
        "device_keys": make_device_keys(alice, alice_dev2.as_str(), &dev2_pair, None),
        "one_time_keys": { "signed_curve25519:otk2": "b3RrMg" },
    });
    let (status, err) = send(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload")).json(&mismatched_device_body),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["errcode"], "M_INVALID_PARAM", "{err}");

    // Mismatched key ID inside `keys` map (`ed25519:ALICE_DEV2` on `ALICE_DEV1`).
    let wrong_key_id = sign_object(
        json!({
            "user_id": alice,
            "device_id": alice_dev1,
            "algorithms": ["m.olm.v1.curve25519-aes-sha2"],
            "keys": {
                format!("ed25519:{alice_dev2}"): public_key_b64(&dev2_pair),
            },
        }),
        alice,
        &dev2_pair,
    );
    let (status, err) = send(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload"))
            .json(&json!({ "device_keys": wrong_key_id })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["errcode"], "M_INVALID_PARAM", "{err}");

    // Forged signature (signed with wrong private key).
    let dev1_pair = keypair(alice_dev1.as_str());
    let wrong_signer = keypair(alice_dev1.as_str());
    let forged = sign_object(
        json!({
            "user_id": alice,
            "device_id": alice_dev1,
            "algorithms": ["m.olm.v1.curve25519-aes-sha2"],
            "keys": {
                format!("ed25519:{alice_dev1}"): public_key_b64(&dev1_pair),
            },
        }),
        alice,
        &wrong_signer,
    );
    let (status, err) = send(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload")).json(&json!({
            "device_keys": forged,
            "one_time_keys": { "signed_curve25519:otk3": "b3RrMw" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["errcode"], "M_INVALID_PARAM", "{err}");

    // Foreign signer inside `signatures`.
    let mut with_foreign_sig = make_device_keys(alice, alice_dev1.as_str(), &dev1_pair, None);
    with_foreign_sig["signatures"][bob.as_str()] = json!({
        format!("ed25519:{bob_dev1}"): "Zm9yZ2Vk"
    });
    let (status, err) = send(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload"))
            .json(&json!({ "device_keys": with_foreign_sig })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["errcode"], "M_INVALID_PARAM", "{err}");

    // Tampered custom extension property after signing must fail signature verification
    // rather than being stripped by typed deserialization.
    let mut tampered_ext = sign_object(
        json!({
            "user_id": alice,
            "device_id": alice_dev1,
            "algorithms": ["m.olm.v1.curve25519-aes-sha2"],
            "keys": {
                format!("ed25519:{alice_dev1}"): public_key_b64(&dev1_pair),
            },
            "dehydrated": false,
            "org.example.signed_ext": "keep-verbatim",
        }),
        alice,
        &dev1_pair,
    );
    tampered_ext["org.example.signed_ext"] = json!("tampered-after-signing");
    let (status, err) = send(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload"))
            .json(&json!({ "device_keys": tampered_ext })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["errcode"], "M_INVALID_PARAM", "{err}");

    // Confirm zero side effects in PostgreSQL after all rejected uploads.
    assert!(
        data::user::get_device_keys(alice, alice_dev1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        data::user::get_device_keys(alice, alice_dev2)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        data::user::get_device_keys(bob, bob_dev1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        data::user::count_one_time_keys(alice, alice_dev1)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        data::user::key::unused_fallback_key_types(alice, alice_dev1)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn verify_cross_signing_signature_hygiene(
    service: &Service,
    alice: &UserId,
    alice_dev1: &OwnedDeviceId,
    alice_dev2: &OwnedDeviceId,
) {
    // 1. Upload initial device keys for ALICE_DEV1 (signed with explicit `"dehydrated": false` and
    //    a custom Matrix extension field to ensure signature verification uses the exact uploaded
    //    JSON rather than a lossy typed re-serialization) and ALICE_DEV2.
    let dev1_pair_v1 = keypair(alice_dev1.as_str());
    let dev1_keys_v1 = sign_object(
        json!({
            "user_id": alice,
            "device_id": alice_dev1,
            "algorithms": ["m.olm.v1.curve25519-aes-sha2", "m.megolm.v1.aes-sha2"],
            "keys": {
                format!("ed25519:{alice_dev1}"): public_key_b64(&dev1_pair_v1),
                format!("curve25519:{alice_dev1}"): public_key_b64(&dev1_pair_v1),
            },
            "dehydrated": false,
            "org.example.signed_ext": "keep-verbatim",
            "unsigned": {
                "device_display_name": "Dev1 v1"
            }
        }),
        alice,
        &dev1_pair_v1,
    );
    ok(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload"))
            .json(&json!({ "device_keys": dev1_keys_v1 })),
    )
    .await;

    let dev2_pair_v1 = keypair(alice_dev2.as_str());
    let dev2_keys_v1 = make_device_keys(alice, alice_dev2.as_str(), &dev2_pair_v1, Some("Dev2 v1"));
    ok(
        service,
        "alice-token-2",
        TestClient::post(format!("{CLIENT_V3}/keys/upload"))
            .json(&json!({ "device_keys": dev2_keys_v1 })),
    )
    .await;

    // 2. Upload initial cross-signing keys (MSK1, SSK1, USK1).
    let (msk1_pair, msk1_name, msk1_json) = make_master_key(alice, "msk_v1");
    let (ssk1_pair, _ssk1_name, ssk1_json) =
        make_sub_signing_key(alice, "self_signing", "ssk_v1", &msk1_pair);
    let (_usk1_pair, _usk1_name, usk1_json) =
        make_sub_signing_key(alice, "user_signing", "usk_v1", &msk1_pair);

    ok(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/device_signing/upload")).json(&json!({
            "master_key": msk1_json,
            "self_signing_key": ssk1_json,
            "user_signing_key": usk1_json,
        })),
    )
    .await;

    // 3. Cross-sign ALICE_DEV1 and ALICE_DEV2 with SSK1, sign ALICE_DEV1 with sibling
    // device ALICE_DEV2, and sign MSK1 with ALICE_DEV1.
    let dev1_signed_by_ssk1 = sign_object(dev1_keys_v1.clone(), alice, &ssk1_pair);
    let dev1_signed_by_dev2 = sign_object(dev1_keys_v1.clone(), alice, &dev2_pair_v1);
    let dev2_signed_by_ssk1 = sign_object(dev2_keys_v1.clone(), alice, &ssk1_pair);
    let msk1_signed_by_dev1 = sign_object(msk1_json.clone(), alice, &dev1_pair_v1);
    let sig_upload = ok(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/signatures/upload")).json(&json!({
            alice.as_str(): {
                alice_dev1.as_str(): dev1_signed_by_ssk1,
                alice_dev2.as_str(): dev2_signed_by_ssk1,
                msk1_name.as_str(): msk1_signed_by_dev1,
            }
        })),
    )
    .await;
    assert_eq!(sig_upload, json!({}), "{sig_upload}");
    let peer_dev_sig_upload = ok(
        service,
        "alice-token-2",
        TestClient::post(format!("{CLIENT_V3}/keys/signatures/upload")).json(&json!({
            alice.as_str(): {
                alice_dev1.as_str(): dev1_signed_by_dev2,
            }
        })),
    )
    .await;
    assert_eq!(peer_dev_sig_upload, json!({}), "{peer_dev_sig_upload}");

    let queried = query_user_keys(service, "alice-token-1", alice).await;
    assert!(
        queried["device_keys"][alice.as_str()][alice_dev1.as_str()]["signatures"][alice.as_str()]
            .get("ed25519:ssk_v1")
            .is_some(),
        "SSK1 signature missing on ALICE_DEV1: {queried}"
    );
    assert!(
        queried["device_keys"][alice.as_str()][alice_dev1.as_str()]["signatures"][alice.as_str()]
            .get(format!("ed25519:{alice_dev2}"))
            .is_some(),
        "ALICE_DEV2 sibling signature missing on ALICE_DEV1: {queried}"
    );
    assert!(
        queried["master_keys"][alice.as_str()]["signatures"][alice.as_str()]
            .get(format!("ed25519:{alice_dev1}"))
            .is_some(),
        "ALICE_DEV1 signature missing on MSK1: {queried}"
    );

    // Re-uploading the queried `DeviceKeys` object (carrying self-signature + SSK1 signature
    // + sibling device ALICE_DEV2 signature + explicit `dehydrated: false` + custom extension)
    // alongside an OTK must succeed cleanly.
    let queried_dev1_obj = queried["device_keys"][alice.as_str()][alice_dev1.as_str()].clone();
    assert_eq!(
        queried_dev1_obj["dehydrated"],
        json!(false),
        "{queried_dev1_obj}"
    );
    assert_eq!(
        queried_dev1_obj["org.example.signed_ext"],
        json!("keep-verbatim"),
        "{queried_dev1_obj}"
    );
    let reupload_queried = ok(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload")).json(&json!({
            "device_keys": queried_dev1_obj,
            "one_time_keys": { "curve25519:reupload_otk": "cmV1cGxvYWRfb3Rr" }
        })),
    )
    .await;
    assert_eq!(
        reupload_queried["one_time_key_counts"]["curve25519"],
        json!(1),
        "{reupload_queried}"
    );

    // 4. Idempotent re-upload of ALICE_DEV1 (only unsigned display_name changed)
    // must preserve valid cross-signing signatures.
    let dev1_keys_v1_renamed = sign_object(
        json!({
            "user_id": alice,
            "device_id": alice_dev1,
            "algorithms": ["m.olm.v1.curve25519-aes-sha2", "m.megolm.v1.aes-sha2"],
            "keys": {
                format!("ed25519:{alice_dev1}"): public_key_b64(&dev1_pair_v1),
                format!("curve25519:{alice_dev1}"): public_key_b64(&dev1_pair_v1),
            },
            "dehydrated": false,
            "org.example.signed_ext": "keep-verbatim",
            "unsigned": {
                "device_display_name": "Dev1 renamed"
            }
        }),
        alice,
        &dev1_pair_v1,
    );
    ok(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload"))
            .json(&json!({ "device_keys": dev1_keys_v1_renamed })),
    )
    .await;
    let queried_after_retry = query_user_keys(service, "alice-token-1", alice).await;
    assert!(
        queried_after_retry["device_keys"][alice.as_str()][alice_dev1.as_str()]["signatures"]
            [alice.as_str()]
        .get("ed25519:ssk_v1")
        .is_some(),
        "idempotent device key re-upload lost SSK1 signature: {queried_after_retry}"
    );
    assert!(
        queried_after_retry["master_keys"][alice.as_str()]["signatures"][alice.as_str()]
            .get(format!("ed25519:{alice_dev1}"))
            .is_some(),
        "idempotent device key re-upload lost MSK1 signature: {queried_after_retry}"
    );

    // 5. Rotate ALICE_DEV1's identity key material via `/keys/upload`:
    // stale SSK1 signature on ALICE_DEV1 AND stale ALICE_DEV1 signature on MSK1
    // must both be pruned, while ALICE_DEV2's SSK1 signature remains untouched.
    let dev1_pair_v2 = keypair(alice_dev1.as_str());
    let dev1_keys_v2 = make_device_keys(alice, alice_dev1.as_str(), &dev1_pair_v2, Some("Dev1 v2"));
    ok(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload"))
            .json(&json!({ "device_keys": dev1_keys_v2 })),
    )
    .await;

    let after_dev1_rotation = query_user_keys(service, "alice-token-1", alice).await;
    assert!(
        after_dev1_rotation["device_keys"][alice.as_str()][alice_dev1.as_str()]["signatures"]
            [alice.as_str()]
        .get("ed25519:ssk_v1")
        .is_none(),
        "stale SSK1 signature survived onto rotated ALICE_DEV1 key: {after_dev1_rotation}"
    );
    assert!(
        after_dev1_rotation["master_keys"][alice.as_str()]["signatures"][alice.as_str()]
            .get(format!("ed25519:{alice_dev1}"))
            .is_none(),
        "stale ALICE_DEV1 signature survived on MSK1 after ALICE_DEV1 key rotation: {after_dev1_rotation}"
    );
    assert!(
        after_dev1_rotation["device_keys"][alice.as_str()][alice_dev2.as_str()]["signatures"]
            [alice.as_str()]
        .get("ed25519:ssk_v1")
        .is_some(),
        "unrelated ALICE_DEV2 signature should remain intact: {after_dev1_rotation}"
    );

    // Re-sign rotated ALICE_DEV1 with SSK1 and re-sign MSK1 with rotated ALICE_DEV1.
    let sig_upload = ok(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/signatures/upload")).json(&json!({
            alice.as_str(): {
                alice_dev1.as_str(): sign_object(dev1_keys_v2.clone(), alice, &ssk1_pair),
                msk1_name.as_str(): sign_object(msk1_json.clone(), alice, &dev1_pair_v2),
            }
        })),
    )
    .await;
    assert_eq!(sig_upload, json!({}), "{sig_upload}");

    // 6. Rotate self-signing key SSK1 -> SSK2 under the same MSK1 (via UIA):
    // SSK1 signatures on ALICE_DEV1 and ALICE_DEV2 must be pruned, while
    // ALICE_DEV1's signature on unchanged MSK1 must remain intact.
    let (ssk2_pair, _ssk2_name, ssk2_json) =
        make_sub_signing_key(alice, "self_signing", "ssk_v2", &msk1_pair);
    upload_signing_keys_with_uia(
        service,
        "alice-token-1",
        alice,
        json!({
            "self_signing_key": ssk2_json,
        }),
    )
    .await;

    let after_ssk_rotation = query_user_keys(service, "alice-token-1", alice).await;
    for dev in [alice_dev1.as_str(), alice_dev2.as_str()] {
        assert!(
            after_ssk_rotation["device_keys"][alice.as_str()][dev]["signatures"][alice.as_str()]
                .get("ed25519:ssk_v1")
                .is_none(),
            "superseded SSK1 signature survived on {dev}: {after_ssk_rotation}"
        );
    }
    assert!(
        after_ssk_rotation["master_keys"][alice.as_str()]["signatures"][alice.as_str()]
            .get(format!("ed25519:{alice_dev1}"))
            .is_some(),
        "unchanged MSK1 lost ALICE_DEV1 signature during SSK rotation: {after_ssk_rotation}"
    );

    // Sign ALICE_DEV1 with SSK2, then rotate master key MSK1 -> MSK2 + SSK3:
    // both ALICE_DEV1's signature on MSK1 and SSK2's signature on ALICE_DEV1 must be pruned.
    let sig_upload = ok(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/signatures/upload")).json(&json!({
            alice.as_str(): {
                alice_dev1.as_str(): sign_object(dev1_keys_v2.clone(), alice, &ssk2_pair),
            }
        })),
    )
    .await;
    assert_eq!(sig_upload, json!({}), "{sig_upload}");

    let (msk2_pair, _msk2_name, msk2_json) = make_master_key(alice, "msk_v2");
    let (_ssk3_pair, _ssk3_name, ssk3_json) =
        make_sub_signing_key(alice, "self_signing", "ssk_v3", &msk2_pair);
    upload_signing_keys_with_uia(
        service,
        "alice-token-1",
        alice,
        json!({
            "master_key": msk2_json,
            "self_signing_key": ssk3_json,
        }),
    )
    .await;

    let after_msk_rotation = query_user_keys(service, "alice-token-1", alice).await;
    assert!(
        after_msk_rotation["master_keys"][alice.as_str()]
            .get("signatures")
            .and_then(|s| s.get(alice.as_str()))
            .and_then(|s| s.get(format!("ed25519:{alice_dev1}")))
            .is_none(),
        "signature on MSK1 leaked onto MSK2: {after_msk_rotation}"
    );
    assert!(
        after_msk_rotation["device_keys"][alice.as_str()][alice_dev1.as_str()]["signatures"]
            [alice.as_str()]
        .get("ed25519:ssk_v2")
        .is_none(),
        "subordinate SSK2 signature survived master key replacement: {after_msk_rotation}"
    );

    // Verify `delete_device_key_material` / `remove_device` acquires the per-user key-material
    // advisory lock so sibling device uploads cannot race inline signature scrubbing:
    let (lock_held_tx, lock_held_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let alice_for_lock = alice.to_owned();
    let holder = tokio::spawn(async move {
        use horme::RunQueryDsl;
        crate::data::connect()
            .transaction::<_, crate::data::DataError, _>(async |conn| {
                diesel::sql_query("SELECT pg_advisory_xact_lock(hashtextextended($1, 7141319))")
                    .bind::<diesel::sql_types::Text, _>(alice_for_lock.as_str())
                    .execute(conn)
                    .await?;
                let _ = lock_held_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
            .await
            .unwrap();
    });
    lock_held_rx.await.unwrap();

    let alice_for_del = alice.to_owned();
    let del_task = tokio::spawn(async move {
        crate::data::user::key::delete_device_key_material(
            &alice_for_del,
            crate::core::device_id!("ALICE_GHOST"),
        )
        .await
        .unwrap();
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !del_task.is_finished(),
        "delete_device_key_material must serialize behind lock_user_key_material"
    );
    let _ = release_tx.send(());
    holder.await.unwrap();
    del_task.await.unwrap();
}

async fn query_user_keys(service: &Service, token: &str, user: &UserId) -> Value {
    ok(
        service,
        token,
        TestClient::post(format!("{CLIENT_V3}/keys/query")).json(&json!({
            "device_keys": {
                user.as_str(): []
            }
        })),
    )
    .await
}

async fn upload_signing_keys_with_uia(
    service: &Service,
    token: &str,
    user: &UserId,
    mut payload: Value,
) {
    let (status, challenge) = send(
        service,
        token,
        TestClient::post(format!("{CLIENT_V3}/keys/device_signing/upload")).json(&payload),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{challenge}");
    let session = challenge["session"].as_str().unwrap();
    payload["auth"] = json!({
        "type": "m.login.password",
        "identifier": {
            "type": "m.id.user",
            "user": user.as_str(),
        },
        "password": ALICE_PASSWORD,
        "session": session,
    });
    ok(
        service,
        token,
        TestClient::post(format!("{CLIENT_V3}/keys/device_signing/upload")).json(&payload),
    )
    .await;
}

async fn verify_backup_deletion_and_snapshot_atomicity(service: &Service, alice: &UserId) {
    let backup_algo = json!({
        "algorithm": "m.megolm_backup.v1.curve25519-aes-sha2",
        "auth_data": {
            "public_key": "YmFja3VwLXB1YmxpYy1rZXk",
            "signatures": {}
        }
    });

    // Deleting a non-existent backup version returns 404 M_NOT_FOUND.
    let (missing_status, missing_body) = send(
        service,
        "alice-token-1",
        TestClient::delete(format!("{CLIENT_V3}/room_keys/version/999999")),
    )
    .await;
    assert_eq!(missing_status, StatusCode::NOT_FOUND, "{missing_body}");
    assert_eq!(missing_body["errcode"], "M_NOT_FOUND", "{missing_body}");

    let created = ok(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/room_keys/version")).json(&backup_algo),
    )
    .await;
    let version: i64 = created["version"].as_str().unwrap().parse().unwrap();
    let initial_meta = ok(
        service,
        "alice-token-1",
        TestClient::get(format!("{CLIENT_V3}/room_keys/version/{version}")),
    )
    .await;
    let base_etag: i64 = initial_meta["etag"].as_str().unwrap().parse().unwrap();
    assert_eq!(initial_meta["count"], 0);

    // Concurrent session uploads paired with concurrent `GET /room_keys/version` and
    // `GET /room_keys/version/{version}` readers: every distinct session upload
    // increments both `count` and `etag` by exactly 1 in the same commit, so no
    // reader may ever observe a torn `(count, etag)` where `etag - base_etag != count`.
    let room = RoomId::parse("!atomic-backup:e2ee-review.example").unwrap();
    let total_sessions = 16usize;

    let writer_service = Service::new(crate::routing::root());
    let room_for_writer = room.clone();
    let writer = tokio::spawn(async move {
        for idx in 0..total_sessions {
            let body = json!({
                "first_message_index": 1,
                "forwarded_count": 0,
                "is_verified": true,
                "session_data": {
                    "ciphertext": format!("ct-{idx}"),
                    "ephemeral": "ZXBoZW1lcmFs",
                    "mac": "bWFj"
                }
            });
            let put_res = ok(
                &writer_service,
                "alice-token-1",
                TestClient::put(format!(
                    "{CLIENT_V3}/room_keys/keys/{room_for_writer}/sess-{idx}?version={version}"
                ))
                .json(&body),
            )
            .await;
            let put_count = put_res["count"].as_i64().unwrap();
            let put_etag: i64 = put_res["etag"].as_str().unwrap().parse().unwrap();
            assert_eq!(put_etag - base_etag, put_count, "{put_res}");
        }
    });

    let mut readers = Vec::new();
    for reader_idx in 0..4 {
        let reader_service = Service::new(crate::routing::root());
        readers.push(tokio::spawn(async move {
            for step in 0..12 {
                let url = if (reader_idx + step) % 2 == 0 {
                    format!("{CLIENT_V3}/room_keys/version")
                } else {
                    format!("{CLIENT_V3}/room_keys/version/{version}")
                };
                let snapshot = ok(&reader_service, "alice-token-1", TestClient::get(url)).await;
                let count = snapshot["count"].as_i64().unwrap();
                let etag: i64 = snapshot["etag"].as_str().unwrap().parse().unwrap();
                assert_eq!(
                    etag - base_etag,
                    count,
                    "torn backup metadata snapshot observed: base_etag={base_etag}, snapshot={snapshot}"
                );
                tokio::task::yield_now().await;
            }
        }));
    }

    writer.await.unwrap();
    for reader in readers {
        reader.await.unwrap();
    }

    let settled = ok(
        service,
        "alice-token-1",
        TestClient::get(format!("{CLIENT_V3}/room_keys/version")),
    )
    .await;
    assert_eq!(settled["count"], total_sessions as u64);
    assert_eq!(
        settled["etag"].as_str().unwrap().parse::<i64>().unwrap(),
        base_etag + total_sessions as i64
    );

    // Delete the active backup version: subsequent reads immediately return 404 M_NOT_FOUND,
    // and idempotent retry of DELETE does not advance the retired etag.
    ok(
        service,
        "alice-token-1",
        TestClient::delete(format!("{CLIENT_V3}/room_keys/version/{version}")),
    )
    .await;
    let retired_etag = key_backup::get_etag(alice, version).await.unwrap();

    for url in [
        format!("{CLIENT_V3}/room_keys/version"),
        format!("{CLIENT_V3}/room_keys/version/{version}"),
        format!("{CLIENT_V3}/room_keys/keys?version={version}"),
        format!("{CLIENT_V3}/room_keys/keys/{room}?version={version}"),
        format!("{CLIENT_V3}/room_keys/keys/{room}/sess-0?version={version}"),
    ] {
        let (status, body) = send(service, "alice-token-1", TestClient::get(&url)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "url={url}, body={body}");
        assert_eq!(body["errcode"], "M_NOT_FOUND", "url={url}, body={body}");
    }

    ok(
        service,
        "alice-token-1",
        TestClient::delete(format!("{CLIENT_V3}/room_keys/version/{version}")),
    )
    .await;
    assert_eq!(
        key_backup::get_etag(alice, version).await.unwrap(),
        retired_etag,
        "idempotent backup deletion retry mutated retired etag"
    );

    // Concurrent `DELETE /room_keys/version/{v2}` racing `GET /room_keys/version` and
    // `GET /room_keys/version/{v2}` must only ever return the pre-delete `(count=3, live_etag)`
    // snapshot or `404 M_NOT_FOUND` — never `200 OK` with `count=0` or `retired_etag`.
    let created_v2 = ok(
        service,
        "alice-token-1",
        TestClient::post(format!("{CLIENT_V3}/room_keys/version")).json(&backup_algo),
    )
    .await;
    let v2: i64 = created_v2["version"].as_str().unwrap().parse().unwrap();
    for idx in 0..3 {
        ok(
            service,
            "alice-token-1",
            TestClient::put(format!(
                "{CLIENT_V3}/room_keys/keys/{room}/v2-sess-{idx}?version={v2}"
            ))
            .json(&json!({
                "first_message_index": 0,
                "forwarded_count": 0,
                "is_verified": true,
                "session_data": {
                    "ciphertext": format!("v2-{idx}"),
                    "ephemeral": "ZXBoZW1lcmFs",
                    "mac": "bWFj"
                }
            })),
        )
        .await;
    }
    let live_v2 = ok(
        service,
        "alice-token-1",
        TestClient::get(format!("{CLIENT_V3}/room_keys/version/{v2}")),
    )
    .await;
    assert_eq!(live_v2["count"], 3);
    let live_v2_etag = live_v2["etag"].as_str().unwrap().to_owned();

    let deleter_service = Service::new(crate::routing::root());
    let deleter = tokio::spawn(async move {
        ok(
            &deleter_service,
            "alice-token-1",
            TestClient::delete(format!("{CLIENT_V3}/room_keys/version/{v2}")),
        )
        .await;
    });
    let mut delete_race_readers = Vec::new();
    for i in 0..6 {
        let rs = Service::new(crate::routing::root());
        delete_race_readers.push(tokio::spawn(async move {
            let url = if i % 2 == 0 {
                format!("{CLIENT_V3}/room_keys/version")
            } else {
                format!("{CLIENT_V3}/room_keys/version/{v2}")
            };
            send(&rs, "alice-token-1", TestClient::get(url)).await
        }));
    }
    deleter.await.unwrap();
    let v2_retired_etag = key_backup::get_etag(alice, v2).await.unwrap();
    for handle in delete_race_readers {
        let (status, body) = handle.await.unwrap();
        match status {
            StatusCode::OK => {
                assert_eq!(body["count"], 3, "torn delete-race count: {body}");
                assert_eq!(body["etag"], live_v2_etag, "torn delete-race etag: {body}");
                assert_ne!(
                    body["etag"], v2_retired_etag,
                    "exposed retired etag: {body}"
                );
            }
            StatusCode::NOT_FOUND => {
                assert_eq!(body["errcode"], "M_NOT_FOUND", "{body}");
            }
            other => panic!("unexpected status during delete race: {other} {body}"),
        }
    }
}

async fn verify_pre_bootstrap_self_signing_device_upload(service: &Service) {
    // 1. Standard `matrix-sdk` pre-bootstrap flow: `POST /keys/upload` carries `device_keys` signed
    //    by both `ed25519:<device_id>` and `ed25519:<base64_self_signing_pub>` before `POST
    //    /keys/device_signing/upload` registers cross-signing keys.
    let carol = provision_user("carol_bootstrap", Some(ALICE_PASSWORD)).await;
    let carol_dev1: OwnedDeviceId = "CAROL_DEV1".into();
    data::user::device::create_device(&carol, &carol_dev1, "carol-token-1", None, None)
        .await
        .unwrap();
    let carol_dev_pair = keypair(carol_dev1.as_str());
    let carol_base_keys = make_device_keys(&carol, carol_dev1.as_str(), &carol_dev_pair, None);

    let (msk_pair, msk_pub) = self_describing_keypair();
    let msk_json = json!({
        "user_id": carol,
        "usage": ["master"],
        "keys": { format!("ed25519:{msk_pub}"): msk_pub },
    });
    let (ssk_pair, ssk_pub) = self_describing_keypair();
    let ssk_json = sign_object(
        json!({
            "user_id": carol,
            "usage": ["self_signing"],
            "keys": { format!("ed25519:{ssk_pub}"): ssk_pub },
        }),
        &carol,
        &msk_pair,
    );

    // Forged pre-bootstrap self-describing signature must still fail atomically before mutating DB.
    let (forger_pair, _) = self_describing_keypair();
    let forged_with_other = sign_object(carol_base_keys.clone(), &carol, &forger_pair);
    let mut forged_carol_keys = carol_base_keys.clone();
    forged_carol_keys["signatures"][carol.as_str()][format!("ed25519:{ssk_pub}")] =
        forged_with_other["signatures"][carol.as_str()]
            [format!("ed25519:{}", forger_pair.version())]
        .clone();
    let (forged_status, forged_err) = send(
        service,
        "carol-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload")).json(&json!({
            "device_keys": forged_carol_keys,
            "one_time_keys": { "signed_curve25519:forged_otk": "Zm9yZ2Vk" },
        })),
    )
    .await;
    assert_eq!(forged_status, StatusCode::BAD_REQUEST, "{forged_err}");
    assert_eq!(forged_err["errcode"], "M_INVALID_PARAM", "{forged_err}");
    assert!(
        data::user::get_device_keys(&carol, &carol_dev1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        data::user::count_one_time_keys(&carol, &carol_dev1)
            .await
            .unwrap()
            .is_empty()
    );

    // Valid pre-signed `device_keys` + OTK upload before `/keys/device_signing/upload` succeeds.
    let pre_signed_carol_keys = sign_object(carol_base_keys.clone(), &carol, &ssk_pair);
    let upload_res = ok(
        service,
        "carol-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload")).json(&json!({
            "device_keys": pre_signed_carol_keys,
            "one_time_keys": { "signed_curve25519:bootstrap_otk": "Ym9vdHN0cmFw" },
        })),
    )
    .await;
    assert_eq!(
        upload_res["one_time_key_counts"]["signed_curve25519"],
        json!(1),
        "{upload_res}"
    );

    // Follow-up `/keys/device_signing/upload` registers MSK + SSK and preserves SSK's inline sig.
    ok(
        service,
        "carol-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/device_signing/upload")).json(&json!({
            "master_key": msk_json,
            "self_signing_key": ssk_json,
        })),
    )
    .await;
    let carol_queried = query_user_keys(service, "carol-token-1", &carol).await;
    assert!(
        carol_queried["device_keys"][carol.as_str()][carol_dev1.as_str()]["signatures"]
            [carol.as_str()]
        .get(format!("ed25519:{ssk_pub}"))
        .is_some(),
        "valid pre-bootstrap SSK signature lost after /keys/device_signing/upload: {carol_queried}"
    );

    // Once cross-signing keys exist for the user, unknown self-describing Ed25519 signatures on
    // `/keys/upload` must be rejected so rotated or unapproved keys cannot bypass UIAA.
    let (rogue_ssk_pair, _) = self_describing_keypair();
    let rogue_signed = sign_object(carol_base_keys, &carol, &rogue_ssk_pair);
    let (rogue_status, rogue_err) = send(
        service,
        "carol-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload"))
            .json(&json!({ "device_keys": rogue_signed })),
    )
    .await;
    assert_eq!(rogue_status, StatusCode::BAD_REQUEST, "{rogue_err}");
    assert_eq!(rogue_err["errcode"], "M_INVALID_PARAM", "{rogue_err}");

    // 2. If a pre-bootstrap upload aborts before `/keys/device_signing/upload` and another device
    //    establishes a different cross-signing identity, the orphaned pre-bootstrap inline
    //    signature must be scrubbed when the real `self_signing_key` is registered.
    let dave = provision_user("dave_aborted_bootstrap", Some(ALICE_PASSWORD)).await;
    let dave_dev1: OwnedDeviceId = "DAVE_DEV1".into();
    let dave_dev2: OwnedDeviceId = "DAVE_DEV2".into();
    data::user::device::create_device(&dave, &dave_dev1, "dave-token-1", None, None)
        .await
        .unwrap();
    data::user::device::create_device(&dave, &dave_dev2, "dave-token-2", None, None)
        .await
        .unwrap();

    let dave_dev1_pair = keypair(dave_dev1.as_str());
    let (aborted_ssk_pair, aborted_ssk_pub) = self_describing_keypair();
    let dave_dev1_keys = sign_object(
        make_device_keys(&dave, dave_dev1.as_str(), &dave_dev1_pair, None),
        &dave,
        &aborted_ssk_pair,
    );
    ok(
        service,
        "dave-token-1",
        TestClient::post(format!("{CLIENT_V3}/keys/upload"))
            .json(&json!({ "device_keys": dave_dev1_keys })),
    )
    .await;

    let dave_dev2_pair = keypair(dave_dev2.as_str());
    let dave_dev2_keys = make_device_keys(&dave, dave_dev2.as_str(), &dave_dev2_pair, None);
    ok(
        service,
        "dave-token-2",
        TestClient::post(format!("{CLIENT_V3}/keys/upload"))
            .json(&json!({ "device_keys": dave_dev2_keys })),
    )
    .await;

    let (real_msk_pair, real_msk_pub) = self_describing_keypair();
    let real_msk_json = json!({
        "user_id": dave,
        "usage": ["master"],
        "keys": { format!("ed25519:{real_msk_pub}"): real_msk_pub },
    });
    let (_real_ssk_pair, real_ssk_pub) = self_describing_keypair();
    let real_ssk_json = sign_object(
        json!({
            "user_id": dave,
            "usage": ["self_signing"],
            "keys": { format!("ed25519:{real_ssk_pub}"): real_ssk_pub },
        }),
        &dave,
        &real_msk_pair,
    );
    ok(
        service,
        "dave-token-2",
        TestClient::post(format!("{CLIENT_V3}/keys/device_signing/upload")).json(&json!({
            "master_key": real_msk_json,
            "self_signing_key": real_ssk_json,
        })),
    )
    .await;

    let dave_queried = query_user_keys(service, "dave-token-2", &dave).await;
    let dave_dev1_sigs = &dave_queried["device_keys"][dave.as_str()][dave_dev1.as_str()]["signatures"]
        [dave.as_str()];
    assert!(
        dave_dev1_sigs
            .get(format!("ed25519:{aborted_ssk_pub}"))
            .is_none(),
        "aborted pre-bootstrap SSK signature survived initial /keys/device_signing/upload: {dave_queried}"
    );
    assert!(
        dave_dev1_sigs.get(format!("ed25519:{dave_dev1}")).is_some(),
        "DAVE_DEV1 self-signature should remain intact: {dave_queried}"
    );
}
