//! Regression tests for PR 19:
//! 1. Concurrent multi-instance `server_local_keypairs` persistence convergence & restart
//!    stability, plus explicit `[keypair]` config override.
//! 2. `state_frame_id`-coherent `appservice_in_room` (only counting `membership == "join"`) and
//!    `ROOM_ID_SPACE_CHUNK_CACHE` invalidation across simulated remote-node DB writes + remote TTL.
//! 3. Supervisor panic recovery with exponential backoff, `/ready` crash-loop degradation and
//!    recovery, and graceful shutdown drain.
//! 4. Presence `idle_timeout` (`online` -> `unavailable`) and `offline_timeout` (`unavailable` ->
//!    `offline`) transitions.
//! 5. `/diagnostics` and `/metrics` access guard (`403 Forbidden` for external or non-loopback
//!    forwarded IPs vs `200 OK` for loopback, local admin bearer token, or `admin.mas_secret`).
//! 6. `"Palpo"` branding in `info::version::name()` and GitHub bug report URL.
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use diesel::sql_types::{BigInt, Text};
use horme::RunQueryDsl;
use salvo::http::StatusCode;
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use super::*;
use crate::config::{KeypairConfig, ServerConfig};
use crate::core::appservice::Registration;
use crate::core::federation::space::SpaceHierarchyParentSummary;
use crate::core::identifiers::*;
use crate::core::presence::PresenceState;
use crate::core::room::RoomType;
use crate::core::signatures::Ed25519KeyPair;
use crate::core::space::SpaceRoomJoinRule;
use crate::core::{OwnedDeviceId, UnixMillis};
use crate::data;
use crate::room::space::{Identifier, REMOTE_SPACE_SUMMARY_TTL, SummaryAccessibility};

const LOCAL_SERVER: &str = "pr19-review.test";
const MAS_SECRET: &str = "pr19-mas-secret-token";
const ADMIN_TOKEN: &str = "tok-pr19-alice-admin";
const REGULAR_TOKEN: &str = "tok-pr19-bob-regular";

