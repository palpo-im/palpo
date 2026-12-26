//! Isolated PostgreSQL + HTTP regression tests for:
//! - Batched per-recipient push rule evaluation, summaries, and outbound push enqueueing
//! - Unread/highlight count & thread summary rollback on redaction and retention expiry
//! - Recursive `/relations?recurse=true` depth-3 traversal and terminal `next_batch == None`
//! - `/messages` (`world_readable`, `invited`, post-leave profile snapshot) & `timestamp_to_event`
//! - `/typing` cross-user `403` + overflow-safe timeout and `/presence` `403` vs `401` + AS
//!   puppeting
//! - Admin & MAS device modification `e2e_key_changes` emission
use diesel::prelude::*;
use horme::RunQueryDsl;
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use crate::core::{
    OwnedDeviceId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UnixMillis, UserId,
};
use crate::data::schema::*;
use crate::data::user::pusher::NewDbPusher;
use crate::{config, data, room};

const SERVER: &str = "push-rel-vis.example";
const MAS_SECRET: &str = "review-mas-shared-secret";

fn encode_segment(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn room_v3(room: &RoomId, suffix: &str) -> String {
    format!(
        "http://localhost/_matrix/client/v3/rooms/{}/{suffix}",
        encode_segment(room.as_str())
    )
}

fn room_v1(room: &RoomId, suffix: &str) -> String {
    format!(
        "http://localhost/_matrix/client/v1/rooms/{}/{suffix}",
        encode_segment(room.as_str())
    )
}

async fn send_req(
    service: &Service,
    token: Option<&str>,
    req: RequestBuilder,
) -> (StatusCode, Value) {
    let router = service.router();
    let req = if let Some(token) = token {
        req.add_header("authorization", format!("Bearer {token}"), true)
    } else {
        req
    };
    tokio::spawn(async move {
        let mut response = req.send(router).await;
        let status = response.status_code.unwrap_or(StatusCode::OK);
        let body = response
            .take_json::<Value>()
            .await
            .unwrap_or_else(|_| json!({}));
        (status, body)
    })
    .await
    .unwrap()
}

async fn ok_req(service: &Service, token: &str, req: RequestBuilder) -> Value {
    let (status, body) = send_req(service, Some(token), req).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "expected 200 OK, got {status}: {body}"
    );
    body
}

async fn provision_user(
    localpart: &str,
    token: &str,
    is_admin: bool,
    display_name: &str,
) -> OwnedUserId {
    let user = UserId::parse(format!("@{localpart}:{SERVER}")).unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: user.clone(),
        ty: None,
        is_admin,
        is_guest: false,
        is_local: true,
        localpart: localpart.to_owned(),
        server_name: user.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::user::create_profile(&data::user::NewDbProfile {
        user_id: user.clone(),
        room_id: None,
        display_name: Some(display_name.to_owned()),
        avatar_url: None,
        blurhash: None,
    })
    .await
    .unwrap();
    data::user::device::create_device(
        &user,
        &OwnedDeviceId::from("DEV"),
        token,
        Some(format!("{localpart}-dev")),
        None,
    )
    .await
    .unwrap();
    crate::user::get_push_rules(&user).await.unwrap();
    user
}

async fn send_message(
    service: &Service,
    token: &str,
    room: &RoomId,
    txn: &str,
    content: Value,
) -> OwnedEventId {
    let body = ok_req(
        service,
        token,
        TestClient::put(room_v3(room, &format!("send/m.room.message/{txn}"))).json(&content),
    )
    .await;
    body["event_id"].as_str().unwrap().try_into().unwrap()
}

async fn max_key_change_sn(user: &UserId) -> i64 {
    e2e_key_changes::table
        .filter(e2e_key_changes::user_id.eq(user))
        .select(diesel::dsl::max(e2e_key_changes::occur_sn))
        .first::<Option<i64>>(&mut data::db())
        .await
        .unwrap()
        .unwrap_or(0)
}

#[test]
#[ignore = "run alone with an empty dedicated PALPO_TEST_DATABASE_URL"]
fn review_push_batch_redaction_retention_relations_and_visibility() {
    run_isolated(run_review);
}

fn run_isolated<F: Future<Output = ()> + 'static>(test: fn() -> F) {
    std::thread::Builder::new()
        .name("review-push-relations-visibility".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(test());
        })
        .unwrap()
        .join()
        .unwrap();
}

/// Run on an idle, dedicated PostgreSQL 15+ cluster with pg_walinspect installed
/// in the empty test database. WAL is cluster-wide. Unlike xact_commit, these
/// counts exclude read-only transactions that do not wait for replication.
#[test]
#[ignore = "requires a dedicated PALPO_TEST_DATABASE_URL with pg_walinspect"]
fn message_send_wal_commits() {
    run_isolated(measure_message_sends);
}

