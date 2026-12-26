//! Every client format names the event a redaction removes at its top level, whichever
//! field the room version keeps it in. Storage and federation keep the event as it was signed.
use diesel::prelude::*;
use horme::RunQueryDsl;
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use crate::core::serde::{CanonicalJsonObject, to_canonical_object};
use crate::core::{EventId, OwnedDeviceId, OwnedEventId, RoomVersionId, UnixMillis, UserId};
use crate::data::schema::*;
use crate::room::timeline;
use crate::{config, data};

const CLIENT: &str = "http://localhost/_matrix/client";
const TOKEN: &str = "redaction-format";

async fn ok(service: &Service, request: RequestBuilder) -> Value {
    let router = service.router();
    let request = request.add_header("authorization", format!("Bearer {TOKEN}"), true);
    let (status, body) = tokio::spawn(async move {
        let mut response = request.send(router).await;
        (
            response.status_code.unwrap(),
            response.take_json::<Value>().await.unwrap(),
        )
    })
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn stored(event_id: &EventId) -> Value {
    event_datas::table
        .filter(event_datas::event_id.eq(event_id))
        .select(event_datas::json_data)
        .first::<Value>(&mut data::db())
        .await
        .unwrap()
}

async fn federated(event_id: &EventId) -> Value {
    let event = timeline::get_pdu_json(event_id).await.unwrap().unwrap();
    let wire = crate::sending::convert_to_outgoing_federation_event(event).await;
    serde_json::from_str(wire.get()).unwrap()
}

/// The redaction as each client endpoint and an appservice transaction serve it.
async fn served(service: &Service, room: &str, redaction: &EventId) -> Vec<(&'static str, Value)> {
    let rooms = format!("{CLIENT}/v3/rooms/{room}");
    let event = ok(
        service,
        TestClient::get(format!("{rooms}/event/{redaction}")),
    )
    .await;
    let context = ok(
        service,
        TestClient::get(format!("{rooms}/context/{redaction}")),
    )
    .await;
    let messages = ok(
        service,
        TestClient::get(format!("{rooms}/messages?dir=b&limit=20")),
    )
    .await;
    let sync = ok(
        service,
        TestClient::get(format!("{CLIENT}/v3/sync?timeout=0")),
    )
    .await;
    let sliding = ok(
        service,
        TestClient::post(format!(
            "{CLIENT}/unstable/org.matrix.simplified_msc3575/sync?timeout=0"
        ))
        .json(&json!({
            "conn_id": "redactions",
            "room_subscriptions": {room: {"timeline_limit": 20, "required_state": []}}
        })),
    )
    .await;
    let appservice = timeline::get_pdu(redaction)
        .await
        .unwrap()
        .to_room_event_without_transaction_id();

    let find = |events: &Value| {
        events
            .as_array()
            .and_then(|events| events.iter().find(|e| e["event_id"] == redaction.as_str()))
            .cloned()
            .unwrap_or_else(|| panic!("the redaction is missing from {events}"))
    };
    vec![
        ("/event", event),
        ("/context", context["event"].clone()),
        ("/messages", find(&messages["chunk"])),
        (
            "/sync",
            find(&sync["rooms"]["join"][room]["timeline"]["events"]),
        ),
        ("sliding sync", find(&sliding["rooms"][room]["timeline"])),
        (
            "appservice transaction",
            serde_json::from_str(appservice.as_str()).unwrap(),
        ),
    ]
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
fn database_redactions_name_their_target_in_every_client_format() {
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
    let (sender, receiver) = tokio::sync::mpsc::channel(256);
    if crate::sending::MPSC_SENDER.set(sender).is_ok() {
        // The other tests of this process send through it too.
        std::mem::forget(receiver);
    }
    config::CONFIG.get_or_init(|| {
        serde_json::from_value(json!({
            "server_name": "redaction-format.example", "db": {"url": "unused-test-config"}
        }))
        .unwrap()
    });
    let user = UserId::parse(format!("@redactionformat:{}", config::server_name())).unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: user.clone(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: true,
        localpart: user.localpart().into(),
        server_name: user.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::user::device::create_device(&user, &OwnedDeviceId::from("DEV"), TOKEN, None, None)
        .await
        .unwrap();
    let service = Service::new(crate::routing::root());

    for version in [RoomVersionId::V10, RoomVersionId::V11, RoomVersionId::V12] {
        let created = ok(
            &service,
            TestClient::post(format!("{CLIENT}/v3/createRoom"))
                .json(&json!({"room_version": version})),
        )
        .await;
        let room = created["room_id"].as_str().unwrap();
        let rooms = format!("{CLIENT}/v3/rooms/{room}");
        let sent = ok(
            &service,
            TestClient::put(format!("{rooms}/send/m.room.message/target"))
                .json(&json!({"msgtype": "m.text", "body": "to be deleted"})),
        )
        .await;
        let target = sent["event_id"].as_str().unwrap();
        let redacted = ok(
            &service,
            TestClient::put(format!("{rooms}/redact/{target}/redaction"))
                .json(&json!({"reason": "typo"})),
        )
        .await;
        let redaction: OwnedEventId = redacted["event_id"].as_str().unwrap().try_into().unwrap();
        let in_content = version != RoomVersionId::V10;
        let stored_before = stored(&redaction).await;
        let federated_before = federated(&redaction).await;

        for (format, event) in served(&service, room, &redaction).await {
            assert_eq!(event["event_id"], redaction.as_str());
            assert_eq!(event["redacts"], target, "v{version} {format}: {event}");
            assert_eq!(
                event["content"], stored_before["content"],
                "v{version} {format}: {event}"
            );
        }

        // The deleted message names its redaction, in the same format.
        let deleted = ok(&service, TestClient::get(format!("{rooms}/event/{target}"))).await;
        let because = &deleted["unsigned"]["redacted_because"];
        assert_eq!(because["event_id"], redaction.as_str(), "{deleted}");
        assert_eq!(because["redacts"], target, "v{version}: {deleted}");
        let target_id = <&EventId>::try_from(target).unwrap();
        for event in [stored(target_id).await, federated(target_id).await] {
            let because = &event["unsigned"]["redacted_because"];
            assert_eq!(because.get("redacts").is_none(), in_content, "{event}");
        }

        // What was signed stays as it is: the stored event, the federation format, and the
        // form an event has when it is loaded and stored again.
        assert_eq!(
            stored(&redaction).await.to_string(),
            stored_before.to_string()
        );
        assert_eq!(
            federated(&redaction).await.to_string(),
            federated_before.to_string()
        );
        let loaded = timeline::get_pdu(&redaction).await.unwrap();
        let loaded = serde_json::to_value(to_canonical_object(&loaded.pdu).unwrap()).unwrap();
        for event in [&stored_before, &federated_before, &loaded] {
            assert_eq!(event.get("redacts").is_none(), in_content, "{event}");
            assert_eq!(
                event["content"].get("redacts").is_some(),
                in_content,
                "{event}"
            );
            assert_eq!(event["hashes"], stored_before["hashes"]);
            assert_eq!(event["signatures"], stored_before["signatures"]);
        }
        let wire: CanonicalJsonObject = serde_json::from_value(federated_before).unwrap();
        assert_eq!(
            crate::event::gen_event_id(&wire, &version).unwrap(),
            redaction
        );
    }
}
