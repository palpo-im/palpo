//! End-to-end PostgreSQL HTTP regression tests for PR 12:
//! - Appservice room alias `{}` deserialization, Bearer `hs_token` auth, non-200 handling, and
//!   federation `/query/directory` fallback
//! - `/search` pre-join visibility `count` leak prevention, pagination under invisible hits, FTS
//!   dictionary consistency, and `m.replace` edit re-indexing
//! - `POST /keys/query` local cache fallback on remote failure, `self_signing_keys` persistence,
//!   and third-party signature stripping
//! - `GET /_matrix/client/v3/notifications` pagination, `only=highlight`, redactions, and receipts

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use diesel::prelude::*;
use horme::RunQueryDsl;
use salvo::conn::Acceptor;
use salvo::conn::rustls::{Keycert, RustlsConfig};
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use crate::core::appservice::Registration;
use crate::core::federation::discovery::{ServerSigningKeys, VerifyKey};
use crate::core::serde::CanonicalJsonObject;
use crate::core::signatures::{self, Ed25519KeyPair};
use crate::core::{
    OwnedDeviceId, OwnedEventId, OwnedRoomAliasId, OwnedRoomId, OwnedUserId, RoomAliasId, RoomId,
    UnixMillis, UserId,
};
use crate::server_key::test_fixture as tls_fixture;
use crate::{config, data};

const LOCAL_SERVER: &str = "pr12-review.example";
const AS_HS_TOKEN: &str = "pr12-hs-secret-token";
const AS_TOKEN: &str = "pr12-as-secret-token";

struct RunningServer(tokio::task::JoinHandle<()>);
impl Drop for RunningServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn generate_pair(version: &str) -> Ed25519KeyPair {
    Ed25519KeyPair::from_der(&Ed25519KeyPair::generate().unwrap(), version.into()).unwrap()
}

fn sign_value(mut raw: Value, server: &str, pair: &Ed25519KeyPair) -> Value {
    let mut object: CanonicalJsonObject = serde_json::from_value(raw.take()).unwrap();
    signatures::sign_json(server, pair, &mut object).unwrap();
    serde_json::to_value(object).unwrap()
}

fn server_key_document(server: &str, pair: &Ed25519KeyPair, until: u64) -> Value {
    let mut keys = ServerSigningKeys::new(server.try_into().unwrap(), UnixMillis(until));
    keys.verify_keys.insert(
        format!("ed25519:{}", pair.version()).try_into().unwrap(),
        VerifyKey::from_bytes(pair.public_key().to_vec()),
    );
    sign_value(serde_json::to_value(keys).unwrap(), server, pair)
}

async fn client_req(
    service: &Service,
    token: &str,
    request: RequestBuilder,
) -> (StatusCode, Value) {
    let router = service.router();
    let request = request.add_header("authorization", format!("Bearer {token}"), true);
    tokio::spawn(async move {
        let mut response = request.send(router).await;
        (
            response.status_code.unwrap(),
            response.take_json().await.unwrap(),
        )
    })
    .await
    .unwrap()
}

async fn client_ok(service: &Service, token: &str, request: RequestBuilder) -> Value {
    let (status, body) = client_req(service, token, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn federation_get(
    service: &Service,
    origin: &str,
    pair: &Ed25519KeyPair,
    uri: &str,
) -> (StatusCode, Value) {
    let signed_req = sign_value(
        json!({
            "method": "GET",
            "uri": uri,
            "origin": origin,
            "destination": LOCAL_SERVER,
        }),
        origin,
        pair,
    );
    let key_id = format!("ed25519:{}", pair.version());
    let sig = signed_req["signatures"][origin][&key_id].as_str().unwrap();
    let auth_header = format!(
        "X-Matrix origin=\"{origin}\",destination=\"{LOCAL_SERVER}\",key=\"{key_id}\",sig=\"{sig}\""
    );
    let router = service.router();
    let url = format!("http://localhost{uri}");
    tokio::spawn(async move {
        let mut response = TestClient::get(url)
            .add_header("authorization", auth_header, true)
            .send(router)
            .await;
        (
            response.status_code.unwrap(),
            response.take_json().await.unwrap(),
        )
    })
    .await
    .unwrap()
}

async fn make_user(name: &str) -> OwnedUserId {
    let user = UserId::parse(format!("@{name}:{LOCAL_SERVER}")).unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: user.clone(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: true,
        localpart: name.into(),
        server_name: user.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::user::ensure_profile_exists(&user).await.unwrap();
    data::user::device::create_device(&user, &OwnedDeviceId::from("DEV1"), name, None, None)
        .await
        .unwrap();
    crate::user::get_push_rules(&user).await.unwrap();
    user
}

async fn send_msg(
    service: &Service,
    token: &str,
    room: &RoomId,
    txn: &str,
    content: Value,
) -> OwnedEventId {
    let res = client_ok(
        service,
        token,
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room}/send/m.room.message/{txn}"
        ))
        .json(&content),
    )
    .await;
    res["event_id"].as_str().unwrap().try_into().unwrap()
}

