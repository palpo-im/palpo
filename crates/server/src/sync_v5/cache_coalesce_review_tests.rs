//! Isolated PostgreSQL review tests for PR 11:
//! 1. External MSC4284 Policy Server HTTP signing runs outside `COORDINATION_POOL` locks.
//! 2. `user::device_lists::changes` caches immutable state frames across sync windows.
//! 3. `sync_v5` coalesces `SlidingSyncCache` updates to `<= 2` SQL `UPDATE`s per request.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use horme::RunQueryDsl;
use salvo::conn::Acceptor;
use salvo::conn::rustls::{Keycert, RustlsConfig};
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify};

use super::*;
use crate::PduBuilder;
use crate::core::RoomVersionId;
use crate::core::room_version_rules::RoomVersionRules;
use crate::core::serde::{CanonicalJsonObject, canonical_json};
use crate::core::signatures::{Ed25519KeyPair, KeyPair, to_canonical_json_string_for_signing};
use crate::server_key::test_fixture as tls_fixture;
use crate::test_database::sql_spy::SqlSpy;

const LOCAL_SERVER: &str = "pr11-review.test";

#[derive(Clone)]
struct PolicyPeer {
    server_name: String,
    keypair: Arc<Ed25519KeyPair>,
    reject_spam: Arc<AtomicBool>,
    pause_first_call: Arc<AtomicBool>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    sign_calls: Arc<AtomicUsize>,
}

impl PolicyPeer {
    fn sign_pdu(&self, mut object: CanonicalJsonObject) -> String {
        object.remove("event_id");
        let redacted =
            canonical_json::redact(object, &RoomVersionRules::V11.redaction, None).unwrap();
        let canonical = to_canonical_json_string_for_signing(&redacted).unwrap();
        self.keypair.sign(canonical.as_bytes()).base64()
    }
}

#[async_trait::async_trait]
impl Handler for PolicyPeer {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        if req.uri().path() != "/_matrix/policy/v1/sign" {
            res.status_code(StatusCode::NOT_FOUND);
            res.render(Json(json!({"errcode": "M_NOT_FOUND"})));
            return;
        }
        self.sign_calls.fetch_add(1, Ordering::SeqCst);
        let payload = req.payload().await.unwrap();
        let object: CanonicalJsonObject = serde_json::from_slice(payload).unwrap();

        if self.pause_first_call.swap(false, Ordering::SeqCst) {
            self.entered.notify_waiters();
            self.release.notified().await;
        }

        if self.reject_spam.load(Ordering::SeqCst) {
            res.render(Json(json!({})));
            return;
        }

        let signature = self.sign_pdu(object);
        res.render(Json(json!({
            (self.server_name.as_str()): {
                "ed25519:policy_server": signature,
            }
        })));
    }
}

struct RunningServer(tokio::task::JoinHandle<()>);
impl Drop for RunningServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn start_policy_peer() -> (PolicyPeer, RunningServer) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let acceptor = TcpListener::new("127.0.0.1:0")
        .rustls(RustlsConfig::new(
            Keycert::new().cert(tls_fixture::CERT).key(tls_fixture::KEY),
        ))
        .bind()
        .await;
    let address = acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();
    let server_name = format!("localhost:{}", address.port());
    let keypair = Arc::new(
        Ed25519KeyPair::from_der(&Ed25519KeyPair::generate().unwrap(), "policy_server".into())
            .unwrap(),
    );
    let peer = PolicyPeer {
        server_name,
        keypair,
        reject_spam: Arc::new(AtomicBool::new(false)),
        pause_first_call: Arc::new(AtomicBool::new(false)),
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
        sign_calls: Arc::new(AtomicUsize::new(0)),
    };
    let handle =
        tokio::spawn(Server::new(acceptor).serve(Router::with_path("{*path}").goal(peer.clone())));
    (peer, RunningServer(handle))
}

