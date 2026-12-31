//! A room's lazily loaded members include the targets of the membership events in its
//! timeline. A kick, ban or invitation by another user changes the target's membership, and
//! clients such as matrix-rust-sdk take a room's members from its required state only.

use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use super::*;

const SYNC: &str = "http://localhost/_matrix/client/unstable/org.matrix.simplified_msc3575/sync";
/// The state a room's timeline needs, with the members it names loaded lazily.
const LAZY_MEMBERS: &[[&str; 2]] = &[["m.room.create", ""], ["m.room.member", "$LAZY"]];

/// Runs a database test on a thread with room for the server's deep futures.
fn run_database_test<F>(name: &str, test: fn() -> F)
where
    F: std::future::Future<Output = ()> + 'static,
{
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(test())
        })
        .unwrap()
        .join()
        .unwrap();
}

fn configure() {
    crate::test_database::init();
    crate::config::CONFIG.get_or_init(|| {
        serde_json::from_value(json!({
            "server_name": "lazy-members.example", "db": {"url": "unused-test-config"},
            "ip_range_denylist": [],
        }))
        .unwrap()
    });
}

/// A local user with device `D`, signed in with `token`.
async fn create_user(localpart: &str, token: &str) -> OwnedUserId {
    let user_id = UserId::parse(format!("@{localpart}:{}", crate::config::server_name())).unwrap();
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
    data::user::device::create_device(&user_id, &OwnedDeviceId::from("D"), token, None, None)
        .await
        .unwrap();
    user_id
}

async fn send(request: RequestBuilder, service: &Service) -> Response {
    let router = service.router();
    tokio::spawn(async move { request.send(router).await })
        .await
        .unwrap()
}

async fn post(service: &Service, token: &str, url: String, body: Value) -> Value {
    let mut response = send(
        TestClient::post(url)
            .add_header("Authorization", format!("Bearer {token}"), true)
            .json(&body),
        service,
    )
    .await;
    let value = response.take_json::<Value>().await.unwrap();
    assert_eq!(response.status_code, Some(StatusCode::OK), "{value}");
    value
}

async fn client_api(service: &Service, token: &str, path: &str, body: Value) -> Value {
    post(
        service,
        token,
        format!("http://localhost/_matrix/client/v3/{path}"),
        body,
    )
    .await
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
fn database_sliding_sync_batches_selected_memberships() {
    run_database_test("sliding-memberships", selected_memberships);
}

async fn selected_memberships() {
    const TOKEN: &str = "sliding-batch-owner";
    configure();
    create_user("batch-owner", TOKEN).await;
    let service = Service::new(crate::routing::root());
    let mut rooms = Vec::new();
    for name in ["subscribed", "active", "idle", "also idle"] {
        let created = client_api(
            &service,
            TOKEN,
            "createRoom",
            json!({
                "room_version": "11", "name": name,
            }),
        )
        .await;
        rooms.push(created["room_id"].as_str().unwrap().to_owned());
    }
    let mut request = json!({
        "conn_id": "batch-members",
        "lists": {"all": {"ranges": [[0, 9]], "timeline_limit": 1, "required_state": []}}
    });
    let start = post(
        &service,
        TOKEN,
        format!("{SYNC}?timeout=0"),
        request.clone(),
    )
    .await;
    assert_eq!(start["rooms"].as_object().unwrap().len(), rooms.len());
    // Advance the stream without changing any room. An immediate idle poll can
    // bypass room selection and leave the list's initial cursor at zero.
    data::next_sn().await.unwrap();
    let settled = post(
        &service,
        TOKEN,
        format!("{SYNC}?timeout=0&pos={}", pos(&start)),
        request.clone(),
    )
    .await;
    let sent = send(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{}/send/m.room.message/batch",
            rooms[1]
        ))
        .add_header("Authorization", format!("Bearer {TOKEN}"), true)
        .json(&json!({"msgtype": "m.text", "body": "active"})),
        &service,
    )
    .await;
    assert_eq!(sent.status_code, Some(StatusCode::OK));
    request["room_subscriptions"] = json!({(&rooms[0]): {
        "timeline_limit": 0, "required_state": [["m.room.name", ""]]
    }});
    let spy = crate::test_database::sql_spy::SqlSpy::install().await;
    let next = post(
        &service,
        TOKEN,
        format!("{SYNC}?timeout=0&pos={}", pos(&settled)),
        request,
    )
    .await;
    let queries = spy.snapshot();
    spy.uninstall().await;
    let lookups: Vec<_> = queries
        .iter()
        .filter(|sql| {
            // The invite snapshot also orders by ID but joins admission data.
            sql.contains("FROM \"room_users\" WHERE")
                && sql.contains("\"room_users\".\"state_data\"")
                && sql.contains("\"room_users\".\"id\" DESC")
        })
        .collect();
    assert_eq!(
        lookups.len(),
        2,
        "one subscription batch and one room batch: {lookups:?}"
    );
    assert_eq!(
        next["rooms"][&rooms[0]]["required_state"][0]["content"]["name"], "subscribed",
        "{next}"
    );
    assert_eq!(
        next["rooms"][&rooms[1]]["timeline"][0]["content"]["body"], "active",
        "{next}"
    );
    for room in &rooms[2..] {
        assert!(next["rooms"].get(room).is_none(), "{next}");
    }
}

