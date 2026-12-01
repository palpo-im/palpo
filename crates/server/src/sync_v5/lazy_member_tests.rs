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
