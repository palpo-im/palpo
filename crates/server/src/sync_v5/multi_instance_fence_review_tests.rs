//! Isolated PostgreSQL review tests for PR 15:
//! 1. `sync_v5` waits on PostgreSQL live/sticky publication and read-receipt snapshot fences across
//!    server instances even in default builds (without `unstable-msc4480` or local `SEQNUM_QUEUE`
//!    visibility), and strictly bounds timeline/receipt/account-data reads to `next_batch`.
//! 2. Cross-instance PostgreSQL `lock_event_append` serializes
//!    `event::handler::process_to_timeline_pdu` state resolution / `force_state` and
//!    `membership::join_room` (`send_join`) state frame commits without self-deadlocking
//!    `COORDINATION_POOL`, while rejecting forged unsigned state PDUs in `send_join`.
//! 3. Inbound federation PDUs enforce Matrix spec DAG fan-in limits (`prev_events <= 20`,
//!    `auth_events <= 10`), reject wrong `m.room.create` references in V11 while accepting
//!    `m.room.create`-less `auth_events` in V12, and bound outbound federation `/event`, `/state`,
//!    and `/get_missing_events` response reads via `read_response_limited`.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use horme::RunQueryDsl;
use palpo_core::state::Event;
use salvo::conn::Acceptor;
use salvo::conn::rustls::{Keycert, RustlsConfig};
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use super::*;
use crate::PduBuilder;
use crate::core::RoomVersionId;
use crate::core::error::ErrorKind;
use crate::core::events::receipt::{Receipt, ReceiptThread, ReceiptType};
use crate::core::federation::discovery::{ServerSigningKeys, VerifyKey};
use crate::core::serde::{CanonicalJsonObject, to_canonical_object};
use crate::core::signatures::{self, Ed25519KeyPair};
use crate::data::room::{DbEventData, DbReceipt, NewDbEvent};
use crate::event::PduEvent;
use crate::server_key::test_fixture as tls_fixture;

const LOCAL_SERVER: &str = "pr15-review.test";
const STICKY_STREAM_LOCK_ID: i64 = 1_346_456_654;

#[derive(Clone)]
struct FederationPeer {
    server_name: String,
    keypair: Arc<Ed25519KeyPair>,
    join_room_id: OwnedRoomId,
    oversized_mode: Arc<AtomicBool>,
    send_join_calls: Arc<AtomicUsize>,
}

impl FederationPeer {
    fn sign_pdu(
        &self,
        mut object: CanonicalJsonObject,
        version: &RoomVersionId,
    ) -> (OwnedEventId, CanonicalJsonObject) {
        object.remove("event_id");
        let rules = crate::room::get_version_rules(version).unwrap();
        signatures::hash_and_sign_event(
            &self.server_name,
            &*self.keypair,
            &mut object,
            &rules.redaction,
        )
        .unwrap();
        let event_id = crate::event::gen_event_id(&object, version).unwrap();
        (event_id, object)
    }
}

#[async_trait::async_trait]
impl Handler for FederationPeer {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        let path = req.uri().path().to_owned();

        if self.oversized_mode.load(Ordering::SeqCst) {
            if path.starts_with("/_matrix/federation/v1/event/") {
                // Exceeds 256 KiB single-event response cap via streamed body without
                // Content-Length.
                let body = format!(
                    "{{\"origin\":\"{}\",\"origin_server_ts\":1,\"pdu\":{{\"pad\":\"{}\"}}}}",
                    self.server_name,
                    "x".repeat(300 * 1024)
                );
                res.headers_mut().insert(
                    salvo::http::header::CONTENT_TYPE,
                    "application/json".parse().unwrap(),
                );
                let _ = res.write_body(body);
                return;
            }
            if path.starts_with("/_matrix/federation/v1/get_missing_events/") {
                // Exceeds 4 MiB /get_missing_events response cap.
                let body = format!(
                    "{{\"events\":[{{\"pad\":\"{}\"}}]}}",
                    "m".repeat(4 * 1024 * 1024 + 8192)
                );
                res.headers_mut().insert(
                    salvo::http::header::CONTENT_TYPE,
                    "application/json".parse().unwrap(),
                );
                let _ = res.write_body(body);
                return;
            }
            if path.starts_with("/_matrix/federation/v1/state/") {
                // Advertise > 32 MiB Content-Length so `read_response_limited` rejects immediately.
                res.headers_mut().insert(
                    salvo::http::header::CONTENT_TYPE,
                    "application/json".parse().unwrap(),
                );
                res.headers_mut().insert(
                    salvo::http::header::CONTENT_LENGTH,
                    (33 * 1024 * 1024_usize).to_string().parse().unwrap(),
                );
                let _ = res.write_body("{\"pdus\":[],\"auth_chain\":[]}");
                return;
            }
        }