fn decode_percent(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

#[derive(Clone)]
struct BridgeMock {
    client_room: OwnedRoomId,
    federation_room: OwnedRoomId,
    bridge_user: OwnedUserId,
    observed: Arc<Mutex<Vec<(String, String, Option<String>, Option<String>)>>>,
}

#[async_trait::async_trait]
impl Handler for BridgeMock {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        let method = req.method().as_str().to_owned();
        let path = req.uri().path().to_owned();
        let auth = req
            .headers()
            .get(reqwest::header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .map(ToOwned::to_owned);
        let query_token = req.query::<String>("access_token");
        self.observed.lock().unwrap().push((
            method.clone(),
            path.clone(),
            auth.clone(),
            query_token.clone(),
        ));

        if method != "GET"
            || auth.as_deref() != Some(&format!("Bearer {AS_HS_TOKEN}"))
            || query_token.as_deref() != Some(AS_HS_TOKEN)
        {
            res.status_code(StatusCode::UNAUTHORIZED);
            res.render(Json(json!({"errcode": "M_UNAUTHORIZED"})));
            return;
        }

        let Some(encoded_alias) = path.strip_prefix("/bridge/_matrix/app/v1/rooms/") else {
            res.status_code(StatusCode::NOT_FOUND);
            res.render(Json(json!({"errcode": "M_NOT_FOUND"})));
            return;
        };
        let decoded = decode_percent(encoded_alias);
        let Ok(alias_id) = RoomAliasId::parse(&decoded) else {
            res.status_code(StatusCode::BAD_REQUEST);
            res.render(Json(json!({"errcode": "M_INVALID_PARAM"})));
            return;
        };

        match alias_id.alias() {
            "irc_client" | "irc_fed" => {
                let room_id = if alias_id.alias() == "irc_client" {
                    self.client_room.clone()
                } else {
                    self.federation_room.clone()
                };
                crate::room::set_alias(room_id, alias_id, &self.bridge_user)
                    .await
                    .unwrap();
                res.status_code(StatusCode::OK);
                res.render(Json(json!({})));
            }
            "irc_error" => {
                // Non-200 status with `{}` JSON body must never be treated as claimed.
                res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
                res.render(Json(json!({})));
            }
            _ => {
                res.status_code(StatusCode::NOT_FOUND);
                res.render(Json(
                    json!({"errcode": "M_NOT_FOUND", "error": "Room alias not found"}),
                ));
            }
        }
    }
}

#[derive(Clone)]
struct RemotePeerMock {
    bootstrap: Value,
    key_query_response: Arc<Mutex<Option<Value>>>,
}

#[async_trait::async_trait]
impl Handler for RemotePeerMock {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        if req.uri().path() == "/_matrix/key/v2/server" {
            res.render(Json(self.bootstrap.clone()));
            return;
        }
        if req.uri().path() == "/_matrix/federation/v1/user/keys/query" {
            match self.key_query_response.lock().unwrap().clone() {
                Some(payload) => {
                    res.status_code(StatusCode::OK);
                    res.render(Json(payload));
                }
                None => {
                    res.status_code(StatusCode::BAD_GATEWAY);
                    res.render(Json(
                        json!({"errcode": "M_UNKNOWN", "error": "remote homeserver unavailable"}),
                    ));
                }
            }
            return;
        }
        res.status_code(StatusCode::NOT_FOUND);
        res.render(Json(json!({"errcode": "M_NOT_FOUND"})));
    }
}