fn run_async(work: impl std::future::Future<Output = ()> + Send + 'static) {
    std::thread::Builder::new()
        .name("pr19-multi-instance-ops-review".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .thread_stack_size(16 * 1024 * 1024)
                .enable_all()
                .build()
                .unwrap()
                .block_on(work);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn unit_branding_and_backoff_contracts() {
    assert_eq!(crate::info::version::name(), "Palpo");
    assert!(crate::info::version::user_agent().starts_with("Palpo/"));
    assert_eq!(
        crate::admin::processor::BUG_REPORT_URL,
        "https://github.com/palpo-im/palpo/issues/new"
    );

    let policy = SupervisionPolicy {
        initial_backoff: Duration::from_millis(100),
        max_backoff: Duration::from_millis(500),
        crash_loop_threshold: 3,
        crash_loop_window: Duration::from_secs(30),
    };
    assert_eq!(compute_backoff(&policy, 1), Duration::from_millis(100));
    assert_eq!(compute_backoff(&policy, 2), Duration::from_millis(200));
    assert_eq!(compute_backoff(&policy, 3), Duration::from_millis(400));
    assert_eq!(compute_backoff(&policy, 4), Duration::from_millis(500));
    assert_eq!(
        compute_backoff(&policy, u32::MAX),
        Duration::from_millis(500)
    );
}

#[test]
fn unit_worker_errors_preserve_the_last_success_until_recovery() {
    let mut state = WorkerState::new();
    state.record_completion(Err(()));
    assert_eq!(state.snapshot("cleanup").last_success_age_ms, None);
    state.record_completion(Ok(()));
    assert_eq!(state.consecutive_errors, 0);

    let previous = Instant::now() - Duration::from_secs(60);
    state.last_success = Some(previous);
    for _ in 0..3 {
        state.record_completion(Err(()));
    }
    let failed = state.snapshot("cleanup");
    assert_eq!(failed.consecutive_errors, 3);
    assert_eq!(failed.panic_count, 0);
    assert_eq!(failed.restart_count, 0);
    assert!(failed.last_success_age_ms.unwrap() >= 60_000);
    assert!(state.last_heartbeat > state.last_success);
    assert!(state.is_healthy(false));
    state.record_panic(&SupervisionPolicy::default());
    assert_eq!(state.last_success, Some(previous));
    assert_eq!(state.consecutive_errors, 3);

    state.record_completion(Ok(()));
    let recovered = state.snapshot("cleanup");
    assert_eq!(recovered.consecutive_errors, 0);
    assert_eq!(recovered.consecutive_panics, 0);
    assert_eq!(recovered.panic_count, 1);
    assert_eq!(state.last_success, state.last_heartbeat);
}

#[tokio::test]
async fn unit_returned_error_is_visible_without_a_restart() {
    let sup = Supervisor::new_isolated();
    sup.spawn_fallible_periodic(
        "cleanup",
        Duration::from_secs(60),
        true,
        SupervisionPolicy::default(),
        || async { Err(()) },
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while sup.snapshots()[0].consecutive_errors == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let failed = &sup.snapshots()[0];
    assert_eq!(failed.consecutive_errors, 1);
    assert!(failed.last_success_age_ms.is_none());
    assert_eq!(failed.restart_count, 0);
    assert!(sup.all_healthy());
    assert!(sup.shutdown_and_drain(Duration::from_secs(2)).await);
}

#[tokio::test]
async fn unit_isolated_supervisor_recovers_panics_and_drains_on_shutdown() {
    let sup = Supervisor::new_isolated();
    assert!(sup.all_healthy());
    assert!(sup.snapshots().is_empty());

    let attempts = Arc::new(AtomicU32::new(0));
    let should_panic = Arc::new(AtomicBool::new(true));
    let policy = SupervisionPolicy {
        initial_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(40),
        crash_loop_threshold: 2,
        crash_loop_window: Duration::from_millis(350),
    };

    {
        let attempts = Arc::clone(&attempts);
        let should_panic = Arc::clone(&should_panic);
        sup.spawn_periodic(
            "unit_flaky_worker",
            Duration::from_millis(500),
            false,
            policy,
            move || {
                let attempts = Arc::clone(&attempts);
                let should_panic = Arc::clone(&should_panic);
                async move {
                    attempts.fetch_add(1, Ordering::AcqRel);
                    if AtomicBool::load(&should_panic, Ordering::Acquire) {
                        panic!("simulated worker panic");
                    }
                }
            },
        );
    }

    tokio::time::timeout(Duration::from_secs(3), async {
        while sup.all_healthy() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("crash-looping worker must mark supervisor degraded");

    let degraded_snap = sup.snapshots();
    assert_eq!(degraded_snap.len(), 1);
    assert!(degraded_snap[0].degraded);
    assert!(degraded_snap[0].panic_count >= 2);
    assert!(degraded_snap[0].restart_count >= 2);
    assert!(degraded_snap[0].last_success_age_ms.is_none());

    should_panic.store(false, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !sup.all_healthy() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("worker must clear degraded state once a step succeeds");

    let healthy_snap = sup.snapshots();
    assert!(!healthy_snap[0].degraded);
    assert_eq!(healthy_snap[0].consecutive_panics, 0);
    assert!(healthy_snap[0].last_success_age_ms.is_some());

    assert!(sup.shutdown_and_drain(Duration::from_secs(2)).await);
    assert!(!sup.snapshots()[0].running);
    assert!(sup.all_healthy());
}

async fn create_local_user(
    localpart: &str,
    is_admin: bool,
    device_id: &str,
    access_token: &str,
) -> OwnedUserId {
    let user_id = UserId::parse(format!("@{localpart}:{LOCAL_SERVER}")).unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: user_id.clone(),
        ty: None,
        is_admin,
        is_guest: false,
        is_local: true,
        localpart: localpart.to_owned(),
        server_name: user_id.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::user::ensure_profile_exists(&user_id).await.unwrap();
    data::user::device::create_device(
        &user_id,
        &OwnedDeviceId::from(device_id),
        access_token,
        None,
        None,
    )
    .await
    .unwrap();
    crate::user::get_push_rules(&user_id).await.unwrap();
    user_id
}

async fn insert_synthetic_state_frame(room_id: &RoomId, tag: &[u8]) -> i64 {
    #[derive(diesel::QueryableByName)]
    struct FrameRow {
        #[diesel(sql_type = BigInt)]
        id: i64,
    }
    diesel::sql_query(
        "INSERT INTO room_state_frames (room_id, hash_data) VALUES ($1, $2) RETURNING id",
    )
    .bind::<Text, _>(room_id.as_str())
    .bind::<diesel::sql_types::Bytea, _>(tag)
    .get_result::<FrameRow>(&mut data::db())
    .await
    .unwrap()
    .id
}

async fn send_with_peer(service: &Service, builder: RequestBuilder, peer: SocketAddr) -> Response {
    let mut req = builder.build();
    *req.remote_addr_mut() = salvo::conn::SocketAddr::from(peer);
    service.handle(req).await
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_multi_instance_keypair_coherent_caches_supervision_and_ops_security() {
    run_async(async {
        crate::test_database::init();

        let conf: ServerConfig = serde_json::from_value(json!({
            "server_name": LOCAL_SERVER,
            "db": { "url": "postgres://redacted-secret-password@localhost/palpo_secret_db" },
            "auto_join_rooms": [],
            "ip_range_denylist": [],
            "admin": { "mas_secret": MAS_SECRET },
            "presence": {
                "allow_local": true,
                "allow_incoming": true,
                "allow_outgoing": false,
                "idle_timeout": 5000,
                "offline_timeout": 20000,
                "timeout_remote_users": false
            }
        }))
        .unwrap();
        crate::config::CONFIG.set(conf.clone()).unwrap();

        // 1. Branding check.
        assert_eq!(crate::info::version::name(), "Palpo");
        assert_eq!(
            crate::admin::processor::BUG_REPORT_URL,
            "https://github.com/palpo-im/palpo/issues/new"
        );

        // 2. Concurrent multi-instance `server_local_keypairs` persistence convergence & restart
        //    stability.
        assert!(conf.keypair.is_none());
        let mut boot_tasks = Vec::new();
        for _ in 0..8 {
            let boot_conf = conf.clone();
            boot_tasks.push(tokio::spawn(async move {
                let kp = crate::config::load_or_persist_keypair(&boot_conf)
                    .await
                    .unwrap();
                (kp.version().to_owned(), kp.public_key().to_vec())
            }));
        }
        let mut resolved_keys = Vec::new();
        for handle in boot_tasks {
            resolved_keys.push(handle.await.unwrap());
        }
        let (canonical_version, canonical_pubkey) = resolved_keys[0].clone();
        for (version, pubkey) in &resolved_keys {
            assert_eq!(version, &canonical_version);
            assert_eq!(pubkey, &canonical_pubkey);
        }

        // Simulated restart reads back the exact same persisted Ed25519 keypair.
        let restarted_kp = crate::config::load_or_persist_keypair(&conf).await.unwrap();
        assert_eq!(restarted_kp.version(), canonical_version);
        assert_eq!(restarted_kp.public_key(), canonical_pubkey.as_slice());

        #[derive(diesel::QueryableByName)]
        struct CountRow {
            #[diesel(sql_type = BigInt)]
            cnt: i64,
        }
        let persisted_rows = diesel::sql_query(
            "SELECT COUNT(*)::BIGINT AS cnt FROM server_local_keypairs WHERE server_id = $1",
        )
        .bind::<Text, _>(LOCAL_SERVER)
        .get_result::<CountRow>(&mut data::db())
        .await
        .unwrap();
        assert_eq!(persisted_rows.cnt, 1);

        // Explicit `[keypair]` config takes precedence without overwriting the DB row.
        let explicit_der = Ed25519KeyPair::generate().unwrap();
        let explicit_kp = Ed25519KeyPair::from_der(&explicit_der, "explicit1".into()).unwrap();
        let mut override_conf = conf.clone();
        override_conf.keypair = Some(KeypairConfig {
            version: "explicit1".into(),
            document: STANDARD.encode(&explicit_der),
        });
        let loaded_explicit = crate::config::load_or_persist_keypair(&override_conf)
            .await
            .unwrap();
        assert_eq!(loaded_explicit.version(), "explicit1");
        assert_eq!(loaded_explicit.public_key(), explicit_kp.public_key());
        let after_override = crate::config::load_or_persist_keypair(&conf).await.unwrap();
        assert_eq!(after_override.version(), canonical_version);
        assert_eq!(after_override.public_key(), canonical_pubkey.as_slice());

        let _ = crate::config::install_keypair(restarted_kp);

        // Seed admin user `alice` and non-admin user `bob`.
        let alice = create_local_user("alice", true, "ALICEDEV", ADMIN_TOKEN).await;
        let _bob = create_local_user("bob", false, "BOBDEV", REGULAR_TOKEN).await;

        let service = Service::new(crate::routing::root());

        // 3. Cross-instance `state_frame_id`-coherent `appservice_in_room` & joined-only filtering.
        let registration: Registration = serde_json::from_value(json!({
            "id": "bridge-review",
            "url": "http://127.0.0.1:65530",
            "as_token": "as-tok-review",
            "hs_token": "hs-tok-review",
            "sender_localpart": "bridge_bot",
            "rate_limited": false,
            "namespaces": {
                "users": [{ "exclusive": true, "regex": format!("@_irc_.*:{LOCAL_SERVER}") }],
                "aliases": [],
                "rooms": []
            }
        }))
        .unwrap();
        crate::appservice::register_appservice(registration)
            .await
            .unwrap();
        let all_as = crate::appservice::all().await.unwrap();
        let as_info = all_as.get("bridge-review").unwrap();

        let mut create_room_res = TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .add_header("authorization", format!("Bearer {ADMIN_TOKEN}"), true)
            .json(&json!({ "room_version": "11", "preset": "public_chat" }))
            .send(&service)
            .await;
        assert_eq!(create_room_res.status_code, Some(StatusCode::OK));
        let created_room_json: Value = create_room_res.take_json().await.unwrap();
        let room_id: OwnedRoomId = created_room_json["room_id"]
            .as_str()
            .unwrap()
            .try_into()
            .unwrap();

        let initial_frame = crate::room::get_current_frame_id(&room_id)
            .await
            .unwrap()
            .expect("created room must have a state_frame_id");
        assert!(
            !crate::room::appservice_in_room(&room_id, as_info)
                .await
                .unwrap()
        );

        // Simulated Node B invites `@_irc_guest` (`membership = 'invite'`) and advances
        // `state_frame_id`.
        let bridge_member = format!("@_irc_guest:{LOCAL_SERVER}");
        let invite_frame = insert_synthetic_state_frame(&room_id, b"pr19-frame-invite").await;
        diesel::sql_query(
            "INSERT INTO room_users (event_id, event_sn, room_id, room_server_id, user_id, user_server_id, sender_id, membership, forgotten, created_at) \
             VALUES ('$syn_inv:pr19', 900001, $1, $2, $3, $2, $4, 'invite', FALSE, 1000)",
        )
        .bind::<Text, _>(room_id.as_str())
        .bind::<Text, _>(LOCAL_SERVER)
        .bind::<Text, _>(&bridge_member)
        .bind::<Text, _>(alice.as_str())
        .execute(&mut data::db())
        .await
        .unwrap();
        diesel::sql_query("UPDATE rooms SET state_frame_id = $1 WHERE id = $2")
            .bind::<BigInt, _>(invite_frame)
            .bind::<Text, _>(room_id.as_str())
            .execute(&mut data::db())
            .await
            .unwrap();
        assert!(
            !crate::room::appservice_in_room(&room_id, as_info)
                .await
                .unwrap(),
            "invited (not yet joined) namespace user must NOT mark appservice_in_room true"
        );

        // Update `room_users.membership = 'join'` WITHOUT changing `state_frame_id` yet:
        // confirms `invite_frame` was cached in memory.
        diesel::sql_query(
            "UPDATE room_users SET membership = 'join' WHERE room_id = $1 AND user_id = $2",
        )
        .bind::<Text, _>(room_id.as_str())
        .bind::<Text, _>(&bridge_member)
        .execute(&mut data::db())
        .await
        .unwrap();
        assert!(
            !crate::room::appservice_in_room(&room_id, as_info)
                .await
                .unwrap(),
            "unchanged state_frame_id must hit the bounded frame-tagged cache"
        );

        // Now advance `rooms.state_frame_id` (simulating Node B committing the join state frame):
        // Node A's cache automatically misses and observes `true`!
        let join_frame = insert_synthetic_state_frame(&room_id, b"pr19-frame-join").await;
        diesel::sql_query("UPDATE rooms SET state_frame_id = $1 WHERE id = $2")
            .bind::<BigInt, _>(join_frame)
            .bind::<Text, _>(room_id.as_str())
            .execute(&mut data::db())
            .await
            .unwrap();
        assert!(
            crate::room::appservice_in_room(&room_id, as_info)
                .await
                .unwrap(),
            "advancing state_frame_id on another instance must invalidate stale false cache"
        );

        // Simulated Node B commits a `leave` for `@_irc_guest` and advances `state_frame_id`:
        // left users must NOT cause stale `true`!
        let leave_frame = insert_synthetic_state_frame(&room_id, b"pr19-frame-leave").await;
        diesel::sql_query(
            "UPDATE room_users SET membership = 'leave' WHERE room_id = $1 AND user_id = $2",
        )
        .bind::<Text, _>(room_id.as_str())
        .bind::<Text, _>(&bridge_member)
        .execute(&mut data::db())
        .await
        .unwrap();
        diesel::sql_query("UPDATE rooms SET state_frame_id = $1 WHERE id = $2")
            .bind::<BigInt, _>(leave_frame)
            .bind::<Text, _>(room_id.as_str())
            .execute(&mut data::db())
            .await
            .unwrap();
        assert!(
            !crate::room::appservice_in_room(&room_id, as_info)
                .await
                .unwrap(),
            "left bridge user must not keep appservice_in_room true"
        );

        // Restore room's real state_frame_id so subsequent operations on `room_id` remain
        // consistent.
        diesel::sql_query("UPDATE rooms SET state_frame_id = $1 WHERE id = $2")
            .bind::<BigInt, _>(initial_frame)
            .bind::<Text, _>(room_id.as_str())
            .execute(&mut data::db())
            .await
            .unwrap();

        // 4. Cross-instance `state_frame_id`-coherent `ROOM_ID_SPACE_CHUNK_CACHE` & remote TTL.
        let mut space_res = TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .add_header("authorization", format!("Bearer {ADMIN_TOKEN}"), true)
            .json(&json!({
                "room_version": "11",
                "preset": "public_chat",
                "name": "Root Space",
                "creation_content": { "type": "m.space" }
            }))
            .send(&service)
            .await;
        assert_eq!(space_res.status_code, Some(StatusCode::OK));
        let space_json: Value = space_res.take_json().await.unwrap();
        let space_id: OwnedRoomId = space_json["room_id"].as_str().unwrap().try_into().unwrap();

        let mut child_b_res = TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .add_header("authorization", format!("Bearer {ADMIN_TOKEN}"), true)
            .json(&json!({
                "room_version": "11",
                "preset": "public_chat",
                "name": "Child B"
            }))
            .send(&service)
            .await;
        assert_eq!(child_b_res.status_code, Some(StatusCode::OK));
        let child_b_json: Value = child_b_res.take_json().await.unwrap();
        let child_b_id: OwnedRoomId = child_b_json["room_id"]
            .as_str()
            .unwrap()
            .try_into()
            .unwrap();

        // Attach first child (`room_id`).
        let link_a_res = TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{space_id}/state/m.space.child/{room_id}"
        ))
        .add_header("authorization", format!("Bearer {ADMIN_TOKEN}"), true)
        .json(&json!({ "via": [LOCAL_SERVER], "suggested": true }))
        .send(&service)
        .await;
        assert_eq!(link_a_res.status_code, Some(StatusCode::OK));

        let space_frame_1 = crate::room::get_current_frame_id(&space_id)
            .await
            .unwrap()
            .unwrap();
        let summary_1 = match crate::room::space::get_summary_and_children_local(
            &space_id,
            &Identifier::UserId(&alice),
            false,
        )
        .await
        .unwrap()
        {
            Some(SummaryAccessibility::Accessible(summary)) => summary,
            other => panic!("expected accessible space summary, got {other:?}"),
        };
        assert_eq!(summary_1.children_state.len(), 1);

        // Commit second child (`child_b_id`), producing `space_frame_2` in PostgreSQL.
        let link_b_res = TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{space_id}/state/m.space.child/{child_b_id}"
        ))
        .add_header("authorization", format!("Bearer {ADMIN_TOKEN}"), true)
        .json(&json!({ "via": [LOCAL_SERVER], "suggested": true }))
        .send(&service)
        .await;
        assert_eq!(link_b_res.status_code, Some(StatusCode::OK));
        let space_frame_2 = crate::room::get_current_frame_id(&space_id)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(space_frame_1, space_frame_2);

        // Seed Node A's stale 1-child summary tagged with `space_frame_1` back into
        // `ROOM_ID_SPACE_CHUNK_CACHE` (simulating Node B having committed `space_frame_2`
        // without running Node A's local invalidation).
        crate::room::space::insert_cached_summary_for_test(
            space_id.clone(),
            false,
            summary_1,
            Some(space_frame_1),
            Duration::ZERO,
        );

        let summary_2 = match crate::room::space::get_summary_and_children_local(
            &space_id,
            &Identifier::UserId(&alice),
            false,
        )
        .await
        .unwrap()
        {
            Some(SummaryAccessibility::Accessible(summary)) => summary,
            other => panic!("expected refreshed space summary, got {other:?}"),
        };
        assert_eq!(
            summary_2.children_state.len(),
            2,
            "stale frame-tagged space cache entry must miss when PostgreSQL state_frame_id advances"
        );

        // Verify remote space summary TTL expiry.
        let remote_room: OwnedRoomId = "!remote_space:peer.example".try_into().unwrap();
        let remote_summary = SpaceHierarchyParentSummary {
            canonical_alias: None,
            name: Some("Remote Cached".into()),
            num_joined_members: 3,
            room_id: remote_room.clone(),
            topic: None,
            world_readable: true,
            guest_can_join: false,
            avatar_url: None,
            join_rule: SpaceRoomJoinRule::Public,
            room_type: Some(RoomType::Space),
            children_state: Vec::new(),
            allowed_room_ids: Vec::new(),
            encryption: None,
            room_version: None,
        };
        crate::room::space::insert_cached_summary_for_test(
            remote_room.clone(),
            false,
            remote_summary.clone(),
            None,
            Duration::from_secs(10),
        );
        assert!(
            crate::room::space::get_summary_and_children_local(
                &remote_room,
                &Identifier::UserId(&alice),
                false,
            )
            .await
            .unwrap()
            .is_some(),
            "fresh remote space cache entry within TTL should hit"
        );

        crate::room::space::insert_cached_summary_for_test(
            remote_room.clone(),
            false,
            remote_summary,
            None,
            REMOTE_SPACE_SUMMARY_TTL + Duration::from_secs(5),
        );
        assert!(
            crate::room::space::get_summary_and_children_local(
                &remote_room,
                &Identifier::UserId(&alice),
                false,
            )
            .await
            .unwrap()
            .is_none(),
            "expired remote space cache entry beyond TTL must miss and evict"
        );

        // 5. Presence `idle_timeout` -> `unavailable` and `offline_timeout` -> `offline`.
        crate::user::set_presence(
            &alice,
            Some(PresenceState::Online),
            Some("Focusing".into()),
            true,
        )
        .await
        .unwrap();
        let active_row = data::user::get_presence(&alice).await.unwrap().unwrap();
        assert_eq!(active_row.state.as_deref(), Some("online"));
        assert_eq!(active_row.currently_active, Some(true));
        let base_ms = active_row.last_active_at.unwrap().0;

        // Neither old remote users nor local rows with recent activity may
        // consume the entire batch before the eligible local user.
        diesel::sql_query(
            "INSERT INTO user_presences (user_id, state, updated_at, last_active_at)
             SELECT '@remote' || n || ':elsewhere.test', 'online', 0, 0
             FROM generate_series(1, 500) n
             UNION ALL
             SELECT '@recent' || n || ':' || $1, 'online', 0, $2
             FROM generate_series(1, 500) n",
        )
        .bind::<diesel::sql_types::Text, _>(alice.server_name().as_str())
        .bind::<diesel::sql_types::BigInt, _>(base_ms as i64 + 6000)
        .execute(&mut data::db())
        .await
        .unwrap();
        // Sweep after 6s (>= idle_timeout 5s, < offline_timeout 20s) -> `unavailable`.
        let idled = crate::user::presence::sweep_presence_timeouts(UnixMillis(base_ms + 6_000))
            .await
            .unwrap();
        assert_eq!(idled, 1);
        diesel::sql_query(
            "DELETE FROM user_presences WHERE user_id LIKE '@recent%' OR user_id LIKE '@remote%'",
        )
        .execute(&mut data::db())
        .await
        .unwrap();
        let idle_event = data::user::last_presence(&alice).await.unwrap();
        assert_eq!(idle_event.content.presence, PresenceState::Unavailable);
        assert_eq!(idle_event.content.status_msg.as_deref(), Some("Focusing"));
        assert_eq!(idle_event.content.currently_active, Some(false));

        // Sweep at 12s (already `unavailable`, still < offline_timeout 20s) -> 0 updates.
        let idle_sn_before = data::user::presence_sn(&alice).await.unwrap();
        let unchanged =
            crate::user::presence::sweep_presence_timeouts(UnixMillis(base_ms + 12_000))
                .await
                .unwrap();
        assert_eq!(unchanged, 0);
        assert_eq!(
            data::user::presence_sn(&alice).await.unwrap(),
            idle_sn_before
        );

        // Sweep after 25s (>= offline_timeout 20s) -> `offline`.
        let offlined = crate::user::presence::sweep_presence_timeouts(UnixMillis(base_ms + 25_000))
            .await
            .unwrap();
        assert_eq!(offlined, 1);
        let offline_event = data::user::last_presence(&alice).await.unwrap();
        assert_eq!(offline_event.content.presence, PresenceState::Offline);
        assert_eq!(
            offline_event.content.status_msg.as_deref(),
            Some("Focusing")
        );
        assert_eq!(offline_event.content.currently_active, Some(false));

        // 6. Supervisor panic recovery + `/ready` crash-loop degradation & recovery.
        crate::sending::guard::init().start();
        crate::readiness::mark_startup_complete();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !crate::readiness::check().await.ready {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("server must become ready once outbound guard starts");

        let ready_ok = TestClient::get("http://localhost/ready")
            .send(&service)
            .await;
        assert_eq!(ready_ok.status_code, Some(StatusCode::OK));

        let crash_probe_panic = Arc::new(AtomicBool::new(true));
        {
            let crash_probe_panic = Arc::clone(&crash_probe_panic);
            crate::supervisor::spawn_periodic_with_policy(
                "review_crash_probe",
                Duration::from_millis(15),
                true,
                SupervisionPolicy {
                    initial_backoff: Duration::from_millis(10),
                    max_backoff: Duration::from_millis(40),
                    crash_loop_threshold: 3,
                    crash_loop_window: Duration::from_secs(15),
                },
                move || {
                    let crash_probe_panic = Arc::clone(&crash_probe_panic);
                    async move {
                        if AtomicBool::load(&crash_probe_panic, Ordering::Acquire) {
                            panic!("synthetic crash-loop panic for readiness review");
                        }
                    }
                },
            );
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            while crate::supervisor::all_healthy() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("crash-looping global worker must degrade readiness");

        let mut degraded_ready_res = TestClient::get("http://localhost/ready")
            .send(&service)
            .await;
        assert_eq!(
            degraded_ready_res.status_code,
            Some(StatusCode::SERVICE_UNAVAILABLE)
        );
        let degraded_ready_body: Value = degraded_ready_res.take_json().await.unwrap();
        assert_eq!(degraded_ready_body["ready"], false);
        assert_eq!(degraded_ready_body["supervised_workers_healthy"], false);

        // `/health` liveness stays 200 OK even while `/ready` is 503 degraded.
        let health_res = TestClient::get("http://localhost/health")
            .send(&service)
            .await;
        assert_eq!(health_res.status_code, Some(StatusCode::OK));

        // Let the supervised worker recover and verify `/ready` returns to 200 OK.
        crash_probe_panic.store(false, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !crate::readiness::check().await.ready {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("recovered worker must restore readiness");

        let recovered_ready_res = TestClient::get("http://localhost/ready")
            .send(&service)
            .await;
        assert_eq!(recovered_ready_res.status_code, Some(StatusCode::OK));

        // 7. `/diagnostics` & `/metrics` access guard (external 403 vs loopback/admin/mas_secret
        //    200).
        let external_peer =
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 42), 51234));
        let loopback_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 51235));
        let loopback_v6 = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 51236, 0, 0));
        let mapped_loopback_v6 = SocketAddr::V6(SocketAddrV6::new(
            Ipv4Addr::LOCALHOST.to_ipv6_mapped(),
            51237,
            0,
            0,
        ));

        for endpoint in ["diagnostics", "metrics"] {
            let url = format!("http://localhost/{endpoint}");

            // Unauthenticated external IP -> 403 Forbidden + Cache-Control: no-store.
            let ext_unauth = send_with_peer(&service, TestClient::get(&url), external_peer).await;
            assert_eq!(ext_unauth.status_code, Some(StatusCode::FORBIDDEN));
            assert_eq!(ext_unauth.headers()["cache-control"], "no-store");

            // Non-admin user token from external IP -> 403 Forbidden.
            let ext_non_admin = send_with_peer(
                &service,
                TestClient::get(&url).add_header(
                    "authorization",
                    format!("Bearer {REGULAR_TOKEN}"),
                    true,
                ),
                external_peer,
            )
            .await;
            assert_eq!(ext_non_admin.status_code, Some(StatusCode::FORBIDDEN));

            // Loopback peer forwarding an external client IP via reverse proxy headers -> 403.
            let proxied_ext_xff = send_with_peer(
                &service,
                TestClient::get(&url).add_header("x-forwarded-for", "198.51.100.99", true),
                loopback_v4,
            )
            .await;
            assert_eq!(proxied_ext_xff.status_code, Some(StatusCode::FORBIDDEN));

            let proxied_ext_fwd = send_with_peer(
                &service,
                TestClient::get(&url).add_header(
                    "forwarded",
                    "for=198.51.100.99;proto=https",
                    true,
                ),
                loopback_v4,
            )
            .await;
            assert_eq!(proxied_ext_fwd.status_code, Some(StatusCode::FORBIDDEN));

            // Direct loopback IPv4, IPv6 ::1, and IPv4-mapped ::ffff:127.0.0.1 -> 200 OK.
            for local_peer in [loopback_v4, loopback_v6, mapped_loopback_v6] {
                let local_ok = send_with_peer(&service, TestClient::get(&url), local_peer).await;
                assert_eq!(local_ok.status_code, Some(StatusCode::OK));
            }

            // External IP with local admin bearer token -> 200 OK.
            let admin_ok = send_with_peer(
                &service,
                TestClient::get(&url).add_header(
                    "authorization",
                    format!("Bearer {ADMIN_TOKEN}"),
                    true,
                ),
                external_peer,
            )
            .await;
            assert_eq!(admin_ok.status_code, Some(StatusCode::OK));

            // External IP with configured `admin.mas_secret` -> 200 OK.
            let mas_ok = send_with_peer(
                &service,
                TestClient::get(&url).add_header(
                    "authorization",
                    format!("Bearer {MAS_SECRET}"),
                    true,
                ),
                external_peer,
            )
            .await;
            assert_eq!(mas_ok.status_code, Some(StatusCode::OK));
        }

        // Inspect `/diagnostics` JSON and `/metrics` Prometheus exposition output.
        let mut diag_res = send_with_peer(
            &service,
            TestClient::get("http://localhost/diagnostics"),
            loopback_v4,
        )
        .await;
        assert_eq!(diag_res.status_code, Some(StatusCode::OK));
        let diag_json: Value = diag_res.take_json().await.unwrap();
        assert_eq!(diag_json["readiness"]["ready"], true);
        assert_eq!(diag_json["readiness"]["supervised_workers_healthy"], true);
        let workers = diag_json["supervised_workers"].as_array().unwrap();
        let probe_entry = workers
            .iter()
            .find(|w| w["name"] == "review_crash_probe")
            .expect("diagnostics must list supervised worker snapshot");
        assert_eq!(probe_entry["degraded"], false);
        assert_eq!(probe_entry["consecutive_errors"], 0);
        assert!(probe_entry["last_success_age_ms"].is_u64());
        assert!(probe_entry["panic_count"].as_u64().unwrap() >= 3);
        assert!(probe_entry["restart_count"].as_u64().unwrap() >= 3);
        assert!(!diag_json.to_string().contains("redacted-secret-password"));

        let mut metrics_res = send_with_peer(
            &service,
            TestClient::get("http://localhost/metrics"),
            loopback_v4,
        )
        .await;
        assert_eq!(metrics_res.status_code, Some(StatusCode::OK));
        assert_eq!(
            metrics_res.headers()["content-type"],
            "text/plain; version=0.0.4; charset=utf-8"
        );
        let metrics_text = metrics_res.take_string().await.unwrap();
        assert!(metrics_text.contains("palpo_ready 1"));
        assert!(metrics_text.contains("palpo_supervised_workers_healthy 1"));
        assert!(metrics_text.contains(
            "palpo_supervised_worker_consecutive_errors{worker=\"review_crash_probe\"} 0"
        ));
        assert!(metrics_text.contains(
            "palpo_supervised_worker_last_success_age_seconds{worker=\"review_crash_probe\"}"
        ));
        assert!(metrics_text.contains("palpo_db_pool_connections{pool=\"query\",state=\"max\"}"));
        assert!(metrics_text.contains("palpo_outbound_queue_rows{state=\"total\"}"));
        assert!(
            metrics_text
                .contains("palpo_supervised_worker_panics_total{worker=\"review_crash_probe\"}")
        );
        assert!(
            metrics_text
                .contains("palpo_supervised_worker_restarts_total{worker=\"review_crash_probe\"}")
        );
        assert!(!metrics_text.contains("redacted-secret-password"));

        crate::supervisor::global()
            .stop_and_remove_worker("review_crash_probe")
            .await;
    });
}