        if path.starts_with("/_matrix/federation/v1/make_join/") {
            let parts: Vec<&str> = path.split('/').collect();
            let raw_user = parts.last().copied().unwrap_or_default();
            let user_id = raw_user
                .replace("%40", "@")
                .replace("%3A", ":")
                .replace("%3a", ":");
            let founder = format!("@founder:{}", self.server_name);
            let (create_id, create_obj) = self.sign_pdu(
                serde_json::from_value(json!({
                    "room_id": self.join_room_id,
                    "sender": founder,
                    "origin": self.server_name,
                    "origin_server_ts": 100,
                    "type": "m.room.create",
                    "state_key": "",
                    "content": {"room_version": "11"},
                    "prev_events": [],
                    "auth_events": [],
                    "depth": 1,
                }))
                .unwrap(),
                &RoomVersionId::V11,
            );
            let (founder_join_id, _) = self.sign_pdu(
                serde_json::from_value(json!({
                    "room_id": self.join_room_id,
                    "sender": founder,
                    "origin": self.server_name,
                    "origin_server_ts": 101,
                    "type": "m.room.member",
                    "state_key": founder,
                    "content": {"membership": "join"},
                    "prev_events": [create_id],
                    "auth_events": [create_id],
                    "depth": 2,
                }))
                .unwrap(),
                &RoomVersionId::V11,
            );
            let (pl_id, _) = self.sign_pdu(
                serde_json::from_value(json!({
                    "room_id": self.join_room_id,
                    "sender": founder,
                    "origin": self.server_name,
                    "origin_server_ts": 102,
                    "type": "m.room.power_levels",
                    "state_key": "",
                    "content": {"users": {(founder.as_str()): 100}},
                    "prev_events": [founder_join_id],
                    "auth_events": [create_id, founder_join_id],
                    "depth": 3,
                }))
                .unwrap(),
                &RoomVersionId::V11,
            );
            let (jr_id, _) = self.sign_pdu(
                serde_json::from_value(json!({
                    "room_id": self.join_room_id,
                    "sender": founder,
                    "origin": self.server_name,
                    "origin_server_ts": 103,
                    "type": "m.room.join_rules",
                    "state_key": "",
                    "content": {"join_rule": "public"},
                    "prev_events": [pl_id],
                    "auth_events": [create_id, founder_join_id, pl_id],
                    "depth": 4,
                }))
                .unwrap(),
                &RoomVersionId::V11,
            );
            let _ = create_obj;
            res.render(Json(json!({
                "room_version": "11",
                "event": {
                    "room_id": self.join_room_id,
                    "sender": user_id,
                    "origin": LOCAL_SERVER,
                    "origin_server_ts": 200,
                    "type": "m.room.member",
                    "state_key": user_id,
                    "content": {"membership": "join"},
                    "prev_events": [jr_id],
                    "auth_events": [create_id, jr_id, pl_id],
                    "depth": 5,
                }
            })));
            return;
        }

        if path.starts_with("/_matrix/federation/v2/send_join/") {
            self.send_join_calls.fetch_add(1, Ordering::SeqCst);
            let founder = format!("@founder:{}", self.server_name);
            let (create_id, create_obj) = self.sign_pdu(
                serde_json::from_value(json!({
                    "room_id": self.join_room_id,
                    "sender": founder,
                    "origin": self.server_name,
                    "origin_server_ts": 100,
                    "type": "m.room.create",
                    "state_key": "",
                    "content": {"room_version": "11"},
                    "prev_events": [],
                    "auth_events": [],
                    "depth": 1,
                }))
                .unwrap(),
                &RoomVersionId::V11,
            );
            let (founder_join_id, founder_join_obj) = self.sign_pdu(
                serde_json::from_value(json!({
                    "room_id": self.join_room_id,
                    "sender": founder,
                    "origin": self.server_name,
                    "origin_server_ts": 101,
                    "type": "m.room.member",
                    "state_key": founder,
                    "content": {"membership": "join"},
                    "prev_events": [create_id],
                    "auth_events": [create_id],
                    "depth": 2,
                }))
                .unwrap(),
                &RoomVersionId::V11,
            );
            let (pl_id, pl_obj) = self.sign_pdu(
                serde_json::from_value(json!({
                    "room_id": self.join_room_id,
                    "sender": founder,
                    "origin": self.server_name,
                    "origin_server_ts": 102,
                    "type": "m.room.power_levels",
                    "state_key": "",
                    "content": {"users": {(founder.as_str()): 100}},
                    "prev_events": [founder_join_id],
                    "auth_events": [create_id, founder_join_id],
                    "depth": 3,
                }))
                .unwrap(),
                &RoomVersionId::V11,
            );
            let (jr_id, jr_obj) = self.sign_pdu(
                serde_json::from_value(json!({
                    "room_id": self.join_room_id,
                    "sender": founder,
                    "origin": self.server_name,
                    "origin_server_ts": 103,
                    "type": "m.room.join_rules",
                    "state_key": "",
                    "content": {"join_rule": "public"},
                    "prev_events": [pl_id],
                    "auth_events": [create_id, founder_join_id, pl_id],
                    "depth": 4,
                }))
                .unwrap(),
                &RoomVersionId::V11,
            );
            // Forged unsigned state PDU included in `send_join.state` — must NEVER bypass
            // `process_join_response_pdu` signature verification or enter room state!
            let forged_topic = json!({
                "room_id": self.join_room_id,
                "sender": founder,
                "origin": self.server_name,
                "origin_server_ts": 104,
                "type": "m.room.topic",
                "state_key": "",
                "content": {"topic": "forged-unsigned-topic"},
                "prev_events": [jr_id],
                "auth_events": [create_id, founder_join_id, pl_id],
                "depth": 5,
                "hashes": {"sha256": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"},
                "signatures": {(self.server_name.as_str()): {"ed25519:peer": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}}
            });

            res.render(Json(json!({
                "origin": self.server_name,
                "auth_chain": [create_obj, founder_join_obj, pl_obj, jr_obj],
                "state": [create_obj, founder_join_obj, pl_obj, jr_obj, forged_topic],
            })));
            return;
        }

        res.status_code(StatusCode::NOT_FOUND);
        res.render(Json(json!({"errcode": "M_NOT_FOUND"})));
    }
}

