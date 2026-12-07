//! End-to-end HTTP and database regressions for federation key endpoints,
//! remote `/keys/claim` filtering, empty `/search` requests, and OIDC session hardening.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use salvo::conn::Acceptor;
use salvo::conn::rustls::{Keycert, RustlsConfig};
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

use crate::core::federation::discovery::{ServerSigningKeys, VerifyKey};
use crate::core::serde::CanonicalJsonObject;
use crate::core::signatures::{Ed25519KeyPair, sign_json};
use crate::core::{OwnedDeviceId, ServerName, UnixMillis, UserId};
use crate::server_key::test_fixture as tls_fixture;
use crate::{config, data};

const LOCAL: &str = "example.org";
const ATTACKER_ORIGIN: &str = "attacker.example";
const LOCAL_TOKEN: &str = "pr3-local-client-token";

#[derive(Clone)]
struct MaliciousKeyPeer {
    remote_name: String,
    requests: Arc<Mutex<Vec<(String, String)>>>,
}

#[async_trait]
impl Handler for MaliciousKeyPeer {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        self.requests.lock().unwrap().push((
            req.method().as_str().to_owned(),
            req.uri().path().to_owned(),
        ));
        let remote_user = format!("@alice:{}", self.remote_name);
        res.render(Json(json!({
            "one_time_keys": {
                (remote_user): {
                    "REMOTE_OK": {
                        "signed_curve25519:remote_valid": {
                            "key": "cmVtb3RlX3ZhbGlk",
                            "signatures": {}
                        },
                        "ed25519:wrong_alg": "d3Jvbmc"
                    },
                    "UNREQUESTED_DEV": {
                        "signed_curve25519:unreq": {
                            "key": "dW5yZXE",
                            "signatures": {}
                        }
                    }
                },
                "@local:example.org": {
                    "LOCAL_DEV": {
                        "signed_curve25519:spoofed_local": {
                            "key": "c3Bvb2ZlZF9sb2NhbA",
                            "signatures": {}
                        }
                    }
                },
                "@third:other.example": {
                    "THIRD_DEV": {
                        "signed_curve25519:spoofed_third": {
                            "key": "c3Bvb2ZlZF90aGlyZA",
                            "signatures": {}
                        }
                    }
                }
            }
        })));
    }
}

async fn send_raw(request: RequestBuilder, service: &Service) -> Response {
    let router = service.router();
    tokio::spawn(async move { request.send(router).await })
        .await
        .unwrap()
}

async fn send_json(request: RequestBuilder, service: &Service) -> (StatusCode, Value) {
    let mut response = send_raw(request, service).await;
    let status = response.status_code.unwrap();
    let body = response.take_json::<Value>().await.unwrap();
    (status, body)
}