/// One request of a client's connection for the room's timeline, with lazy members.
async fn sync(service: &Service, token: &str, pos: Option<&str>) -> Value {
    let url = match pos {
        Some(pos) => format!("{SYNC}?timeout=0&pos={pos}"),
        None => format!("{SYNC}?timeout=0"),
    };
    post(
        service,
        token,
        url,
        json!({
            "conn_id": "lazy-members",
            "lists": {"all_rooms": {
                "ranges": [[0, 20]],
                "timeline_limit": 1,
                "required_state": LAZY_MEMBERS,
            }},
        }),
    )
    .await
}

fn pos(response: &Value) -> &str {
    response["pos"].as_str().unwrap()
}

/// `user_id`'s membership as the response's required state for `room_id` carries it.
fn membership<'a>(response: &'a Value, room_id: &RoomId, user_id: &UserId) -> Option<&'a str> {
    response["rooms"][room_id.as_str()]["required_state"]
        .as_array()?
        .iter()
        .find(|event| event["type"] == "m.room.member" && event["state_key"] == user_id.as_str())
        .and_then(|event| event["content"]["membership"].as_str())
}

const OWNER: &str = "sliding-lazy-owner";
const WATCHER: &str = "sliding-lazy-watcher";
const MEMBER: &str = "sliding-lazy-member";
const GUEST: &str = "sliding-lazy-guest";

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
fn database_sliding_sync_delivers_unread_counts_without_timeline() {
    run_database_test("sliding-unread", unread_counts);
}