async fn measure_message_sends() {
    crate::test_database::init();
    let (tx, _rx) = tokio::sync::mpsc::channel(1024);
    crate::sending::MPSC_SENDER.set(tx).unwrap();
    config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": SERVER,
                "db": { "url": "unused-test-config" },
                "auto_join_rooms": []
            }))
            .unwrap(),
        )
        .unwrap();
    provision_user("alice", "tok-alice", false, "Alice").await;
    provision_user("bob", "tok-bob", false, "Bob").await;
    let service = Service::new(crate::routing::root());
    let created = ok_req(
        &service,
        "tok-alice",
        TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .json(&json!({"room_version":"11", "preset":"public_chat"})),
    )
    .await;
    let room: OwnedRoomId = created["room_id"].as_str().unwrap().try_into().unwrap();
    ok_req(
        &service,
        "tok-bob",
        TestClient::post(room_v3(&room, "join")).json(&json!({})),
    )
    .await;

    #[derive(QueryableByName)]
    struct Position {
        #[diesel(sql_type = diesel::sql_types::Text)]
        lsn: String,
    }
    #[derive(QueryableByName)]
    struct Count {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        commits: i64,
    }
    let content = json!({"msgtype":"m.text", "body":"hello"});
    send_message(&service, "tok-alice", &room, "warmup", content.clone()).await;
    let start: Position = diesel::sql_query("SELECT pg_current_wal_insert_lsn()::text AS lsn")
        .get_result(&mut data::db())
        .await
        .unwrap();
    const SENDS: i64 = 20;
    let now = std::time::Instant::now();
    for i in 0..SENDS {
        send_message(
            &service,
            "tok-alice",
            &room,
            &format!("msg-{i}"),
            content.clone(),
        )
        .await;
    }
    let elapsed = now.elapsed();
    let count: Count = diesel::sql_query(
        "SELECT count(*) AS commits FROM pg_get_wal_records_info($1::pg_lsn, pg_current_wal_flush_lsn())
         WHERE resource_manager = 'Transaction' AND record_type = 'COMMIT'",
    )
    .bind::<diesel::sql_types::Text, _>(start.lsn)
    .get_result(&mut data::db()).await.unwrap();
    assert!(count.commits >= SENDS);
    eprintln!(
        "{SENDS} sends in {elapsed:?}, {} WAL commits ({:.2}/send)",
        count.commits,
        count.commits as f64 / SENDS as f64
    );
}

