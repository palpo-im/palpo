//! Isolated HTTP + PostgreSQL regression tests for redaction authorization,
//! cross-room event/context bounds, room version 11/12 redactions, and thread
//! root `latest_event` scrubbing.
use std::collections::BTreeMap;

use diesel::prelude::*;
use horme::RunQueryDsl;
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::value::to_raw_value;
use serde_json::{Value, json};

use crate::core::events::TimelineEventType;
use crate::core::serde::to_canonical_object;
use crate::core::{
    EventId, OwnedDeviceId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, RoomVersionId,
    UnixMillis, UserId,
};
use crate::data::schema::*;
use crate::event::{EventHash, PduBuilder, PduEvent};
use crate::{config, data, room};

async fn request(service: &Service, token: &str, req: RequestBuilder) -> (StatusCode, Value) {
    let router = service.router();
    let req = req.add_header("authorization", format!("Bearer {token}"), true);
    tokio::spawn(async move {
        let mut response = req.send(router).await;
        (
            response.status_code.unwrap(),
            response.take_json().await.unwrap(),
        )
    })
    .await
    .unwrap()
}

async fn ok(service: &Service, token: &str, req: RequestBuilder) -> Value {
    let (status, body) = request(service, token, req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn create_user(name: &str) -> OwnedUserId {
    let user = UserId::parse(format!("@{name}:{}", config::server_name())).unwrap();
    data::user::create_user(&data::user::NewDbUser {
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
    data::user::ensure_profile_exists(&user).await.unwrap();
    data::user::device::create_device(&user, &OwnedDeviceId::from("DEV"), name, None, None)
        .await
        .unwrap();
    crate::user::get_push_rules(&user).await.unwrap();
    user
}

fn room_url(room: &RoomId, suffix: &str) -> String {
    let encoded_room =
        url::form_urlencoded::byte_serialize(room.as_str().as_bytes()).collect::<String>();
    format!("http://localhost/_matrix/client/v3/rooms/{encoded_room}/{suffix}")
}

fn event_segment(event_id: &EventId) -> String {
    url::form_urlencoded::byte_serialize(event_id.as_str().as_bytes()).collect()
}

async fn send_text(
    service: &Service,
    token: &str,
    room: &RoomId,
    txn: &str,
    body_text: &str,
    thread_root: Option<&EventId>,
) -> OwnedEventId {
    let mut content = json!({ "msgtype": "m.text", "body": body_text });
    if let Some(root) = thread_root {
        content["m.relates_to"] = json!({
            "rel_type": "m.thread",
            "event_id": root,
            "is_falling_back": true,
            "m.in_reply_to": { "event_id": root }
        });
    }
    let res = ok(
        service,
        token,
        TestClient::put(room_url(room, &format!("send/m.room.message/{txn}"))).json(&content),
    )
    .await;
    res["event_id"].as_str().unwrap().try_into().unwrap()
}

async fn raw_event_json(event_id: &EventId) -> Value {
    event_datas::table
        .filter(event_datas::event_id.eq(event_id))
        .select(event_datas::json_data)
        .first::<Value>(&mut data::db())
        .await
        .unwrap()
}

async fn redaction_count(room: &RoomId) -> i64 {
    events::table
        .filter(events::room_id.eq(room))
        .filter(events::ty.eq("m.room.redaction"))
        .count()
        .get_result(&mut data::db())
        .await
        .unwrap()
}

async fn create_room_with_roles(
    service: &Service,
    version: &str,
    moderator: &UserId,
    unprivileged: &UserId,
) -> OwnedRoomId {
    let created = ok(
        service,
        "creator",
        TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
            "room_version": version,
            "preset": "private_chat",
            "invite": [moderator, unprivileged]
        })),
    )
    .await;
    let room: OwnedRoomId = created["room_id"].as_str().unwrap().try_into().unwrap();
    for token in ["moderator", "unprivileged"] {
        ok(
            service,
            token,
            TestClient::post(room_url(&room, "join")).json(&json!({})),
        )
        .await;
    }
    let mut pl = ok(
        service,
        "creator",
        TestClient::get(room_url(&room, "state/m.room.power_levels")),
    )
    .await;
    pl["users"][moderator.as_str()] = json!(50);
    pl["redact"] = json!(50);
    ok(
        service,
        "creator",
        TestClient::put(room_url(&room, "state/m.room.power_levels")).json(&pl),
    )
    .await;
    room
}

async fn append_inbound_redaction_pdu(
    room_id: &RoomId,
    room_version: &RoomVersionId,
    sender: &UserId,
    target: &EventId,
    reason: &str,
) -> OwnedEventId {
    let state_lock = room::lock_state(room_id).await;
    let prev_events: Vec<OwnedEventId> = room::state::get_forward_extremities(room_id)
        .await
        .unwrap()
        .into_iter()
        .collect();
    let version_rules = room::get_version_rules(room_version).unwrap();
    let content = to_raw_value(&json!({
        "redacts": target,
        "reason": reason,
    }))
    .unwrap();
    let auth_events = room::state::get_auth_events(
        room_id,
        &TimelineEventType::RoomRedaction,
        sender,
        None,
        &content,
        &version_rules.authorization,
    )
    .await
    .unwrap();
    let mut max_depth = 0;
    for prev_id in &prev_events {
        if let Ok(prev) = room::timeline::get_pdu(prev_id).await {
            max_depth = max_depth.max(prev.depth);
        }
    }
    let pdu = PduEvent {
        event_id: EventId::parse("$placeholder:redaction-review.example").unwrap(),
        event_ty: TimelineEventType::RoomRedaction,
        room_id: room_id.to_owned(),
        sender: sender.to_owned(),
        origin_server_ts: UnixMillis::now(),
        content,
        state_key: None,
        prev_events,
        depth: max_depth + 1,
        auth_events: auth_events.values().map(|e| e.event_id.clone()).collect(),
        // Inbound V11/V12 federated redactions carry `redacts` only in `content`.
        redacts: None,
        unsigned: BTreeMap::new(),
        hashes: EventHash {
            sha256: "placeholder".to_owned(),
        },
        signatures: None,
        extra_data: BTreeMap::new(),
        rejection_reason: None,
        transaction_device: None,
        transaction_endpoint: None,
        thread_participants: Default::default(),
        thread_latest: None,
        redaction_room_version: None,
    };
    let mut pdu_json = to_canonical_object(&pdu).unwrap();
    pdu_json.remove("event_id");
    pdu_json.insert("origin".to_owned(), config::server_name().as_str().into());
    crate::server_key::hash_and_sign_event(&mut pdu_json, room_version).unwrap();
    let event_id = crate::event::gen_event_id(&pdu_json, room_version).unwrap();
    let parsed =
        PduEvent::from_json_value(room_id, &event_id, serde_json::to_value(&pdu_json).unwrap())
            .unwrap();
    assert!(
        parsed.redacts.is_none(),
        "V11/V12 inbound redaction must have pdu.redacts == None"
    );
    let (outlier, outlier_json, _guard) = PduBuilder::save_as_outlier(parsed, pdu_json, sender)
        .await
        .unwrap();
    room::timeline::append_pdu(&outlier, outlier_json, &state_lock)
        .await
        .unwrap();
    event_id
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_redactions_enforce_permissions_room_bounds_v11_and_threads() {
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
}

async fn run() {
    crate::test_database::init();
    config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": "redaction-review.example",
                "db": { "url": "unused" },
                "auto_join_rooms": [],
                "federation": { "enable": true },
                "presence": { "allow_local": false, "allow_incoming": false, "allow_outgoing": false },
                "rc_message": { "per_second": 10000, "burst": 1000 }
            }))
            .unwrap(),
        )
        .unwrap();
    let (wakeups, _receiver) = tokio::sync::mpsc::channel(4096);
    crate::sending::MPSC_SENDER.set(wakeups).unwrap();

    let creator = create_user("creator").await;
    let moderator = create_user("moderator").await;
    let unprivileged = create_user("unprivileged").await;
    create_user("outsider").await;

    let service = Service::new(crate::routing::root());

    let room_v10 = create_room_with_roles(&service, "10", &moderator, &unprivileged).await;
    let room_v11 = create_room_with_roles(&service, "11", &moderator, &unprivileged).await;
    let room_v12 = create_room_with_roles(&service, "12", &moderator, &unprivileged).await;

    // Separate room B (created by moderator, with unprivileged joined) for cross-room checks.
    let created_b = ok(
        &service,
        "moderator",
        TestClient::post("http://localhost/_matrix/client/v3/createRoom").json(&json!({
            "room_version": "11",
            "preset": "private_chat",
            "invite": [&unprivileged]
        })),
    )
    .await;
    let room_b: OwnedRoomId = created_b["room_id"].as_str().unwrap().try_into().unwrap();
    ok(
        &service,
        "unprivileged",
        TestClient::post(room_url(&room_b, "join")).json(&json!({})),
    )
    .await;
    let event_in_room_b = send_text(
        &service,
        "moderator",
        &room_b,
        "room-b-msg",
        "confidential room B body",
        None,
    )
    .await;
    let unpriv_in_room_b = send_text(
        &service,
        "unprivileged",
        &room_b,
        "room-b-unpriv-msg",
        "unprivileged message in room B",
        None,
    )
    .await;

    // 1. PL 0 user attempting to redact another user's message or state event in V10, V11 & V12 ->
    //    403.
    for (label, room, ver) in [
        ("v10", &room_v10, 10),
        ("v11", &room_v11, 11),
        ("v12", &room_v12, 12),
    ] {
        let creator_msg = send_text(
            &service,
            "creator",
            room,
            &format!("creator-msg-{label}"),
            "protected creator message",
            None,
        )
        .await;
        let topic_res = ok(
            &service,
            "creator",
            TestClient::put(room_url(room, "state/m.room.topic"))
                .json(&json!({ "topic": format!("protected topic {label}") })),
        )
        .await;
        let topic_id: OwnedEventId = topic_res["event_id"].as_str().unwrap().try_into().unwrap();
        let before_redactions = redaction_count(room).await;

        for (idx, target) in [&creator_msg, &topic_id].iter().enumerate() {
            let (status, body) = request(
                &service,
                "unprivileged",
                TestClient::put(room_url(
                    room,
                    &format!("redact/{}/unpriv-deny-{idx}", event_segment(target)),
                ))
                .json(&json!({ "reason": "unauthorized" })),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
            assert_eq!(body["errcode"], "M_FORBIDDEN");

            let (out_status, out_body) = request(
                &service,
                "outsider",
                TestClient::put(room_url(
                    room,
                    &format!("redact/{}/outsider-deny-{idx}", event_segment(target)),
                ))
                .json(&json!({})),
            )
            .await;
            assert_eq!(out_status, StatusCode::FORBIDDEN, "{label}: {out_body}");

            let (send_status, send_body) = request(
                &service,
                "unprivileged",
                TestClient::put(room_url(
                    room,
                    &format!("send/m.room.redaction/unpriv-send-deny-{idx}"),
                ))
                .json(&json!({ "redacts": target, "reason": "bypass" })),
            )
            .await;
            if ver < 11 {
                assert_eq!(send_status, StatusCode::BAD_REQUEST, "{label}: {send_body}");
                assert_eq!(send_body["errcode"], "M_BAD_JSON");
            } else {
                assert_eq!(send_status, StatusCode::FORBIDDEN, "{label}: {send_body}");
                assert_eq!(send_body["errcode"], "M_FORBIDDEN");
            }
        }

        if ver >= 11 {
            // Missing `content.redacts` in V11+ must be rejected with 400 M_BAD_JSON.
            let (bad_status, bad_body) = request(
                &service,
                "creator",
                TestClient::put(room_url(room, "send/m.room.redaction/missing-redacts"))
                    .json(&json!({ "reason": "missing target" })),
            )
            .await;
            assert_eq!(bad_status, StatusCode::BAD_REQUEST, "{bad_body}");
            assert_eq!(bad_body["errcode"], "M_BAD_JSON");
        }

        assert_eq!(
            redaction_count(room).await,
            before_redactions,
            "rejected redactions must not persist events in {label}"
        );
        let fetched_msg = ok(
            &service,
            "unprivileged",
            TestClient::get(room_url(
                room,
                &format!("event/{}", event_segment(&creator_msg)),
            )),
        )
        .await;
        assert_eq!(fetched_msg["content"]["body"], "protected creator message");
        let fetched_topic = ok(
            &service,
            "unprivileged",
            TestClient::get(room_url(
                room,
                &format!("event/{}", event_segment(&topic_id)),
            )),
        )
        .await;
        assert_eq!(
            fetched_topic["content"]["topic"],
            format!("protected topic {label}")
        );
    }

    // 2. Cross-room redaction & cross-room GET /event and /context bounds.
    let attacker_room_res = ok(
        &service,
        "unprivileged",
        TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .json(&json!({ "room_version": "11" })),
    )
    .await;
    let attacker_room: OwnedRoomId = attacker_room_res["room_id"]
        .as_str()
        .unwrap()
        .try_into()
        .unwrap();

    for (token, room, target, txn) in [
        ("creator", &room_v10, &event_in_room_b, "cross-v10"),
        ("creator", &room_v11, &event_in_room_b, "cross-v11"),
        ("creator", &room_v12, &event_in_room_b, "cross-v12"),
        (
            "unprivileged",
            &attacker_room,
            &event_in_room_b,
            "cross-att-other",
        ),
        (
            "unprivileged",
            &attacker_room,
            &unpriv_in_room_b,
            "cross-att-own",
        ),
    ] {
        let (status, body) = request(
            &service,
            token,
            TestClient::put(room_url(
                room,
                &format!("redact/{}/{txn}", event_segment(target)),
            ))
            .json(&json!({ "reason": "cross-room" })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{txn}: {body}");
        assert_eq!(body["errcode"], "M_FORBIDDEN");
    }

    let (cross_send_status, cross_send_body) = request(
        &service,
        "creator",
        TestClient::put(room_url(&room_v11, "send/m.room.redaction/cross-send"))
            .json(&json!({ "redacts": &event_in_room_b })),
    )
    .await;
    assert_eq!(
        cross_send_status,
        StatusCode::FORBIDDEN,
        "{cross_send_body}"
    );
    assert!(
        !room::state::user_can_redact(&event_in_room_b, &creator, &room_v11, true)
            .await
            .unwrap()
    );

    // Even a user joined to BOTH room_v11 and room_b must receive 404 M_NOT_FOUND when
    // querying $event_in_room_b under room_v11's /event, /context, or /report routes.
    for token in ["creator", "moderator", "unprivileged"] {
        let (ev_status, ev_body) = request(
            &service,
            token,
            TestClient::get(room_url(
                &room_v11,
                &format!("event/{}", event_segment(&event_in_room_b)),
            )),
        )
        .await;
        assert_eq!(ev_status, StatusCode::NOT_FOUND, "{token}: {ev_body}");
        assert_eq!(ev_body["errcode"], "M_NOT_FOUND");

        let (ctx_status, ctx_body) = request(
            &service,
            token,
            TestClient::get(room_url(
                &room_v11,
                &format!("context/{}", event_segment(&event_in_room_b)),
            )),
        )
        .await;
        assert_eq!(ctx_status, StatusCode::NOT_FOUND, "{token}: {ctx_body}");
        assert_eq!(ctx_body["errcode"], "M_NOT_FOUND");

        let (rep_status, rep_body) = request(
            &service,
            token,
            TestClient::post(room_url(
                &room_v11,
                &format!("report/{}", event_segment(&event_in_room_b)),
            ))
            .json(&json!({ "score": -50, "reason": "wrong room" })),
        )
        .await;
        assert_eq!(rep_status, StatusCode::NOT_FOUND, "{token}: {rep_body}");
        assert_eq!(rep_body["errcode"], "M_NOT_FOUND");
    }

    // Non-members cannot probe or report private room events even with the matching room_id.
    let private_att_msg = send_text(
        &service,
        "unprivileged",
        &attacker_room,
        "att-msg-1",
        "secret",
        None,
    )
    .await;
    let (non_member_rep_status, non_member_rep_body) = request(
        &service,
        "creator",
        TestClient::post(room_url(
            &attacker_room,
            &format!("report/{}", event_segment(&private_att_msg)),
        ))
        .json(&json!({ "score": -50, "reason": "probe" })),
    )
    .await;
    assert_eq!(
        non_member_rep_status,
        StatusCode::NOT_FOUND,
        "{non_member_rep_body}"
    );
    assert_eq!(non_member_rep_body["errcode"], "M_NOT_FOUND");

    // Confirm room_b's events are completely untouched and readable in room_b.
    let intact_b = ok(
        &service,
        "moderator",
        TestClient::get(room_url(
            &room_b,
            &format!("event/{}", event_segment(&event_in_room_b)),
        )),
    )
    .await;
    assert_eq!(intact_b["content"]["body"], "confidential room B body");
    let intact_ctx_b = ok(
        &service,
        "moderator",
        TestClient::get(room_url(
            &room_b,
            &format!("context/{}", event_segment(&event_in_room_b)),
        )),
    )
    .await;
    assert_eq!(
        intact_ctx_b["event"]["content"]["body"],
        "confidential room B body"
    );

    // 3. Sender redacting own message & moderator (PL 50) redacting another user's message,
    // plus V10 vs V11/V12 `redacts` placement on the persisted redaction PDU.
    for (label, room, expect_content_redacts) in [
        ("v10", &room_v10, false),
        ("v11", &room_v11, true),
        ("v12", &room_v12, true),
    ] {
        let own_msg = send_text(
            &service,
            "unprivileged",
            room,
            &format!("own-{label}"),
            "my own secret",
            None,
        )
        .await;
        let own_redact_res = ok(
            &service,
            "unprivileged",
            TestClient::put(room_url(
                room,
                &format!("redact/{}/own-redact-{label}", event_segment(&own_msg)),
            ))
            .json(&json!({ "reason": "typo" })),
        )
        .await;
        let own_redact_id: OwnedEventId = own_redact_res["event_id"]
            .as_str()
            .unwrap()
            .try_into()
            .unwrap();
        let stored_redaction = raw_event_json(&own_redact_id).await;
        if expect_content_redacts {
            assert!(
                stored_redaction.get("redacts").is_none(),
                "{label} redaction must not set top-level redacts: {stored_redaction}"
            );
            assert_eq!(stored_redaction["content"]["redacts"], own_msg.as_str());
        } else {
            assert_eq!(stored_redaction["redacts"], own_msg.as_str());
            assert!(
                stored_redaction["content"].get("redacts").is_none(),
                "{label} redaction must not duplicate redacts in content: {stored_redaction}"
            );
        }
        let redacted_own = ok(
            &service,
            "creator",
            TestClient::get(room_url(
                room,
                &format!("event/{}", event_segment(&own_msg)),
            )),
        )
        .await;
        assert_eq!(redacted_own["content"], json!({}));
        assert_eq!(
            redacted_own["unsigned"]["redacted_because"]["event_id"],
            own_redact_id.as_str()
        );

        let other_msg = send_text(
            &service,
            "unprivileged",
            room,
            &format!("other-{label}"),
            "moderated content",
            None,
        )
        .await;
        ok(
            &service,
            "moderator",
            TestClient::put(room_url(
                room,
                &format!("redact/{}/mod-redact-{label}", event_segment(&other_msg)),
            ))
            .json(&json!({ "reason": "moderation" })),
        )
        .await;
        let redacted_other = ok(
            &service,
            "creator",
            TestClient::get(room_url(
                room,
                &format!("event/{}", event_segment(&other_msg)),
            )),
        )
        .await;
        assert_eq!(redacted_other["content"], json!({}));
    }

    // 4. Inbound V11 & V12 federated-shape redaction PDUs (`pdu.redacts = None`, `content.redacts`)
    // and version-aware `PduEvent::redact` preserving `content.redacts` on redacted V11 redactions.
    for (room, version) in [
        (&room_v11, RoomVersionId::V11),
        (&room_v12, RoomVersionId::V12),
    ] {
        let fed_target = send_text(
            &service,
            "unprivileged",
            room,
            "fed-target",
            "federated target secret",
            None,
        )
        .await;
        let fed_redaction_id = append_inbound_redaction_pdu(
            room,
            &version,
            &moderator,
            &fed_target,
            "federated moderation",
        )
        .await;

        let after_fed = ok(
            &service,
            "creator",
            TestClient::get(room_url(
                room,
                &format!("event/{}", event_segment(&fed_target)),
            )),
        )
        .await;
        assert_eq!(after_fed["content"], json!({}));
        assert!(
            !raw_event_json(&fed_target)
                .await
                .to_string()
                .contains("federated target secret")
        );

        // Redact the V11/V12 redaction event itself: `content.redacts` MUST be preserved
        // while `content.reason` MUST be stripped per Room Version 11+ RedactionRules.
        ok(
            &service,
            "creator",
            TestClient::put(room_url(
                room,
                &format!(
                    "redact/{}/redact-the-redaction",
                    event_segment(&fed_redaction_id)
                ),
            ))
            .json(&json!({ "reason": "scrub reason" })),
        )
        .await;
        let redacted_redaction = raw_event_json(&fed_redaction_id).await;
        assert_eq!(
            redacted_redaction["content"],
            json!({ "redacts": fed_target.as_str() }),
            "V11/V12 redacted m.room.redaction must preserve content.redacts"
        );
    }

    // Also confirm `timeline::redact_pdu` refuses cross-room redaction even if called directly.
    let v11_redaction_pdu = room::timeline::get_pdu(
        &append_inbound_redaction_pdu(
            &room_v11,
            &RoomVersionId::V11,
            &creator,
            &event_in_room_b,
            "forged cross-room pdu",
        )
        .await,
    )
    .await
    .unwrap();
    room::timeline::redact_pdu(&event_in_room_b, &v11_redaction_pdu, &RoomVersionId::V11)
        .await
        .unwrap();
    assert_eq!(
        raw_event_json(&event_in_room_b).await["content"]["body"],
        "confidential room B body"
    );

    // 5. Thread root `latest_event` scrubbing on reply redaction (both at rest in PostgreSQL
    // `event_datas.json_data` and across all HTTP client endpoints).
    let thread_root = send_text(
        &service,
        "creator",
        &room_v11,
        "thread-root",
        "thread root body",
        None,
    )
    .await;
    let reply_one = send_text(
        &service,
        "unprivileged",
        &room_v11,
        "thread-reply-1",
        "first thread reply plaintext",
        Some(&thread_root),
    )
    .await;
    let reply_two = send_text(
        &service,
        "creator",
        &room_v11,
        "thread-reply-2",
        "secret latest reply plaintext",
        Some(&thread_root),
    )
    .await;

    assert!(
        raw_event_json(&thread_root)
            .await
            .to_string()
            .contains("secret latest reply plaintext")
    );

    ok(
        &service,
        "creator",
        TestClient::put(room_url(
            &room_v11,
            &format!("redact/{}/scrub-thread-latest", event_segment(&reply_two)),
        ))
        .json(&json!({ "reason": "sensitive" })),
    )
    .await;

    let stored_root = raw_event_json(&thread_root).await;
    assert!(
        !stored_root
            .to_string()
            .contains("secret latest reply plaintext"),
        "persisted event_datas for thread root must scrub redacted latest_event plaintext: {stored_root}"
    );
    assert_eq!(
        stored_root["unsigned"]["m.relations"]["m.thread"]["latest_event"]["event_id"],
        reply_two.as_str()
    );
    assert_eq!(
        stored_root["unsigned"]["m.relations"]["m.thread"]["latest_event"]["content"],
        json!({})
    );

    let stored_reason = &stored_root["unsigned"]["m.relations"]["m.thread"]["latest_event"]["unsigned"]
        ["redacted_because"];
    assert_eq!(stored_reason["content"]["redacts"], reply_two.as_str());
    assert!(stored_reason.get("redacts").is_none());

    let root_http = ok(
        &service,
        "creator",
        TestClient::get(room_url(
            &room_v11,
            &format!("event/{}", event_segment(&thread_root)),
        )),
    )
    .await;
    assert!(
        !root_http
            .to_string()
            .contains("secret latest reply plaintext"),
        "{root_http}"
    );
    assert_eq!(
        root_http["unsigned"]["m.relations"]["m.thread"]["latest_event"]["event_id"],
        reply_two.as_str()
    );
    assert_eq!(
        root_http["unsigned"]["m.relations"]["m.thread"]["latest_event"]["content"],
        json!({})
    );
    let client_reason = &root_http["unsigned"]["m.relations"]["m.thread"]["latest_event"]["unsigned"]
        ["redacted_because"];
    assert_eq!(client_reason["redacts"], reply_two.as_str());
    assert_eq!(client_reason["content"], stored_reason["content"]);
    assert_eq!(root_http["unsigned"]["m.relations"]["m.thread"]["count"], 2);

    for list_endpoint in [
        "threads?include=all".to_owned(),
        "messages?dir=b&limit=50".to_owned(),
        format!("context/{}?limit=20", event_segment(&reply_one)),
    ] {
        let page = ok(
            &service,
            "creator",
            TestClient::get(room_url(&room_v11, &list_endpoint)),
        )
        .await;
        assert!(
            !page.to_string().contains("secret latest reply plaintext"),
            "{list_endpoint}: {page}"
        );
    }

    // Redact the remaining reply as well; neither reply's plaintext may appear anywhere.
    ok(
        &service,
        "moderator",
        TestClient::put(room_url(
            &room_v11,
            &format!("redact/{}/scrub-thread-first", event_segment(&reply_one)),
        ))
        .json(&json!({})),
    )
    .await;
    let final_root = ok(
        &service,
        "creator",
        TestClient::get(room_url(
            &room_v11,
            &format!("event/{}", event_segment(&thread_root)),
        )),
    )
    .await;
    let final_str = final_root.to_string();
    assert!(!final_str.contains("first thread reply plaintext"));
    assert!(!final_str.contains("secret latest reply plaintext"));
}
