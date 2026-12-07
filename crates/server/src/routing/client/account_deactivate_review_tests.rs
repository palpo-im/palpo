//! Isolated PostgreSQL HTTP coverage for account deactivation (`erase: true` + `knock`
//! retraction) and Space hierarchy (`limit=1`, `max_depth`, and `from` cursor pagination).
use std::collections::BTreeSet;

use diesel::prelude::*;
use horme::RunQueryDsl;
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use crate::core::encryption::{CrossSigningKey, KeyUsage};
use crate::core::{OwnedDeviceId, OwnedRoomId, OwnedUserId, UnixMillis, UserId};
use crate::data::schema::*;
use crate::{config, data, storage};

const SERVER: &str = "pr7-review.example";

async fn send_raw(request: RequestBuilder, service: &Service) -> Response {
    let router = service.router();
    tokio::spawn(async move { request.send(router).await })
        .await
        .unwrap()
}

async fn send_json(
    service: &Service,
    token: Option<&str>,
    mut request: RequestBuilder,
) -> (StatusCode, Value) {
    if let Some(token) = token {
        request = request.add_header("authorization", format!("Bearer {token}"), true);
    }
    let mut response = send_raw(request, service).await;
    let status = response.status_code.unwrap();
    let body = response
        .take_json::<Value>()
        .await
        .unwrap_or_else(|_| json!({}));
    (status, body)
}

async fn ok_json(service: &Service, token: &str, request: RequestBuilder) -> Value {
    let (status, body) = send_json(service, Some(token), request).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "expected 200 OK, got {status}: {body}"
    );
    body
}

async fn provision_user(localpart: &str, password: &str, token: &str) -> OwnedUserId {
    let user_id = UserId::parse(format!("@{localpart}:{SERVER}")).unwrap();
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
    crate::user::set_password(&user_id, password).await.unwrap();
    data::user::device::create_device(&user_id, &OwnedDeviceId::from("DEV1"), token, None, None)
        .await
        .unwrap();
    user_id
}

async fn upload_media(service: &Service, token: &str, content: &'static str) -> String {
    let created = ok_json(
        service,
        token,
        TestClient::post("http://localhost/_matrix/media/v3/create"),
    )
    .await;
    let uri = created["content_uri"].as_str().unwrap();
    let media_id = uri.rsplit('/').next().unwrap().to_owned();
    let upload_resp = send_raw(
        TestClient::put(format!(
            "http://localhost/_matrix/media/v3/upload/{SERVER}/{media_id}"
        ))
        .add_header("authorization", format!("Bearer {token}"), true)
        .add_header("content-type", "text/plain", true)
        .body(content),
        service,
    )
    .await;
    assert_eq!(upload_resp.status_code, Some(StatusCode::OK));
    media_id
}

async fn create_room_with_body(service: &Service, token: &str, body: Value) -> OwnedRoomId {
    let res = ok_json(
        service,
        token,
        TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&body),
    )
    .await;
    res["room_id"].as_str().unwrap().try_into().unwrap()
}

async fn link_space_child(
    service: &Service,
    token: &str,
    parent: &OwnedRoomId,
    child: &OwnedRoomId,
    order: &str,
) {
    ok_json(
        service,
        token,
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{parent}/state/m.space.child/{child}"
        ))
        .json(&json!({
            "via": [SERVER],
            "order": order,
            "suggested": true
        })),
    )
    .await;
}