struct RunningPeer(tokio::task::JoinHandle<()>);
impl Drop for RunningPeer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn start_federation_peer() -> (FederationPeer, RunningPeer) {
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
    let server_name = format!("127.0.0.1:{}", address.port());
    let keypair = Arc::new(
        Ed25519KeyPair::from_der(&Ed25519KeyPair::generate().unwrap(), "peer".into()).unwrap(),
    );
    let mut keys = ServerSigningKeys::new(
        server_name.as_str().try_into().unwrap(),
        UnixMillis(UnixMillis::now().0 + 86_400_000),
    );
    keys.verify_keys.insert(
        "ed25519:peer".try_into().unwrap(),
        VerifyKey::from_bytes(keypair.public_key().to_vec()),
    );
    crate::server_key::seed_verified_keys(keys, &keypair).await;

    let join_room_id: OwnedRoomId = format!("!sendjoin-fenced:{server_name}")
        .try_into()
        .unwrap();
    let peer = FederationPeer {
        server_name,
        keypair,
        join_room_id,
        oversized_mode: Arc::new(AtomicBool::new(false)),
        send_join_calls: Arc::new(AtomicUsize::new(0)),
    };
    let handle =
        tokio::spawn(Server::new(acceptor).serve(Router::with_path("{*path}").goal(peer.clone())));
    (peer, RunningPeer(handle))
}

async fn send_http(builder: RequestBuilder, service: &Service) -> (StatusCode, Value) {
    let router = service.router();
    let mut response = tokio::spawn(async move { builder.send(router).await })
        .await
        .unwrap();
    let status = response.status_code.unwrap();
    (status, response.take_json().await.unwrap())
}

async fn provision_local_user(localpart: &str) -> (OwnedUserId, String, data::user::DbUser) {
    let user: OwnedUserId = format!("@{localpart}:{LOCAL_SERVER}").try_into().unwrap();
    let token = format!("{localpart}-pr15-token");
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
    let db_user = data::schema::users::table
        .find(&user)
        .first::<data::user::DbUser>(&mut crate::data::db())
        .await
        .unwrap();
    (user, token, db_user)
}

