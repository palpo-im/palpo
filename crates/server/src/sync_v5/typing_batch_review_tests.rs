//! Regression test proving `sync_v5` batches typing lookups across rooms without read-path deletes.
use std::collections::BTreeMap;

use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use super::*;
use crate::PduBuilder;
use crate::core::RoomVersionId;
use crate::test_database::sql_spy::SqlSpy;

const TOKEN_ALICE: &str = "typing-batch-alice-token";
const TOKEN_BOB: &str = "typing-batch-bob-token";
const ROOM_COUNT: usize = 25;

async fn response(builder: RequestBuilder, service: &Service) -> (StatusCode, Value) {
    let router = service.router();
    let mut response = tokio::spawn(async move { builder.send(router).await })
        .await
        .unwrap();
    let status = response.status_code.unwrap();
    (status, response.take_json().await.unwrap())
}

async fn sliding_sync(service: &Service, body: Value, pos: Option<&str>) -> Value {
    let url = format!(
        "http://localhost/_matrix/client/unstable/org.matrix.simplified_msc3575/sync?timeout=0{}",
        pos.map(|pos| format!("&pos={pos}")).unwrap_or_default()
    );
    let (status, json) = response(
        TestClient::post(url)
            .add_header("Authorization", format!("Bearer {TOKEN_ALICE}"), true)
            .json(&body),
        service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sliding sync failed: {json}");
    json
}

async fn create_room(service: &Service, token: &str) -> OwnedRoomId {
    let (status, created) = response(
        TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .add_header("Authorization", format!("Bearer {token}"), true)
            .json(&json!({"room_version": "11", "preset": "private_chat"})),
        service,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "createRoom failed: {created}");
    created["room_id"].as_str().unwrap().try_into().unwrap()
}

async fn create_local_user(localpart: &str, device: &str, token: &str) -> OwnedUserId {
    let user_id: OwnedUserId = format!("@{localpart}:typing-batch.test")
        .try_into()
        .unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: user_id.clone(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: true,
        localpart: localpart.into(),
        server_name: user_id.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::user::ensure_profile_exists(&user_id).await.unwrap();
    data::user::device::create_device(&user_id, &OwnedDeviceId::from(device), token, None, None)
        .await
        .unwrap();
    user_id
}

fn typing_map(sync_body: &Value) -> BTreeMap<String, Vec<String>> {
    let Some(rooms) = sync_body
        .pointer("/extensions/typing/rooms")
        .and_then(Value::as_object)
    else {
        return BTreeMap::new();
    };
    rooms
        .iter()
        .map(|(room_id, edu)| {
            let mut users: Vec<String> = edu["content"]["user_ids"]
                .as_array()
                .unwrap_or_else(|| panic!("missing content.user_ids for {room_id}: {edu}"))
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect();
            users.sort();
            (room_id.clone(), users)
        })
        .collect()
}

fn room_typings_select_count(spy: &SqlSpy) -> usize {
    spy.snapshot()
        .iter()
        .filter(|sql| {
            let upper = sql.to_ascii_uppercase();
            upper.contains("ROOM_TYPINGS") && upper.trim_start().starts_with("SELECT")
        })
        .count()
}

fn room_typings_delete_count(spy: &SqlSpy) -> usize {
    spy.snapshot()
        .iter()
        .filter(|sql| {
            let upper = sql.to_ascii_uppercase();
            upper.contains("ROOM_TYPINGS") && upper.contains("DELETE")
        })
        .count()
}

#[tokio::test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
async fn review_sliding_typing_batches_queries_without_read_deletes() {
    tokio::task::spawn_blocking(|| {
        std::thread::Builder::new()
            .name("typing-batch-review".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(sliding_typing_batches_queries_without_read_deletes());
            })
            .unwrap()
            .join()
            .unwrap();
    })
    .await
    .unwrap();
}

async fn sliding_typing_batches_queries_without_read_deletes() {
    crate::test_database::init();
    crate::config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": "typing-batch.test",
                "db": {"url": "unused-test-config"},
                "ip_range_denylist": [],
                "presence": {
                    "allow_local": false,
                    "allow_incoming": false,
                    "allow_outgoing": false
                },
                "typing": {
                    "allow_outgoing": false
                }
            }))
            .unwrap(),
        )
        .unwrap();

    let alice = create_local_user("alice", "DA", TOKEN_ALICE).await;
    let bob = create_local_user("bob", "DB", TOKEN_BOB).await;
    let carol = create_local_user("carol", "DC", "typing-batch-carol-token").await;

    let service = Service::new(crate::routing::root());
    let mut joined_rooms = Vec::with_capacity(ROOM_COUNT);
    for _ in 0..ROOM_COUNT {
        joined_rooms.push(create_room(&service, TOKEN_ALICE).await);
    }
    let outsider_room = create_room(&service, TOKEN_BOB).await;

    let now_ms = UnixMillis::now().get();
    // Active typers in rooms 0, 1, 2 + unjoined outsider room.
    room::typing::add_typing(&bob, &joined_rooms[0], now_ms + 30_000, false)
        .await
        .unwrap();
    room::typing::add_typing(&bob, &joined_rooms[1], now_ms + 30_000, false)
        .await
        .unwrap();
    room::typing::add_typing(&carol, &joined_rooms[1], now_ms + 30_000, false)
        .await
        .unwrap();
    room::typing::add_typing(&carol, &joined_rooms[2], now_ms + 30_000, false)
        .await
        .unwrap();
    room::typing::add_typing(&bob, &outsider_room, now_ms + 30_000, false)
        .await
        .unwrap();

    // Historical stopped / expired typings in rooms 3 and 4 prior to initial sync.
    room::typing::add_typing(&bob, &joined_rooms[3], now_ms + 30_000, false)
        .await
        .unwrap();
    room::typing::remove_typing(&bob, &joined_rooms[3], false)
        .await
        .unwrap();
    data::room::typing::upsert_typing(&joined_rooms[4], &carol, (now_ms as i64) - 100)
        .await
        .unwrap();
    room::typing::publish_expired_typings().await.unwrap();

    let req_body = json!({
        "conn_id": "typing-batch",
        "lists": {
            "all": {
                "ranges": [[0, 24]],
                "timeline_limit": 1
            }
        },
        "extensions": {
            "typing": { "enabled": true }
        }
    });

    let spy = SqlSpy::install().await;

    // 1. Initial sync across 25 joined rooms: bounded constant SELECTs, zero DELETEs.
    spy.reset();
    let initial = sliding_sync(&service, req_body.clone(), None).await;
    let selects = room_typings_select_count(&spy);
    let deletes = room_typings_delete_count(&spy);
    assert!(
        (1..=3).contains(&selects),
        "expected <= 3 room_typings SELECTs across {ROOM_COUNT} rooms on initial sync, got {selects}"
    );
    assert_eq!(
        deletes, 0,
        "sync_v5 read path must not execute DELETE FROM room_typings"
    );
    assert_eq!(
        typing_map(&initial),
        BTreeMap::from([
            (joined_rooms[0].to_string(), vec![bob.to_string()]),
            (
                joined_rooms[1].to_string(),
                vec![bob.to_string(), carol.to_string()],
            ),
            (joined_rooms[2].to_string(), vec![carol.to_string()]),
        ])
    );

    // 2. Incremental sync: room 0 explicitly stops, room 1 drops one typer, room 2 expires.
    room::typing::remove_typing(&bob, &joined_rooms[0], false)
        .await
        .unwrap();
    room::typing::remove_typing(&bob, &joined_rooms[1], false)
        .await
        .unwrap();
    data::room::typing::upsert_typing(
        &joined_rooms[2],
        &carol,
        (UnixMillis::now().get() as i64) - 1,
    )
    .await
    .unwrap();
    room::typing::publish_expired_typings().await.unwrap();

    spy.reset();
    let incremental = sliding_sync(&service, req_body.clone(), initial["pos"].as_str()).await;
    let selects = room_typings_select_count(&spy);
    let deletes = room_typings_delete_count(&spy);
    assert!(
        (1..=3).contains(&selects),
        "expected <= 3 room_typings SELECTs across {ROOM_COUNT} rooms on incremental sync, got {selects}"
    );
    assert_eq!(
        deletes, 0,
        "incremental sync_v5 read path must not execute DELETE FROM room_typings"
    );
    assert_eq!(
        typing_map(&incremental),
        BTreeMap::from([
            (joined_rooms[0].to_string(), Vec::new()),
            (joined_rooms[1].to_string(), vec![carol.to_string()]),
            (joined_rooms[2].to_string(), Vec::new()),
        ]),
        "newly stopped and newly expired typing rooms must emit empty user_ids to clear clients"
    );

    // 3. Advance stream via an unrelated message so sync enters the full path again;
    // already-cleared rooms 0 and 2 must not keep re-emitting empty lists.
    crate::room::timeline::build_and_append_pdu(
        PduBuilder {
            event_type: "m.room.message".into(),
            content: serde_json::value::to_raw_value(&json!({
                "msgtype": "m.text",
                "body": "advance stream"
            }))
            .unwrap(),
            ..Default::default()
        },
        &alice,
        &joined_rooms[5],
        &RoomVersionId::V11,
        &crate::room::lock_state(&joined_rooms[5]).await,
    )
    .await
    .unwrap();

    spy.reset();
    let settled = sliding_sync(&service, req_body, incremental["pos"].as_str()).await;
    let selects = room_typings_select_count(&spy);
    let deletes = room_typings_delete_count(&spy);
    assert!(
        (1..=3).contains(&selects),
        "expected <= 3 room_typings SELECTs on settled incremental sync, got {selects}"
    );
    assert_eq!(deletes, 0);
    assert_eq!(
        typing_map(&settled),
        BTreeMap::from([(joined_rooms[1].to_string(), vec![carol.to_string()])])
    );

    // 4. Room filter scopes to requested joined rooms and never leaks non-joined rooms.
    room::typing::add_typing(
        &bob,
        &joined_rooms[6],
        UnixMillis::now().get() + 30_000,
        false,
    )
    .await
    .unwrap();
    let filtered_req = json!({
        "conn_id": "typing-batch",
        "extensions": {
            "typing": {
                "enabled": true,
                "rooms": [joined_rooms[6], outsider_room]
            }
        }
    });
    spy.reset();
    let filtered = sliding_sync(&service, filtered_req, settled["pos"].as_str()).await;
    assert!((1..=3).contains(&room_typings_select_count(&spy)));
    assert_eq!(room_typings_delete_count(&spy), 0);
    assert_eq!(
        typing_map(&filtered),
        BTreeMap::from([(joined_rooms[6].to_string(), vec![bob.to_string()])])
    );

    spy.assert_coverage().await;
    spy.uninstall().await;
}