async fn unread_counts() {
    const WRITER: &str = "sliding-counts-writer";
    const READER: &str = "sliding-counts-reader";
    configure();
    create_user("counts-writer", WRITER).await;
    let reader = create_user("counts-reader", READER).await;
    crate::user::get_push_rules(&reader).await.unwrap();
    let service = Service::new(crate::routing::root());
    let created = client_api(
        &service,
        WRITER,
        "createRoom",
        json!({
            "room_version": "11", "preset": "public_chat"
        }),
    )
    .await;
    let room = created["room_id"].as_str().unwrap();
    client_api(&service, READER, &format!("join/{room}"), json!({})).await;
    for enabled in [false, true] {
        let request = json!({
            "conn_id": format!("counts-{enabled}"),
            "room_subscriptions": {(room): {"timeline_limit": 0}},
            "extensions": {"receipts": {"enabled": enabled}}
        });
        let poll = async |prev: &Value| {
            post(
                &service,
                READER,
                format!("{SYNC}?timeout=0&pos={}", pos(prev)),
                request.clone(),
            )
            .await
        };
        let mut last = post(
            &service,
            READER,
            format!("{SYNC}?timeout=0"),
            request.clone(),
        )
        .await;
        for receipt in ["m.read", "m.read.private"] {
            let mut sent = send(
                TestClient::put(format!(
                    "http://localhost/_matrix/client/v3/rooms/{room}/send/m.room.message/{enabled}-{receipt}"
                ))
                .add_header("Authorization", format!("Bearer {WRITER}"), true)
                .json(&json!({"msgtype": "m.text", "body": "hello"})),
                &service,
            ).await;
            let event = sent.take_json::<Value>().await.unwrap();
            let id = event["event_id"].as_str().unwrap();
            let unread = poll(&last).await;
            assert_eq!(unread["rooms"][room]["notification_count"], 1, "{unread}");
            // Settle the subscription past the message. Only the read cursor
            // should make the next response include this room.
            data::next_sn().await.unwrap();
            let settled = poll(&unread).await;
            client_api(
                &service,
                READER,
                &format!("rooms/{room}/receipt/{receipt}/{id}"),
                json!({}),
            )
            .await;
            let read = poll(&settled).await;
            assert_eq!(read["rooms"][room]["notification_count"], 0, "{read}");
            assert_eq!(
                read["extensions"]["receipts"]["rooms"].get(room).is_some(),
                enabled,
                "{read}"
            );
            last = poll(&read).await;
            assert!(last["rooms"].get(room).is_none(), "{last}");
        }
    }
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
fn database_sliding_sync_sends_the_targets_of_membership_changes_as_lazy_members() {
    run_database_test("sliding-sync-lazy-members", membership_change_targets);
}

/// The owner removes a member and invites a guest. The watcher's client learns both changes
/// only through the targets' membership events in the room's required state.
async fn membership_change_targets() {
    configure();
    create_user("lazy-owner", OWNER).await;
    let watcher = create_user("lazy-watcher", WATCHER).await;
    let member = create_user("lazy-member", MEMBER).await;
    let guest = create_user("lazy-guest", GUEST).await;
    let service = Service::new(crate::routing::root());
    let created = client_api(
        &service,
        OWNER,
        "createRoom",
        json!({"room_version": "11", "preset": "private_chat", "name": "Lazy members room"}),
    )
    .await;
    let room_id = OwnedRoomId::try_from(created["room_id"].as_str().unwrap()).unwrap();
    for (user_id, token) in [(&watcher, WATCHER), (&member, MEMBER)] {
        client_api(
            &service,
            OWNER,
            &format!("rooms/{room_id}/invite"),
            json!({"user_id": user_id}),
        )
        .await;
        client_api(&service, token, &format!("rooms/{room_id}/join"), json!({})).await;
    }
    let start = sync(&service, WATCHER, None).await;
    assert_eq!(
        membership(&start, &room_id, &member),
        Some("join"),
        "{start}"
    );

    let other = client_api(&service, OWNER, "createRoom", json!({"room_version": "11"})).await;
    let plain = RoomId::parse(other["room_id"].as_str().unwrap()).unwrap();
    let rooms = [room_id.as_ref(), plain.as_ref()];
    assert!(
        state_batch::encrypted_rooms(&rooms)
            .await
            .unwrap()
            .is_empty()
    );
    let encryption = send(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_id}/state/m.room.encryption/"
        ))
        .add_header("Authorization", format!("Bearer {OWNER}"), true)
        .json(&json!({"algorithm": "m.megolm.v1.aes-sha2"})),
        &service,
    )
    .await;
    assert_eq!(encryption.status_code, Some(StatusCode::OK));
    room::ENCRYPTED_ROOM_CACHE.clear();
    let spy = crate::test_database::sql_spy::SqlSpy::install().await;
    let encrypted = state_batch::encrypted_rooms(&rooms).await.unwrap();
    assert_eq!(encrypted, HashSet::from([room_id.clone()]));
    assert_eq!(
        spy.snapshot().len(),
        1,
        "encryption filter should execute one query across rooms"
    );
    spy.reset();
    let heroes = state_batch::heroes(&room_id, &watcher).await.unwrap();
    assert!(heroes.iter().any(|hero| hero.user_id == member));
    assert!(heroes.iter().all(|hero| hero.user_id != watcher));
    assert_eq!(
        spy.snapshot().len(),
        2,
        "one candidate scan and one hero state fetch"
    );
    state::STATE_FIELD_ID_CACHE.clear();
    spy.reset();
    let fields =
        state_batch::member_fields(&[watcher.as_str(), member.as_str(), "@absent:example.org"])
            .await
            .unwrap();
    assert_eq!(fields.len(), 2);
    assert_eq!(
        spy.snapshot().len(),
        1,
        "one field lookup for all lazy senders"
    );
    spy.uninstall().await;

    client_api(
        &service,
        OWNER,
        &format!("rooms/{room_id}/kick"),
        json!({"user_id": member}),
    )
    .await;
    let kicked = sync(&service, WATCHER, Some(pos(&start))).await;
    assert_eq!(
        membership(&kicked, &room_id, &member),
        Some("leave"),
        "{kicked}"
    );

    client_api(
        &service,
        OWNER,
        &format!("rooms/{room_id}/invite"),
        json!({"user_id": guest}),
    )
    .await;
    let invited = sync(&service, WATCHER, Some(pos(&kicked))).await;
    assert_eq!(
        membership(&invited, &room_id, &guest),
        Some("invite"),
        "{invited}"
    );
}