#[tokio::test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
async fn review_deactivate_erase_knocks_and_space_hierarchy_pagination() {
    tokio::task::spawn_blocking(|| {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(run());
            })
            .unwrap()
            .join()
            .unwrap();
    })
    .await
    .unwrap();
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_erase_recovery_survives_idle_and_early_room_failure() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    crate::test_database::init();
                    let media_dir = tempfile::tempdir().unwrap();
                    config::CONFIG
                        .set(serde_json::from_value(json!({
                            "server_name": SERVER,
                            "db": {"url": "unused"},
                            "auto_join_rooms": [],
                            "storage": {"backend": "fs", "root": media_dir.path().to_str().unwrap()}
                        })).unwrap())
                        .unwrap();
                    storage::init(&config::get().storage).unwrap();
                    let (wakeups, _rx) = tokio::sync::mpsc::channel(4096);
                    crate::sending::MPSC_SENDER.set(wakeups).unwrap();

                    // Start with no pending work, then let the initial empty
                    // sweep finish before a later erasure request arrives.
                    crate::user::start_pending_erasure_recovery();
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    let user = provision_user("recovery", "password", "recovery-token").await;
                    let unavailable_room = "!missing:pr7-review.example".try_into().unwrap();
                    assert!(
                        crate::user::full_user_deactivate_with_erase(
                            &user,
                            &[unavailable_room],
                            true,
                        )
                        .await
                        .is_err()
                    );
                    let pending: i64 = user_sessions::table
                        .filter(user_sessions::user_id.eq(&user))
                        .filter(
                            user_sessions::session_type
                                .eq(crate::user::PENDING_ERASURE_SESSION_TYPE),
                        )
                        .count()
                        .get_result(&mut data::db())
                        .await
                        .unwrap();
                    assert_eq!(
                        pending, 1,
                        "the early failure must retain recovery authorization"
                    );

                    // No manual retry and no server restart: the worker must
                    // pick up the marker despite the early return above.
                    tokio::time::timeout(std::time::Duration::from_secs(45), async {
                        loop {
                            let pending: i64 = user_sessions::table
                                .filter(user_sessions::user_id.eq(&user))
                                .filter(
                                    user_sessions::session_type
                                        .eq(crate::user::PENDING_ERASURE_SESSION_TYPE),
                                )
                                .count()
                                .get_result(&mut data::db())
                                .await
                                .unwrap();
                            if pending == 0 {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                    })
                    .await
                    .expect("the idle recovery worker must finish the interrupted erasure");
                    assert!(data::user::is_deactivated(&user).await.unwrap());
                    let devices_left: i64 = user_devices::table
                        .filter(user_devices::user_id.eq(&user))
                        .count()
                        .get_result(&mut data::db())
                        .await
                        .unwrap();
                    assert_eq!(devices_left, 0);
                });
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn run() {
    crate::test_database::init();
    let media_dir = tempfile::tempdir().unwrap();
    config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": SERVER,
                "db": {"url": "unused"},
                "auto_join_rooms": [],
                "ip_range_denylist": [],
                "storage": {"backend": "fs", "root": media_dir.path().to_str().unwrap()},
                "presence": {"allow_local": true, "allow_incoming": false, "allow_outgoing": false},
                "rc_general": {"per_second": 10000, "burst": 1000},
                "rc_message": {"per_second": 10000, "burst": 1000}
            }))
            .unwrap(),
        )
        .unwrap();
    storage::init(&config::get().storage).unwrap();
    let (wakeups, _rx) = tokio::sync::mpsc::channel(4096);
    crate::sending::MPSC_SENDER.set(wakeups).unwrap();

    let alice = provision_user("alice", "alice-pw", "alice-tok").await;
    let bob = provision_user("bob", "bob-pw", "bob-tok").await;
    let carol = provision_user("carol", "carol-pw", "carol-tok").await;

    let service = Service::new(crate::routing::root());

    // -------------------------------------------------------------------------
    // 1. Account deactivation with `erase: true` and `knock` membership retraction
    // -------------------------------------------------------------------------
    let alice_media_id = upload_media(&service, "alice-tok", "alice-private-media").await;
    let download_before = send_raw(
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/media/download/{SERVER}/{alice_media_id}"
        ))
        .add_header("authorization", "Bearer bob-tok", true),
        &service,
    )
    .await;
    assert_eq!(download_before.status_code, Some(StatusCode::OK));

    // Profile, presence, OpenID token, login token, and cross-signing key
    ok_json(
        &service,
        "alice-tok",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/profile/{alice}/displayname"
        ))
        .json(&json!({"displayname": "Alice Secret Name"})),
    )
    .await;
    ok_json(
        &service,
        "alice-tok",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/profile/{alice}/avatar_url"
        ))
        .json(&json!({"avatar_url": format!("mxc://{SERVER}/{alice_media_id}")})),
    )
    .await;
    data::user::set_profile_field(&alice, "org.example.bio", json!("secret bio"))
        .await
        .unwrap();
    ok_json(
        &service,
        "alice-tok",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/presence/{alice}/status"
        ))
        .json(&json!({"presence": "online", "status_msg": "here"})),
    )
    .await;
    ok_json(
        &service,
        "alice-tok",
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/openid/request_token"
        ))
        .json(&json!({})),
    )
    .await;
    crate::user::create_login_token(&alice, "alice-login-token")
        .await
        .unwrap();
    data::user::key::add_cross_signing_key(
        &alice,
        "master",
        &CrossSigningKey {
            user_id: alice.clone(),
            usage: vec![KeyUsage::Master],
            keys: Default::default(),
            signatures: Default::default(),
        },
    )
    .await
    .unwrap();

    // Joined room shared with Bob
    let shared_room = create_room_with_body(
        &service,
        "alice-tok",
        json!({
            "room_version": "11",
            "preset": "private_chat",
            "invite": [bob]
        }),
    )
    .await;
    ok_json(
        &service,
        "bob-tok",
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/rooms/{shared_room}/join"
        ))
        .json(&json!({})),
    )
    .await;

    // Global & room account data
    ok_json(
        &service,
        "alice-tok",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/account_data/org.example.global_pref"
        ))
        .json(&json!({"theme": "dark"})),
    )
    .await;
    ok_json(
        &service,
        "alice-tok",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/rooms/{shared_room}/account_data/org.example.room_note"
        ))
        .json(&json!({"note": "confidential"})),
    )
    .await;

    // Key backup version + room key
    let backup_ver = ok_json(
        &service,
        "alice-tok",
        TestClient::post("http://localhost/_matrix/client/v3/room_keys/version").json(&json!({
            "algorithm": "m.megolm_backup.v1.curve25519-aes-sha2",
            "auth_data": {
                "public_key": "X5fE9g1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6q7r8s8",
                "signatures": {}
            }
        })),
    )
    .await;
    let version = backup_ver["version"].as_str().unwrap();
    ok_json(
        &service,
        "alice-tok",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/room_keys/keys?version={version}"
        ))
        .json(&json!({
            "rooms": {
                shared_room.as_str(): {
                    "sessions": {
                        "sess-1": {
                            "first_message_index": 0,
                            "forwarded_count": 0,
                            "is_verified": true,
                            "session_data": {
                                "ephemeral": "X5fE9g1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6q7r8s8",
                                "ciphertext": "YWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXo",
                                "mac": "MTIzNDU2Nzg"
                            }
                        }
                    }
                }
            }
        })),
    )
    .await;

    // Knock room hosted by Bob; Alice knocks on it
    let knock_room = create_room_with_body(
        &service,
        "bob-tok",
        json!({
            "room_version": "11",
            "preset": "private_chat"
        }),
    )
    .await;
    ok_json(
        &service,
        "bob-tok",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{knock_room}/state/m.room.join_rules/"
        ))
        .json(&json!({"join_rule": "knock"})),
    )
    .await;
    ok_json(
        &service,
        "alice-tok",
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/knock/{knock_room}"
        ))
        .json(&json!({"reason": "let me in"})),
    )
    .await;

    let knock_member_before = ok_json(
        &service,
        "bob-tok",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{knock_room}/state/m.room.member/{alice}"
        )),
    )
    .await;
    assert_eq!(knock_member_before["membership"], "knock");

    // Step 1 of UIAA challenge for deactivate
    let (uiaa_status, uiaa_body) = send_json(
        &service,
        Some("alice-tok"),
        TestClient::post("http://localhost/_matrix/client/v3/account/deactivate")
            .json(&json!({"erase": true})),
    )
    .await;
    assert_eq!(uiaa_status, StatusCode::UNAUTHORIZED, "{uiaa_body}");
    let session = uiaa_body["session"].as_str().unwrap();

    // Complete deactivation with `erase: true`
    let deactivate_res = ok_json(
        &service,
        "alice-tok",
        TestClient::post("http://localhost/_matrix/client/v3/account/deactivate").json(&json!({
            "erase": true,
            "auth": {
                "type": "m.login.password",
                "identifier": {"type": "m.id.user", "user": "alice"},
                "password": "alice-pw",
                "session": session
            }
        })),
    )
    .await;
    assert_eq!(deactivate_res["id_server_unbind_result"], "no-support");

    // Verify access token invalidated
    let (whoami_status, _) = send_json(
        &service,
        Some("alice-tok"),
        TestClient::get("http://localhost/_matrix/client/v3/account/whoami"),
    )
    .await;
    assert_eq!(whoami_status, StatusCode::UNAUTHORIZED);

    // Verify media erased (download rejected, thumbnail 404, storage object & DB row deleted)
    let (download_after_status, download_after_err) = send_json(
        &service,
        Some("bob-tok"),
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/media/download/{SERVER}/{alice_media_id}"
        )),
    )
    .await;
    assert_eq!(download_after_status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(download_after_err["errcode"], "M_NOT_YET_UPLOADED");

    let (thumb_after_status, thumb_after_err) = send_json(
        &service,
        Some("bob-tok"),
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/media/thumbnail/{SERVER}/{alice_media_id}?width=32&height=32"
        )),
    )
    .await;
    assert_eq!(thumb_after_status, StatusCode::NOT_FOUND);
    assert_eq!(thumb_after_err["errcode"], "M_NOT_FOUND");

    assert!(
        !storage::exists(&crate::media::media_storage_key(
            &config::get().server_name,
            &alice_media_id
        ))
        .await
        .unwrap()
    );

    let mut conn = data::db();
    let remaining_media: i64 = media_metadatas::table
        .filter(media_metadatas::created_by.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_media, 0);

    // Verify account data, key backups, cross-signing, tokens, UIAA, presence, and profiles wiped
    let remaining_user_datas: i64 = user_datas::table
        .filter(user_datas::user_id.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_user_datas, 0);

    let remaining_room_keys: i64 = e2e_room_keys::table
        .filter(e2e_room_keys::user_id.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_room_keys, 0);

    let remaining_backup_versions: i64 = e2e_room_keys_versions::table
        .filter(e2e_room_keys_versions::user_id.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_backup_versions, 0);

    let remaining_cross_signing: i64 = e2e_cross_signing_keys::table
        .filter(e2e_cross_signing_keys::user_id.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_cross_signing, 0);

    let remaining_openid: i64 = user_openid_tokens::table
        .filter(user_openid_tokens::user_id.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_openid, 0);

    let remaining_login_tokens: i64 = user_login_tokens::table
        .filter(user_login_tokens::user_id.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_login_tokens, 0);

    let remaining_uiaa: i64 = user_uiaa_datas::table
        .filter(user_uiaa_datas::user_id.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_uiaa, 0);

    let remaining_presence: i64 = user_presences::table
        .filter(user_presences::user_id.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_presence, 0);

    let remaining_profiles: i64 = user_profiles::table
        .filter(user_profiles::user_id.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_profiles, 0);

    let remaining_profile_changes: i64 = user_profile_changes::table
        .filter(user_profile_changes::user_id.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_profile_changes, 0);

    let remaining_passwords: i64 = user_passwords::table
        .filter(user_passwords::user_id.eq(alice.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(remaining_passwords, 0);

    // Verify knocked room transitioned Alice's membership from `knock` to `leave`
    // AND cleared Alice's profile fields directly on the leave event (even though
    // `profile::propagate` only updates joined rooms).
    let knock_member_after = ok_json(
        &service,
        "bob-tok",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{knock_room}/state/m.room.member/{alice}"
        )),
    )
    .await;
    assert_eq!(knock_member_after["membership"], "leave");
    assert!(knock_member_after.get("displayname").is_none());
    assert!(knock_member_after.get("avatar_url").is_none());

    let latest_knock_room_membership: String = room_users::table
        .filter(room_users::room_id.eq(knock_room.as_str()))
        .filter(room_users::user_id.eq(alice.as_str()))
        .order_by(room_users::id.desc())
        .select(room_users::membership)
        .first(&mut conn)
        .await
        .unwrap();
    assert_eq!(latest_knock_room_membership, "leave");

    // Verify joined room member state has displayname and avatar_url cleared on leave
    let shared_member_after = ok_json(
        &service,
        "bob-tok",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{shared_room}/state/m.room.member/{alice}"
        )),
    )
    .await;
    assert_eq!(shared_member_after["membership"], "leave");
    assert!(shared_member_after.get("displayname").is_none());
    assert!(shared_member_after.get("avatar_url").is_none());

    // Also verify `erase: false` preserves uploaded media while still retracting `knock`
    let carol_media_id = upload_media(&service, "carol-tok", "carol-preserved-media").await;
    ok_json(
        &service,
        "carol-tok",
        TestClient::post(format!(
            "http://localhost/_matrix/client/v3/knock/{knock_room}"
        ))
        .json(&json!({})),
    )
    .await;
    let (_, carol_uiaa) = send_json(
        &service,
        Some("carol-tok"),
        TestClient::post("http://localhost/_matrix/client/v3/account/deactivate")
            .json(&json!({"erase": false})),
    )
    .await;
    ok_json(
        &service,
        "carol-tok",
        TestClient::post("http://localhost/_matrix/client/v3/account/deactivate").json(&json!({
            "erase": false,
            "auth": {
                "type": "m.login.password",
                "identifier": {"type": "m.id.user", "user": "carol"},
                "password": "carol-pw",
                "session": carol_uiaa["session"].as_str().unwrap()
            }
        })),
    )
    .await;
    let carol_media_after = send_raw(
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/media/download/{SERVER}/{carol_media_id}"
        ))
        .add_header("authorization", "Bearer bob-tok", true),
        &service,
    )
    .await;
    assert_eq!(carol_media_after.status_code, Some(StatusCode::OK));
    let carol_knock_after = ok_json(
        &service,
        "bob-tok",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{knock_room}/state/m.room.member/{carol}"
        )),
    )
    .await;
    assert_eq!(carol_knock_after["membership"], "leave");

    // -------------------------------------------------------------------------
    // 2. Space hierarchy: Root -> [SubspaceA -> [LeafA1, LeafA2], SubspaceB -> [LeafB1], LeafC]
    // -------------------------------------------------------------------------
    let create_space = |name: &str| {
        json!({
            "room_version": "11",
            "preset": "public_chat",
            "name": name,
            "creation_content": {"type": "m.space"}
        })
    };
    let create_leaf = |name: &str| {
        json!({
            "room_version": "11",
            "preset": "public_chat",
            "name": name
        })
    };

    let root = create_room_with_body(&service, "bob-tok", create_space("Root")).await;
    let subspace_a = create_room_with_body(&service, "bob-tok", create_space("SubspaceA")).await;
    let leaf_a1 = create_room_with_body(&service, "bob-tok", create_leaf("LeafA1")).await;
    let leaf_a2 = create_room_with_body(&service, "bob-tok", create_leaf("LeafA2")).await;
    let subspace_b = create_room_with_body(&service, "bob-tok", create_space("SubspaceB")).await;
    let leaf_b1 = create_room_with_body(&service, "bob-tok", create_leaf("LeafB1")).await;
    let leaf_c = create_room_with_body(&service, "bob-tok", create_leaf("LeafC")).await;

    link_space_child(&service, "bob-tok", &root, &subspace_a, "01").await;
    link_space_child(&service, "bob-tok", &root, &subspace_b, "02").await;
    link_space_child(&service, "bob-tok", &root, &leaf_c, "03").await;
    link_space_child(&service, "bob-tok", &subspace_a, &leaf_a1, "01").await;
    link_space_child(&service, "bob-tok", &subspace_a, &leaf_a2, "02").await;
    link_space_child(&service, "bob-tok", &subspace_b, &leaf_b1, "01").await;

    // a) `limit=1` paginates through all 7 rooms one-by-one with zero skips/duplicates
    let mut paginated_rooms = Vec::new();
    let mut seen_rooms = BTreeSet::new();
    let mut next_batch: Option<String> = None;
    for step in 0..10 {
        let url = match &next_batch {
            Some(token) => format!(
                "http://localhost/_matrix/client/v1/rooms/{root}/hierarchy?limit=1&from={token}"
            ),
            None => format!("http://localhost/_matrix/client/v1/rooms/{root}/hierarchy?limit=1"),
        };
        let page = ok_json(&service, "bob-tok", TestClient::get(url)).await;
        let rooms = page["rooms"].as_array().unwrap();
        assert_eq!(
            rooms.len(),
            1,
            "step {step} should return exactly 1 room: {page}"
        );
        let room_id: OwnedRoomId = rooms[0]["room_id"].as_str().unwrap().try_into().unwrap();
        assert!(
            seen_rooms.insert(room_id.clone()),
            "duplicate room {room_id} on paginated hierarchy"
        );
        paginated_rooms.push(room_id);
        next_batch = page
            .get("next_batch")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if next_batch.is_none() {
            break;
        }
    }
    assert!(
        next_batch.is_none(),
        "pagination should finish with next_batch: None"
    );
    assert_eq!(
        paginated_rooms,
        vec![
            root.clone(),
            subspace_a.clone(),
            leaf_a1.clone(),
            leaf_a2.clone(),
            subspace_b.clone(),
            leaf_b1.clone(),
            leaf_c.clone(),
        ]
    );

    // b) `max_depth=0` returns only `[Root]` (with Root's `children_state` intact)
    let depth0 = ok_json(
        &service,
        "bob-tok",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/rooms/{root}/hierarchy?max_depth=0"
        )),
    )
    .await;
    let depth0_rooms: Vec<OwnedRoomId> = depth0["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["room_id"].as_str().unwrap().try_into().unwrap())
        .collect();
    assert_eq!(depth0_rooms, vec![root.clone()]);
    assert_eq!(
        depth0["rooms"][0]["children_state"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(depth0.get("next_batch").is_none());

    // c) `max_depth=1` returns `[Root, SubspaceA, SubspaceB, LeafC]` and excludes depth-2 leaves
    let depth1 = ok_json(
        &service,
        "bob-tok",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/rooms/{root}/hierarchy?max_depth=1"
        )),
    )
    .await;
    let depth1_rooms: Vec<OwnedRoomId> = depth1["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["room_id"].as_str().unwrap().try_into().unwrap())
        .collect();
    assert_eq!(
        depth1_rooms,
        vec![
            root.clone(),
            subspace_a.clone(),
            subspace_b.clone(),
            leaf_c.clone()
        ]
    );
    assert!(depth1.get("next_batch").is_none());

    // Paginating with `max_depth=1&limit=2` across 2 pages + parameter change rejection
    let depth1_p1 = ok_json(
        &service,
        "bob-tok",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/rooms/{root}/hierarchy?max_depth=1&limit=2"
        )),
    )
    .await;
    let tok_d1 = depth1_p1["next_batch"].as_str().unwrap();
    let (changed_depth_status, changed_depth_err) = send_json(
        &service,
        Some("bob-tok"),
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/rooms/{root}/hierarchy?max_depth=2&limit=2&from={tok_d1}"
        )),
    )
    .await;
    assert_eq!(changed_depth_status, StatusCode::BAD_REQUEST);
    assert_eq!(changed_depth_err["errcode"], "M_INVALID_PARAM");

    let depth1_p2 = ok_json(
        &service,
        "bob-tok",
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/rooms/{root}/hierarchy?max_depth=1&limit=2&from={tok_d1}"
        )),
    )
    .await;
    let depth1_p2_rooms: Vec<OwnedRoomId> = depth1_p2["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["room_id"].as_str().unwrap().try_into().unwrap())
        .collect();
    assert_eq!(depth1_p2_rooms, vec![subspace_b.clone(), leaf_c.clone()]);
    assert!(depth1_p2.get("next_batch").is_none());

    // d) Invalid `from=garbage` (and empty `from=` or cross-room token) returns 400 M_INVALID_PARAM
    for bad_query in ["from=garbage", "from=", "limit=0"] {
        let (bad_status, bad_body) = send_json(
            &service,
            Some("bob-tok"),
            TestClient::get(format!(
                "http://localhost/_matrix/client/v1/rooms/{root}/hierarchy?{bad_query}"
            )),
        )
        .await;
        assert_eq!(
            bad_status,
            StatusCode::BAD_REQUEST,
            "query `{bad_query}` should fail with 400: {bad_body}"
        );
        assert_eq!(bad_body["errcode"], "M_INVALID_PARAM", "{bad_body}");
    }

    // Token issued for `root` must also be rejected if replayed against `subspace_a`
    let (cross_room_status, cross_room_body) = send_json(
        &service,
        Some("bob-tok"),
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/rooms/{subspace_a}/hierarchy?max_depth=1&limit=2&from={tok_d1}"
        )),
    )
    .await;
    assert_eq!(cross_room_status, StatusCode::BAD_REQUEST);
    assert_eq!(cross_room_body["errcode"], "M_INVALID_PARAM");

    // -------------------------------------------------------------------------
    // 3. Recoverable erasure when storage deletion fails mid-flight (client retry + server retry)
    // -------------------------------------------------------------------------
    let dave = provision_user("dave", "dave-pw", "dave-tok").await;
    let dave_media_ok = upload_media(&service, "dave-tok", "dave-ok-media").await;
    let dave_media_fail = upload_media(&service, "dave-tok", "dave-fail-media").await;
    ok_json(
        &service,
        "dave-tok",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/user/{dave}/account_data/org.example.secret"
        ))
        .json(&json!({"k": "v"})),
    )
    .await;

    // Replace `dave_media_fail`'s file path with a non-empty directory so OpenDAL's non-recursive
    // `operator.delete(&key)` fails deterministically on both Unix and Windows while
    // `dave_media_ok` and all independent DB cleanup still complete.
    let fail_rel = crate::media::media_storage_key(&config::get().server_name, &dave_media_fail);
    let fail_abs = media_dir.path().join(&fail_rel);
    let saved_bytes = std::fs::read(&fail_abs).unwrap();
    std::fs::remove_file(&fail_abs).unwrap();
    std::fs::create_dir_all(&fail_abs).unwrap();
    std::fs::write(fail_abs.join("pin"), b"hold").unwrap();

    let (_, dave_uiaa) = send_json(
        &service,
        Some("dave-tok"),
        TestClient::post("http://localhost/_matrix/client/v3/account/deactivate")
            .json(&json!({"erase": true})),
    )
    .await;
    let (dave_fail_status, _) = send_json(
        &service,
        Some("dave-tok"),
        TestClient::post("http://localhost/_matrix/client/v3/account/deactivate").json(&json!({
            "erase": true,
            "auth": {
                "type": "m.login.password",
                "identifier": {"type": "m.id.user", "user": "dave"},
                "password": "dave-pw",
                "session": dave_uiaa["session"].as_str().unwrap()
            }
        })),
    )
    .await;
    assert_ne!(
        dave_fail_status,
        StatusCode::OK,
        "transient media deletion failure must surface an error"
    );

    // Healthy media and independent account data were still erased immediately:
    let dave_ok_remaining: i64 = media_metadatas::table
        .filter(media_metadatas::media_id.eq(&dave_media_ok))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(dave_ok_remaining, 0);
    let dave_secret_remaining: i64 = user_datas::table
        .filter(user_datas::user_id.eq(dave.as_str()))
        .filter(user_datas::data_type.eq("org.example.secret"))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(dave_secret_remaining, 0);
    let dave_marker_count: i64 = user_sessions::table
        .filter(user_sessions::user_id.eq(dave.as_str()))
        .filter(user_sessions::session_id.eq(crate::user::PENDING_ERASURE_SESSION_ID))
        .filter(user_sessions::session_type.eq(crate::user::PENDING_ERASURE_SESSION_TYPE))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(dave_marker_count, 1);

    // Client-writable account_data CANNOT spoof server-only pending erasure authorization:
    ok_json(
        &service,
        "bob-tok",
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/user/{bob}/account_data/io.palpo.pending_account_erasure"
        ))
        .json(&json!({"pending": true})),
    )
    .await;

    // Dave's token is still valid so the client can retry once storage recovers:
    let (dave_whoami_mid, _) = send_json(
        &service,
        Some("dave-tok"),
        TestClient::get("http://localhost/_matrix/client/v3/account/whoami"),
    )
    .await;
    assert_eq!(dave_whoami_mid, StatusCode::OK);

    // Restore file so storage recovery succeeds, then retry client deactivation:
    std::fs::remove_file(fail_abs.join("pin")).unwrap();
    std::fs::remove_dir(&fail_abs).unwrap();
    std::fs::write(&fail_abs, &saved_bytes).unwrap();

    let (_, dave_retry_uiaa) = send_json(
        &service,
        Some("dave-tok"),
        TestClient::post("http://localhost/_matrix/client/v3/account/deactivate")
            .json(&json!({"erase": true})),
    )
    .await;
    ok_json(
        &service,
        "dave-tok",
        TestClient::post("http://localhost/_matrix/client/v3/account/deactivate").json(&json!({
            "erase": true,
            "auth": {
                "type": "m.login.password",
                "identifier": {"type": "m.id.user", "user": "dave"},
                "password": "dave-pw",
                "session": dave_retry_uiaa["session"].as_str().unwrap()
            }
        })),
    )
    .await;

    let dave_all_media_after: i64 = media_metadatas::table
        .filter(media_metadatas::created_by.eq(dave.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(dave_all_media_after, 0);
    let dave_all_sessions_after: i64 = user_sessions::table
        .filter(user_sessions::user_id.eq(dave.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(dave_all_sessions_after, 0);
    let (dave_whoami_after, _) = send_json(
        &service,
        Some("dave-tok"),
        TestClient::get("http://localhost/_matrix/client/v3/account/whoami"),
    )
    .await;
    assert_eq!(dave_whoami_after, StatusCode::UNAUTHORIZED);

    // Also verify server-side durable recovery (`retry_pending_account_erasures`) when the client
    // disconnects after a transient storage failure and never retries itself:
    let erin = provision_user("erin", "erin-pw", "erin-tok").await;
    let erin_media = upload_media(&service, "erin-tok", "erin-fail-media").await;
    let erin_rel = crate::media::media_storage_key(&config::get().server_name, &erin_media);
    let erin_abs = media_dir.path().join(&erin_rel);
    let erin_bytes = std::fs::read(&erin_abs).unwrap();
    std::fs::remove_file(&erin_abs).unwrap();
    std::fs::create_dir_all(&erin_abs).unwrap();
    std::fs::write(erin_abs.join("pin"), b"hold").unwrap();

    let (_, erin_uiaa) = send_json(
        &service,
        Some("erin-tok"),
        TestClient::post("http://localhost/_matrix/client/v3/account/deactivate")
            .json(&json!({"erase": true})),
    )
    .await;
    let (erin_fail_status, _) = send_json(
        &service,
        Some("erin-tok"),
        TestClient::post("http://localhost/_matrix/client/v3/account/deactivate").json(&json!({
            "erase": true,
            "auth": {
                "type": "m.login.password",
                "identifier": {"type": "m.id.user", "user": "erin"},
                "password": "erin-pw",
                "session": erin_uiaa["session"].as_str().unwrap()
            }
        })),
    )
    .await;
    assert_ne!(erin_fail_status, StatusCode::OK);

    std::fs::remove_file(erin_abs.join("pin")).unwrap();
    std::fs::remove_dir(&erin_abs).unwrap();
    std::fs::write(&erin_abs, &erin_bytes).unwrap();

    let recovered = crate::user::retry_pending_account_erasures().await.unwrap();
    assert_eq!(recovered, 1);
    let (bob_still_active, _) = send_json(
        &service,
        Some("bob-tok"),
        TestClient::get("http://localhost/_matrix/client/v3/account/whoami"),
    )
    .await;
    assert_eq!(
        bob_still_active,
        StatusCode::OK,
        "account_data write without UIAA must never trigger pending erasure"
    );
    let erin_media_after: i64 = media_metadatas::table
        .filter(media_metadatas::created_by.eq(erin.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(erin_media_after, 0);
    let erin_sessions_after: i64 = user_sessions::table
        .filter(user_sessions::user_id.eq(erin.as_str()))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap();
    assert_eq!(erin_sessions_after, 0);
    let (erin_whoami_after, _) = send_json(
        &service,
        Some("erin-tok"),
        TestClient::get("http://localhost/_matrix/client/v3/account/whoami"),
    )
    .await;
    assert_eq!(erin_whoami_after, StatusCode::UNAUTHORIZED);
}