async fn run_review() {
    crate::test_database::init();
    let (tx, _rx) = tokio::sync::mpsc::channel(1024);
    let _ = crate::sending::MPSC_SENDER.set(tx);

    #[allow(unused_mut)]
    let mut conf_json = json!({
        "server_name": SERVER,
        "db": { "url": "unused-test-config" },
        "ip_range_denylist": [],
        "auto_join_rooms": [],
        "presence": {
            "allow_local": true,
            "allow_incoming": false,
            "allow_outgoing": false
        },
        "admin": {
            "mas_secret": MAS_SECRET
        }
    });
    #[cfg(feature = "unstable-msc1763")]
    {
        conf_json["retention"] = json!({ "enable": true });
    }
    config::CONFIG
        .set(serde_json::from_value(conf_json).unwrap())
        .unwrap();

    let alice = provision_user("alice", "tok-alice", true, "Alice Before").await;
    let bob = provision_user("bob", "tok-bob", false, "Bobby").await;
    let carol = provision_user("carol", "tok-carol", false, "Carol").await;
    let dave = provision_user("dave", "tok-dave", false, "Dave").await;
    let _outsider = provision_user("outsider", "tok-outsider", false, "Outsider").await;
    let invitee = provision_user("invitee", "tok-invitee", false, "Invitee").await;
    let leaver = provision_user("leaver", "tok-leaver", false, "Leaver").await;

    // Dave ignores Alice; ignored senders must not trigger notifications or outbound push.
    data::user::set_ignored_users(&dave, std::slice::from_ref(&alice))
        .await
        .unwrap();

    // Configure pushers for Bob (enabled), Carol (one enabled, one disabled), and Dave (enabled).
    for (uid, pushkey, enabled) in [
        (&bob, "bob-push-1", true),
        (&carol, "carol-push-enabled", true),
        (&carol, "carol-push-disabled", false),
        (&dave, "dave-push-ignored", true),
    ] {
        data::user::pusher::set_pusher(
            &NewDbPusher {
                user_id: uid.clone(),
                kind: "http".to_owned(),
                app_id: "im.palpo.review".to_owned(),
                app_display_name: "Palpo Review".to_owned(),
                device_id: OwnedDeviceId::from("DEV"),
                device_display_name: "Device".to_owned(),
                access_token_id: None,
                profile_tag: None,
                pushkey: pushkey.to_owned(),
                lang: "en".to_owned(),
                data: json!({ "url": "https://push.example/_matrix/push/v1/notify" }),
                enabled,
                created_at: UnixMillis::now(),
            },
            true,
        )
        .await
        .unwrap();
    }

    let service = Service::new(crate::routing::root());

    // =========================================================================
    // 1 & 2. Batched Push Evaluation/Enqueueing + Redaction Summary Rollback
    // =========================================================================
    let created = ok_req(
        &service,
        "tok-alice",
        TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
            "room_version": "11",
            "preset": "public_chat",
            "initial_state": [
                {
                    "type": "m.room.encryption",
                    "state_key": "",
                    "content": { "algorithm": "m.megolm.v1.aes-sha2" }
                }
            ]
        })),
    )
    .await;
    let main_room: OwnedRoomId = created["room_id"].as_str().unwrap().try_into().unwrap();
    for tok in ["tok-bob", "tok-carol", "tok-dave"] {
        ok_req(
            &service,
            tok,
            TestClient::post(room_v3(&main_room, "join")).json(&json!({})),
        )
        .await;
    }
    diesel::delete(outgoing_requests::table.filter(outgoing_requests::kind.eq("push")))
        .execute(&mut data::db())
        .await
        .unwrap();

    // Alice sends a message mentioning Bobby's display name.
    let msg1 = send_message(
        &service,
        "tok-alice",
        &main_room,
        "push-msg-1",
        json!({ "msgtype": "m.text", "body": "Hello Bobby, check this out!" }),
    )
    .await;

    let bob_summary = room::user::notify_summary(&bob, &main_room).await.unwrap();
    assert_eq!(
        (bob_summary.notification_count, bob_summary.highlight_count),
        (1, 1),
        "Bob must receive both notification and display-name highlight"
    );
    let carol_summary = room::user::notify_summary(&carol, &main_room)
        .await
        .unwrap();
    assert_eq!(
        (
            carol_summary.notification_count,
            carol_summary.highlight_count
        ),
        (1, 0),
        "Carol must receive regular notification without highlight"
    );
    let dave_summary = room::user::notify_summary(&dave, &main_room).await.unwrap();
    assert_eq!(
        (
            dave_summary.notification_count,
            dave_summary.highlight_count
        ),
        (0, 0),
        "Ignored sender must not increment Dave's unread notification summary"
    );

    let queued_pushkeys: Vec<Option<String>> = outgoing_requests::table
        .filter(outgoing_requests::kind.eq("push"))
        .filter(outgoing_requests::pdu_id.eq(msg1.as_str()))
        .order_by(outgoing_requests::pushkey.asc())
        .select(outgoing_requests::pushkey)
        .load(&mut data::db())
        .await
        .unwrap();
    assert_eq!(
        queued_pushkeys,
        vec![
            Some("bob-push-1".to_owned()),
            Some("carol-push-enabled".to_owned()),
        ],
        "Only enabled pushers for non-ignoring notified members should be queued"
    );

    // Alice sends a thread reply mentioning Bobby on `msg1`.
    let thread_reply = send_message(
        &service,
        "tok-alice",
        &main_room,
        "push-thread-1",
        json!({
            "msgtype": "m.text",
            "body": "Bobby thread ping",
            "m.relates_to": {
                "rel_type": "m.thread",
                "event_id": msg1,
                "is_falling_back": true,
                "m.in_reply_to": { "event_id": msg1 }
            }
        }),
    )
    .await;

    let bob_summary = room::user::notify_summary(&bob, &main_room).await.unwrap();
    assert_eq!(bob_summary.notification_count, 1);
    let bob_thread = bob_summary
        .threads
        .get(&msg1)
        .expect("thread summary exists");
    assert_eq!(
        (bob_thread.notification_count, bob_thread.highlight_count),
        (1, 1)
    );

    // Redacting the unread thread reply must roll back Bob's thread notification/highlight counts.
    ok_req(
        &service,
        "tok-alice",
        TestClient::put(room_v3(
            &main_room,
            &format!(
                "redact/{}/redact-thread-1",
                encode_segment(thread_reply.as_str())
            ),
        ))
        .json(&json!({ "reason": "mistake" })),
    )
    .await;
    let bob_summary = room::user::notify_summary(&bob, &main_room).await.unwrap();
    assert_eq!(bob_summary.notification_count, 1, "main count preserved");
    assert_eq!(
        bob_summary
            .threads
            .get(&msg1)
            .map(|t| (t.notification_count, t.highlight_count))
            .unwrap_or((0, 0)),
        (0, 0),
        "redacted thread reply must not leave phantom thread unread/highlight counts"
    );

    // Redacting the unread main message must roll back main room counts to 0 for Bob and Carol.
    ok_req(
        &service,
        "tok-alice",
        TestClient::put(room_v3(
            &main_room,
            &format!("redact/{}/redact-msg-1", encode_segment(msg1.as_str())),
        ))
        .json(&json!({ "reason": "cleanup" })),
    )
    .await;
    for uid in [&bob, &carol] {
        let summary = room::user::notify_summary(uid, &main_room).await.unwrap();
        assert_eq!(
            (
                summary.all_notification_count(),
                summary.all_highlight_count()
            ),
            (0, 0),
            "redacted main message must clear unread/highlight counts for {uid}"
        );
    }

    // =========================================================================
    // 3. Retention Expiry Unread/Highlight & Thread Summary Rollback (MSC1763)
    // =========================================================================
    #[cfg(feature = "unstable-msc1763")]
    {
        let ret_created = ok_req(
            &service,
            "tok-alice",
            TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
                "room_version": "11",
                "preset": "public_chat"
            })),
        )
        .await;
        let ret_room: OwnedRoomId = ret_created["room_id"].as_str().unwrap().try_into().unwrap();
        ok_req(
            &service,
            "tok-bob",
            TestClient::post(room_v3(&ret_room, "join")).json(&json!({})),
        )
        .await;
        ok_req(
            &service,
            "tok-alice",
            TestClient::put(room_v3(&ret_room, "state/org.matrix.msc1763.retention"))
                .json(&json!({ "max_lifetime": 350 })),
        )
        .await;

        let ret_root = send_message(
            &service,
            "tok-alice",
            &ret_room,
            "ret-root",
            json!({ "msgtype": "m.text", "body": "thread root" }),
        )
        .await;
        // Refresh retention lifetime so `ret_root` won't expire before `ret_reply1`, wait no:
        // keep `ret_root` alive by adjusting `origin_server_ts` of `ret_reply1` specifically!
        ok_req(
            &service,
            "tok-alice",
            TestClient::put(room_v3(&ret_room, "state/org.matrix.msc1763.retention"))
                .json(&json!({ "max_lifetime": 60_000 })),
        )
        .await;

        let ret_reply1 = send_message(
            &service,
            "tok-alice",
            &ret_room,
            "ret-reply-1",
            json!({
                "msgtype": "m.text",
                "body": "Bobby first thread reply",
                "m.relates_to": { "rel_type": "m.thread", "event_id": ret_root }
            }),
        )
        .await;
        let ret_reply2 = send_message(
            &service,
            "tok-alice",
            &ret_room,
            "ret-reply-2",
            json!({
                "msgtype": "m.text",
                "body": "Bobby second thread reply",
                "m.relates_to": { "rel_type": "m.thread", "event_id": ret_root }
            }),
        )
        .await;
        let _ret_tail = send_message(
            &service,
            "tok-alice",
            &ret_room,
            "ret-tail",
            json!({ "msgtype": "m.text", "body": "keep live extremity" }),
        )
        .await;

        let before_exp = room::user::notify_summary(&bob, &ret_room).await.unwrap();
        assert_eq!(
            before_exp
                .threads
                .get(&ret_root)
                .map(|t| (t.notification_count, t.highlight_count)),
            Some((2, 2))
        );

        // Age `ret_reply1` past the 60s retention window while keeping `ret_root` and `ret_reply2`
        // fresh.
        let expired_ts = UnixMillis(UnixMillis::now().get().saturating_sub(120_000));
        diesel::update(events::table.filter(events::id.eq(&ret_reply1)))
            .set(events::origin_server_ts.eq(expired_ts))
            .execute(&mut data::db())
            .await
            .unwrap();
        let mut raw_r1: Value = event_datas::table
            .find(&ret_reply1)
            .select(event_datas::json_data)
            .first(&mut data::db())
            .await
            .unwrap();
        raw_r1["origin_server_ts"] = json!(expired_ts.get());
        diesel::update(event_datas::table.find(&ret_reply1))
            .set(event_datas::json_data.eq(&raw_r1))
            .execute(&mut data::db())
            .await
            .unwrap();

        crate::retention::sweep().await.unwrap();
        assert!(crate::retention::was_expired(&ret_reply1).await.unwrap());

        let mid_exp = room::user::notify_summary(&bob, &ret_room).await.unwrap();
        assert_eq!(
            mid_exp
                .threads
                .get(&ret_root)
                .map(|t| (t.notification_count, t.highlight_count)),
            Some((1, 1)),
            "expiring one unread thread reply must decrement thread unread/highlight counts"
        );
        let root_view = ok_req(
            &service,
            "tok-bob",
            TestClient::get(room_v3(
                &ret_room,
                &format!("event/{}", encode_segment(ret_root.as_str())),
            )),
        )
        .await;
        assert_eq!(
            root_view["unsigned"]["m.relations"]["m.thread"]["count"].as_u64(),
            Some(1)
        );
        assert_eq!(
            root_view["unsigned"]["m.relations"]["m.thread"]["latest_event"]["event_id"].as_str(),
            Some(ret_reply2.as_str())
        );

        // Now age `ret_reply2` past retention as well; with zero surviving replies,
        // `m.thread` and the `threads` row must be removed and counts must hit 0.
        diesel::update(events::table.filter(events::id.eq(&ret_reply2)))
            .set(events::origin_server_ts.eq(expired_ts))
            .execute(&mut data::db())
            .await
            .unwrap();
        let mut raw_r2: Value = event_datas::table
            .find(&ret_reply2)
            .select(event_datas::json_data)
            .first(&mut data::db())
            .await
            .unwrap();
        raw_r2["origin_server_ts"] = json!(expired_ts.get());
        diesel::update(event_datas::table.find(&ret_reply2))
            .set(event_datas::json_data.eq(&raw_r2))
            .execute(&mut data::db())
            .await
            .unwrap();

        crate::retention::sweep().await.unwrap();
        assert!(crate::retention::was_expired(&ret_reply2).await.unwrap());

        let after_exp = room::user::notify_summary(&bob, &ret_room).await.unwrap();
        assert_eq!(
            after_exp
                .threads
                .get(&ret_root)
                .map(|t| (t.notification_count, t.highlight_count))
                .unwrap_or((0, 0)),
            (0, 0)
        );
        let remaining_thread_rows: i64 = threads::table
            .filter(threads::room_id.eq(&ret_room))
            .filter(threads::event_id.eq(&ret_root))
            .count()
            .get_result(&mut data::db())
            .await
            .unwrap();
        assert_eq!(
            remaining_thread_rows, 0,
            "threads row must be deleted when all replies expire"
        );
        let root_view_empty = ok_req(
            &service,
            "tok-bob",
            TestClient::get(room_v3(
                &ret_room,
                &format!("event/{}", encode_segment(ret_root.as_str())),
            )),
        )
        .await;
        assert!(
            root_view_empty["unsigned"]["m.relations"]["m.thread"].is_null(),
            "m.thread bundle must be removed when no surviving replies remain: {root_view_empty}"
        );
    }

    // =========================================================================
    // 4. Recursive `/relations?recurse=true` (depth 3) & terminal `next_batch`
    // =========================================================================
    let rel_root = send_message(
        &service,
        "tok-alice",
        &main_room,
        "rel-root",
        json!({ "msgtype": "m.text", "body": "relations root" }),
    )
    .await;
    let rel_d1 = send_message(
        &service,
        "tok-alice",
        &main_room,
        "rel-d1",
        json!({
            "msgtype": "m.text",
            "body": "depth 1 thread reply",
            "m.relates_to": { "rel_type": "m.thread", "event_id": rel_root }
        }),
    )
    .await;
    let rel_d2 = send_message(
        &service,
        "tok-alice",
        &main_room,
        "rel-d2",
        json!({
            "msgtype": "m.text",
            "body": "depth 2 reference",
            "m.relates_to": { "rel_type": "m.reference", "event_id": rel_d1 }
        }),
    )
    .await;
    let rel_d3: OwnedEventId = ok_req(
        &service,
        "tok-alice",
        TestClient::put(room_v3(&main_room, "send/m.reaction/rel-d3")).json(&json!({
            "m.relates_to": {
                "rel_type": "m.annotation",
                "event_id": rel_d2,
                "key": "👍"
            }
        })),
    )
    .await["event_id"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();
    let _rel_d4: OwnedEventId = ok_req(
        &service,
        "tok-alice",
        TestClient::put(room_v3(&main_room, "send/m.reaction/rel-d4")).json(&json!({
            "m.relates_to": {
                "rel_type": "m.annotation",
                "event_id": rel_d3,
                "key": "🎉"
            }
        })),
    )
    .await["event_id"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();

    // Paginate with limit=2 and recurse=true forward: page 1 has 2 items + next_batch,
    // page 2 has 1 item (depth 3) + next_batch == None (depth 4 excluded!).
    let rel_page1 = ok_req(
        &service,
        "tok-alice",
        TestClient::get(room_v3(
            &main_room,
            &format!(
                "relations/{}?recurse=true&dir=f&limit=2",
                encode_segment(rel_root.as_str())
            ),
        )),
    )
    .await;
    assert_eq!(rel_page1["recursion_depth"].as_u64(), Some(3));
    let p1_ids: Vec<&str> = rel_page1["chunk"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event_id"].as_str().unwrap())
        .collect();
    assert_eq!(p1_ids, vec![rel_d1.as_str(), rel_d2.as_str()]);
    let next_batch = rel_page1["next_batch"]
        .as_str()
        .expect("page 1 must emit next_batch when more events exist");

    let rel_page2 = ok_req(
        &service,
        "tok-alice",
        TestClient::get(room_v3(
            &main_room,
            &format!(
                "relations/{}?recurse=true&dir=f&limit=2&from={}",
                encode_segment(rel_root.as_str()),
                encode_segment(next_batch)
            ),
        )),
    )
    .await;
    let p2_ids: Vec<&str> = rel_page2["chunk"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event_id"].as_str().unwrap())
        .collect();
    assert_eq!(p2_ids, vec![rel_d3.as_str()]);
    assert!(
        rel_page2["next_batch"].is_null(),
        "terminal relations page must omit next_batch: {rel_page2}"
    );

    // Exact-fit page (`limit=3` with 3 matching events) must also return `next_batch == None`.
    let rel_exact = ok_req(
        &service,
        "tok-alice",
        TestClient::get(room_v3(
            &main_room,
            &format!(
                "relations/{}?recurse=true&dir=f&limit=3",
                encode_segment(rel_root.as_str())
            ),
        )),
    )
    .await;
    assert_eq!(rel_exact["chunk"].as_array().unwrap().len(), 3);
    assert!(
        rel_exact["next_batch"].is_null(),
        "exact-limit terminal page must omit next_batch: {rel_exact}"
    );

    // Transitive rel_type filter: traverse through m.thread -> m.reference to find m.annotation at
    // depth 3.
    let rel_filtered = ok_req(
        &service,
        "tok-alice",
        TestClient::get(room_v3(
            &main_room,
            &format!(
                "relations/{}/m.annotation?recurse=true",
                encode_segment(rel_root.as_str())
            ),
        )),
    )
    .await;
    let filtered_ids: Vec<&str> = rel_filtered["chunk"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event_id"].as_str().unwrap())
        .collect();
    assert_eq!(filtered_ids, vec![rel_d3.as_str()]);
    assert!(rel_filtered["next_batch"].is_null());

    // =========================================================================
    // 5. `/messages` (`world_readable`, `invited`, post-leave snapshot) & `timestamp_to_event`
    // =========================================================================
    // 5a. world_readable room allows non-member `/messages`
    let wr_room: OwnedRoomId = ok_req(
        &service,
        "tok-alice",
        TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
            "room_version": "11",
            "initial_state": [
                {
                    "type": "m.room.history_visibility",
                    "state_key": "",
                    "content": { "history_visibility": "world_readable" }
                }
            ]
        })),
    )
    .await["room_id"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();
    let wr_msg = send_message(
        &service,
        "tok-alice",
        &wr_room,
        "wr-msg-1",
        json!({ "msgtype": "m.text", "body": "world readable hello" }),
    )
    .await;
    let wr_messages = ok_req(
        &service,
        "tok-outsider",
        TestClient::get(room_v3(&wr_room, "messages?dir=b&limit=20")),
    )
    .await;
    assert!(
        wr_messages["chunk"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event_id"].as_str() == Some(wr_msg.as_str())),
        "non-member must read world_readable /messages"
    );

    // 5b. invited history_visibility room allows invited user `/messages` and forbids uninvited
    // outsider
    let inv_room: OwnedRoomId = ok_req(
        &service,
        "tok-alice",
        TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
            "room_version": "11",
            "initial_state": [
                {
                    "type": "m.room.history_visibility",
                    "state_key": "",
                    "content": { "history_visibility": "invited" }
                }
            ]
        })),
    )
    .await["room_id"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();
    let (outsider_status, _) = send_req(
        &service,
        Some("tok-outsider"),
        TestClient::get(room_v3(&inv_room, "messages?dir=b&limit=10")),
    )
    .await;
    assert_eq!(outsider_status, StatusCode::FORBIDDEN);

    ok_req(
        &service,
        "tok-alice",
        TestClient::post(room_v3(&inv_room, "invite")).json(&json!({ "user_id": invitee })),
    )
    .await;
    let post_invite_msg = send_message(
        &service,
        "tok-alice",
        &inv_room,
        "inv-msg-1",
        json!({ "msgtype": "m.text", "body": "visible while invited" }),
    )
    .await;
    let inv_messages = ok_req(
        &service,
        "tok-invitee",
        TestClient::get(room_v3(&inv_room, "messages?dir=b&limit=20")),
    )
    .await;
    assert!(
        inv_messages["chunk"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event_id"].as_str() == Some(post_invite_msg.as_str())),
        "invited user must see post-invite /messages in invited-visibility room"
    );

    // 5c. joined history_visibility: timestamp_to_event pre-join protection & post-leave /messages
    // state snapshot
    let joined_room: OwnedRoomId = ok_req(
        &service,
        "tok-alice",
        TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
            "room_version": "11",
            "initial_state": [
                {
                    "type": "m.room.history_visibility",
                    "state_key": "",
                    "content": { "history_visibility": "joined" }
                }
            ]
        })),
    )
    .await["room_id"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();
    let pre_join_msg = send_message(
        &service,
        "tok-alice",
        &joined_room,
        "pre-join-secret",
        json!({ "msgtype": "m.text", "body": "secret before leaver joined" }),
    )
    .await;
    // Make the hidden message the only backward candidate. Room setup events
    // can remain visible under the earlier shared history visibility.
    let pre_join_ts = UnixMillis(1);
    diesel::update(events::table.find(&pre_join_msg))
        .set(events::origin_server_ts.eq(pre_join_ts))
        .execute(&mut data::db())
        .await
        .unwrap();

    ok_req(
        &service,
        "tok-alice",
        TestClient::post(room_v3(&joined_room, "invite")).json(&json!({ "user_id": leaver })),
    )
    .await;
    ok_req(
        &service,
        "tok-leaver",
        TestClient::post(room_v3(&joined_room, "join")).json(&json!({})),
    )
    .await;
    let during_join_msg = send_message(
        &service,
        "tok-alice",
        &joined_room,
        "during-join-msg",
        json!({ "msgtype": "m.text", "body": "visible during leaver membership" }),
    )
    .await;

    // Backward timestamp_to_event at `pre_join_ts` must NOT leak `pre_join_msg` to `leaver`.
    let (ts_back_status, ts_back_body) = send_req(
        &service,
        Some("tok-leaver"),
        TestClient::get(room_v1(
            &joined_room,
            &format!("timestamp_to_event?ts={}&dir=b", pre_join_ts.get()),
        )),
    )
    .await;
    assert_eq!(
        ts_back_status,
        StatusCode::NOT_FOUND,
        "pre-join event must not leak via backward timestamp_to_event: {ts_back_body}"
    );
    // Forward timestamp_to_event from `pre_join_ts` must skip `pre_join_msg` and return a visible
    // event.
    let ts_fwd_body = ok_req(
        &service,
        "tok-leaver",
        TestClient::get(room_v1(
            &joined_room,
            &format!("timestamp_to_event?ts={}&dir=f", pre_join_ts.get()),
        )),
    )
    .await;
    assert_ne!(
        ts_fwd_body["event_id"].as_str(),
        Some(pre_join_msg.as_str()),
        "forward timestamp_to_event must skip invisible pre-join events"
    );

    // `leaver` leaves, then `alice` changes her display name and sends a post-leave message.
    ok_req(
        &service,
        "tok-leaver",
        TestClient::post(room_v3(&joined_room, "leave")).json(&json!({})),
    )
    .await;
    ok_req(
        &service,
        "tok-alice",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/profile/{}/displayname",
            encode_segment(alice.as_str())
        ))
        .json(&json!({ "displayname": "Alice Post-Leave Secret" })),
    )
    .await;
    let post_leave_msg = send_message(
        &service,
        "tok-alice",
        &joined_room,
        "post-leave-secret",
        json!({ "msgtype": "m.text", "body": "after leaver departed" }),
    )
    .await;

    let leaver_msgs = ok_req(
        &service,
        "tok-leaver",
        TestClient::get(room_v3(&joined_room, "messages?dir=b&limit=50")),
    )
    .await;
    let leaver_chunk_ids: Vec<&str> = leaver_msgs["chunk"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event_id"].as_str().unwrap())
        .collect();
    assert!(leaver_chunk_ids.contains(&during_join_msg.as_str()));
    assert!(!leaver_chunk_ids.contains(&pre_join_msg.as_str()));
    assert!(!leaver_chunk_ids.contains(&post_leave_msg.as_str()));
    for state_ev in leaver_msgs["state"].as_array().unwrap() {
        if state_ev["type"].as_str() == Some("m.room.member")
            && state_ev["state_key"].as_str() == Some(alice.as_str())
        {
            assert_ne!(
                state_ev["content"]["displayname"].as_str(),
                Some("Alice Post-Leave Secret"),
                "post-leave profile change must not leak in /messages lazy state: {state_ev}"
            );
        }
    }

    // =========================================================================
    // 6. `/typing` Cross-User 403 + Overflow Timeout & `/presence` 403 + AS Puppet
    // =========================================================================
    let (cross_typing_status, _) = send_req(
        &service,
        Some("tok-alice"),
        TestClient::put(room_v3(
            &main_room,
            &format!("typing/{}", encode_segment(bob.as_str())),
        ))
        .json(&json!({ "typing": true, "timeout": 30_000 })),
    )
    .await;
    assert_eq!(
        cross_typing_status,
        StatusCode::FORBIDDEN,
        "setting typing state for another user must return 403 M_FORBIDDEN"
    );

    let (overflow_typing_status, overflow_typing_body) = send_req(
        &service,
        Some("tok-alice"),
        TestClient::put(room_v3(
            &main_room,
            &format!("typing/{}", encode_segment(alice.as_str())),
        ))
        .json(&json!({ "typing": true, "timeout": u64::MAX })),
    )
    .await;
    assert_eq!(
        overflow_typing_status,
        StatusCode::OK,
        "huge typing timeout must saturate cleanly without overflow: {overflow_typing_body}"
    );

    // Presence: unauthenticated -> 401; unauthorized authenticated user -> 403 (NOT 401!)
    let (unauth_pres_status, _) = send_req(
        &service,
        None,
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/presence/{}/status",
            encode_segment(alice.as_str())
        )),
    )
    .await;
    assert_eq!(unauth_pres_status, StatusCode::UNAUTHORIZED);

    let (forbid_get_pres_status, forbid_get_pres_body) = send_req(
        &service,
        Some("tok-outsider"),
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/presence/{}/status",
            encode_segment(alice.as_str())
        )),
    )
    .await;
    assert_eq!(
        forbid_get_pres_status,
        StatusCode::FORBIDDEN,
        "forbidden presence read must return 403 M_FORBIDDEN, not 401: {forbid_get_pres_body}"
    );
    assert_eq!(
        forbid_get_pres_body["errcode"].as_str(),
        Some("M_FORBIDDEN")
    );

    let (forbid_put_pres_status, _) = send_req(
        &service,
        Some("tok-outsider"),
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/presence/{}/status",
            encode_segment(alice.as_str())
        ))
        .json(&json!({ "presence": "online", "status_msg": "spoof" })),
    )
    .await;
    assert_eq!(forbid_put_pres_status, StatusCode::FORBIDDEN);

    // Appservice puppeting presence: updating puppeted user must not clobber AS bot's own presence.
    let as_bot = provision_user("asbot", "tok-asbot-dev", false, "AS Bot").await;
    let puppet_user = UserId::parse(format!("@_bridge_puppet:{SERVER}")).unwrap();
    crate::appservice::register_appservice(
        serde_json::from_value(json!({
            "id": "review-presence-as",
            "url": null,
            "as_token": "as-secret-token",
            "hs_token": "hs-secret-token",
            "sender_localpart": "asbot",
            "namespaces": {
                "users": [{ "exclusive": true, "regex": "@_bridge_.*" }],
                "aliases": [],
                "rooms": []
            }
        }))
        .unwrap(),
    )
    .await
    .unwrap();

    ok_req(
        &service,
        "as-secret-token",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/presence/{}/status",
            encode_segment(as_bot.as_str())
        ))
        .json(&json!({ "presence": "unavailable", "status_msg": "bot idle" })),
    )
    .await;
    // 1) Update namespace user WITHOUT `?user_id=` (previously clobbered `as_bot` under default
    //    features!)
    ok_req(
        &service,
        "as-secret-token",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/presence/{}/status",
            encode_segment(puppet_user.as_str())
        ))
        .json(&json!({ "presence": "online", "status_msg": "puppet namespace" })),
    )
    .await;
    // 2) Also update via `?user_id=` puppeting query parameter.
    ok_req(
        &service,
        "as-secret-token",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/presence/{}/status?user_id={}",
            encode_segment(puppet_user.as_str()),
            encode_segment(puppet_user.as_str())
        ))
        .json(&json!({ "presence": "online", "status_msg": "puppet active" })),
    )
    .await;

    let bot_pres = ok_req(
        &service,
        "as-secret-token",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/presence/{}/status",
            encode_segment(as_bot.as_str())
        )),
    )
    .await;
    assert_eq!(
        bot_pres["presence"].as_str(),
        Some("unavailable"),
        "AS bot presence must not be clobbered by puppet update: {bot_pres}"
    );
    let puppet_pres = ok_req(
        &service,
        "as-secret-token",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/presence/{}/status?user_id={}",
            encode_segment(puppet_user.as_str()),
            encode_segment(puppet_user.as_str())
        )),
    )
    .await;
    assert_eq!(puppet_pres["presence"].as_str(), Some("online"));

    // =========================================================================
    // 7. Admin & MAS Device Modification E2EE `e2e_key_changes` Emission
    // =========================================================================
    let sn0 = max_key_change_sn(&bob).await;
    ok_req(
        &service,
        "tok-alice",
        TestClient::post(format!(
            "http://localhost/_synapse/admin/v2/users/{}/devices",
            encode_segment(bob.as_str())
        ))
        .json(&json!({ "device_id": "ADM_DEV_1", "display_name": "Admin Provisioned" })),
    )
    .await;
    let sn1 = max_key_change_sn(&bob).await;
    assert!(
        sn1 > sn0,
        "admin create_device must emit e2e_key_changes ({sn1} <= {sn0})"
    );

    ok_req(
        &service,
        "tok-alice",
        TestClient::put(format!(
            "http://localhost/_synapse/admin/v2/users/{}/devices/ADM_DEV_1",
            encode_segment(bob.as_str())
        ))
        .json(&json!({ "display_name": "Admin Renamed" })),
    )
    .await;
    let sn2 = max_key_change_sn(&bob).await;
    assert!(
        sn2 > sn1,
        "admin put_device must emit e2e_key_changes ({sn2} <= {sn1})"
    );

    ok_req(
        &service,
        MAS_SECRET,
        TestClient::post("http://localhost/_synapse/mas/upsert_device").json(&json!({
            "localpart": "bob",
            "device_id": "MAS_DEV_1",
            "display_name": "MAS Created"
        })),
    )
    .await;
    let sn3 = max_key_change_sn(&bob).await;
    assert!(
        sn3 > sn2,
        "MAS upsert_device must emit e2e_key_changes ({sn3} <= {sn2})"
    );

    ok_req(
        &service,
        MAS_SECRET,
        TestClient::post("http://localhost/_synapse/mas/update_device_display_name").json(&json!({
            "localpart": "bob",
            "device_id": "MAS_DEV_1",
            "display_name": "MAS Renamed"
        })),
    )
    .await;
    let sn4 = max_key_change_sn(&bob).await;
    assert!(
        sn4 > sn3,
        "MAS update_device_display_name must emit e2e_key_changes ({sn4} <= {sn3})"
    );

    ok_req(
        &service,
        MAS_SECRET,
        TestClient::post("http://localhost/_synapse/mas/sync_devices").json(&json!({
            "localpart": "bob",
            "devices": ["DEV", "MAS_DEV_2"]
        })),
    )
    .await;
    let sn5 = max_key_change_sn(&bob).await;
    assert!(
        sn5 > sn4,
        "MAS sync_devices must emit e2e_key_changes ({sn5} <= {sn4})"
    );
}