async fn send_request(builder: RequestBuilder, service: &Service) -> (StatusCode, Value) {
    let router = service.router();
    let mut response = tokio::spawn(async move { builder.send(router).await })
        .await
        .unwrap();
    let status = response.status_code.unwrap();
    (status, response.take_json().await.unwrap())
}

async fn provision_local_user(localpart: &str) -> (OwnedUserId, String) {
    let user: OwnedUserId = format!("@{localpart}:{LOCAL_SERVER}").try_into().unwrap();
    let token = format!("{localpart}-review-token");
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
    data::user::device::create_device(&user, &OwnedDeviceId::from("D"), &token, None, None)
        .await
        .unwrap();
    crate::user::get_push_rules(&user).await.unwrap();
    (user, token)
}

async fn create_room(service: &Service, token: &str, encrypted: bool) -> OwnedRoomId {
    let initial_state = if encrypted {
        json!([{"type": "m.room.encryption", "state_key": "", "content": {"algorithm": "m.megolm.v1.aes-sha2"}}])
    } else {
        json!([])
    };
    let (status, created) = send_request(
        TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .add_header("Authorization", format!("Bearer {token}"), true)
            .json(&json!({
                "room_version": "11",
                "preset": "public_chat",
                "initial_state": initial_state,
            })),
        service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    created["room_id"].as_str().unwrap().try_into().unwrap()
}

async fn join_room(service: &Service, room: &RoomId, token: &str) {
    let (status, body) = send_request(
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{room}/join"
        ))
        .add_header("Authorization", format!("Bearer {token}"), true)
        .json(&json!({})),
        service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn sliding_sync(
    service: &Service,
    token: &str,
    body: Value,
    pos: Option<&str>,
) -> (StatusCode, Value) {
    let url = format!(
        "http://localhost/_matrix/client/unstable/org.matrix.simplified_msc3575/sync?timeout=0{}",
        pos.map(|p| format!("&pos={p}")).unwrap_or_default()
    );
    send_request(
        TestClient::post(url)
            .add_header("Authorization", format!("Bearer {token}"), true)
            .json(&body),
        service,
    )
    .await
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_policy_unlock_device_list_frame_cache_and_sync_v5_single_save() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_review());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn run_review() {
    crate::test_database::init();
    crate::config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": LOCAL_SERVER,
                "db": {"url": "unused-test-config"},
                "ip_range_denylist": [],
                "allow_invalid_tls_certificates": true,
                "http_client": {"federation_retries": 0},
                "presence": {"allow_local": true, "allow_incoming": false, "allow_outgoing": false}
            }))
            .unwrap(),
        )
        .unwrap();

    let (wakeup_tx, _wakeup_rx) = tokio::sync::mpsc::channel(crate::sending::WAKEUP_QUEUE_CAPACITY);
    let _ = crate::sending::MPSC_SENDER.set(wakeup_tx);

    let service = Arc::new(Service::new(crate::routing::root()));
    let (alice, alice_token) = provision_local_user("alice").await;
    let (bob, bob_token) = provision_local_user("bob").await;
    let (carol, carol_token) = provision_local_user("carol").await;

    // =========================================================================
    // 1. MSC4284 remote Policy Server HTTP call must NEVER hold COORDINATION_POOL
    // =========================================================================
    let (policy_peer, _running_peer) = start_policy_peer().await;
    let policy_room = create_room(&service, &alice_token, false).await;

    // Join a remote user belonging to the policy server so `is_server_joined` is true,
    // then configure `m.room.policy` (state_key = "").
    let remote_moderator: OwnedUserId = format!("@moderator:{}", policy_peer.server_name)
        .try_into()
        .unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: remote_moderator.clone(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: false,
        localpart: "moderator".into(),
        server_name: remote_moderator.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    {
        let lock = crate::room::lock_state(&policy_room).await;
        crate::room::timeline::build_and_append_pdu(
            PduBuilder {
                event_type: "m.room.member".into(),
                state_key: Some(remote_moderator.to_string()),
                content: serde_json::value::to_raw_value(&json!({"membership": "join"})).unwrap(),
                ..Default::default()
            },
            &remote_moderator,
            &policy_room,
            &RoomVersionId::V11,
            &lock,
        )
        .await
        .unwrap();
    }
    let pubkey_b64 =
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(policy_peer.keypair.public_key());
    let (status, policy_resp) = send_request(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{policy_room}/state/m.room.policy/"
        ))
        .add_header("Authorization", format!("Bearer {alice_token}"), true)
        .json(&json!({
            "via": policy_peer.server_name,
            "public_keys": {
                "ed25519": pubkey_b64,
            }
        })),
        &service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{policy_resp}");

    let coord_max = crate::data::COORDINATION_POOL
        .get()
        .unwrap()
        .status()
        .max_size;
    assert!(coord_max >= 1);

    let mut independent_rooms = Vec::new();
    for _ in 0..(coord_max + 4) {
        independent_rooms.push(create_room(&service, &alice_token, false).await);
    }

    // Pause the policy server inside `POST /_matrix/policy/v1/sign` and verify:
    // (a) Every single `COORDINATION_POOL` connection can be acquired concurrently,
    // (b) `coord_max + 4` independent rooms can append events concurrently without blocking,
    // (c) Even if a cross-process append advances `policy_room`'s forward extremities while
    //     the remote HTTP call is in flight, `build_and_append_pdu_with_transaction` detects
    //     the stale cursor, rebuilds, re-signs, and commits cleanly!
    policy_peer.pause_first_call.store(true, Ordering::SeqCst);
    let entered_wait = policy_peer.entered.notified();
    let policy_service = Arc::clone(&service);
    let policy_room_clone = policy_room.clone();
    let alice_token_clone = alice_token.clone();
    let in_flight_send = tokio::spawn(async move {
        send_request(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{policy_room_clone}/send/m.room.message/txn-policy-ok"
            ))
            .add_header("Authorization", format!("Bearer {alice_token_clone}"), true)
            .json(&json!({"msgtype": "m.text", "body": "checked outside coordination lock"})),
            &policy_service,
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(5), entered_wait)
        .await
        .expect("policy server must receive sign request promptly");

    // Prove 0 COORDINATION_POOL connections are held by acquiring ALL `coord_max` leases
    // simultaneously at a barrier while the remote HTTP request is still paused!
    let barrier = Arc::new(Barrier::new(coord_max));
    let mut lease_tasks = Vec::with_capacity(coord_max);
    for _ in 0..coord_max {
        let barrier = Arc::clone(&barrier);
        lease_tasks.push(tokio::spawn(async move {
            let mut fence = crate::data::coordination_connect();
            fence
                .transaction::<_, crate::AppError, _>(async |conn| {
                    diesel::sql_query("SELECT 1").execute(conn).await?;
                    barrier.wait().await;
                    Ok(())
                })
                .await
                .unwrap();
        }));
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        for task in lease_tasks {
            task.await.unwrap();
        }
    })
    .await
    .expect("in-flight remote policy HTTP call must hold zero COORDINATION_POOL leases");

    // Also prove `coord_max + 4` concurrent appends across other rooms succeed immediately!
    let mut other_sends = Vec::new();
    for (idx, other_room) in independent_rooms.iter().enumerate() {
        let svc = Arc::clone(&service);
        let room_id = other_room.clone();
        let tok = alice_token.clone();
        other_sends.push(tokio::spawn(async move {
            send_request(
                TestClient::put(format!(
                    "http://localhost/_matrix/client/v3/rooms/{room_id}/send/m.room.message/other-{idx}"
                ))
                .add_header("Authorization", format!("Bearer {tok}"), true)
                .json(&json!({"msgtype": "m.text", "body": format!("other {idx}")})),
                &svc,
            )
            .await
        }));
    }
    for task in other_sends {
        let (st, resp) = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("unrelated room sends must not block on slow policy server")
            .unwrap();
        assert_eq!(st, StatusCode::OK, "{resp}");
    }

    // Release the paused policy server and confirm the signed event is persisted with the
    // policy server's ed25519 signature.
    policy_peer.release.notify_waiters();
    let (send_status, send_body) = in_flight_send.await.unwrap();
    assert_eq!(send_status, StatusCode::OK, "{send_body}");
    let signed_event_id: OwnedEventId = send_body["event_id"].as_str().unwrap().try_into().unwrap();
    let stored_pdu = crate::room::timeline::get_pdu_json(&signed_event_id)
        .await
        .unwrap()
        .expect("signed event must exist in event_datas");
    assert!(
        stored_pdu
            .get("signatures")
            .and_then(|s| s.as_object())
            .and_then(|s| s.get(policy_peer.server_name.as_str()))
            .and_then(|s| s.as_object())
            .and_then(|s| s.get("ed25519:policy_server"))
            .is_some(),
        "persisted event must carry the remote policy server signature: {stored_pdu:?}"
    );
    assert_eq!(policy_peer.sign_calls.load(Ordering::SeqCst), 1);

    // Cross-process race simulation: mutate forward extremities while remote policy HTTP
    // signing is paused, proving Phase 2 detects the cursor change, retries with updated
    // prev_events, and succeeds!
    policy_peer.pause_first_call.store(true, Ordering::SeqCst);
    let entered_race = policy_peer.entered.notified();
    let race_service = Arc::clone(&service);
    let race_room = policy_room.clone();
    let race_token = alice_token.clone();
    let raced_send = tokio::spawn(async move {
        send_request(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{race_room}/send/m.room.message/txn-policy-race"
            ))
            .add_header("Authorization", format!("Bearer {race_token}"), true)
            .json(&json!({"msgtype": "m.text", "body": "survives cross-process prev_events race"})),
            &race_service,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered_race)
        .await
        .unwrap();

    // Simulate another cluster node publishing an event (`$interleaved`) while our node's
    // policy request is in flight by inserting a new forward extremity row (and corresponding
    // minimal outlier event) directly in PostgreSQL, then replacing it cleanly.
    let (interleaved_pdu, interleaved_json) = PduBuilder {
        event_type: "m.room.message".into(),
        content: serde_json::value::to_raw_value(
            &json!({"msgtype": "m.text", "body": "concurrent cluster event"}),
        )
        .unwrap(),
        ..Default::default()
    }
    .hash_sign(&remote_moderator, &policy_room, &RoomVersionId::V11)
    .await
    .unwrap();
    let mut signed_interleaved = interleaved_json;
    let interleaved_sig = policy_peer.sign_pdu(signed_interleaved.clone());
    signed_interleaved
        .get_mut("signatures")
        .unwrap()
        .as_object_mut()
        .unwrap()
        .insert(
            policy_peer.server_name.clone(),
            serde_json::from_value(json!({"ed25519:policy_server": interleaved_sig})).unwrap(),
        );
    let (saved_interleaved, _, guard) =
        PduBuilder::save_as_outlier(interleaved_pdu, signed_interleaved, &remote_moderator)
            .await
            .unwrap();
    drop(guard);
    diesel::delete(
        event_forward_extremities::table
            .filter(event_forward_extremities::room_id.eq(&policy_room)),
    )
    .execute(&mut crate::data::db())
    .await
    .unwrap();
    diesel::insert_into(event_forward_extremities::table)
        .values((
            event_forward_extremities::room_id.eq(&policy_room),
            event_forward_extremities::event_id.eq(&saved_interleaved.event_id),
        ))
        .execute(&mut crate::data::db())
        .await
        .unwrap();

    policy_peer.release.notify_waiters();
    let (raced_status, raced_body) = raced_send.await.unwrap();
    assert_eq!(raced_status, StatusCode::OK, "{raced_body}");
    assert_eq!(
        policy_peer.sign_calls.load(Ordering::SeqCst),
        3,
        "stale cursor must trigger exactly one rebuild + re-sign (1 earlier + 2 for raced send)"
    );
    let raced_event_id: OwnedEventId = raced_body["event_id"].as_str().unwrap().try_into().unwrap();
    let raced_pdu = crate::room::timeline::get_pdu(&raced_event_id)
        .await
        .unwrap();
    assert_eq!(
        raced_pdu.prev_events,
        vec![saved_interleaved.event_id.clone()],
        "rebuilt PDU must reference the concurrent extremity"
    );

    // Policy rejection (403 probable spam) must fail cleanly without leaving outlier rows!
    let events_before_reject: i64 = events::table
        .filter(events::room_id.eq(&policy_room))
        .count()
        .get_result(&mut crate::data::db())
        .await
        .unwrap();
    policy_peer.reject_spam.store(true, Ordering::SeqCst);
    let (reject_status, reject_body) = send_request(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{policy_room}/send/m.room.message/txn-policy-spam"
        ))
        .add_header("Authorization", format!("Bearer {alice_token}"), true)
        .json(&json!({"msgtype": "m.text", "body": "buy spam now"})),
        &service,
    )
    .await;
    assert_eq!(reject_status, StatusCode::FORBIDDEN, "{reject_body}");
    let events_after_reject: i64 = events::table
        .filter(events::room_id.eq(&policy_room))
        .count()
        .get_result(&mut crate::data::db())
        .await
        .unwrap();
    assert_eq!(
        events_before_reject, events_after_reject,
        "rejected remote policy event must not leave persisted outlier rows"
    );
    policy_peer.reject_spam.store(false, Ordering::SeqCst);

    // =========================================================================
    // 2. Process-wide bounded immutable frame cache in `user::device_lists::changes`
    // =========================================================================
    let mut e2ee_rooms = Vec::new();
    for _ in 0..4 {
        let room = create_room(&service, &alice_token, true).await;
        join_room(&service, &room, &bob_token).await;
        join_room(&service, &room, &carol_token).await;
        e2ee_rooms.push(room);
    }
    crate::user::device_lists::clear_frame_cache_for_tests();
    assert_eq!(crate::user::device_lists::cached_frame_count_for_tests(), 0);

    let first_window_end = data::curr_sn().await.unwrap() + 1;
    let initial_lists = crate::user::device_lists::changes(&alice, 0, first_window_end)
        .await
        .unwrap();
    let expected_changed: BTreeSet<OwnedUserId> =
        [alice.clone(), bob, carol, remote_moderator].into();
    assert_eq!(
        initial_lists
            .changed
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>(),
        expected_changed
    );
    assert!(
        crate::user::device_lists::cached_frame_count_for_tests() >= e2ee_rooms.len(),
        "cold device_lists::changes must populate immutable frame cache"
    );

    // Append an ordinary timeline message so `curr_sn` advances while all room state
    // frames remain unchanged (`before_frame == after_frame`).
    let (msg_status, msg_body) = send_request(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{}/send/m.room.message/txn-unchanged-frame",
            e2ee_rooms[0]
        ))
        .add_header("Authorization", format!("Bearer {bob_token}"), true)
        .json(&json!({"msgtype": "m.text", "body": "timeline only"})),
        &service,
    )
    .await;
    assert_eq!(msg_status, StatusCode::OK, "{msg_body}");
    let second_window_end = data::curr_sn().await.unwrap() + 1;

    let spy = SqlSpy::install().await;
    spy.reset();
    let warm_lists =
        crate::user::device_lists::changes(&alice, first_window_end, second_window_end)
            .await
            .unwrap();
    assert!(warm_lists.changed.is_empty());
    assert!(warm_lists.left.is_empty());
    let warm_queries = spy.snapshot();
    assert!(
        !warm_queries.iter().any(|sql| sql.contains("event_datas")),
        "warm incremental device_lists::changes across unchanged rooms must execute 0 event_datas queries, got: {warm_queries:#?}"
    );
    assert!(
        !warm_queries
            .iter()
            .any(|sql| sql.contains("room_state_fields")),
        "warm incremental device_lists::changes must execute 0 room_state_fields queries, got: {warm_queries:#?}"
    );
    assert_eq!(
        warm_queries
            .iter()
            .filter(|sql| sql.contains("room_users"))
            .count(),
        1,
        "candidate rooms must be queried once per device_lists::changes call"
    );

    // =========================================================================
    // 3. Coalesce `SlidingSyncCache` writes in `sync_v5` (`<= 2` UPDATEs)
    // =========================================================================
    for idx in 0..3 {
        let (st, body) = send_request(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{}/state/org.palpo.review.state/k{idx}",
                e2ee_rooms[0]
            ))
            .add_header("Authorization", format!("Bearer {alice_token}"), true)
            .json(&json!({"idx": idx})),
            &service,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
    }

    let mut extensions = json!({
        "e2ee": {"enabled": true},
        "account_data": {"enabled": true},
        "to_device": {"enabled": true},
        "receipts": {"enabled": true},
        "typing": {"enabled": true},
    });
    if cfg!(feature = "unstable-msc4262") {
        extensions["org.matrix.msc4262.profiles"] = json!({"enabled": true});
    }
    if cfg!(feature = "unstable-msc4559") {
        extensions["org.matrix.msc4559.presence"] = json!({"enabled": true});
    }

    let sync_req = json!({
        "conn_id": "coalesce-check",
        "lists": {
            "encrypted": {
                "ranges": [[0, 10]],
                "timeline_limit": 5,
                "filters": {"is_encrypted": true},
                "required_state": [["m.room.encryption", ""], ["m.room.member", "$LAZY"]]
            },
            "all": {
                "ranges": [[0, 20]],
                "timeline_limit": 5,
                "required_state": [["org.palpo.review.state", "*"]]
            },
            "invites": {
                "ranges": [[0, 10]],
                "timeline_limit": 0,
                "filters": {"is_invite": true}
            }
        },
        "room_subscriptions": {
            (e2ee_rooms[0].as_str()): {
                "timeline_limit": 5,
                "required_state": [["org.palpo.review.state", "*"], ["m.room.encryption", ""]]
            }
        },
        "extensions": extensions,
    });

    // Initial sync_v5 request: 1 INSERT + 1 coalesced end-of-response UPDATE (`<= 2` UPDATEs).
    spy.reset();
    let (init_status, init_sync) =
        sliding_sync(&service, &alice_token, sync_req.clone(), None).await;
    assert_eq!(init_status, StatusCode::OK, "{init_sync}");
    let init_updates = spy
        .snapshot()
        .iter()
        .filter(|sql| sql.starts_with("UPDATE sliding_sync_connections"))
        .count();
    assert!(
        init_updates <= 2,
        "initial sync_v5 with 3 lists + subscriptions + extensions must execute <= 2 UPDATE sliding_sync_connections, got {init_updates}"
    );

    // Emit both a new state event and a new timeline message before incremental sync_v5.
    let (st, state_resp) = send_request(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{}/state/org.palpo.review.state/k0",
            e2ee_rooms[0]
        ))
        .add_header("Authorization", format!("Bearer {alice_token}"), true)
        .json(&json!({"idx": "updated"})),
        &service,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{state_resp}");
    let (st, msg_resp) = send_request(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{}/send/m.room.message/txn-inc-1",
            e2ee_rooms[0]
        ))
        .add_header("Authorization", format!("Bearer {bob_token}"), true)
        .json(&json!({"msgtype": "m.text", "body": "incremental event"})),
        &service,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{msg_resp}");

    // Incremental sync_v5 acknowledging initial state/window/profile/presence tokens AND
    // recording new state/window/known_rooms/list_counts updates: must execute <= 2 UPDATEs!
    spy.reset();
    let (inc_status, inc_sync) = sliding_sync(
        &service,
        &alice_token,
        sync_req.clone(),
        init_sync["pos"].as_str(),
    )
    .await;
    assert_eq!(inc_status, StatusCode::OK, "{inc_sync}");
    assert_eq!(
        inc_sync["rooms"][e2ee_rooms[0].as_str()]["required_state"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let inc_updates = spy
        .snapshot()
        .iter()
        .filter(|sql| sql.starts_with("UPDATE sliding_sync_connections"))
        .count();
    assert!(
        (1..=2).contains(&inc_updates),
        "incremental sync_v5 with acknowledgements + new deliveries must execute 1..=2 UPDATE sliding_sync_connections, got {inc_updates}"
    );

    // Ordinary timeline-only follow-up sync (once state/windows are acknowledged): 1 UPDATE!
    let (st, settle_sync) = sliding_sync(
        &service,
        &alice_token,
        sync_req.clone(),
        inc_sync["pos"].as_str(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{settle_sync}");

    let (st, msg2_resp) = send_request(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{}/send/m.room.message/txn-inc-2",
            e2ee_rooms[0]
        ))
        .add_header("Authorization", format!("Bearer {bob_token}"), true)
        .json(&json!({"msgtype": "m.text", "body": "second incremental message"})),
        &service,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{msg2_resp}");

    spy.reset();
    let (msg_sync_status, msg_sync) = sliding_sync(
        &service,
        &alice_token,
        sync_req.clone(),
        settle_sync["pos"].as_str(),
    )
    .await;
    assert_eq!(msg_sync_status, StatusCode::OK, "{msg_sync}");
    let msg_sync_updates = spy
        .snapshot()
        .iter()
        .filter(|sql| sql.starts_with("UPDATE sliding_sync_connections"))
        .count();
    assert_eq!(
        msg_sync_updates, 1,
        "steady-state incremental sync_v5 must coalesce into 1 single UPDATE sliding_sync_connections, got {msg_sync_updates}"
    );

    // Idle re-poll (`since_sn > curr_sn`): 0 UPDATEs when `updated_at` is still fresh!
    spy.reset();
    let (idle_status, idle_sync) = sliding_sync(
        &service,
        &alice_token,
        sync_req.clone(),
        msg_sync["pos"].as_str(),
    )
    .await;
    assert_eq!(idle_status, StatusCode::OK, "{idle_sync}");
    let idle_updates = spy
        .snapshot()
        .iter()
        .filter(|sql| sql.starts_with("UPDATE sliding_sync_connections"))
        .count();
    assert_eq!(
        idle_updates, 0,
        "idle re-poll with unchanged counts/windows must execute 0 UPDATE sliding_sync_connections"
    );

    // Review regression #1 (`4817114451`): an actively polling connection whose serialized
    // `cache_data` stays unchanged must still refresh `sliding_sync_connections.updated_at`
    // periodically without rewriting JSONB or bumping `version`, surviving 7-day expiry cleanup.
    let stale_updated_at = (UnixMillis::now().get() as i64) - (8 * 24 * 60 * 60 * 1000);
    let version_before_touch: i64 = sliding_sync_connections::table
        .filter(sliding_sync_connections::conn_id.eq("coalesce-check"))
        .select(sliding_sync_connections::version)
        .first(&mut crate::data::db())
        .await
        .unwrap();
    diesel::update(
        sliding_sync_connections::table
            .filter(sliding_sync_connections::conn_id.eq("coalesce-check")),
    )
    .set(sliding_sync_connections::updated_at.eq(stale_updated_at))
    .execute(&mut crate::data::db())
    .await
    .unwrap();

    let (touch_status, touch_sync) = sliding_sync(
        &service,
        &alice_token,
        sync_req.clone(),
        idle_sync["pos"].as_str(),
    )
    .await;
    assert_eq!(touch_status, StatusCode::OK, "{touch_sync}");
    let (version_after_touch, refreshed_updated_at): (i64, i64) = sliding_sync_connections::table
        .filter(sliding_sync_connections::conn_id.eq("coalesce-check"))
        .select((
            sliding_sync_connections::version,
            sliding_sync_connections::updated_at,
        ))
        .first(&mut crate::data::db())
        .await
        .unwrap();
    assert_eq!(
        version_after_touch, version_before_touch,
        "expiry refresh on unchanged payload must not rewrite cache_data or bump version"
    );
    assert!(
        refreshed_updated_at > stale_updated_at,
        "unchanged polling request must refresh stale updated_at ({refreshed_updated_at} <= {stale_updated_at})"
    );
    cleanup_expired_connections().await;
    let surviving_rows: i64 = sliding_sync_connections::table
        .filter(sliding_sync_connections::conn_id.eq("coalesce-check"))
        .count()
        .get_result(&mut crate::data::db())
        .await
        .unwrap();
    assert_eq!(
        surviving_rows, 1,
        "actively polling unchanged connection must survive cleanup_expired_connections"
    );

    // Review regression #2 (`4817114457`): under `unstable-msc4559`, staged presence changes
    // are kept local to each request so overlapping requests cannot clobber unsent >500 backlog.
    #[cfg(feature = "unstable-msc4559")]
    {
        let mut visible_many = BTreeSet::new();
        let mut changed_req1 = BTreeMap::new();
        for idx in 0..520_usize {
            let uid: OwnedUserId = format!("@presence_u{idx}:{LOCAL_SERVER}")
                .try_into()
                .unwrap();
            visible_many.insert(uid.clone());
            changed_req1.insert(uid, (10_000 + idx) as i64);
        }
        let alice_uid: OwnedUserId = format!("@alice:{LOCAL_SERVER}").try_into().unwrap();
        let alice_dev: OwnedDeviceId = "ALICE_DEV".into();
        let conn_name = Some("presence-local-stage".to_owned());

        // Request 1 previews 520 presence updates; before Request 1 flushes, overlapping
        // Request 2 previews 0 new changes on the same connection.
        let preview_1 = preview_presence_updates(
            &alice_uid,
            &alice_dev,
            &conn_name,
            &visible_many,
            &changed_req1,
        )
        .await;
        assert_eq!(preview_1.len(), 520);
        let preview_2 = preview_presence_updates(
            &alice_uid,
            &alice_dev,
            &conn_name,
            &visible_many,
            &BTreeMap::new(),
        )
        .await;
        assert!(preview_2.is_empty());

        // Request 1 sends the first 500 and flushes its own request-local `(visible_many,
        // changed_req1)`: the remaining 20 unsent users must stay durable in `presence_queue`!
        let sent_first_batch: BTreeMap<OwnedUserId, Seqnum> = preview_1
            .iter()
            .take(500)
            .map(|(u, sn)| (u.clone(), *sn))
            .collect();
        let initial_first_batch: BTreeSet<OwnedUserId> = sent_first_batch.keys().cloned().collect();
        let delivery_tok = "tok_req1";
        update_connection(&alice_uid, &alice_dev, &conn_name, |cached| {
            apply_presence_queue_updates(cached, &visible_many, &changed_req1);
            apply_presence_updates_sent(
                cached,
                delivery_tok,
                &sent_first_batch,
                &initial_first_batch,
                &visible_many,
            );
        })
        .await;
        acknowledge_presence_delivery(&alice_uid, &alice_dev, &conn_name, Some(delivery_tok)).await;
        let remaining_after_ack = preview_presence_updates(
            &alice_uid,
            &alice_dev,
            &conn_name,
            &visible_many,
            &BTreeMap::new(),
        )
        .await;
        assert_eq!(
            remaining_after_ack.len(),
            20,
            "the 20 unsent presence updates beyond the 500-user batch limit must remain queued after overlapping preview"
        );
    }

    spy.assert_coverage().await;
    spy.uninstall().await;
}
