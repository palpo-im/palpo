//! HTTP regression test for room upgrades (`POST /rooms/{roomId}/upgrade`) and V11/V12
//! room creation (`POST /createRoom`).
use diesel::prelude::*;
use horme::RunQueryDsl;
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use crate::core::{OwnedDeviceId, OwnedRoomId, OwnedUserId, UnixMillis, UserId};
use crate::data::schema::rooms;
use crate::{config, data};

async fn send(service: &Service, token: &str, request: RequestBuilder) -> (StatusCode, Value) {
    let router = service.router();
    let request = request.add_header("Authorization", format!("Bearer {token}"), true);
    let mut response = tokio::spawn(async move { request.send(router).await })
        .await
        .unwrap();
    let status = response
        .status_code
        .expect("response must carry HTTP status");
    let body: Value = response.take_json().await.unwrap();
    (status, body)
}

async fn ok(service: &Service, token: &str, request: RequestBuilder) -> Value {
    let (status, body) = send(service, token, request).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "expected 200 OK, got {status}: {body}"
    );
    body
}

async fn provision(localpart: &str) -> (OwnedUserId, String) {
    let user = UserId::parse(format!("@{localpart}:{}", config::server_name())).unwrap();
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
    let token = format!("{localpart}-token");
    data::user::device::create_device(&user, &OwnedDeviceId::from("D"), &token, None, None)
        .await
        .unwrap();
    crate::user::get_push_rules(&user).await.unwrap();
    (user, token)
}

async fn room_count() -> i64 {
    rooms::table
        .count()
        .get_result(&mut data::db())
        .await
        .unwrap()
}

async fn placeholder_room_ids() -> Vec<String> {
    rooms::table
        .filter(rooms::id.like("!placehold%"))
        .select(rooms::id)
        .load::<String>(&mut data::db())
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
async fn review_room_upgrade_preserves_new_power_levels_blocks_orphans_and_v11_create() {
    tokio::task::spawn_blocking(|| {
        std::thread::Builder::new()
            .name("room-upgrade-review-http".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(exercise_room_upgrade_and_v11_create());
            })
            .unwrap()
            .join()
            .unwrap();
    })
    .await
    .unwrap();
}