async fn create_room_with_version(service: &Service, token: &str, version: &str) -> OwnedRoomId {
    let (status, created) = send_http(
        TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .add_header("Authorization", format!("Bearer {token}"), true)
            .json(&json!({
                "room_version": version,
                "preset": "public_chat",
            })),
        service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    created["room_id"].as_str().unwrap().try_into().unwrap()
}

async fn sliding_sync_http(
    service: &Service,
    token: &str,
    body: Value,
    pos: Option<&str>,
) -> (StatusCode, Value) {
    let url = format!(
        "http://localhost/_matrix/client/unstable/org.matrix.simplified_msc3575/sync?timeout=0{}",
        pos.map(|p| format!("&pos={p}")).unwrap_or_default()
    );
    send_http(
        TestClient::post(url)
            .add_header("Authorization", format!("Bearer {token}"), true)
            .json(&body),
        service,
    )
    .await
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_multi_instance_sync_v5_fences_room_locks_and_dag_bounds() {
    std::thread::Builder::new()
        .name("pr15-review".into())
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
                "presence": {"allow_local": false, "allow_incoming": false, "allow_outgoing": false}
            }))
            .unwrap(),
        )
        .unwrap();

    let (wakeup_tx, _wakeup_rx) = tokio::sync::mpsc::channel(crate::sending::WAKEUP_QUEUE_CAPACITY);
    let _ = crate::sending::MPSC_SENDER.set(wakeup_tx);

    let service = Arc::new(Service::new(crate::routing::root()));
    let (alice, alice_token, _alice_db) = provision_local_user("alice").await;
    let (bob, bob_token, bob_db) = provision_local_user("bob").await;

    let room_v11 = create_room_with_version(&service, &alice_token, "11").await;
    let (status, join_resp) = send_http(
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_v11}/join"
        ))
        .add_header("Authorization", format!("Bearer {bob_token}"), true)
        .json(&json!({})),
        &service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{join_resp}");

    // =========================================================================
    // 1. `sync_v5` Multi-Instance Publication & Receipt Fences + `next_batch` Bound
    // =========================================================================
    let sync_req_json = json!({
        "conn_id": "pr15-fence",
        "lists": {
            "all": {
                "ranges": [[0, 20]],
                "timeline_limit": 20
            }
        },
        "extensions": {
            "receipts": {"enabled": true},
            "account_data": {"enabled": true}
        }
    });

    let (status, initial_sync) =
        sliding_sync_http(&service, &alice_token, sync_req_json.clone(), None).await;
    assert_eq!(status, StatusCode::OK, "{initial_sync}");
    let pos0 = initial_sync["pos"].as_str().unwrap().to_owned();

    // 1A. Simulate Instance B mid-commit on a separate DB connection holding the live/sticky
    // publication lock after allocating `occur_sn_seq` — WITHOUT touching local `SEQNUM_QUEUE`!
    let room_frame = crate::room::get_frame_id(&room_v11, None).await.unwrap();
    let remote_msg_id: OwnedEventId = "$instance-b-live-msg:pr15-review.test".try_into().unwrap();
    let mut remote_writer = data::checkout().await.unwrap();
    diesel::sql_query("BEGIN")
        .execute(&mut remote_writer)
        .await
        .unwrap();
    diesel::sql_query("SELECT pg_advisory_xact_lock($1)")
        .bind::<diesel::sql_types::BigInt, _>(STICKY_STREAM_LOCK_ID)
        .execute(&mut remote_writer)
        .await
        .unwrap();
    let uncommitted_msg_sn: i64 =
        diesel::dsl::sql::<diesel::sql_types::BigInt>("SELECT nextval('occur_sn_seq')")
            .get_result(&mut remote_writer)
            .await
            .unwrap();

    let msg_pdu: PduEvent = serde_json::from_value(json!({
        "event_id": remote_msg_id,
        "room_id": room_v11,
        "sender": bob,
        "type": "m.room.message",
        "content": {"msgtype": "m.text", "body": "from-instance-b"},
        "origin_server_ts": 500,
        "depth": 10,
        "prev_events": [],
        "auth_events": [],
        "hashes": {"sha256": ""}
    }))
    .unwrap();
    let msg_canonical = to_canonical_object(&msg_pdu).unwrap();
    let mut db_msg = NewDbEvent::from_canonical_json_with_room_id(
        &remote_msg_id,
        uncommitted_msg_sn,
        &msg_canonical,
        false,
        &room_v11,
    )
    .unwrap();
    db_msg.is_outlier = false;
    db_msg.save_with_conn(&mut *remote_writer).await.unwrap();
    DbEventData {
        event_id: remote_msg_id.clone(),
        event_sn: uncommitted_msg_sn,
        room_id: room_v11.clone(),
        internal_metadata: None,
        format_version: None,
        json_data: serde_json::to_value(&msg_canonical).unwrap(),
    }
    .save_with_conn(&mut *remote_writer)
    .await
    .unwrap();
    diesel::insert_into(event_points::table)
        .values((
            event_points::event_id.eq(&remote_msg_id),
            event_points::event_sn.eq(uncommitted_msg_sn),
            event_points::room_id.eq(&room_v11),
            event_points::frame_id.eq(Some(room_frame)),
            event_points::before_frame_id.eq(Some(room_frame)),
            event_points::live_published_sn.eq(Some(uncommitted_msg_sn)),
            event_points::live_published_frame_id.eq(Some(room_frame)),
        ))
        .execute(&mut remote_writer)
        .await
        .unwrap();

    {
        let service_ref = Arc::clone(&service);
        let token_clone = alice_token.clone();
        let body_clone = sync_req_json.clone();
        let pos0_clone = pos0.clone();
        let sync_fut = async move {
            sliding_sync_http(&service_ref, &token_clone, body_clone, Some(&pos0_clone)).await
        };
        tokio::pin!(sync_fut);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut sync_fut)
                .await
                .is_err(),
            "sync_v5 must wait on the PostgreSQL live publication fence rather than skipping uncommitted Instance B events"
        );
        diesel::sql_query("COMMIT")
            .execute(&mut remote_writer)
            .await
            .unwrap();
        let (status, after_msg_sync) = sync_fut.await;
        assert_eq!(status, StatusCode::OK, "{after_msg_sync}");
        let delivered_ids: Vec<&str> = after_msg_sync["rooms"][room_v11.as_str()]["timeline"]
            .as_array()
            .expect("room timeline must include Instance B message")
            .iter()
            .filter_map(|ev| ev["event_id"].as_str())
            .collect();
        assert!(
            delivered_ids.contains(&remote_msg_id.as_str()),
            "Instance B message must be delivered after fence release, got {delivered_ids:?}"
        );
        let pos1 = after_msg_sync["pos"].as_str().unwrap().to_owned();
        let pos1_sn = pos1.parse::<crate::event::SyncPosition>().unwrap().event_sn;
        assert!(pos1_sn > uncommitted_msg_sn);

        // 1B. Simulate Instance B mid-commit publishing a read receipt via
        // `publish_receipt_with_conn` without touching local `SEQNUM_QUEUE`!
        let mut receipt_writer = data::checkout().await.unwrap();
        diesel::sql_query("BEGIN")
            .execute(&mut receipt_writer)
            .await
            .unwrap();
        let receipt_payload = Receipt::new(UnixMillis(600));
        data::room::receipt::publish_receipt_with_conn(
            &mut receipt_writer,
            &DbReceipt {
                sn: 0,
                ty: ReceiptType::Read.to_string(),
                room_id: room_v11.clone(),
                user_id: bob.clone(),
                event_id: remote_msg_id.clone(),
                event_sn: uncommitted_msg_sn,
                thread_id: None,
                json_data: serde_json::to_value(&receipt_payload).unwrap(),
                receipt_at: UnixMillis(600),
            },
        )
        .await
        .unwrap();

        let service_ref = Arc::clone(&service);
        let token_clone = alice_token.clone();
        let body_clone = sync_req_json.clone();
        let pos1_clone = pos1.clone();
        let receipt_sync_fut = async move {
            sliding_sync_http(&service_ref, &token_clone, body_clone, Some(&pos1_clone)).await
        };
        tokio::pin!(receipt_sync_fut);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut receipt_sync_fut)
                .await
                .is_err(),
            "sync_v5 must wait on the PostgreSQL receipt snapshot lock before issuing pos"
        );
        diesel::sql_query("COMMIT")
            .execute(&mut receipt_writer)
            .await
            .unwrap();
        let (status, after_receipt_sync) = receipt_sync_fut.await;
        assert_eq!(status, StatusCode::OK, "{after_receipt_sync}");
        assert!(
            after_receipt_sync
                .pointer(&format!(
                    "/extensions/receipts/rooms/{}/content/{}/m.read/{}",
                    room_v11, remote_msg_id, bob
                ))
                .is_some(),
            "Instance B read receipt must be delivered after receipt fence release: {after_receipt_sync}"
        );
    }

    // 1C. Verify `process_rooms` / `read_receipts_until` / `load_timeline` strictly honor
    // `next_batch` upper bound (never leaking events or receipts committed at `sn >= next_batch`).
    let empty_window_sn = data::next_sn().await.unwrap();
    let boundary_next_batch = empty_window_sn + 1;
    let post_boundary_pdu = crate::room::timeline::build_and_append_pdu(
        PduBuilder::timeline(
            &crate::core::events::room::message::RoomMessageEventContent::text_plain(
                "committed-after-next-batch",
            ),
        ),
        &bob,
        &room_v11,
        &RoomVersionId::V11,
        &crate::room::lock_state(&room_v11).await,
    )
    .await
    .unwrap();
    data::room::receipt::insert_receipt(&DbReceipt {
        sn: 0,
        ty: ReceiptType::Read.to_string(),
        room_id: room_v11.clone(),
        user_id: bob.clone(),
        event_id: post_boundary_pdu.event_id.clone(),
        event_sn: post_boundary_pdu.event_sn,
        thread_id: match ReceiptThread::Unthreaded {
            ReceiptThread::Thread(id) => Some(id),
            _ => None,
        },
        json_data: serde_json::to_value(Receipt::new(UnixMillis(700))).unwrap(),
        receipt_at: UnixMillis(700),
    })
    .await
    .unwrap();

    let bounded_receipts = read_receipts_until(
        &room_v11,
        empty_window_sn,
        boundary_next_batch,
        Some(&alice),
    )
    .await
    .unwrap();
    assert!(
        bounded_receipts.is_empty(),
        "receipts committed at or after next_batch must not leak into an earlier sync window"
    );
    let invite_snap =
        crate::membership::invited_rooms_for_sync(&alice, 0, "D".into(), empty_window_sn)
            .await
            .unwrap();
    let parsed_req: SyncEventsReqBody = serde_json::from_value(sync_req_json.clone()).unwrap();
    let mut bounded_res = SyncEventsResBody::new(boundary_next_batch.to_string());
    let mut known = KnownRooms::new();
    known.insert(
        "all".into(),
        BTreeMap::from([(room_v11.clone(), empty_window_sn)]),
    );
    let (bounded_rooms, ..) = process_rooms(
        SyncInfo {
            sender_id: &alice,
            device_id: "D".into(),
            since_sn: empty_window_sn,
            req_body: &parsed_req,
        },
        &invite_snap,
        &HashSet::new(),
        &BTreeSet::new(),
        &BTreeMap::from([(
            room_v11.clone(),
            TodoRoom::new(BTreeSet::new(), 20, empty_window_sn),
        )]),
        &known,
        &mut bounded_res,
        #[cfg(feature = "unstable-msc4480")]
        &sticky::Offer::default(),
    )
    .await
    .unwrap();
    assert!(
        bounded_rooms.is_empty(),
        "events committed at or after next_batch must not leak into process_rooms: {bounded_rooms:?}"
    );

    // =========================================================================
    // 2. Cross-Instance PostgreSQL `lock_event_append` for Federation State & `send_join`
    // =========================================================================
    let (peer, _running_peer) = start_federation_peer().await;
    let peer_server = ServerName::parse(&peer.server_name).unwrap();
    let remote_mod: OwnedUserId = format!("@moderator:{}", peer.server_name)
        .try_into()
        .unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: remote_mod.clone(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: false,
        localpart: "moderator".into(),
        server_name: peer_server.clone(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    {
        let lock = crate::room::lock_state(&room_v11).await;
        crate::room::timeline::build_and_append_pdu(
            PduBuilder {
                event_type: "m.room.member".into(),
                state_key: Some(remote_mod.to_string()),
                content: serde_json::value::to_raw_value(&json!({"membership": "join"})).unwrap(),
                ..Default::default()
            },
            &remote_mod,
            &room_v11,
            &RoomVersionId::V11,
            &lock,
        )
        .await
        .unwrap();
        // Grant remote_mod power level 50 so it can set m.room.topic.
        crate::room::timeline::build_and_append_pdu(
            PduBuilder {
                event_type: "m.room.power_levels".into(),
                state_key: Some(String::new()),
                content: serde_json::value::to_raw_value(&json!({
                    "users": {(alice.as_str()): 100, (remote_mod.as_str()): 50},
                    "state_default": 50
                }))
                .unwrap(),
                ..Default::default()
            },
            &alice,
            &room_v11,
            &RoomVersionId::V11,
            &lock,
        )
        .await
        .unwrap();
    }
    data::room::add_joined_server(&room_v11, &peer_server)
        .await
        .unwrap();

    // Build a valid signed inbound federation `m.room.topic` state PDU from `remote_mod`.
    let create_pdu = crate::room::get_create(&room_v11)
        .await
        .unwrap()
        .into_inner();
    let pl_pdu = crate::room::get_state(&room_v11, &StateEventType::RoomPowerLevels, "", None)
        .await
        .unwrap();
    let mod_member_pdu = crate::room::get_state(
        &room_v11,
        &StateEventType::RoomMember,
        remote_mod.as_str(),
        None,
    )
    .await
    .unwrap();
    let prev_tips = state::get_forward_extremities(&room_v11).await.unwrap();
    let (topic_event_id, topic_wire) = peer.sign_pdu(
        serde_json::from_value(json!({
            "room_id": room_v11,
            "sender": remote_mod,
            "origin": peer.server_name,
            "origin_server_ts": 900,
            "type": "m.room.topic",
            "state_key": "",
            "content": {"topic": "federated-topic"},
            "prev_events": [prev_tips[0]],
            "auth_events": [create_pdu.event_id, pl_pdu.event_id, mod_member_pdu.event_id],
            "depth": 30,
        }))
        .unwrap(),
        &RoomVersionId::V11,
    );
    let outlier = crate::event::handler::process_to_outlier_pdu(
        &peer_server,
        &topic_event_id,
        &room_v11,
        &RoomVersionId::V11,
        topic_wire,
    )
    .await
    .unwrap()
    .expect("valid outlier");
    assert!(!outlier.soft_failed && outlier.pdu.rejection_reason.is_none());
    let (saved_topic_pdu, saved_topic_json, _guard) =
        outlier.save_to_database(false).await.unwrap();

    // Hold `lock_event_append` on a separate DB connection (simulating Instance B updating
    // `rooms.state_frame_id` for `m.room.name`), and prove `process_to_timeline_pdu` waits!
    let mut append_holder = data::checkout().await.unwrap();
    diesel::sql_query("BEGIN")
        .execute(&mut append_holder)
        .await
        .unwrap();
    data::room::timeline::lock_event_append(&mut append_holder, &room_v11)
        .await
        .unwrap();

    // Prepare Instance B's concurrent `m.room.name` event & state frame while holding the lock.
    let instance_b_name_id: OwnedEventId = "$instance-b-name:pr15-review.test".try_into().unwrap();
    let (name_sn, _name_guard) = crate::event::ensure_event_sn(&room_v11, &instance_b_name_id)
        .await
        .unwrap();
    let name_pdu: PduEvent = serde_json::from_value(json!({
        "event_id": instance_b_name_id,
        "room_id": room_v11,
        "sender": alice,
        "type": "m.room.name",
        "state_key": "",
        "content": {"name": "instance-b-room-name"},
        "origin_server_ts": 899,
        "depth": 29,
        "prev_events": [prev_tips[0]],
        "auth_events": [create_pdu.event_id, pl_pdu.event_id],
        "hashes": {"sha256": ""}
    }))
    .unwrap();
    let name_canonical = to_canonical_object(&name_pdu).unwrap();
    let mut db_name = NewDbEvent::from_canonical_json_with_room_id(
        &instance_b_name_id,
        name_sn,
        &name_canonical,
        false,
        &room_v11,
    )
    .unwrap();
    db_name.is_outlier = false;
    db_name.save_with_conn(&mut *append_holder).await.unwrap();
    DbEventData {
        event_id: instance_b_name_id.clone(),
        event_sn: name_sn,
        room_id: room_v11.clone(),
        internal_metadata: None,
        format_version: None,
        json_data: serde_json::to_value(&name_canonical).unwrap(),
    }
    .save_with_conn(&mut *append_holder)
    .await
    .unwrap();

    {
        let handler_fut = crate::event::handler::process_to_timeline_pdu(
            saved_topic_pdu,
            saved_topic_json,
            Some(&peer_server),
        );
        tokio::pin!(handler_fut);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut handler_fut)
                .await
                .is_err(),
            "event::handler::process_to_timeline_pdu must wait on PostgreSQL lock_event_append"
        );

        // Instance B updates `rooms.state_frame_id` to include `m.room.name` right before releasing
        // `lock_event_append`.
        let curr_frame = crate::room::get_frame_id(&room_v11, None).await.unwrap();
        let mut full_compressed = (*state::load_frame_info(curr_frame)
            .await
            .unwrap()
            .pop()
            .unwrap()
            .full_state)
            .clone();
        let name_field_id = state::ensure_field_id(&StateEventType::RoomName, "")
            .await
            .unwrap();
        full_compressed.retain(|ce| ce.field_id() != name_field_id);
        full_compressed.insert(state::CompressedEvent::new(name_field_id, name_sn));
        let delta = state::save_state(&room_v11, Arc::new(full_compressed))
            .await
            .unwrap();
        diesel::update(rooms::table.find(&room_v11))
            .set(rooms::state_frame_id.eq(Some(delta.frame_id)))
            .execute(&mut append_holder)
            .await
            .unwrap();
        diesel::sql_query("COMMIT")
            .execute(&mut append_holder)
            .await
            .unwrap();

        handler_fut.await.unwrap();
    }

    // Both Instance B's `m.room.name` AND Instance A's federated `m.room.topic` must be preserved!
    assert_eq!(
        crate::room::get_name(&room_v11).await.unwrap(),
        "instance-b-room-name",
        "Instance A federation state commit must not clobber Instance B's concurrent state frame"
    );
    assert_eq!(
        crate::room::get_topic(&room_v11).await.unwrap(),
        "federated-topic"
    );

    // 2B. Verify `membership::join_room` (`send_join`) waits on `lock_event_append`, avoids
    // duplicate/unverified state persistence, and rejects forged state PDUs in `send_join.state`!
    let mut join_lock_holder = data::checkout().await.unwrap();
    diesel::sql_query("BEGIN")
        .execute(&mut join_lock_holder)
        .await
        .unwrap();
    data::room::timeline::lock_event_append(&mut join_lock_holder, &peer.join_room_id)
        .await
        .unwrap();

    {
        let servers = vec![peer_server.clone()];
        let join_room_id = peer.join_room_id.clone();
        let join_fut = crate::membership::join_room(
            &bob_db,
            Some("D".into()),
            &join_room_id,
            None,
            &servers,
            None,
            None,
            BTreeMap::new(),
        );
        tokio::pin!(join_fut);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut join_fut)
                .await
                .is_err(),
            "send_join room state commit must wait on PostgreSQL lock_event_append"
        );
        assert_eq!(
            peer.send_join_calls.load(Ordering::SeqCst),
            1,
            "send_join HTTP exchange completed and join_room is waiting specifically on lock_event_append"
        );
        diesel::sql_query("COMMIT")
            .execute(&mut join_lock_holder)
            .await
            .unwrap();

        let joined = join_fut.await.unwrap();
        assert_eq!(joined.room_id, peer.join_room_id);
    }
    assert!(
        crate::room::user::is_joined(&bob, &peer.join_room_id)
            .await
            .unwrap(),
        "bob must be joined in current room state after send_join"
    );
    assert!(
        crate::room::get_topic(&peer.join_room_id).await.is_err(),
        "forged unsigned state PDU in send_join.state must never enter room state"
    );

    // =========================================================================
    // 3. Inbound DAG Bounds, `m.room.create` Auth Check (V11 vs V12), & Bounded Reads
    // =========================================================================
    // 3A. > 20 `prev_events` rejected, > 10 `auth_events` rejected.
    let too_many_prevs: Vec<String> = (0..21)
        .map(|i| format!("$prev-{i}:{}", peer.server_name))
        .collect();
    let (bad_prev_id, bad_prev_wire) = peer.sign_pdu(
        serde_json::from_value(json!({
            "room_id": room_v11,
            "sender": remote_mod,
            "origin": peer.server_name,
            "origin_server_ts": 1000,
            "type": "m.room.message",
            "content": {"msgtype": "m.text", "body": "21 prevs"},
            "prev_events": too_many_prevs,
            "auth_events": [create_pdu.event_id, pl_pdu.event_id, mod_member_pdu.event_id],
            "depth": 35,
        }))
        .unwrap(),
        &RoomVersionId::V11,
    );
    let prev_err = crate::event::handler::process_incoming_pdu(
        &peer_server,
        &bad_prev_id,
        &room_v11,
        &RoomVersionId::V11,
        bad_prev_wire,
        true,
        false,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(prev_err, crate::AppError::Matrix(ref m) if m.kind == ErrorKind::InvalidParam),
        "expected M_INVALID_PARAM for > 20 prev_events, got {prev_err:?}"
    );

    let too_many_auths: Vec<String> = (0..11)
        .map(|i| format!("$auth-{i}:{}", peer.server_name))
        .collect();
    let (bad_auth_id, bad_auth_wire) = peer.sign_pdu(
        serde_json::from_value(json!({
            "room_id": room_v11,
            "sender": remote_mod,
            "origin": peer.server_name,
            "origin_server_ts": 1001,
            "type": "m.room.message",
            "content": {"msgtype": "m.text", "body": "11 auths"},
            "prev_events": [prev_tips[0]],
            "auth_events": too_many_auths,
            "depth": 35,
        }))
        .unwrap(),
        &RoomVersionId::V11,
    );
    let auth_err = crate::event::handler::process_incoming_pdu(
        &peer_server,
        &bad_auth_id,
        &room_v11,
        &RoomVersionId::V11,
        bad_auth_wire,
        true,
        false,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(auth_err, crate::AppError::Matrix(ref m) if m.kind == ErrorKind::InvalidParam),
        "expected M_INVALID_PARAM for > 10 auth_events, got {auth_err:?}"
    );

    // 3B. V11 wrong `m.room.create` in `auth_events` rejected vs V12 `m.room.create`-less
    // `auth_events` accepted.
    let (rogue_create_id, rogue_create_wire) = peer.sign_pdu(
        serde_json::from_value(json!({
            "room_id": room_v11,
            "sender": remote_mod,
            "origin": peer.server_name,
            "origin_server_ts": 1002,
            "type": "m.room.create",
            "state_key": "",
            "content": {"room_version": "11"},
            "prev_events": [],
            "auth_events": [],
            "depth": 1,
        }))
        .unwrap(),
        &RoomVersionId::V11,
    );
    let rogue_create_outlier = crate::event::handler::process_to_outlier_pdu(
        &peer_server,
        &rogue_create_id,
        &room_v11,
        &RoomVersionId::V11,
        rogue_create_wire,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        rogue_create_outlier.pdu.rejection_reason.as_deref(),
        Some("incoming event refers to wrong create event"),
        "duplicate/rogue m.room.create in an existing room must be rejected"
    );

    let wrong_create_ref: OwnedEventId = format!("$wrong-create:{}", peer.server_name)
        .try_into()
        .unwrap();
    let (wrong_v11_id, wrong_v11_wire) = peer.sign_pdu(
        serde_json::from_value(json!({
            "room_id": room_v11,
            "sender": remote_mod,
            "origin": peer.server_name,
            "origin_server_ts": 1003,
            "type": "m.room.message",
            "content": {"msgtype": "m.text", "body": "wrong v11 create"},
            "prev_events": [topic_event_id],
            "auth_events": [wrong_create_ref, pl_pdu.event_id, mod_member_pdu.event_id],
            "depth": 36,
        }))
        .unwrap(),
        &RoomVersionId::V11,
    );
    let wrong_v11_outlier = crate::event::handler::process_to_outlier_pdu(
        &peer_server,
        &wrong_v11_id,
        &room_v11,
        &RoomVersionId::V11,
        wrong_v11_wire,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        wrong_v11_outlier.pdu.rejection_reason.as_deref(),
        Some("incoming event refers to wrong create event"),
        "V11 event referencing wrong m.room.create must be rejected"
    );

    // Room Version 12: valid non-create event has NO `m.room.create` in `auth_events` and MUST
    // succeed!
    let room_v12 = create_room_with_version(&service, &alice_token, "12").await;
    {
        let lock = crate::room::lock_state(&room_v12).await;
        crate::room::timeline::build_and_append_pdu(
            PduBuilder {
                event_type: "m.room.member".into(),
                state_key: Some(remote_mod.to_string()),
                content: serde_json::value::to_raw_value(&json!({"membership": "join"})).unwrap(),
                ..Default::default()
            },
            &remote_mod,
            &room_v12,
            &RoomVersionId::V12,
            &lock,
        )
        .await
        .unwrap();
    }
    data::room::add_joined_server(&room_v12, &peer_server)
        .await
        .unwrap();
    let v12_pl = crate::room::get_state(&room_v12, &StateEventType::RoomPowerLevels, "", None)
        .await
        .unwrap();
    let v12_mod_member = crate::room::get_state(
        &room_v12,
        &StateEventType::RoomMember,
        remote_mod.as_str(),
        None,
    )
    .await
    .unwrap();
    let v12_tips = state::get_forward_extremities(&room_v12).await.unwrap();
    let (v12_msg_id, v12_msg_wire) = peer.sign_pdu(
        serde_json::from_value(json!({
            "room_id": room_v12,
            "sender": remote_mod,
            "origin": peer.server_name,
            "origin_server_ts": 1004,
            "type": "m.room.message",
            "content": {"msgtype": "m.text", "body": "valid v12 message"},
            "prev_events": [v12_tips[0]],
            "auth_events": [v12_pl.event_id, v12_mod_member.event_id],
            "depth": 10,
        }))
        .unwrap(),
        &RoomVersionId::V12,
    );
    crate::event::handler::process_incoming_pdu(
        &peer_server,
        &v12_msg_id,
        &room_v12,
        &RoomVersionId::V12,
        v12_msg_wire,
        true,
        false,
    )
    .await
    .unwrap();
    let stored_v12 = crate::room::timeline::get_pdu(&v12_msg_id).await.unwrap();
    assert!(
        !stored_v12.is_outlier && !stored_v12.soft_failed && !stored_v12.rejected(),
        "valid V12 event without m.room.create in auth_events must be promoted to the live timeline"
    );

    // V12 event that illegally includes `m.room.create` in `auth_events` must be rejected!
    let v12_create_id = EventId::parse(format!("${}", room_v12.strip_sigil())).unwrap();
    let (bad_v12_id, bad_v12_wire) = peer.sign_pdu(
        serde_json::from_value(json!({
            "room_id": room_v12,
            "sender": remote_mod,
            "origin": peer.server_name,
            "origin_server_ts": 1005,
            "type": "m.room.message",
            "content": {"msgtype": "m.text", "body": "bad v12 with create in auth_events"},
            "prev_events": [v12_msg_id],
            "auth_events": [v12_create_id, v12_pl.event_id, v12_mod_member.event_id],
            "depth": 11,
        }))
        .unwrap(),
        &RoomVersionId::V12,
    );
    let bad_v12_outlier = crate::event::handler::process_to_outlier_pdu(
        &peer_server,
        &bad_v12_id,
        &room_v12,
        &RoomVersionId::V12,
        bad_v12_wire,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        bad_v12_outlier.pdu.rejected(),
        "V12 event listing m.room.create in auth_events must be rejected"
    );

    // 3C. Bounded outbound federation reads reject oversized `/event`, `/state`, and
    // `/get_missing_events`.
    peer.oversized_mode.store(true, Ordering::SeqCst);

    let event_fetch_err = crate::event::fetching::fetch_event(&peer_server, &topic_event_id)
        .await
        .unwrap_err();
    assert!(
        matches!(event_fetch_err, crate::AppError::Matrix(ref m) if m.kind == ErrorKind::TooLarge),
        "expected M_TOO_LARGE from oversized /event response, got {event_fetch_err:?}"
    );

    let state_fetch_err = crate::event::fetching::fetch_and_process_missing_state(
        &peer_server,
        &room_v11,
        &RoomVersionId::V11,
        &topic_event_id,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(state_fetch_err, crate::AppError::Matrix(ref m) if m.kind == ErrorKind::TooLarge),
        "expected M_TOO_LARGE from oversized /state response, got {state_fetch_err:?}"
    );

    let mut missing_parent_probe = stored_v12.pdu.clone();
    missing_parent_probe.event_id = "$probe-missing-parent:pr15-review.test".try_into().unwrap();
    missing_parent_probe.prev_events =
        vec!["$nonexistent-parent:pr15-review.test".try_into().unwrap()];
    let missing_fetch_err = crate::event::fetching::fetch_and_process_missing_events(
        &peer_server,
        &room_v12,
        &RoomVersionId::V12,
        &missing_parent_probe,
        false,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(missing_fetch_err, crate::AppError::Matrix(ref m) if m.kind == ErrorKind::TooLarge),
        "expected M_TOO_LARGE from oversized /get_missing_events response, got {missing_fetch_err:?}"
    );
}
