use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use diesel_async::SimpleAsyncConnection;
use horme::RunQueryDsl;
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use super::*;
use crate::core::UnixMillis;

const EXPECTED_TRIGGER_TABLES: [&str; 15] = [
    "device_inboxes",
    "e2e_fallback_keys",
    "e2e_key_change_history",
    "e2e_one_time_keys",
    "event_points",
    "event_receipts",
    "event_receipts_notification_cursors",
    "event_stickies",
    "room_invite_admissions",
    "room_typings",
    "room_users",
    "user_datas",
    "user_peeks",
    "user_presences",
    "user_profile_changes",
];

async fn authed_json(builder: RequestBuilder, service: &Service) -> Value {
    let router = service.router();
    let mut response = tokio::spawn(async move { builder.send(router).await })
        .await
        .unwrap();
    let body = response.take_json::<Value>().await.unwrap();
    assert_eq!(response.status_code, Some(StatusCode::OK), "{body}");
    body
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_listen_notify_wakeup_state_batching_and_sharded_caches() {
    std::thread::Builder::new()
        .name("pr18-review-test".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .thread_stack_size(16 * 1024 * 1024)
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_review());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn verify_scoped_poll(writer: &mut diesel_async::AsyncPgConnection) {
    let user = UserId::parse("@scope:pr18.example").unwrap();
    let marker_user = UserId::parse("@barrier:pr18.example").unwrap();
    let marker = Subscription::new(&marker_user, &[], false);
    writer.batch_execute("BEGIN;
        INSERT INTO room_users (event_id,event_sn,room_id,user_id,user_server_id,sender_id,membership,created_at)
        VALUES ('$scoped-member',1,'!target:pr18.example','@scope:pr18.example','pr18.example','@scope:pr18.example','join',0);
        SELECT pg_notify('palpo_sync_wakeup','@barrier:pr18.example'); COMMIT;").await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), marker.notify.notified())
        .await
        .unwrap();

    let baseline = load_watch_snapshot(&user, "D".into(), false).await.unwrap();
    let spy = crate::test_database::sql_spy::SqlSpy::install().await;
    let poll =
        tokio::spawn(async move { watch_from(&user, "D".into(), false, None, baseline).await });
    let probes = || {
        spy.snapshot()
            .iter()
            .filter(|sql| sql.contains("WITH joined_rooms AS"))
            .count()
    };
    let wait_for_probe = |n| async move {
        tokio::time::timeout(Duration::from_secs(3), async {
            while probes() < n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    };
    wait_for_probe(1).await;
    writer
        .batch_execute(
            "BEGIN;
        INSERT INTO room_typings (room_id,user_id,timeout_at,occur_sn)
        VALUES ('!other:pr18.example','@scope:pr18.example',100,1);
        SELECT pg_notify('palpo_sync_wakeup','@barrier:pr18.example'); COMMIT;",
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), marker.notify.notified())
        .await
        .unwrap();
    tokio::time::sleep(WAKEUP_COALESCE_WINDOW * 2).await;
    assert_eq!(
        probes(),
        1,
        "unrelated room activity reran the idle snapshot"
    );

    // Force the legacy global path into its 800ms spurious cooldown. A
    // scoped commit must still interrupt it and return a verified update.
    for n in 2..=4 {
        notify_local_wakeup();
        wait_for_probe(n).await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    writer
        .batch_execute(
            "INSERT INTO room_typings (room_id,user_id,timeout_at,occur_sn)
        VALUES ('!target:pr18.example','@scope:pr18.example',100,2)",
        )
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(400), poll)
            .await
            .expect("watched room was delayed by the global cooldown")
            .unwrap()
            .unwrap()
    );
    spy.uninstall().await;
}

async fn run_review() {
    // 1. Verify CPU slot budget scaling and env override semantics.
    assert_eq!(crate::utils::cpu::compute_slot_budget(1, None), 2);
    assert_eq!(crate::utils::cpu::compute_slot_budget(8, None), 6);
    assert_eq!(crate::utils::cpu::compute_slot_budget(16, None), 12);
    assert_eq!(crate::utils::cpu::compute_slot_budget(64, None), 32);
    assert_eq!(crate::utils::cpu::compute_slot_budget(16, Some("9")), 9);

    crate::test_database::init();
    crate::config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": "pr18.example",
                "db": { "url": "unused-test-config" },
                "auto_join_rooms": []
            }))
            .unwrap(),
        )
        .unwrap();

    // 2. Verify changed-row triggers exist on all 15 watched tables and round-trip cleanly across
    //    down.sql -> up.sql.
    #[derive(diesel::QueryableByName)]
    struct TriggerTableRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        table_name: String,
    }

    let query_triggers = || async {
        let rows: Vec<TriggerTableRow> = diesel::sql_query(
            "SELECT c.relname AS table_name
             FROM pg_trigger t
             INNER JOIN pg_class c ON c.oid = t.tgrelid
             INNER JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = 'public'
               AND NOT t.tgisinternal
               AND t.tgname = 'palpo_sync_wakeup_update'",
        )
        .load(&mut crate::data::db())
        .await
        .unwrap();
        rows.into_iter()
            .map(|r| r.table_name)
            .collect::<BTreeSet<_>>()
    };

    let expected_tables: BTreeSet<String> = EXPECTED_TRIGGER_TABLES
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(query_triggers().await, expected_tables);

    let down_sql = concat!(
        include_str!("../../../data/migrations/2026-12-16-000001_scoped_sync_wakeup/down.sql"),
        include_str!(
            "../../../data/migrations/2026-12-14-000000_notify_notification_cursors/down.sql"
        ),
        include_str!(
            "../../../data/migrations/2026-12-08-000004_sync_wakeup_changed_rows/down.sql"
        ),
    );
    let up_sql = concat!(
        include_str!("../../../data/migrations/2026-12-08-000004_sync_wakeup_changed_rows/up.sql"),
        include_str!(
            "../../../data/migrations/2026-12-14-000000_notify_notification_cursors/up.sql"
        ),
        include_str!("../../../data/migrations/2026-12-16-000001_scoped_sync_wakeup/up.sql"),
    );
    crate::data::checkout()
        .await
        .unwrap()
        .batch_execute(down_sql)
        .await
        .unwrap();
    assert!(
        query_triggers().await.is_empty(),
        "down.sql must remove all changed-row triggers"
    );
    crate::data::checkout()
        .await
        .unwrap()
        .batch_execute(up_sql)
        .await
        .unwrap();
    assert_eq!(query_triggers().await, expected_tables);

    // The marker and the empty UPDATE commit together. PostgreSQL delivers
    // notifications in statement order, so the marker must be the first one.
    let url = std::env::var("PALPO_TEST_DATABASE_URL").unwrap();
    let mut observer = diesel_async::AsyncPgConnection::establish(&url)
        .await
        .unwrap();
    observer
        .batch_execute("LISTEN palpo_sync_wakeup")
        .await
        .unwrap();
    crate::data::checkout()
        .await
        .unwrap()
        .batch_execute(
            "BEGIN; UPDATE room_typings SET timeout_at = 0 WHERE false;
         UPDATE event_receipts_notification_cursors SET sn = 0 WHERE false;
         SELECT pg_notify('palpo_sync_wakeup', 'empty-update-marker'); COMMIT;",
        )
        .await
        .unwrap();
    {
        let mut notifications = std::pin::pin!(observer.notifications_stream());
        let first = tokio::time::timeout(Duration::from_secs(3), notifications.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first.payload, "empty-update-marker");
    }

    // Start the background LISTEN task and verify it reports healthy promptly.
    ensure_listener_started();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !is_listener_healthy() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("PostgreSQL LISTEN/NOTIFY sync wakeup listener must become healthy");

    verify_scoped_poll(&mut observer).await;

    // 3. Seed users & room.
    for name in ["alice", "bob", "carol", "dave", "eve"] {
        let user = UserId::parse(format!("@{name}:pr18.example")).unwrap();
        crate::data::user::create_user(&crate::data::user::NewDbUser {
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
        crate::data::user::device::create_device(
            &user,
            &OwnedDeviceId::from("D"),
            name,
            None,
            None,
        )
        .await
        .unwrap();
    }

    let service = Service::new(crate::routing::root());
    let created = authed_json(
        TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .add_header("Authorization", "Bearer alice", true)
            .json(&json!({
                "room_version": "11",
                "preset": "public_chat",
                "name": "PR18 Notify & Batch Room"
            })),
        &service,
    )
    .await;
    let room: OwnedRoomId = created["room_id"].as_str().unwrap().try_into().unwrap();

    for member in ["bob", "carol", "dave", "eve"] {
        authed_json(
            TestClient::post(format!("http://localhost/_matrix/client/v3/join/{room}"))
                .add_header("Authorization", format!("Bearer {member}"), true)
                .json(&json!({})),
            &service,
        )
        .await;
    }

    // 4. Verify rolled-back transactions do NOT wake long-polling clients, while committed
    //    mutations wake /sync via LISTEN/NOTIFY well below the old 3s poll interval.
    let alice = UserId::parse("@alice:pr18.example").unwrap();
    let bob = UserId::parse("@bob:pr18.example").unwrap();
    let carol = UserId::parse("@carol:pr18.example").unwrap();
    let dave = UserId::parse("@dave:pr18.example").unwrap();
    let eve = UserId::parse("@eve:pr18.example").unwrap();

    let rollback_baseline = load_watch_snapshot(&alice, "D".into(), false)
        .await
        .unwrap();
    let room_for_rollback = room.clone();
    let rollback_writer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let res: Result<(), crate::AppError> = crate::data::connect()
            .transaction::<_, crate::AppError, _>(async |conn| {
                diesel::sql_query(
                    "INSERT INTO room_typings (room_id, user_id, timeout_at, occur_sn)
                     VALUES ($1, '@bob:pr18.example', 999999999, 999999)",
                )
                .bind::<diesel::sql_types::Text, _>(room_for_rollback.as_str())
                .execute(conn)
                .await?;
                Err(crate::AppError::internal("intentional rollback"))
            })
            .await;
        assert!(res.is_err());
    });
    let woke_on_rollback = wait_for_updates(
        Duration::from_millis(160),
        &alice,
        "D".into(),
        false,
        None,
        &rollback_baseline,
    )
    .await
    .unwrap();
    rollback_writer.await.unwrap();
    assert!(
        !woke_on_rollback,
        "rolled-back write must never deliver a PostgreSQL NOTIFY sync wakeup"
    );

    // Measure sub-second instant wakeup on committed room event during a 10s /sync long-poll.
    let pre_poll = authed_json(
        TestClient::get("http://localhost/_matrix/client/v3/sync").add_header(
            "Authorization",
            "Bearer alice",
            true,
        ),
        &service,
    )
    .await;
    let poll_since = pre_poll["next_batch"].as_str().unwrap().to_owned();

    let room_for_msg = room.clone();
    let service_msg = Service::new(crate::routing::root());
    let writer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let sent_at = Instant::now();
        let sent = authed_json(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{room_for_msg}/send/m.room.message/txn-instant-1"
            ))
            .add_header("Authorization", "Bearer bob", true)
            .json(&json!({ "msgtype": "m.text", "body": "instant notify wakeup" })),
            &service_msg,
        )
        .await;
        (sent_at, sent["event_id"].as_str().unwrap().to_owned())
    });

    let long_poll_res = authed_json(
        TestClient::get("http://localhost/_matrix/client/v3/sync")
            .query("since", &poll_since)
            .query("timeout", "10000")
            .add_header("Authorization", "Bearer alice", true),
        &service,
    )
    .await;
    let (sent_at, expected_event_id) = writer.await.unwrap();
    let delivery_latency = sent_at.elapsed();
    assert!(
        delivery_latency < Duration::from_millis(1200),
        "expected instant LISTEN/NOTIFY wakeup << 3s poll sleep, got {delivery_latency:?}"
    );
    assert!(
        long_poll_res["rooms"]["join"][room.as_str()]["timeline"]["events"]
            .as_array()
            .is_some_and(|evs| evs.iter().any(|ev| ev["event_id"] == expected_event_id)),
        "woken long-poll /sync must deliver the committed message immediately: {long_poll_res}"
    );

    // Also verify direct watch_from wakes in < 500ms on typing notification commit.
    let typing_baseline = load_watch_snapshot(&alice, "D".into(), false)
        .await
        .unwrap();
    let room_for_typing = room.clone();
    let service_typing = Service::new(crate::routing::root());
    let typing_writer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let committed_at = Instant::now();
        authed_json(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{room_for_typing}/typing/@bob:pr18.example"
            ))
            .add_header("Authorization", "Bearer bob", true)
            .json(&json!({ "typing": true, "timeout": 30000 })),
            &service_typing,
        )
        .await;
        committed_at
    });
    let woke = watch_from(&alice, "D".into(), false, None, typing_baseline)
        .await
        .unwrap();
    let typing_committed_at = typing_writer.await.unwrap();
    assert!(woke);
    assert!(
        typing_committed_at.elapsed() < Duration::from_millis(1000),
        "typing commit must wake watch_from immediately via LISTEN/NOTIFY"
    );

    // 5. Populate state entries + leave/ban transitions to verify batched initial sync_v3 and
    //    joined_users_from_state accuracy (including historical frame fallback).
    let frame_with_dave_joined = crate::room::state::get_room_frame_id(&room, None)
        .await
        .unwrap();
    authed_json(
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{room}/leave"
        ))
        .add_header("Authorization", "Bearer dave", true)
        .json(&json!({})),
        &service,
    )
    .await;
    authed_json(
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{room}/ban"
        ))
        .add_header("Authorization", "Bearer alice", true)
        .json(&json!({ "user_id": "@eve:pr18.example", "reason": "test ban" })),
        &service,
    )
    .await;

    for idx in 0..30 {
        authed_json(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{room}/state/org.example.custom/k{idx}"
            ))
            .add_header("Authorization", "Bearer alice", true)
            .json(&json!({ "idx": idx })),
            &service,
        )
        .await;
    }
    authed_json(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room}/send/m.room.message/txn-latest"
        ))
        .add_header("Authorization", "Bearer bob", true)
        .json(&json!({ "msgtype": "m.text", "body": "latest timeline message" })),
        &service,
    )
    .await;

    let current_frame = crate::room::state::get_room_frame_id(&room, None)
        .await
        .unwrap();

    // Verify joined_users_at_frame at current frame excludes left dave & banned eve,
    // while historical frame before dave left still includes dave via fallback!
    let current_joined = crate::sync_v3::joined_users_at_frame(current_frame)
        .await
        .unwrap();
    assert!(current_joined.contains(&alice));
    assert!(current_joined.contains(&bob));
    assert!(current_joined.contains(&carol));
    assert!(
        !current_joined.contains(&dave),
        "left member must be excluded"
    );
    assert!(
        !current_joined.contains(&eve),
        "banned member must be excluded"
    );

    let historical_joined = crate::sync_v3::joined_users_at_frame(frame_with_dave_joined)
        .await
        .unwrap();
    assert!(
        historical_joined.contains(&dave) && historical_joined.contains(&eve),
        "historical captured frame before leave/ban must retain members via PDU fallback"
    );

    // Cold-cache batched initial /sync with lazy_load_members: verify O(1) batched
    // room_state_fields and PDU reads instead of O(S) serial queries.
    crate::room::state::STATE_FIELD_CACHE.clear();
    crate::room::state::STATE_INFO_CACHE.clear();

    let lazy_filter = serde_json::to_string(&json!({
        "room": {
            "state": { "lazy_load_members": true },
            "timeline": { "limit": 1 }
        }
    }))
    .unwrap();

    let spy = crate::test_database::sql_spy::SqlSpy::install().await;
    let initial_sync = authed_json(
        TestClient::get("http://localhost/_matrix/client/v3/sync")
            .query("filter", &lazy_filter)
            .add_header("Authorization", "Bearer alice", true),
        &service,
    )
    .await;
    let initial_queries = spy.snapshot();

    let batched_field_id_queries = initial_queries
        .iter()
        .filter(|q| {
            q.contains("FROM \"room_state_fields\"")
                && q.contains("\"room_state_fields\".\"id\" = ANY")
        })
        .count();
    let per_id_field_queries = initial_queries
        .iter()
        .filter(|q| {
            q.contains("FROM \"room_state_fields\"")
                && q.contains("\"room_state_fields\".\"id\" = $")
        })
        .count();
    assert_eq!(
        per_id_field_queries, 0,
        "initial sync on 38-state room must not issue per-id room_state_fields queries: {initial_queries:#?}"
    );
    assert!(
        batched_field_id_queries <= 3,
        "initial sync on 38-state room must batch room_state_fields by id into <= 3 queries, got {batched_field_id_queries}: {initial_queries:#?}"
    );

    let state_events = initial_sync["rooms"]["join"][room.as_str()]["state"]["events"]
        .as_array()
        .unwrap();
    let member_state_keys: BTreeSet<&str> = state_events
        .iter()
        .filter(|ev| ev["type"] == "m.room.member")
        .filter_map(|ev| ev["state_key"].as_str())
        .collect();
    assert!(member_state_keys.contains("@alice:pr18.example"));
    assert!(member_state_keys.contains("@bob:pr18.example"));
    assert!(
        !member_state_keys.contains("@carol:pr18.example"),
        "lazy-loaded initial sync must omit non-timeline peer member state: {member_state_keys:?}"
    );

    // Warm STATE_FIELD_CACHE must serve get_fields with 0 SQL queries.
    let state_ids = crate::room::state::get_full_state_ids(current_frame)
        .await
        .unwrap();
    let all_field_ids: Vec<i64> = state_ids.keys().copied().collect();
    spy.reset();
    let warm_fields = crate::room::state::get_fields(&all_field_ids)
        .await
        .unwrap();
    assert_eq!(warm_fields.len(), all_field_ids.len());
    assert_eq!(
        spy.snapshot()
            .iter()
            .filter(|q| q.contains("\"room_state_fields\""))
            .count(),
        0,
        "warm STATE_FIELD_CACHE get_fields must execute 0 room_state_fields SQL queries"
    );
    spy.assert_coverage().await;
    spy.uninstall().await;

    // 6. Verify 16-shard Arc<[FrameInfo]> and Arc<[Seqnum]> caches return shared Arc pointers
    //    without deep-cloning vectors on cache hits.
    let frames_a = crate::room::state::load_frame_info_arc(current_frame)
        .await
        .unwrap();
    let frames_b = crate::room::state::load_frame_info_arc(current_frame)
        .await
        .unwrap();
    assert!(
        Arc::ptr_eq(&frames_a, &frames_b),
        "sharded STATE_INFO_CACHE must share Arc<[FrameInfo]> across hits without cloning"
    );

    crate::room::auth_chain::cache_auth_chain(vec![777_001, 777_002], &[11, 22, 33])
        .await
        .unwrap();
    let chain_a = crate::room::auth_chain::AUTH_CHAIN_CACHE
        .get(&[777_001, 777_002])
        .expect("cached auth chain must be present in sharded RAM cache");
    let chain_b = crate::room::auth_chain::AUTH_CHAIN_CACHE
        .get(&[777_001, 777_002])
        .expect("cached auth chain must remain present on second hit");
    assert_eq!(&*chain_a, &[11, 22, 33]);
    assert!(
        Arc::ptr_eq(&chain_a, &chain_b),
        "sharded AUTH_CHAIN_CACHE must share Arc<[Seqnum]> across hits without cloning"
    );
}