async fn exercise_room_upgrade_and_v11_create() {
    crate::test_database::init();
    let _ = config::CONFIG.set(
        serde_json::from_value(json!({
            "server_name": "room-upgrade.example",
            "db": { "url": "unused-test-config" },
            "ip_range_denylist": [],
            "auto_join_rooms": [],
            "rc_message": { "per_second": 10000.0, "burst": 10000 }
        }))
        .unwrap(),
    );

    let (alice, alice_token) = provision("alice").await;
    let (bob, bob_token) = provision("bob").await;
    let (_carol, carol_token) = provision("carol").await;
    let (dave, _dave_token) = provision("dave").await;

    let service = Service::new(crate::routing::root());

    // 1. Non-canonical float in `creation_content` on V11 and V12 returns 400 M_BAD_JSON without
    //    panicking or leaving orphan/placeholder room rows.
    assert_eq!(room_count().await, 0);
    for version in ["11", "12"] {
        let (status, err_body) = send(
            &service,
            &alice_token,
            TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
                "room_version": version,
                "creation_content": { "float": 1.25 }
            })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "version {version}: {err_body}"
        );
        assert_eq!(
            err_body["errcode"], "M_BAD_JSON",
            "version {version}: {err_body}"
        );
    }
    assert_eq!(
        room_count().await,
        0,
        "failed createRoom must not persist orphan rooms"
    );
    assert!(placeholder_room_ids().await.is_empty());

    // 2. `POST /createRoom` with `"room_version": "11"` omits `"creator"` in `m.room.create` (both
    //    default and custom `creation_content`) while retaining creator PL 100.
    for payload in [
        json!({
            "room_version": "11",
            "preset": "public_chat"
        }),
        json!({
            "room_version": "11",
            "preset": "public_chat",
            "creation_content": {
                "m.federate": false,
                "creator": "@spoof:room-upgrade.example"
            }
        }),
    ] {
        let created = ok(
            &service,
            &alice_token,
            TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&payload),
        )
        .await;
        let v11_room: OwnedRoomId = created["room_id"].as_str().unwrap().try_into().unwrap();

        let create_state = ok(
            &service,
            &alice_token,
            TestClient::get(format!(
                "http://localhost/_matrix/client/v3/rooms/{v11_room}/state/m.room.create"
            )),
        )
        .await;
        assert_eq!(create_state["room_version"], "11", "{create_state}");
        assert!(
            create_state.get("creator").is_none(),
            "V11 m.room.create must omit deprecated creator field: {create_state}"
        );

        let pl_state = ok(
            &service,
            &alice_token,
            TestClient::get(format!(
                "http://localhost/_matrix/client/v3/rooms/{v11_room}/state/m.room.power_levels"
            )),
        )
        .await;
        assert_eq!(
            pl_state["users"][alice.as_str()],
            100,
            "V11 room creator must retain PL 100: {pl_state}"
        );
    }

    // Also verify V12 `POST /createRoom` leaves zero `!placehold*` rows in `rooms`.
    let v12_created = ok(
        &service,
        &alice_token,
        TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
            "room_version": "12",
            "preset": "public_chat"
        })),
    )
    .await;
    let v12_direct: OwnedRoomId = v12_created["room_id"].as_str().unwrap().try_into().unwrap();
    let v12_create_state = ok(
        &service,
        &alice_token,
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{v12_direct}/state/m.room.create"
        )),
    )
    .await;
    assert_eq!(v12_create_state["room_version"], "12");
    assert!(v12_create_state.get("creator").is_none());
    assert!(
        placeholder_room_ids().await.is_empty(),
        "V12 createRoom must not leave !placehold* rows in rooms"
    );

    // 3. Create a V10 room with `invite: 0` (`private_chat` with public join rule via initial_state
    //    or `public_chat` with invite=0) and join PL 0 `bob`. Verify unprivileged member (`bob`)
    //    and non-member (`carol`) get 403 M_FORBIDDEN on `/upgrade` with ZERO orphan rooms created.
    let v10_created = ok(
        &service,
        &alice_token,
        TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
            "room_version": "10",
            "preset": "public_chat",
            "power_level_content_override": {
                "invite": 0
            }
        })),
    )
    .await;
    let v10_room: OwnedRoomId = v10_created["room_id"].as_str().unwrap().try_into().unwrap();

    let v10_create_state = ok(
        &service,
        &alice_token,
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{v10_room}/state/m.room.create"
        )),
    )
    .await;
    assert_eq!(v10_create_state["room_version"], "10");
    assert_eq!(v10_create_state["creator"], alice.as_str());

    ok(
        &service,
        &bob_token,
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{v10_room}/join"
        ))
        .json(&json!({})),
    )
    .await;

    // Sanity check: PL 0 `bob` can speak in `v10_room` prior to upgrade.
    ok(
        &service,
        &bob_token,
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{v10_room}/send/m.room.message/pre-upgrade"
        ))
        .json(&json!({ "msgtype": "m.text", "body": "hello before upgrade" })),
    )
    .await;

    let count_before_denied_upgrades = room_count().await;

    // Non-member (`carol`) and PL 0 member (`bob`) cannot upgrade to V11 or V12.
    for (label, token) in [("non-member", &carol_token), ("pl0-member", &bob_token)] {
        for target_version in ["11", "12"] {
            let (status, err_body) = send(
                &service,
                token,
                TestClient::post(format!(
                    "http://localhost/_matrix/client/v3/rooms/{v10_room}/upgrade"
                ))
                .json(&json!({ "new_version": target_version })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{label} -> v{target_version} must return 403: {err_body}"
            );
            assert_eq!(
                err_body["errcode"], "M_FORBIDDEN",
                "{label} -> v{target_version}: {err_body}"
            );
        }
    }

    // Upgrading a nonexistent room returns 404 M_NOT_FOUND without creating any rooms.
    let (missing_status, missing_body) = send(
        &service,
        &alice_token,
        TestClient::post(
            "http://localhost/_matrix/client/v3/rooms/!nonexistent:room-upgrade.example/upgrade",
        )
        .json(&json!({ "new_version": "12" })),
    )
    .await;
    assert_eq!(missing_status, StatusCode::NOT_FOUND, "{missing_body}");
    assert_eq!(missing_body["errcode"], "M_NOT_FOUND", "{missing_body}");

    assert_eq!(
        room_count().await,
        count_before_denied_upgrades,
        "rejected /upgrade requests must not leak orphan rooms"
    );
    assert!(placeholder_room_ids().await.is_empty());

    // 4. Authorized creator (`alice`) upgrades V10 -> V11:
    //    - Old room `v10_room` is tombstoned and locked down (`bob` gets 403 sending
    //      messages/invites).
    //    - New room `v11_upgraded` omits `"creator"`, preserves `events_default = 0` & `invite =
    //      0`, and allows PL 0 `bob` to join, send messages (200 OK), and invite `dave` (200 OK).
    let v11_upgrade_res = ok(
        &service,
        &alice_token,
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{v10_room}/upgrade"
        ))
        .json(&json!({ "new_version": "11" })),
    )
    .await;
    let v11_upgraded: OwnedRoomId = v11_upgrade_res["replacement_room"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();

    let v10_tombstone = ok(
        &service,
        &alice_token,
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{v10_room}/state/m.room.tombstone"
        )),
    )
    .await;
    assert_eq!(v10_tombstone["replacement_room"], v11_upgraded.as_str());

    let (old_v10_msg_status, old_v10_msg_err) = send(
        &service,
        &bob_token,
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{v10_room}/send/m.room.message/post-v10-upgrade"
        ))
        .json(&json!({ "msgtype": "m.text", "body": "blocked in tombstoned v10 room" })),
    )
    .await;
    assert_eq!(
        old_v10_msg_status,
        StatusCode::FORBIDDEN,
        "{old_v10_msg_err}"
    );
    assert_eq!(
        old_v10_msg_err["errcode"], "M_FORBIDDEN",
        "{old_v10_msg_err}"
    );

    let (old_v10_invite_status, old_v10_invite_err) = send(
        &service,
        &bob_token,
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{v10_room}/invite"
        ))
        .json(&json!({ "user_id": dave.as_str() })),
    )
    .await;
    assert_eq!(
        old_v10_invite_status,
        StatusCode::FORBIDDEN,
        "{old_v10_invite_err}"
    );

    let v11_upgraded_create = ok(
        &service,
        &alice_token,
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{v11_upgraded}/state/m.room.create"
        )),
    )
    .await;
    assert_eq!(v11_upgraded_create["room_version"], "11");
    assert_eq!(
        v11_upgraded_create["predecessor"]["room_id"],
        v10_room.as_str()
    );
    assert!(
        v11_upgraded_create.get("creator").is_none(),
        "upgraded V11 room must omit creator field: {v11_upgraded_create}"
    );

    let v11_upgraded_pl = ok(
        &service,
        &alice_token,
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{v11_upgraded}/state/m.room.power_levels"
        )),
    )
    .await;
    assert_eq!(
        v11_upgraded_pl
            .get("events_default")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        0,
        "replacement V11 room must preserve events_default = 0: {v11_upgraded_pl}"
    );
    assert_eq!(
        v11_upgraded_pl
            .get("invite")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        0,
        "replacement V11 room must preserve invite = 0: {v11_upgraded_pl}"
    );
    assert_eq!(v11_upgraded_pl["users"][alice.as_str()], 100);

    ok(
        &service,
        &bob_token,
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{v11_upgraded}/join"
        ))
        .json(&json!({})),
    )
    .await;
    let bob_v11_msg = ok(
        &service,
        &bob_token,
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{v11_upgraded}/send/m.room.message/in-v11-upgraded"
        ))
        .json(&json!({ "msgtype": "m.text", "body": "PL 0 speaks in upgraded V11 room" })),
    )
    .await;
    assert!(bob_v11_msg["event_id"].as_str().is_some());

    ok(
        &service,
        &bob_token,
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{v11_upgraded}/invite"
        ))
        .json(&json!({ "user_id": dave.as_str() })),
    )
    .await;

    // 5. Authorized creator (`alice`) upgrades V11 -> V12:
    //    - Old room `v11_upgraded` is tombstoned and locked down (`bob` gets 403 sending messages).
    //    - New room `v12_upgraded` omits creator from `m.room.power_levels.users` (per V12 rules),
    //      preserves `events_default = 0` & `invite = 0`, allows PL 0 `bob` to join and speak, and
    //      leaves ZERO `!placehold*` rows in `rooms`.
    let v12_upgrade_res = ok(
        &service,
        &alice_token,
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{v11_upgraded}/upgrade"
        ))
        .json(&json!({ "new_version": "12" })),
    )
    .await;
    let v12_upgraded: OwnedRoomId = v12_upgrade_res["replacement_room"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();

    let v11_tombstone = ok(
        &service,
        &alice_token,
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{v11_upgraded}/state/m.room.tombstone"
        )),
    )
    .await;
    assert_eq!(v11_tombstone["replacement_room"], v12_upgraded.as_str());

    let (old_v11_msg_status, old_v11_msg_err) = send(
        &service,
        &bob_token,
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{v11_upgraded}/send/m.room.message/post-v11-upgrade"
        ))
        .json(&json!({ "msgtype": "m.text", "body": "blocked in tombstoned v11 room" })),
    )
    .await;
    assert_eq!(
        old_v11_msg_status,
        StatusCode::FORBIDDEN,
        "{old_v11_msg_err}"
    );
    assert_eq!(
        old_v11_msg_err["errcode"], "M_FORBIDDEN",
        "{old_v11_msg_err}"
    );

    let v12_upgraded_create = ok(
        &service,
        &alice_token,
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{v12_upgraded}/state/m.room.create"
        )),
    )
    .await;
    assert_eq!(v12_upgraded_create["room_version"], "12");
    assert_eq!(
        v12_upgraded_create["predecessor"]["room_id"],
        v11_upgraded.as_str()
    );
    assert!(v12_upgraded_create.get("creator").is_none());

    let v12_upgraded_pl = ok(
        &service,
        &alice_token,
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{v12_upgraded}/state/m.room.power_levels"
        )),
    )
    .await;
    assert_eq!(
        v12_upgraded_pl
            .get("events_default")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        0,
        "replacement V12 room must preserve events_default = 0: {v12_upgraded_pl}"
    );
    assert_eq!(
        v12_upgraded_pl
            .get("invite")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        0,
        "replacement V12 room must preserve invite = 0: {v12_upgraded_pl}"
    );
    assert!(
        v12_upgraded_pl
            .get("users")
            .and_then(Value::as_object)
            .is_none_or(|users| !users.contains_key(alice.as_str())),
        "V12 power_levels.users must not contain room creator: {v12_upgraded_pl}"
    );

    ok(
        &service,
        &bob_token,
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{v12_upgraded}/join"
        ))
        .json(&json!({})),
    )
    .await;
    let bob_v12_msg = ok(
        &service,
        &bob_token,
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{v12_upgraded}/send/m.room.message/in-v12-upgraded"
        ))
        .json(&json!({ "msgtype": "m.text", "body": "PL 0 speaks in upgraded V12 room" })),
    )
    .await;
    assert!(bob_v12_msg["event_id"].as_str().is_some());

    // Verify V12 -> V12 upgrade strips `additional_creators` (`bob`) from `power_levels.users`.
    let mut v12_pl_with_mod = v12_upgraded_pl.clone();
    v12_pl_with_mod["users"] = json!({ bob.as_str(): 50 });
    ok(
        &service,
        &alice_token,
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{v12_upgraded}/state/m.room.power_levels"
        ))
        .json(&v12_pl_with_mod),
    )
    .await;
    let v12_to_v12_res = ok(
        &service,
        &alice_token,
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{v12_upgraded}/upgrade"
        ))
        .json(&json!({
            "new_version": "12",
            "additional_creators": [bob.as_str()]
        })),
    )
    .await;
    let v12_second: OwnedRoomId = v12_to_v12_res["replacement_room"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();
    let v12_second_pl = ok(
        &service,
        &alice_token,
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{v12_second}/state/m.room.power_levels"
        )),
    )
    .await;
    assert!(
        v12_second_pl
            .get("users")
            .and_then(Value::as_object)
            .is_none_or(|users| !users.contains_key(bob.as_str())),
        "V12 additional_creators must be removed from replacement power_levels.users: {v12_second_pl}"
    );

    // Verify upgrading a room that has NO `m.room.power_levels` state event preserves the
    // Matrix spec absent-state defaults (`invite = 0`, `events_default = 0`) in the new room.
    let pl_less_room = crate::core::identifiers::RoomId::new_v1(&crate::config::get().server_name);
    {
        let lock = crate::room::lock_state(&pl_less_room).await;
        crate::room::ensure_room(&pl_less_room, &crate::core::RoomVersionId::V10)
            .await
            .unwrap();
        crate::room::timeline::build_and_append_pdu(
            crate::PduBuilder::state(
                String::new(),
                &crate::core::events::room::create::RoomCreateEventContent::new_v1(alice.clone()),
            ),
            &alice,
            &pl_less_room,
            &crate::core::RoomVersionId::V10,
            &lock,
        )
        .await
        .unwrap();
        crate::room::timeline::build_and_append_pdu(
            crate::PduBuilder::state(
                alice.as_str().to_owned(),
                &crate::core::events::room::member::RoomMemberEventContent::new(
                    crate::core::events::room::member::MembershipState::Join,
                ),
            ),
            &alice,
            &pl_less_room,
            &crate::core::RoomVersionId::V10,
            &lock,
        )
        .await
        .unwrap();
    }
    let pl_less_upgrade = ok(
        &service,
        &alice_token,
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{pl_less_room}/upgrade"
        ))
        .json(&json!({ "new_version": "11" })),
    )
    .await;
    let pl_less_replacement: OwnedRoomId = pl_less_upgrade["replacement_room"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();
    let pl_less_replacement_pl = ok(
        &service,
        &alice_token,
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{pl_less_replacement}/state/m.room.power_levels"
        )),
    )
    .await;
    assert_eq!(
        pl_less_replacement_pl
            .get("invite")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        0,
        "upgrading a room without m.room.power_levels must preserve absent-state invite = 0: {pl_less_replacement_pl}"
    );
    assert_eq!(
        pl_less_replacement_pl
            .get("events_default")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        0,
        "upgrading a room without m.room.power_levels must preserve events_default = 0: {pl_less_replacement_pl}"
    );

    assert!(
        placeholder_room_ids().await.is_empty(),
        "V12 room upgrades must never leave !placehold* rows in rooms"
    );
}