#[test]
#[ignore = "requires an empty dedicated PostgreSQL instance via PALPO_TEST_DATABASE_URL"]
fn review_appservice_alias_search_visibility_key_cache_and_notifications() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_review_case());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn run_review_case() {
    crate::test_database::init();

    // Start programmable TLS remote homeserver for federation `/query/directory` auth &
    // `/user/keys/query`.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let remote_acceptor = TcpListener::new("127.0.0.1:0")
        .rustls(RustlsConfig::new(
            Keycert::new().cert(tls_fixture::CERT).key(tls_fixture::KEY),
        ))
        .bind()
        .await;
    let remote_addr = remote_acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();
    let remote_server_name = format!("localhost:{}", remote_addr.port());
    let remote_pair = generate_pair("remote1");
    let now_ms = UnixMillis::now().0;
    let bootstrap_doc = server_key_document(&remote_server_name, &remote_pair, now_ms + 300_000);
    let remote_user = format!("@dana:{remote_server_name}");
    let remote_third_party = format!("@mallory:{remote_server_name}");
    let initial_remote_keys = json!({
        "device_keys": {
            (&remote_user): {
                "DEV_DANA": {
                    "user_id": &remote_user,
                    "device_id": "DEV_DANA",
                    "algorithms": ["m.olm.v1.curve25519-aes-sha2", "m.megolm.v1.aes-sha2"],
                    "keys": {
                        "curve25519:DEV_DANA": "Y3VydmUyNTUxOVRlc3RLZXk",
                        "ed25519:DEV_DANA": "ZWQyNTUxOVRlc3RLZXk"
                    },
                    "signatures": {
                        (&remote_user): {
                            "ed25519:DEV_DANA": "ZGV2aWNlU2lnbmF0dXJl"
                        }
                    }
                }
            }
        },
        "master_keys": {
            (&remote_user): {
                "user_id": &remote_user,
                "usage": ["master"],
                "keys": {
                    "ed25519:master_dana": "bWFzdGVyS2V5QmFzZTY0"
                },
                "signatures": {
                    (&remote_user): {
                        "ed25519:DEV_DANA": "c2VsZlNpZ01hc3Rlcg"
                    },
                    (&remote_third_party): {
                        "ed25519:msk_mallory": "dGhpcmRQYXJ0eVNpZ01hc3Rlcg"
                    }
                }
            }
        },
        "self_signing_keys": {
            (&remote_user): {
                "user_id": &remote_user,
                "usage": ["self_signing"],
                "keys": {
                    "ed25519:ssk_dana": "c2VsZlNpZ25pbmdLZXlCYXNlNjQ"
                },
                "signatures": {
                    (&remote_user): {
                        "ed25519:master_dana": "c2VsZlNpZ1NlbGZTaWduaW5n"
                    },
                    (&remote_third_party): {
                        "ed25519:usk_mallory": "dGhpcmRQYXJ0eVNpZ1NlbGZTaWduaW5n"
                    }
                }
            }
        }
    });
    let key_query_state = Arc::new(Mutex::new(Some(initial_remote_keys)));
    let remote_mock = RemotePeerMock {
        bootstrap: bootstrap_doc,
        key_query_response: Arc::clone(&key_query_state),
    };
    let _remote_guard = RunningServer(tokio::spawn(
        Server::new(remote_acceptor).serve(Router::with_path("{*path}").goal(remote_mock)),
    ));

    config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": LOCAL_SERVER,
                "db": {"url": "unused"},
                "auto_join_rooms": [],
                "federation": {"enable": true},
                "trusted_servers": [&remote_server_name],
                "query_trusted_key_servers_first": false,
                "ip_range_denylist": [],
                "allow_invalid_tls_certificates": true,
                "presence": {"allow_local": false, "allow_incoming": false, "allow_outgoing": false},
                "http_client": {"federation_retries": 0},
                "request_conn_timeout": 1000,
                "request_timeout": 1000,
                "request_total_timeout": 2000,
                "rc_message": {"per_second": 10000, "burst": 1000}
            }))
            .unwrap(),
        )
        .unwrap();

    let (wakeups, _receiver) = tokio::sync::mpsc::channel(4096);
    crate::sending::MPSC_SENDER.set(wakeups).unwrap();

    // Force non-English session default_text_search_config on the DB so FTS queries
    // that omit `'english'` fail to stem English words stored with `to_tsvector('english', ...)`.
    diesel::sql_query(
        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET default_text_search_config = ''pg_catalog.simple''', current_database()); END $$;",
    )
    .execute(&mut data::db())
    .await
    .unwrap();
    diesel::sql_query("SET default_text_search_config = 'pg_catalog.simple'")
        .execute(&mut data::db())
        .await
        .unwrap();

    let alice = make_user("alice").await;
    let bob = make_user("bob").await;
    let bridge_user = UserId::parse(format!("@ircbot:{LOCAL_SERVER}")).unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: bridge_user.clone(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: true,
        localpart: "ircbot".into(),
        server_name: bridge_user.server_name().to_owned(),
        appservice_id: Some("irc-bridge".into()),
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::user::ensure_profile_exists(&bridge_user)
        .await
        .unwrap();

    let service = Service::new(crate::routing::root());

    // -------------------------------------------------------------------------
    // 1. Appservice room alias query (`{}` body, Bearer hs_token, 404/500, federation
    //    /query/directory)
    // -------------------------------------------------------------------------
    let bridge_listener = TcpListener::new("127.0.0.1:0").bind().await;
    let bridge_addr = bridge_listener.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();
    let registration: Registration = serde_json::from_value(json!({
        "id": "irc-bridge",
        "url": format!("http://{bridge_addr}/bridge"),
        "as_token": AS_TOKEN,
        "hs_token": AS_HS_TOKEN,
        "sender_localpart": "ircbot",
        "namespaces": {
            "users": [{"exclusive": true, "regex": format!("@irc_.*:{LOCAL_SERVER}")}],
            "aliases": [{"exclusive": true, "regex": format!("#irc_.*:{LOCAL_SERVER}")}]
        }
    }))
    .unwrap();
    crate::appservice::register_appservice(registration)
        .await
        .unwrap();

    // Keep room creation outside the bridge's one-second HTTP read budget.
    // Only the callback may claim an alias, so both lookups still need the bridge.
    async fn create_bridge_room(service: &Service) -> OwnedRoomId {
        let created = client_ok(
            service,
            AS_TOKEN,
            TestClient::post("http://localhost/_matrix/client/v3/createRoom")
                .json(&json!({"room_version":"11","visibility":"public"})),
        )
        .await;
        created["room_id"].as_str().unwrap().try_into().unwrap()
    }
    let client_room = create_bridge_room(&service).await;
    let federation_room = create_bridge_room(&service).await;
    let observed_as_calls = Arc::new(Mutex::new(Vec::new()));
    let bridge_mock = BridgeMock {
        client_room: client_room.clone(),
        federation_room: federation_room.clone(),
        bridge_user,
        observed: Arc::clone(&observed_as_calls),
    };
    let _bridge_guard = RunningServer(tokio::spawn(
        Server::new(bridge_listener).serve(Router::with_path("{*path}").goal(bridge_mock)),
    ));

    // Client directory lookup resolves appservice `{}` 200 OK response and sends Bearer hs_token.
    let client_alias_body = client_ok(
        &service,
        "alice",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/directory/room/%23irc_client%3A{LOCAL_SERVER}"
        )),
    )
    .await;
    let bridged_client_room: OwnedRoomId = client_alias_body["room_id"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();
    assert!(
        client_alias_body["servers"]
            .as_array()
            .unwrap()
            .contains(&json!(LOCAL_SERVER))
    );

    // Unknown appservice alias (404) and 500 error with `{}` body both return 404 M_NOT_FOUND.
    for missing in ["irc_missing", "irc_error"] {
        let (status, err_body) = client_req(
            &service,
            "alice",
            TestClient::get(format!(
                "http://localhost/_matrix/client/v3/directory/room/%23{missing}%3A{LOCAL_SERVER}"
            )),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{missing}: {err_body}");
        assert_eq!(err_body["errcode"], "M_NOT_FOUND");
    }

    // Federation `/_matrix/federation/v1/query/directory` resolves local appservice aliases too!
    let (fed_status, fed_dir_body) = federation_get(
        &service,
        &remote_server_name,
        &remote_pair,
        &format!("/_matrix/federation/v1/query/directory?room_alias=%23irc_fed%3A{LOCAL_SERVER}"),
    )
    .await;
    assert_eq!(fed_status, StatusCode::OK, "{fed_dir_body}");
    let bridged_fed_room: OwnedRoomId = fed_dir_body["room_id"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(bridged_client_room, client_room);
    assert_eq!(bridged_fed_room, federation_room);
    assert_ne!(bridged_client_room, bridged_fed_room);
    assert!(
        fed_dir_body["servers"]
            .as_array()
            .unwrap()
            .contains(&json!(LOCAL_SERVER))
    );

    // Federation `/query/directory` returns 404 M_NOT_FOUND for unclaimed local and foreign
    // aliases.
    for alias_query in [
        format!("%23irc_unknown_fed%3A{LOCAL_SERVER}"),
        "%23foreign_room%3Aother.example".to_owned(),
    ] {
        let (status, body) = federation_get(
            &service,
            &remote_server_name,
            &remote_pair,
            &format!("/_matrix/federation/v1/query/directory?room_alias={alias_query}"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{alias_query}: {body}");
        assert_eq!(body["errcode"], "M_NOT_FOUND");
    }

    {
        let calls = observed_as_calls.lock().unwrap();
        assert!(calls.len() >= 4);
        for (method, path, auth, query_token) in calls.iter() {
            assert_eq!(method, "GET");
            assert!(path.starts_with("/bridge/_matrix/app/v1/rooms/%23irc_"));
            assert_eq!(auth.as_deref(), Some(&*format!("Bearer {AS_HS_TOKEN}")));
            assert_eq!(query_token.as_deref(), Some(AS_HS_TOKEN));
        }
    }

    // -------------------------------------------------------------------------
    // 2. `/search` pre-join visibility count leak, pagination, FTS stemming & `m.replace` edits
    // -------------------------------------------------------------------------
    let created_room = client_ok(
        &service,
        "alice",
        TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
            "room_version": "11",
            "preset": "private_chat"
        })),
    )
    .await;
    let room_id: OwnedRoomId = created_room["room_id"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();

    client_ok(
        &service,
        "alice",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_id}/state/m.room.history_visibility"
        ))
        .json(&json!({"history_visibility": "joined"})),
    )
    .await;

    // Pre-join secret messages with higher term frequency so they outrank post-join hits in Rank
    // order.
    for i in 0..3 {
        send_msg(
            &service,
            "alice",
            &room_id,
            &format!("pre-secret-{i}"),
            json!({
                "msgtype": "m.text",
                "body": "classifiedneedle classifiedneedle classifiedneedle running"
            }),
        )
        .await;
    }

    // Invite and join Bob AFTER the secret messages were sent.
    client_ok(
        &service,
        "alice",
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_id}/invite"
        ))
        .json(&json!({"user_id": &bob})),
    )
    .await;
    client_ok(
        &service,
        "bob",
        TestClient::post(format!("http://localhost/_matrix/client/v3/join/{room_id}"))
            .json(&json!({})),
    )
    .await;

    // Bob MUST see `count: 0` and empty `results` for pre-join hits (no count side-channel!).
    let pre_join_search = client_ok(
        &service,
        "bob",
        TestClient::post("http://localhost/_matrix/client/v3/search").json(&json!({
            "search_categories": {
                "room_events": {
                    "search_term": "classifiedneedle"
                }
            }
        })),
    )
    .await;
    assert_eq!(
        pre_join_search["search_categories"]["room_events"]["count"],
        0
    );
    assert_eq!(
        pre_join_search["search_categories"]["room_events"]["results"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert!(
        pre_join_search["search_categories"]["room_events"]
            .get("next_batch")
            .is_none()
    );

    // Alice can still see all 3 pre-join hits, and English stemming ("runs" -> "run") matches
    // "running" even though the DB default_text_search_config was set to 'pg_catalog.simple'!
    let alice_stem_search = client_ok(
        &service,
        "alice",
        TestClient::post("http://localhost/_matrix/client/v3/search").json(&json!({
            "search_categories": {
                "room_events": {
                    "search_term": "runs"
                }
            }
        })),
    )
    .await;
    assert_eq!(
        alice_stem_search["search_categories"]["room_events"]["count"],
        3
    );

    // Now send 3 post-join messages visible to Bob.
    let mut visible_ids = Vec::new();
    for i in 0..3 {
        let ev = send_msg(
            &service,
            "alice",
            &room_id,
            &format!("post-visible-{i}"),
            json!({
                "msgtype": "m.text",
                "body": format!("classifiedneedle postjoinitem{i}")
            }),
        )
        .await;
        visible_ids.push(ev);
    }

    // Bob searches with `limit: 2` in default Rank order (where the 3 invisible higher-rank hits
    // precede the 3 visible hits in the index!): page 1 MUST return 2 visible hits (not 0!),
    // `count` MUST be 3 (not 6!), and page 2 MUST return the 3rd visible hit with `next_batch:
    // None`.
    let bob_page1 = client_ok(
        &service,
        "bob",
        TestClient::post("http://localhost/_matrix/client/v3/search").json(&json!({
            "search_categories": {
                "room_events": {
                    "search_term": "classifiedneedle",
                    "filter": {"limit": 2}
                }
            }
        })),
    )
    .await;
    assert_eq!(bob_page1["search_categories"]["room_events"]["count"], 3);
    let page1_results = bob_page1["search_categories"]["room_events"]["results"]
        .as_array()
        .unwrap();
    assert_eq!(page1_results.len(), 2);
    let next_batch = bob_page1["search_categories"]["room_events"]["next_batch"]
        .as_str()
        .expect("page 1 must provide next_batch for 3rd visible hit");

    let bob_page2 = client_ok(
        &service,
        "bob",
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/search?next_batch={next_batch}"
        ))
        .json(&json!({
            "search_categories": {
                "room_events": {
                    "search_term": "classifiedneedle",
                    "filter": {"limit": 2}
                }
            }
        })),
    )
    .await;
    assert_eq!(bob_page2["search_categories"]["room_events"]["count"], 3);
    let page2_results = bob_page2["search_categories"]["room_events"]["results"]
        .as_array()
        .unwrap();
    assert_eq!(page2_results.len(), 1);
    assert!(
        bob_page2["search_categories"]["room_events"]
            .get("next_batch")
            .is_none()
    );

    let mut returned_visible: Vec<OwnedEventId> = page1_results
        .iter()
        .chain(page2_results.iter())
        .map(|r| {
            r["result"]["event_id"]
                .as_str()
                .unwrap()
                .try_into()
                .unwrap()
        })
        .collect();
    returned_visible.sort();
    let mut expected_visible = visible_ids.clone();
    expected_visible.sort();
    assert_eq!(returned_visible, expected_visible);

    // A full terminal page still has a cursor. Following it must terminate
    // with an empty page, without repeating the final result (including limit=1).
    for limit in [1, 3] {
        let request_body = json!({
            "search_categories": {"room_events": {
                "search_term": "classifiedneedle", "filter": {"limit": limit}
            }}
        });
        let mut cursor = None;
        let mut seen = BTreeSet::new();
        for _ in 0..=3 {
            let url = cursor.as_ref().map_or_else(
                || "http://localhost/_matrix/client/v3/search".to_owned(),
                |token| format!("http://localhost/_matrix/client/v3/search?next_batch={token}"),
            );
            let page = client_ok(&service, "bob", TestClient::post(url).json(&request_body)).await;
            let events = page["search_categories"]["room_events"]["results"]
                .as_array()
                .unwrap();
            let next = page["search_categories"]["room_events"]["next_batch"].as_str();
            if events.is_empty() {
                assert!(next.is_none());
                break;
            }
            assert_eq!(events.len(), limit);
            for event in events {
                assert!(seen.insert(event["result"]["event_id"].as_str().unwrap().to_owned()));
            }
            cursor = Some(
                next.expect("a full page must retain its continuation cursor")
                    .to_owned(),
            );
        }
        assert_eq!(seen.len(), 3);
    }

    // `m.replace` edit re-indexing and sender authorization check.
    let orig_msg = send_msg(
        &service,
        "alice",
        &room_id,
        "editable-orig",
        json!({
            "msgtype": "m.text",
            "body": "embarrassingtypo sharedanchor"
        }),
    )
    .await;

    // Forged `m.replace` from Bob (different sender) MUST NOT overwrite Alice's search index.
    send_msg(
        &service,
        "bob",
        &room_id,
        "forged-replace",
        json!({
            "msgtype": "m.text",
            "body": "* forgedhijack",
            "m.new_content": {
                "msgtype": "m.text",
                "body": "forgedhijack"
            },
            "m.relates_to": {
                "rel_type": "m.replace",
                "event_id": &orig_msg
            }
        }),
    )
    .await;

    for (term, expected_count) in [("embarrassingtypo", 1), ("forgedhijack", 0)] {
        let res = client_ok(
            &service,
            "bob",
            TestClient::post("http://localhost/_matrix/client/v3/search").json(&json!({
                "search_categories": {"room_events": {"search_term": term}}
            })),
        )
        .await;
        assert_eq!(
            res["search_categories"]["room_events"]["count"], expected_count,
            "term {term}"
        );
    }

    // Valid `m.replace` from Alice overwrites `$orig`'s indexed vector without duplicating rows.
    let edit_v1 = send_msg(
        &service,
        "alice",
        &room_id,
        "valid-replace",
        json!({
            "msgtype": "m.text",
            "body": "* fixedstatement sharedanchor",
            "m.new_content": {
                "msgtype": "m.text",
                "body": "fixedstatement sharedanchor"
            },
            "m.relates_to": {
                "rel_type": "m.replace",
                "event_id": &orig_msg
            }
        }),
    )
    .await;

    for (term, expected_count) in [
        ("embarrassingtypo", 0),
        ("fixedstatement", 1),
        ("sharedanchor", 1),
    ] {
        let res = client_ok(
            &service,
            "bob",
            TestClient::post("http://localhost/_matrix/client/v3/search").json(&json!({
                "search_categories": {"room_events": {"search_term": term}}
            })),
        )
        .await;
        assert_eq!(
            res["search_categories"]["room_events"]["count"], expected_count,
            "term {term}"
        );
        if expected_count == 1 {
            assert_eq!(
                res["search_categories"]["room_events"]["results"][0]["result"]["event_id"],
                orig_msg.as_str()
            );
        }
    }

    // Out-of-order older edit arriving later (simulating delayed federation / backfill) MUST NOT
    // roll the search vector backward over a newer valid edit (`edit_v2`).
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let edit_v2 = send_msg(
        &service,
        "alice",
        &room_id,
        "valid-replace-v2",
        json!({
            "msgtype": "m.text",
            "body": "* neweststatement sharedanchor",
            "m.new_content": {
                "msgtype": "m.text",
                "body": "neweststatement sharedanchor"
            },
            "m.relates_to": {
                "rel_type": "m.replace",
                "event_id": &orig_msg
            }
        }),
    )
    .await;
    let edit_v1_ts: i64 = crate::data::schema::events::table
        .find(&edit_v1)
        .select(crate::data::schema::events::origin_server_ts)
        .first(&mut data::db())
        .await
        .unwrap();
    let delayed_old_edit = send_msg(
        &service,
        "alice",
        &room_id,
        "delayed-old-replace",
        json!({
            "msgtype": "m.text",
            "body": "* stalebackfilledit sharedanchor",
            "m.new_content": {
                "msgtype": "m.text",
                "body": "stalebackfilledit sharedanchor"
            },
            "m.relates_to": {
                "rel_type": "m.replace",
                "event_id": &orig_msg
            }
        }),
    )
    .await;
    // Backdate `delayed_old_edit` to an older `origin_server_ts` and re-run `search::save_pdu`
    // as backfill/federation out-of-order ingestion does:
    diesel::update(crate::data::schema::events::table.find(&delayed_old_edit))
        .set(crate::data::schema::events::origin_server_ts.eq(edit_v1_ts - 10))
        .execute(&mut data::db())
        .await
        .unwrap();
    let delayed_pdu = crate::room::timeline::get_pdu(&delayed_old_edit)
        .await
        .unwrap();
    let delayed_json = crate::data::schema::event_datas::table
        .find(&delayed_old_edit)
        .select(crate::data::schema::event_datas::json_data)
        .first::<serde_json::Value>(&mut data::db())
        .await
        .unwrap();
    let delayed_canon: crate::core::serde::CanonicalJsonObject =
        serde_json::from_value(delayed_json).unwrap();
    crate::event::search::save_pdu(&delayed_pdu, &delayed_canon)
        .await
        .unwrap();

    for (term, expected_count) in [
        ("neweststatement", 1),
        ("stalebackfilledit", 0),
        ("fixedstatement", 0),
    ] {
        let res = client_ok(
            &service,
            "bob",
            TestClient::post("http://localhost/_matrix/client/v3/search").json(&json!({
                "search_categories": {"room_events": {"search_term": term}}
            })),
        )
        .await;
        assert_eq!(
            res["search_categories"]["room_events"]["count"], expected_count,
            "out-of-order edit term {term}"
        );
    }

    // Redacting `edit_v2` MUST rebuild `$orig`'s search vector to the previous latest valid edit
    // (`edit_v1`: `"fixedstatement"`), and redacting remaining edits reverts to `$orig`'s body!
    client_ok(
        &service,
        "alice",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_id}/redact/{edit_v2}/redact-edit-v2"
        ))
        .json(&json!({})),
    )
    .await;
    for (term, expected_count) in [("neweststatement", 0), ("fixedstatement", 1)] {
        let res = client_ok(
            &service,
            "bob",
            TestClient::post("http://localhost/_matrix/client/v3/search").json(&json!({
                "search_categories": {"room_events": {"search_term": term}}
            })),
        )
        .await;
        assert_eq!(
            res["search_categories"]["room_events"]["count"], expected_count,
            "after redacting edit_v2 term {term}"
        );
    }
    for remaining_edit in [&edit_v1, &delayed_old_edit] {
        client_ok(
            &service,
            "alice",
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{room_id}/redact/{remaining_edit}/redact-{remaining_edit}"
            ))
            .json(&json!({})),
        )
        .await;
    }
    for (term, expected_count) in [
        ("fixedstatement", 0),
        ("stalebackfilledit", 0),
        ("embarrassingtypo", 1),
    ] {
        let res = client_ok(
            &service,
            "bob",
            TestClient::post("http://localhost/_matrix/client/v3/search").json(&json!({
                "search_categories": {"room_events": {"search_term": term}}
            })),
        )
        .await;
        assert_eq!(
            res["search_categories"]["room_events"]["count"], expected_count,
            "after redacting all edits term {term}"
        );
    }

    // -------------------------------------------------------------------------
    // 3. `POST /keys/query` remote cache fallback, `self_signing_keys` persistence & sig cleaning
    // -------------------------------------------------------------------------
    let keys_live = client_ok(
        &service,
        "alice",
        TestClient::post("http://localhost/_matrix/client/v3/keys/query").json(&json!({
            "device_keys": {
                (&remote_user): []
            }
        })),
    )
    .await;
    assert!(
        keys_live.get("failures").is_none_or(|f| f == &json!({})),
        "live remote key query should have no failures: {keys_live}"
    );
    assert_eq!(
        keys_live["device_keys"][&remote_user]["DEV_DANA"]["device_id"],
        "DEV_DANA"
    );
    assert!(
        keys_live["master_keys"][&remote_user]["signatures"][&remote_user].is_object(),
        "target user's self-signature on master_key must be preserved"
    );
    assert!(
        keys_live["master_keys"][&remote_user]["signatures"]
            .get(&remote_third_party)
            .is_none(),
        "third-party signature on remote master_key must not leak"
    );
    assert!(
        keys_live["self_signing_keys"][&remote_user]["signatures"][&remote_user].is_object(),
        "target user's self-signature on self_signing_key must be preserved"
    );
    assert!(
        keys_live["self_signing_keys"][&remote_user]["signatures"]
            .get(&remote_third_party)
            .is_none(),
        "third-party signature on remote self_signing_key must not leak"
    );

    // Simulate remote homeserver outage: `/keys/query` must record `failures` AND still return
    // cached `device_keys`, `master_keys`, and `self_signing_keys`!
    *key_query_state.lock().unwrap() = None;

    for requested_devices in [json!([]), json!(["DEV_DANA"])] {
        let keys_cached = client_ok(
            &service,
            "alice",
            TestClient::post("http://localhost/_matrix/client/v3/keys/query").json(&json!({
                "device_keys": {
                    (&remote_user): requested_devices
                }
            })),
        )
        .await;
        assert_eq!(
            keys_cached["failures"],
            json!({ (&remote_server_name): {} }),
            "remote failure must be reported in failures"
        );
        assert_eq!(
            keys_cached["device_keys"][&remote_user]["DEV_DANA"]["keys"]["ed25519:DEV_DANA"],
            "ZWQyNTUxOVRlc3RLZXk"
        );
        assert_eq!(
            keys_cached["master_keys"][&remote_user]["keys"]["ed25519:master_dana"],
            "bWFzdGVyS2V5QmFzZTY0"
        );
        assert!(
            keys_cached["master_keys"][&remote_user]["signatures"]
                .get(&remote_third_party)
                .is_none()
        );
        assert_eq!(
            keys_cached["self_signing_keys"][&remote_user]["keys"]["ed25519:ssk_dana"],
            "c2VsZlNpZ25pbmdLZXlCYXNlNjQ"
        );
        assert!(
            keys_cached["self_signing_keys"][&remote_user]["signatures"]
                .get(&remote_third_party)
                .is_none()
        );
    }

    // -------------------------------------------------------------------------
    // 4. `GET /_matrix/client/v3/notifications`
    // -------------------------------------------------------------------------
    let carol = make_user("carol").await;

    // Empty notifications MUST return `{"notifications": []}` (not `{}`).
    let empty_notifs = client_ok(
        &service,
        "carol",
        TestClient::get("http://localhost/_matrix/client/v3/notifications"),
    )
    .await;
    assert_eq!(empty_notifs, json!({"notifications": []}));

    let dm_created = client_ok(
        &service,
        "alice",
        TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
            "room_version": "11",
            "preset": "private_chat",
            "invite": [&carol]
        })),
    )
    .await;
    let dm_room: OwnedRoomId = dm_created["room_id"].as_str().unwrap().try_into().unwrap();
    client_ok(
        &service,
        "carol",
        TestClient::post(format!("http://localhost/_matrix/client/v3/join/{dm_room}"))
            .json(&json!({})),
    )
    .await;

    let n1 = send_msg(
        &service,
        "alice",
        &dm_room,
        "notif-1",
        json!({"msgtype": "m.text", "body": "first quiet dm"}),
    )
    .await;
    let n2_highlight = send_msg(
        &service,
        "alice",
        &dm_room,
        "notif-2-hl",
        json!({
            "msgtype": "m.text",
            "body": "ping carol urgent",
            "m.mentions": {"user_ids": [&carol]}
        }),
    )
    .await;
    let n3 = send_msg(
        &service,
        "alice",
        &dm_room,
        "notif-3",
        json!({"msgtype": "m.text", "body": "third quiet dm"}),
    )
    .await;

    // Paginate newest-first (`n3`, `n2_highlight`, then `n1`).
    let notif_page1 = client_ok(
        &service,
        "carol",
        TestClient::get("http://localhost/_matrix/client/v3/notifications?limit=2"),
    )
    .await;
    let page1_list = notif_page1["notifications"].as_array().unwrap();
    assert_eq!(page1_list.len(), 2);
    assert_eq!(page1_list[0]["event"]["event_id"], n3.as_str());
    assert_eq!(page1_list[0]["room_id"], dm_room.as_str());
    assert_eq!(page1_list[0]["read"], false);
    assert!(
        page1_list[0]["actions"]
            .as_array()
            .unwrap()
            .contains(&json!("notify"))
    );
    assert_eq!(page1_list[1]["event"]["event_id"], n2_highlight.as_str());
    let next_notif_token = notif_page1["next_token"]
        .as_str()
        .expect("must return next_token when more notifications remain");

    let notif_page2 = client_ok(
        &service,
        "carol",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/notifications?limit=2&from={next_notif_token}"
        )),
    )
    .await;
    let page2_list = notif_page2["notifications"].as_array().unwrap();
    assert_eq!(page2_list.len(), 2);
    assert_eq!(page2_list[0]["event"]["event_id"], n1.as_str());
    assert_eq!(page2_list[1]["event"]["type"], "m.room.member");
    assert_eq!(page2_list[1]["event"]["state_key"], carol.as_str());
    assert_eq!(page2_list[1]["event"]["content"]["membership"], "invite");
    assert!(notif_page2.get("next_token").is_none());

    // `only=highlight` returns only the highlighted mention.
    let highlights_only = client_ok(
        &service,
        "carol",
        TestClient::get("http://localhost/_matrix/client/v3/notifications?only=highlight"),
    )
    .await;
    let hl_list = highlights_only["notifications"].as_array().unwrap();
    assert_eq!(hl_list.len(), 1);
    assert_eq!(hl_list[0]["event"]["event_id"], n2_highlight.as_str());

    // Redacting the highlighted event excludes it from `/notifications`.
    client_ok(
        &service,
        "alice",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{dm_room}/redact/{n2_highlight}/redact-hl"
        ))
        .json(&json!({})),
    )
    .await;
    let highlights_after_redact = client_ok(
        &service,
        "carol",
        TestClient::get("http://localhost/_matrix/client/v3/notifications?only=highlight"),
    )
    .await;
    assert_eq!(highlights_after_redact, json!({"notifications": []}));

    // Advancing Carol's read receipt to `n3` MUST preserve notification history with `read: true`
    // while newer post-receipt notifications appear with `read: false`!
    client_ok(
        &service,
        "carol",
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{dm_room}/receipt/m.read/{n3}"
        ))
        .json(&json!({})),
    )
    .await;
    let n4 = send_msg(
        &service,
        "alice",
        &dm_room,
        "notif-4",
        json!({"msgtype": "m.text", "body": "fourth unread dm"}),
    )
    .await;
    let after_receipt = client_ok(
        &service,
        "carol",
        TestClient::get("http://localhost/_matrix/client/v3/notifications"),
    )
    .await;
    let after_list = after_receipt["notifications"].as_array().unwrap();
    assert_eq!(after_list.len(), 4, "{after_receipt}");
    assert_eq!(after_list[0]["event"]["event_id"], n4.as_str());
    assert_eq!(after_list[0]["read"], false);
    assert_eq!(after_list[1]["event"]["event_id"], n3.as_str());
    assert_eq!(after_list[1]["read"], true);
    assert_eq!(after_list[2]["event"]["event_id"], n1.as_str());
    assert_eq!(after_list[2]["read"], true);
    assert_eq!(after_list[3]["event"]["type"], "m.room.member");
    assert_eq!(after_list[3]["read"], true);

    // Invalid `from` token returns 400 M_INVALID_PARAM.
    let (bad_from_status, bad_from_body) = client_req(
        &service,
        "carol",
        TestClient::get("http://localhost/_matrix/client/v3/notifications?from=not-a-seqnum"),
    )
    .await;
    assert_eq!(bad_from_status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_from_body["errcode"], "M_INVALID_PARAM");

    // Suppress unused warning onOwnedRoomAliasId import if unused.
    let _: OwnedRoomAliasId = format!("#check:{LOCAL_SERVER}").try_into().unwrap();
    let _ = alice;
}