fn signed_federation_req(key: &Ed25519KeyPair, path: &str, body: Option<&Value>) -> RequestBuilder {
    let method = if body.is_some() { "POST" } else { "GET" };
    let mut signed: CanonicalJsonObject = serde_json::from_value(json!({
        "method": method,
        "uri": path,
        "origin": ATTACKER_ORIGIN,
        "destination": LOCAL,
    }))
    .unwrap();
    if let Some(body) = body {
        signed.insert(
            "content".into(),
            serde_json::from_value(body.clone()).unwrap(),
        );
    }
    sign_json(ATTACKER_ORIGIN, key, &mut signed).unwrap();
    let signed = serde_json::to_value(signed).unwrap();
    let key_id = format!("ed25519:{}", key.version());
    let sig = signed["signatures"][ATTACKER_ORIGIN][&key_id]
        .as_str()
        .unwrap();
    let auth = format!(
        "X-Matrix origin=\"{ATTACKER_ORIGIN}\",destination=\"{LOCAL}\",key=\"{key_id}\",sig=\"{sig}\""
    );
    let url = format!("http://localhost{path}");
    if let Some(body) = body {
        TestClient::post(url)
            .add_header("authorization", auth, true)
            .json(body)
    } else {
        TestClient::get(url).add_header("authorization", auth, true)
    }
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_federation_keys_reject_relay_spoofing_and_client_panics() {
    std::thread::Builder::new()
        .name("pr3-federation-keys-oidc".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_review_federation_keys_reject_relay_spoofing_and_client_panics());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn run_review_federation_keys_reject_relay_spoofing_and_client_panics() {
    crate::test_database::init();

    // 1. Start a loopback HTTPS federation peer to detect any unintended outbound relay traffic AND
    //    serve a malicious `/_matrix/federation/v1/user/keys/claim` payload.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let acceptor = TcpListener::new("127.0.0.1:0")
        .rustls(RustlsConfig::new(
            Keycert::new().cert(tls_fixture::CERT).key(tls_fixture::KEY),
        ))
        .bind()
        .await;
    let peer_addr = acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();
    let remote_server = format!("127.0.0.1:{}", peer_addr.port());
    let peer_requests = Arc::new(Mutex::new(Vec::new()));
    let peer_handler = MaliciousKeyPeer {
        remote_name: remote_server.clone(),
        requests: peer_requests.clone(),
    };
    let peer_task = tokio::spawn(
        Server::new(acceptor).serve(
            Router::new().push(
                Router::with_path("{**rest}")
                    .get(peer_handler.clone())
                    .post(peer_handler),
            ),
        ),
    );

    // 2. Start a loopback OIDC IdP returning a multi-byte UTF-8 subject without `name`/`email`.
    let idp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let idp_issuer = format!("http://{}", idp_listener.local_addr().unwrap());
    let idp_exchanges = Arc::new(AtomicUsize::new(0));
    let seen_exchanges = idp_exchanges.clone();
    let idp_origin = idp_issuer.clone();
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &rng,
    )
    .unwrap();
    let encoding_key = jsonwebtoken::EncodingKey::from_ec_der(pkcs8.as_ref());
    let mut jwk =
        jsonwebtoken::jwk::Jwk::from_encoding_key(&encoding_key, jsonwebtoken::Algorithm::ES256)
            .unwrap();
    jwk.common.key_id = Some("fed-review-kid".to_owned());
    jwk.common.public_key_use = Some(jsonwebtoken::jwk::PublicKeyUse::Signature);
    let jwks_doc = serde_json::to_value(jsonwebtoken::jwk::JwkSet { keys: vec![jwk] }).unwrap();
    let idp_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = idp_listener.accept().await else {
                break;
            };
            let mut request = Vec::new();
            loop {
                let mut chunk = [0; 4096];
                let count = stream.read(&mut chunk).await.unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                let Some(end) = request.windows(4).position(|value| value == b"\r\n\r\n") else {
                    continue;
                };
                let header = String::from_utf8_lossy(&request[..end]);
                let length = header
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request);
            let response = if request.starts_with("GET /.well-known/openid-configuration ") {
                json!({
                    "issuer": idp_origin,
                    "authorization_endpoint": format!("{idp_origin}/authorize"),
                    "token_endpoint": format!("{idp_origin}/token"),
                    "userinfo_endpoint": format!("{idp_origin}/userinfo"),
                    "jwks_uri": format!("{idp_origin}/jwks"),
                })
            } else if request.starts_with("GET /jwks ") {
                jwks_doc.clone()
            } else if request.starts_with("POST /token ") {
                let (_, body) = request.split_once("\r\n\r\n").unwrap_or(("", ""));
                let code = url::form_urlencoded::parse(body.as_bytes())
                    .find(|(k, _)| k == "code")
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default();
                let nonce = code.strip_prefix("valid-code:").unwrap_or("");
                let now_secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
                header.kid = Some("fed-review-kid".to_owned());
                let id_token = jsonwebtoken::encode(
                    &header,
                    &json!({
                        "iss": idp_origin,
                        "sub": "1234567é-sub",
                        "aud": "palpo-test",
                        "exp": now_secs + 300,
                        "iat": now_secs,
                        "nonce": nonce,
                    }),
                    &encoding_key,
                )
                .unwrap();
                seen_exchanges.fetch_add(1, Ordering::SeqCst);
                json!({
                    "access_token": "idp-direct-token",
                    "token_type": "Bearer",
                    "expires_in": 300,
                    "id_token": id_token,
                })
            } else {
                json!({
                    "sub": "1234567é-sub"
                })
            }
            .to_string();
            let header = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                response.len()
            );
            let _ = stream.write_all(header.as_bytes()).await;
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": LOCAL,
                "db": { "url": "unused-test-config" },
                "federation": { "enable": true },
                "ip_range_denylist": [],
                "allow_invalid_tls_certificates": true,
                "auto_join_rooms": [],
                "oidc": {
                    "enable": true,
                    "allow_registration": true,
                    "require_email_verified": false,
                    "sso_allowed_redirect_origins": ["https://client.example"],
                    "providers": {
                        "test": {
                            "issuer": idp_issuer,
                            "client_id": "palpo-test",
                            "client_secret": "test-secret",
                            "redirect_uri": "https://example.org/_matrix/client/oidc/callback"
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

    // Seed local user + device + keys.
    let local_user = UserId::parse(format!("@local:{LOCAL}")).unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: local_user.clone(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: true,
        localpart: local_user.localpart().to_owned(),
        server_name: local_user.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::user::ensure_profile_exists(&local_user)
        .await
        .unwrap();
    let local_device = OwnedDeviceId::from("LOCAL_DEV");
    data::user::device::create_device(&local_user, &local_device, LOCAL_TOKEN, None, None)
        .await
        .unwrap();

    // Seed remote federation signing keys for `attacker.example`.
    let attacker_server = ServerName::parse(ATTACKER_ORIGIN).unwrap();
    let attacker_key =
        Ed25519KeyPair::from_der(&Ed25519KeyPair::generate().unwrap(), "pr3".into()).unwrap();
    let mut signing_keys = ServerSigningKeys::new(
        attacker_server,
        UnixMillis(UnixMillis::now().0 + 86_400_000),
    );
    signing_keys.verify_keys.insert(
        "ed25519:pr3".try_into().unwrap(),
        VerifyKey::from_bytes(attacker_key.public_key().to_vec()),
    );
    crate::server_key::seed_verified_keys(signing_keys, &attacker_key).await;

    let service = Service::new(crate::routing::root());

    // Upload identity keys and two one-time keys for `@local:example.org`.
    let device_pair =
        Ed25519KeyPair::from_der(&Ed25519KeyPair::generate().unwrap(), "LOCAL_DEV".into()).unwrap();
    let device_public = crate::core::serde::Base64::<crate::core::serde::base64::Standard, _>::new(
        device_pair.public_key(),
    )
    .encode();
    let mut device_keys: CanonicalJsonObject = serde_json::from_value(json!({
        "user_id": local_user,
        "device_id": "LOCAL_DEV",
        "algorithms": ["m.olm.v1.curve25519-aes-sha2"],
        "keys": {
            "curve25519:LOCAL_DEV": device_public.clone(),
            "ed25519:LOCAL_DEV": device_public
        }
    }))
    .unwrap();
    sign_json(local_user.as_str(), &device_pair, &mut device_keys).unwrap();
    let (status, upload_body) = send_json(
        TestClient::post("http://localhost/_matrix/client/v3/keys/upload")
            .add_header("Authorization", format!("Bearer {LOCAL_TOKEN}"), true)
            .json(&json!({
                "device_keys": device_keys,
                "one_time_keys": {
                    "signed_curve25519:otk1": {
                        "key": "bG9jYWxfb3RrMQ",
                        "signatures": {
                            (local_user.as_str()): {
                                "ed25519:LOCAL_DEV": "c2lnMQ"
                            }
                        }
                    },
                    "signed_curve25519:otk2": {
                        "key": "bG9jYWxfb3RrMg",
                        "signatures": {
                            (local_user.as_str()): {
                                "ed25519:LOCAL_DEV": "c2lnMg"
                            }
                        }
                    }
                }
            })),
        &service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{upload_body}");
    assert_eq!(upload_body["one_time_key_counts"]["signed_curve25519"], 2);

    // 3. Federation S2S `/user/keys/query` and `/user/keys/claim` MUST reject foreign users with
    //    400 M_INVALID_PARAM and make ZERO outbound requests, without consuming local keys.
    let foreign_user = format!("@victim:{remote_server}");
    for version in ["v1", "v2"] {
        for query_payload in [
            json!({ "device_keys": { (&foreign_user): [] } }),
            json!({ "device_keys": { (local_user.as_str()): [], (&foreign_user): [] } }),
        ] {
            let (status, body) = send_json(
                signed_federation_req(
                    &attacker_key,
                    &format!("/_matrix/federation/{version}/user/keys/query"),
                    Some(&query_payload),
                ),
                &service,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["errcode"], "M_INVALID_PARAM", "{body}");
        }

        for claim_payload in [
            json!({
                "one_time_keys": {
                    (&foreign_user): { "REMOTE_OK": "signed_curve25519" }
                }
            }),
            json!({
                "one_time_keys": {
                    (local_user.as_str()): { "LOCAL_DEV": "signed_curve25519" },
                    (&foreign_user): { "REMOTE_OK": "signed_curve25519" }
                }
            }),
        ] {
            let (status, body) = send_json(
                signed_federation_req(
                    &attacker_key,
                    &format!("/_matrix/federation/{version}/user/keys/claim"),
                    Some(&claim_payload),
                ),
                &service,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["errcode"], "M_INVALID_PARAM", "{body}");
        }
    }
    assert!(
        peer_requests.lock().unwrap().is_empty(),
        "S2S key endpoints must never proxy requests to third-party servers"
    );
    assert_eq!(
        data::user::count_one_time_keys(&local_user, &local_device)
            .await
            .unwrap()
            .get(&crate::core::DeviceKeyAlgorithm::SignedCurve25519)
            .copied(),
        Some(2),
        "rejected mixed S2S claim must not deplete local one-time keys"
    );

    // Positive control: valid S2S query and claim for `@local:example.org` succeed.
    let (status, query_res) = send_json(
        signed_federation_req(
            &attacker_key,
            "/_matrix/federation/v1/user/keys/query",
            Some(&json!({ "device_keys": { (local_user.as_str()): [] } })),
        ),
        &service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{query_res}");
    assert!(query_res["device_keys"][local_user.as_str()]["LOCAL_DEV"].is_object());

    let (status, claim_res) = send_json(
        signed_federation_req(
            &attacker_key,
            "/_matrix/federation/v1/user/keys/claim",
            Some(&json!({
                "one_time_keys": {
                    (local_user.as_str()): { "LOCAL_DEV": "signed_curve25519" }
                }
            })),
        ),
        &service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{claim_res}");
    assert_eq!(
        claim_res["one_time_keys"][local_user.as_str()]["LOCAL_DEV"]["signed_curve25519:otk1"]["key"],
        "bG9jYWxfb3RrMQ"
    );

    // 4. Federation S2S `GET /_matrix/federation/v1/user/devices/{user_id}` enforces local domain
    //    (400) and local account existence (404).
    let encoded_foreign = urlencoding_user(&foreign_user);
    let (status, body) = send_json(
        signed_federation_req(
            &attacker_key,
            &format!("/_matrix/federation/v1/user/devices/{encoded_foreign}"),
            None,
        ),
        &service,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["errcode"], "M_INVALID_PARAM", "{body}");

    let encoded_missing = urlencoding_user("@nonexistent:example.org");
    let (status, body) = send_json(
        signed_federation_req(
            &attacker_key,
            &format!("/_matrix/federation/v1/user/devices/{encoded_missing}"),
            None,
        ),
        &service,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["errcode"], "M_NOT_FOUND", "{body}");

    let encoded_local = urlencoding_user(local_user.as_str());
    let (status, body) = send_json(
        signed_federation_req(
            &attacker_key,
            &format!("/_matrix/federation/v1/user/devices/{encoded_local}"),
            None,
        ),
        &service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["devices"][0]["device_id"], "LOCAL_DEV");
    assert!(peer_requests.lock().unwrap().is_empty());

    // 5. Client `POST /_matrix/client/v3/keys/claim` strips spoofed local/third-party users,
    //    unrequested devices, and wrong algorithms returned by a malicious remote server.
    let remote_alice = format!("@alice:{remote_server}");
    let (status, client_claim) = send_json(
        TestClient::post("http://localhost/_matrix/client/v3/keys/claim")
            .add_header("Authorization", format!("Bearer {LOCAL_TOKEN}"), true)
            .json(&json!({
                "one_time_keys": {
                    (local_user.as_str()): { "LOCAL_DEV": "signed_curve25519" },
                    (&remote_alice): { "REMOTE_OK": "signed_curve25519" }
                }
            })),
        &service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{client_claim}");
    assert_eq!(peer_requests.lock().unwrap().len(), 1);
    assert_eq!(
        client_claim["one_time_keys"][local_user.as_str()]["LOCAL_DEV"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        client_claim["one_time_keys"][local_user.as_str()]["LOCAL_DEV"]["signed_curve25519:otk2"]["key"],
        "bG9jYWxfb3RrMg",
        "remote peer must not overwrite local user's claimed one-time key"
    );
    assert!(
        client_claim["one_time_keys"]
            .get("@third:other.example")
            .is_none()
    );
    let remote_devices = client_claim["one_time_keys"][&remote_alice]
        .as_object()
        .unwrap();
    assert_eq!(remote_devices.len(), 1);
    let remote_keys = remote_devices["REMOTE_OK"].as_object().unwrap();
    assert_eq!(remote_keys.len(), 1);
    assert_eq!(
        remote_keys["signed_curve25519:remote_valid"]["key"],
        "cmVtb3RlX3ZhbGlk"
    );
    assert!(client_claim["failures"][&remote_server].is_object());

    // 6. Client `POST /_matrix/client/v3/search` with `{"search_categories":{}}` returns 200 OK.
    let (status, search_body) = send_json(
        TestClient::post("http://localhost/_matrix/client/v3/search")
            .add_header("Authorization", format!("Bearer {LOCAL_TOKEN}"), true)
            .json(&json!({ "search_categories": {} })),
        &service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{search_body}");
    assert_eq!(search_body, json!({ "search_categories": {} }));

    // 7. OIDC callback rejects unsigned/tampered cookies with 401, handles multi-byte UTF-8 state
    //    without panicking, and clears `oidc_session` on direct callback completion.
    let auth_res = send_raw(
        TestClient::get("http://localhost/_matrix/client/oidc/auth?provider=test"),
        &service,
    )
    .await;
    assert_eq!(auth_res.status_code, Some(StatusCode::FOUND));
    let auth_location = Url::parse(auth_res.headers()["location"].to_str().unwrap()).unwrap();
    let expected_state = auth_location
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let expected_nonce = auth_location
        .query_pairs()
        .find(|(k, _)| k == "nonce")
        .unwrap()
        .1
        .into_owned();
    let set_cookie = auth_res.headers()["set-cookie"].to_str().unwrap();
    assert!(set_cookie.contains("Path=/_matrix/client"), "{set_cookie}");
    let signed_cookie = set_cookie.split(';').next().unwrap().to_owned();
    assert!(
        signed_cookie.starts_with("oidc_session=s1."),
        "{signed_cookie}"
    );

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let unsigned_json_cookie = cookie::Cookie::new(
        "oidc_session",
        json!({
            "state": expected_state,
            "code_verifier": null,
            "provider": "test",
            "created_at": now_secs
        })
        .to_string(),
    )
    .encoded()
    .to_string();
    let (_, sig_part) = signed_cookie.rsplit_once('.').unwrap();
    let tampered_cookie = format!("oidc_session=s1.e30.{sig_part}");
    for bad_cookie in [unsigned_json_cookie, tampered_cookie] {
        let mut cb_url = Url::parse("http://localhost/_matrix/client/oidc/callback").unwrap();
        cb_url
            .query_pairs_mut()
            .append_pair("code", "valid-code")
            .append_pair("state", &expected_state);
        let (status, body) = send_json(
            TestClient::get(cb_url).add_header("Cookie", bad_cookie, true),
            &service,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["errcode"], "M_UNAUTHORIZED", "{body}");
    }
    assert_eq!(idp_exchanges.load(Ordering::SeqCst), 0);

    let mut utf8_cb_url = Url::parse("http://localhost/_matrix/client/oidc/callback").unwrap();
    utf8_cb_url
        .query_pairs_mut()
        .append_pair("code", "x")
        .append_pair("state", "éaaaaaaa");
    let (status, body) = send_json(
        TestClient::get(utf8_cb_url).add_header("Cookie", signed_cookie.clone(), true),
        &service,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
    assert_eq!(idp_exchanges.load(Ordering::SeqCst), 0);

    let mut valid_cb_url = Url::parse("http://localhost/_matrix/client/oidc/callback").unwrap();
    valid_cb_url
        .query_pairs_mut()
        .append_pair("code", &format!("valid-code:{expected_nonce}"))
        .append_pair("state", &expected_state);
    let mut valid_cb_res = send_raw(
        TestClient::get(valid_cb_url).add_header("Cookie", signed_cookie, true),
        &service,
    )
    .await;
    assert_eq!(valid_cb_res.status_code, Some(StatusCode::OK));
    let cleared_cookie = valid_cb_res.headers()["set-cookie"].to_str().unwrap();
    assert!(
        cleared_cookie.starts_with("oidc_session=;"),
        "{cleared_cookie}"
    );
    assert!(cleared_cookie.contains("Max-Age=0"), "{cleared_cookie}");
    assert!(
        cleared_cookie.contains("Path=/_matrix/client"),
        "{cleared_cookie}"
    );
    let oidc_login = valid_cb_res.take_json::<Value>().await.unwrap();
    let created_oidc_user = UserId::parse(oidc_login["user_id"].as_str().unwrap()).unwrap();
    assert_eq!(
        data::user::display_name(&created_oidc_user)
            .await
            .unwrap()
            .as_deref(),
        Some("User 1234567")
    );
    assert_eq!(idp_exchanges.load(Ordering::SeqCst), 1);

    peer_task.abort();
    idp_task.abort();
}

fn urlencoding_user(user_id: &str) -> String {
    user_id.replace('@', "%40").replace(':', "%3A")
}