#[cfg(feature = "sync-v4")]
#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
fn database_v4_sync_windows_state_and_positions() {
    run_database_test("v4-room-sync", v4_room_sync);
}

#[cfg(feature = "sync-v4")]
async fn v4_room_sync() {
    configure();
    let owner = create_user("v4-owner", "v4-owner").await;
    create_user("v4-outsider", "v4-outsider").await;
    let service = Service::new(crate::routing::root());
    let path = "http://localhost/_matrix/client/v4/sync";
    let create = async |name: &str| {
        client_api(
            &service,
            "v4-owner",
            "createRoom",
            json!({"room_version":"11","preset":"private_chat","name":name}),
        )
        .await["room_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let first_room = create("First room").await;
    let second_room = create("Second room").await;
    let mut body = json!({"conn_id":"windows","lists":{"all":{"range":[0,0],"required_state":{"include":[{}],"exclude":[{"type":"m.room.member"}]},"timeline_limit":0}}});
    let initial = post(&service, "v4-owner", path.into(), body.clone()).await;
    assert_eq!(initial["lists"]["all"]["count"], 2, "{initial}");
    let visible = &initial["rooms"][&second_room];
    assert_eq!(visible["initial"], true, "{initial}");
    assert!(initial["rooms"].get(&first_room).is_none());
    let required = visible["required_state"].as_array().unwrap();
    assert!(required.iter().any(|e| e["type"] == "m.room.create"));
    assert!(required.iter().all(|e| e["type"] != "m.room.member"));
    body["pos"] = initial["pos"].clone();
    let quiet = post(&service, "v4-owner", path.into(), body.clone()).await;
    assert!(quiet["rooms"].get(&second_room).is_none(), "{quiet}");
    body["lists"]["all"]
        .as_object_mut()
        .unwrap()
        .remove("range");
    body["room_subscriptions"] = json!({(&second_room):{"timeline_limit":1,"required_state":{"include":[{"type":"m.room.member","state_key":owner.as_str()}]}}});
    let expanded = post(&service, "v4-owner", path.into(), body.clone()).await;
    assert_eq!(
        expanded["rooms"][&first_room]["initial"], true,
        "{expanded}"
    );
    assert!(
        expanded["rooms"][&second_room]["required_state"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "m.room.member" && e["state_key"] == owner.as_str()),
        "{expanded}"
    );
    let retry = post(&service, "v4-owner", path.into(), body.clone()).await;
    let room_payloads = |mut response: Value| {
        let mut rooms = response["rooms"].take();
        for room in rooms.as_object_mut().unwrap().values_mut() {
            for field in ["timeline", "required_state"] {
                if let Some(events) = room.get_mut(field).and_then(Value::as_array_mut) {
                    for event in events {
                        if let Some(unsigned) =
                            event.get_mut("unsigned").and_then(Value::as_object_mut)
                        {
                            // Event age is measured when the response is rendered.
                            unsigned.remove("age");
                        }
                    }
                }
            }
        }
        rooms
    };
    assert_eq!(room_payloads(expanded), room_payloads(retry));
    let mut bad = send(
        TestClient::post(path)
            .add_header("Authorization", "Bearer v4-outsider", true)
            .json(&body),
        &service,
    )
    .await;
    assert_eq!(
        bad.take_json::<Value>().await.unwrap()["errcode"],
        "M_UNKNOWN_POS"
    );
    let other=post(&service,"v4-outsider",path.into(),json!({"room_subscriptions":{(&second_room):{"timeline_limit":1,"required_state":{"include":[{}]}}}})).await;
    assert!(other.get("rooms").is_none(), "{other}");
}

#[cfg(feature = "sync-v4")]
#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
fn database_v4_sync_batches_tag_filters() {
    run_database_test("v4-tags", v4_tags);
}

#[cfg(feature = "sync-v4")]
async fn v4_tags() {
    configure();
    let owner = create_user("v4-tags", "v4-tags").await;
    let other = create_user("v4-tags-other", "v4-tags-other").await;
    let service = Service::new(crate::routing::root());
    let path = "http://localhost/_matrix/client/v4/sync";
    let create = async || {
        let room = client_api(
            &service,
            "v4-tags",
            "createRoom",
            json!({"room_version":"11"}),
        )
        .await;
        OwnedRoomId::try_from(room["room_id"].as_str().unwrap()).unwrap()
    };
    let first = create().await;
    let second = create().await;
    for (user, room) in [(&owner, &first), (&other, &second)] {
        data::user::set_data(
            user,
            Some(room.clone()),
            "m.tag",
            json!({"tags":{"m.favourite":{}}}),
        )
        .await
        .unwrap();
    }

    let list = |filters: Value| json!({"filters":filters,"required_state":{},"timeline_limit":0,"range":[0,0]});
    let mut body = json!({"conn_id":"tags","lists":{
        "included":list(json!({"tags":["m.favourite"]})),
        "excluded":list(json!({"not_tags":["m.favourite"]})),
        "conflict":list(json!({"tags":["m.favourite"],"not_tags":["m.favourite"]}))
    }});
    let spy = crate::test_database::sql_spy::SqlSpy::install().await;
    let initial = post(&service, "v4-tags", path.into(), body.clone()).await;
    let queries = spy.snapshot();
    spy.uninstall().await;
    assert_eq!(initial["lists"]["included"]["count"], 1, "{initial}");
    assert_eq!(initial["lists"]["excluded"]["count"], 1, "{initial}");
    assert_eq!(initial["lists"]["conflict"]["count"], 0, "{initial}");
    assert_eq!(
        initial["rooms"][first.as_str()]["lists"],
        json!(["included"])
    );
    assert_eq!(
        initial["rooms"][second.as_str()]["lists"],
        json!(["excluded"])
    );
    assert_eq!(
        queries.iter().filter(|sql| sql.contains("m.tag")).count(),
        1,
        "all rooms and lists should share one tag read"
    );

    data::user::delete_room_data(&owner, &first, "m.tag")
        .await
        .unwrap();
    body["pos"] = initial["pos"].clone();
    let updated = post(&service, "v4-tags", path.into(), body).await;
    assert_eq!(updated["lists"]["included"]["count"], 0, "{updated}");
    assert_eq!(updated["lists"]["excluded"]["count"], 2, "{updated}");
}

#[cfg(feature = "sync-v4")]
#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
fn database_v4_sync_extensions_and_threads() {
    run_database_test("v4-sync-extensions", v4_sync_extensions);
}

#[cfg(feature = "sync-v4")]
async fn v4_sync_extensions() {
    configure();
    let alice = create_user("v4-ext-alice", "v4-ext-alice").await;
    let bob = create_user("v4-ext-bob", "v4-ext-bob").await;
    let service = Service::new(crate::routing::root());
    let path = "http://localhost/_matrix/client/v4/sync";

    let room_id = client_api(
        &service,
        "v4-ext-alice",
        "createRoom",
        json!({"room_version": "11", "preset": "public_chat", "name": "Ext Room"}),
    )
    .await["room_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client_api(
        &service,
        "v4-ext-bob",
        &format!("join/{room_id}"),
        json!({}),
    )
    .await;

    // 1. Seed global + room account data for alice.
    let res = send(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/account_data/com.example.global"
        ))
        .add_header("Authorization", "Bearer v4-ext-alice", true)
        .json(&json!({"v": 1})),
        &service,
    )
    .await;
    assert_eq!(res.status_code, Some(StatusCode::OK));
    let res = send(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/rooms/{room_id}/account_data/com.example.room"
        ))
        .add_header("Authorization", "Bearer v4-ext-alice", true)
        .json(&json!({"r": 1})),
        &service,
    )
    .await;
    assert_eq!(res.status_code, Some(StatusCode::OK));

    // 2. Seed two to-device messages for alice's device `D`.
    let res = send(
        TestClient::put("http://localhost/_matrix/client/v3/sendToDevice/com.example.ping/txn1")
            .add_header("Authorization", "Bearer v4-ext-bob", true)
            .json(&json!({
                "messages": {
                    alice.as_str(): { "D": { "seq": 1 } }
                }
            })),
        &service,
    )
    .await;
    assert_eq!(res.status_code, Some(StatusCode::OK));
    let res = send(
        TestClient::put("http://localhost/_matrix/client/v3/sendToDevice/com.example.ping/txn2")
            .add_header("Authorization", "Bearer v4-ext-bob", true)
            .json(&json!({
                "messages": {
                    alice.as_str(): { "D": { "seq": 2 } }
                }
            })),
        &service,
    )
    .await;
    assert_eq!(res.status_code, Some(StatusCode::OK));

    // 3. Seed a message, read receipt, and typing event from bob.
    let mut msg_res = send(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_id}/send/m.room.message/v4-msg-1"
        ))
        .add_header("Authorization", "Bearer v4-ext-bob", true)
        .json(&json!({"msgtype": "m.text", "body": "root message"})),
        &service,
    )
    .await;
    assert_eq!(msg_res.status_code, Some(StatusCode::OK));
    let root_id = msg_res.take_json::<Value>().await.unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let rcpt_res = send(
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_id}/receipt/m.read/{root_id}"
        ))
        .add_header("Authorization", "Bearer v4-ext-bob", true)
        .json(&json!({})),
        &service,
    )
    .await;
    assert_eq!(rcpt_res.status_code, Some(StatusCode::OK));

    let typ_res = send(
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_id}/typing/{bob}"
        ))
        .add_header("Authorization", "Bearer v4-ext-bob", true)
        .json(&json!({"typing": true, "timeout": 30000})),
        &service,
    )
    .await;
    assert_eq!(typ_res.status_code, Some(StatusCode::OK));

    #[cfg(feature = "unstable-msc4360")]
    {
        let reply_res = send(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{room_id}/send/m.room.message/v4-reply-1"
            ))
            .add_header("Authorization", "Bearer v4-ext-bob", true)
            .json(&json!({
                "msgtype": "m.text",
                "body": "thread reply",
                "m.relates_to": {
                    "rel_type": "m.thread",
                    "event_id": root_id,
                    "is_falling_back": true,
                    "m.in_reply_to": { "event_id": root_id }
                }
            })),
            &service,
        )
        .await;
        assert_eq!(reply_res.status_code, Some(StatusCode::OK));
    }

    // 4. Initial /v4/sync with all core extensions (+ MSC4360 threads when compiled in).
    let mut extensions = json!({
        "to_device": { "enabled": true, "limit": 1 },
        "e2ee": { "enabled": true },
        "account_data": { "enabled": true },
        "receipts": { "enabled": true },
        "typing": { "enabled": true }
    });
    #[cfg(feature = "unstable-msc4360")]
    {
        extensions["io.element.msc4360.threads"] = json!({
            "enabled": true,
            "include_roots": true
        });
    }

    // Invalid acknowledgements and limits must fail before deleting anything.
    for (fields, code) in [
        (json!({"limit": 0}), "M_BAD_JSON"),
        (json!({"limit": -1}), "M_BAD_JSON"),
        (json!({"since": "9223372036854775807"}), "M_INVALID_PARAM"),
    ] {
        let mut td = fields;
        td["enabled"] = json!(true);
        let mut res = send(
            TestClient::post(path)
                .add_header("Authorization", "Bearer v4-ext-alice", true)
                .json(&json!({"extensions": {"to_device": td}})),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::BAD_REQUEST));
        assert_eq!(res.take_json::<Value>().await.unwrap()["errcode"], code);
    }

    let first = post(
        &service,
        "v4-ext-alice",
        path.into(),
        json!({
            "conn_id": "ext-test",
            "lists": {
                "all": {
                    "required_state": { "include": [] },
                    "timeline_limit": 0
                }
            },
            "extensions": extensions
        }),
    )
    .await;

    // Verify to_device limit=1 delivered first message only.
    let td1 = &first["extensions"]["to_device"];
    assert_eq!(td1["messages"].as_array().unwrap().len(), 1, "{first}");
    assert_eq!(td1["messages"][0]["content"]["seq"], 1, "{first}");
    let td_since_1 = td1["next_batch"].as_str().unwrap().to_owned();

    assert!(
        first["extensions"]["e2ee"].get("device_lists").is_none(),
        "{first}"
    );
    let mut wrong_owner = send(
        TestClient::post(path)
            .add_header("Authorization", "Bearer v4-ext-bob", true)
            .json(&json!({"extensions": {"to_device": {"enabled": true, "since": td_since_1}}})),
        &service,
    )
    .await;
    assert_eq!(wrong_owner.status_code, Some(StatusCode::BAD_REQUEST));
    assert_eq!(
        wrong_owner.take_json::<Value>().await.unwrap()["errcode"],
        "M_INVALID_PARAM"
    );

    // Verify e2ee returned key counts and fallback array.
    assert!(
        first["extensions"]["e2ee"]["device_one_time_keys_count"].is_object(),
        "{first}"
    );
    assert!(
        first["extensions"]["e2ee"]["device_unused_fallback_key_types"].is_array(),
        "{first}"
    );

    // Verify global and room account_data delivered.
    assert!(
        first["extensions"]["account_data"]["global"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "com.example.global"),
        "{first}"
    );
    assert!(
        first["extensions"]["account_data"]["rooms"][&room_id]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "com.example.room"),
        "{first}"
    );

    // Bob's receipt is outside the initial empty timeline.
    assert!(
        first["extensions"]["receipts"]["rooms"][&room_id][&root_id]["m.read"][bob.as_str()]
            .is_null(),
        "{first}"
    );
    assert!(
        first["extensions"]["typing"]["rooms"][&room_id]["user_ids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u == bob.as_str()),
        "{first}"
    );

    #[cfg(feature = "unstable-msc4360")]
    {
        assert!(
            first["extensions"]["io.element.msc4360.threads"]["updates"][&room_id][&root_id]
                ["thread_root"]
                .is_object(),
            "{first}"
        );
    }

    // 5. Incremental /v4/sync acknowledging first pos and first to_device batch: must deliver
    //    second to-device message and omit unchanged account_data/receipts/typing.
    extensions["to_device"] = json!({ "enabled": true, "since": td_since_1 });
    extensions["typing"]["lists"] = json!([]);
    extensions["typing"]["rooms"] = json!([room_id]);
    let second = post(
        &service,
        "v4-ext-alice",
        path.into(),
        json!({
            "conn_id": "ext-test",
            "pos": first["pos"],
            "lists": {
                "all": {
                    "required_state": { "include": [] },
                    "timeline_limit": 0
                }
            },
            "extensions": extensions
        }),
    )
    .await;
    let td2 = &second["extensions"]["to_device"];
    assert_eq!(td2["messages"].as_array().unwrap().len(), 1, "{second}");
    assert_eq!(td2["messages"][0]["content"]["seq"], 2, "{second}");
    assert!(
        second["extensions"].get("account_data").is_none(),
        "{second}"
    );
    assert!(second["extensions"].get("receipts").is_none(), "{second}");
    assert!(second["extensions"].get("typing").is_none(), "{second}");

    // 6. Acknowledging second to_device batch clears inbox.
    let td_since_2 = td2["next_batch"].as_str().unwrap().to_owned();
    extensions["to_device"] = json!({ "enabled": true, "since": td_since_2 });
    // Re-enter typing scope and expand the timeline to include Bob's receipt.
    extensions["typing"] = json!({"enabled": true});
    let third = post(
        &service,
        "v4-ext-alice",
        path.into(),
        json!({
            "conn_id": "ext-test",
            "pos": second["pos"],
            "lists": {
                "all": {
                    "required_state": { "include": [] },
                    "timeline_limit": 10
                }
            },
            "extensions": extensions
        }),
    )
    .await;
    assert!(
        third["extensions"]["to_device"]["messages"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{third}"
    );
    assert!(
        third["extensions"]["receipts"]["rooms"][&room_id][&root_id]["m.read"][bob.as_str()]
            .is_object(),
        "{third}"
    );
    assert_eq!(
        third["extensions"]["typing"]["rooms"][&room_id]["user_ids"],
        json!([bob]),
        "{third}"
    );
}

#[cfg(feature = "sync-v4")]
#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
fn database_v4_sync_reuses_joined_space_children_across_lists() {
    run_database_test("v4-spaces", v4_spaces);
}

#[cfg(feature = "sync-v4")]
async fn v4_spaces() {
    configure();
    let token = "v4-spaces";
    create_user(token, token).await;
    let service = Service::new(crate::routing::root());
    let create = async |content: Value| {
        client_api(
            &service,
            token,
            "createRoom",
            json!({
                "room_version":"11", "creation_content":content
            }),
        )
        .await["room_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let first = create(json!({})).await;
    let second = create(json!({})).await;
    let space = create(json!({"type":"m.space"})).await;
    let link = async |child: &str, content: Value| {
        let response = send(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{space}/state/m.space.child/{child}"
            ))
            .add_header("Authorization", format!("Bearer {token}"), true)
            .json(&content),
            &service,
        )
        .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
    };
    for child in [&first, &second] {
        link(child, json!({"via":[crate::config::server_name()]})).await;
    }
    let path = "http://localhost/_matrix/client/v4/sync";
    let mut body = json!({"conn_id":"spaces","lists":{}});
    for i in 0..10 {
        body["lists"][format!("window{i}")] = json!({
            "filters":{"spaces":[space,space]}, "required_state":{}, "timeline_limit":0, "range":[0,0]
        });
    }
    let spy = crate::test_database::sql_spy::SqlSpy::install().await;
    let initial = post(&service, token, path.into(), body.clone()).await;
    let queries = spy.snapshot();
    spy.uninstall().await;
    assert_eq!(
        queries
            .iter()
            .filter(|q| q.contains("space_memberships"))
            .count(),
        1
    );
    assert_eq!(initial["lists"]["window0"]["count"], 2, "{initial}");
    assert_eq!(
        initial["rooms"][&second]["lists"].as_array().unwrap().len(),
        10
    );
    assert!(initial["rooms"].get(&first).is_none());

    link(&second, json!({})).await;
    body["pos"] = initial["pos"].clone();
    let updated = post(&service, token, path.into(), body.clone()).await;
    assert_eq!(updated["lists"]["window0"]["count"], 1, "{updated}");
    assert_eq!(updated["rooms"][&first]["initial"], true, "{updated}");
    client_api(&service, token, &format!("rooms/{space}/leave"), json!({})).await;
    body["pos"] = updated["pos"].clone();
    let left = post(&service, token, path.into(), body).await;
    assert_eq!(left["lists"]["window0"]["count"], 0, "{left}");
}
