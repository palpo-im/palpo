//! Isolated HTTP/PostgreSQL coverage for delayed sticky request locations.
use salvo::prelude::*;
use salvo::test::TestClient;
use serde_json::{Value, json};

use crate::data;
use crate::test_database::delayed_events::{ok, run, send, setup};

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_delayed_sticky_body_reaches_storage_and_delivery() {
    run(delayed_sticky_body);
}

async fn delayed_sticky_body() {
    let (service, user, room) = setup().await;
    let base = "http://localhost/_matrix/client/unstable/org.matrix.msc4140";
    let stable = "http://localhost/_matrix/client/v3";
    let management = "http://localhost/_matrix/client/v1/delayed_events";
    let capabilities = ok(&service, TestClient::get(format!("{stable}/capabilities"))).await;
    let config = &crate::config::get().delayed_events;
    for key in ["m.delayed_events", "org.matrix.msc4140.delayed_events"] {
        assert_eq!(
            capabilities["capabilities"][key],
            json!({"max_delay_ms": config.max_delay_ms, "max_scheduled": config.max_scheduled})
        );
    }
    let mut delivered = Vec::new();
    for (txn, state, body_sticky, query_sticky) in [
        ("body-message", false, true, false),
        ("body-state", true, true, false),
        ("legacy-query", false, false, true),
        ("matching-both", false, true, true),
        ("ordinary", false, false, false),
    ] {
        let ty = if state {
            "m.room.topic"
        } else {
            "m.room.message"
        };
        let mut body = json!({"delay_ms":60000, "content":if state {
            json!({"topic":"scheduled"})
        } else { json!({"msgtype":"m.text","body":txn}) }});
        if state {
            body["state_key"] = json!("");
        }
        if body_sticky {
            body["org.matrix.msc4354.sticky_duration_ms"] = json!(60000);
        }
        let query = if query_sticky {
            "?org.matrix.msc4354.sticky_duration_ms=60000"
        } else {
            ""
        };
        let path = format!("/rooms/{room}/delayed_event/{ty}/{txn}{query}");
        let (first, retry) = if body_sticky {
            (stable, base)
        } else {
            (base, stable)
        };
        let url = format!("{first}{path}");
        let scheduled = ok(&service, TestClient::put(&url).json(&body)).await;
        let delay_id = scheduled["delay_id"].as_str().unwrap();
        let lookup = format!("{management}/{delay_id}");
        let pending = ok(&service, TestClient::get(&lookup)).await;
        assert_eq!(pending["delay_id"], delay_id);
        assert_eq!(pending["content"], body["content"]);
        assert_eq!(pending["delay_ms"], 60000);
        assert!(pending["delayed_since_ts"].is_number());
        assert!(pending.get("finalised").is_none());
        assert_eq!(
            ok(
                &service,
                TestClient::put(format!("{retry}{path}")).json(&body)
            )
            .await,
            scheduled
        );
        let row = data::room::delayed_event::get_by_delay_id(&user, delay_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.sticky_duration_ms,
            (body_sticky || query_sticky).then_some(60000)
        );
        if txn.starts_with("body-") {
            ok(&service, TestClient::post(format!("{lookup}/restart"))).await;
            let restored = data::room::delayed_event::get_by_delay_id(&user, delay_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(restored.sticky_duration_ms, Some(60000));
            ok(
                &service,
                TestClient::post(format!("{base}/delayed_events/{delay_id}/send")),
            )
            .await;
            let row = data::room::delayed_event::get_by_delay_id(&user, delay_id)
                .await
                .unwrap()
                .unwrap();
            let event_id = row.event_id.unwrap();
            let pdu = crate::room::timeline::get_pdu(&event_id).await.unwrap();
            assert_eq!(pdu.sticky_object().unwrap()["duration_ms"], 60000);
            let sent = ok(&service, TestClient::get(&lookup)).await;
            assert_eq!(sent["finalised"]["event_id"], event_id.as_str());
            delivered.push((event_id, delay_id.to_owned()));
        } else {
            ok(&service, TestClient::post(format!("{lookup}/cancel"))).await;
            let cancelled = ok(&service, TestClient::get(&lookup)).await;
            assert!(cancelled["finalised"]["finalised_ts"].is_number());
            assert!(cancelled["finalised"].get("event_id").is_none());
        }
    }
    let limit = crate::config::get().delayed_events.max_delay_ms;
    for (prefix, code) in [
        (stable, "M_DELAY_TOO_LARGE"),
        (base, "ORG.MATRIX.MSC4140_DELAY_TOO_LARGE"),
    ] {
        let url = format!("{prefix}/rooms/{room}/delayed_event/m.room.message/limit");
        let (status, error) = send(
            &service,
            TestClient::put(url).json(
                &json!({"delay_ms": limit + 1, "content": {"msgtype":"m.text", "body":"limit"}}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["errcode"], code);
    }
    let sync_url = "http://localhost/_matrix/client/v3/sync?timeout=0";
    let first = ok(&service, TestClient::get(sync_url)).await;
    fn unsigned<'a>(sync: &'a Value, room: &str, id: &str) -> &'a Value {
        &sync["rooms"]["join"][room]["timeline"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["event_id"] == id)
            .unwrap()["unsigned"]
    }
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let second = ok(&service, TestClient::get(sync_url)).await;
    for (id, delay_id) in delivered {
        let first = unsigned(&first, room.as_str(), id.as_str());
        let second = unsigned(&second, room.as_str(), id.as_str());
        assert_eq!(first["delay_id"], delay_id);
        assert_eq!(first["org.matrix.msc4140.delay_id"], delay_id);
        assert!(first.get("transaction_id").is_none());
        let initial = first["msc4354_sticky_duration_ttl_ms"].as_u64().unwrap();
        assert!(initial > 0 && initial <= 60000);
        assert!(second["msc4354_sticky_duration_ttl_ms"].as_u64().unwrap() < initial);
    }
    for (index, invalid) in [json!(-1), json!(3600001), json!(1.5), json!("60000")]
        .into_iter()
        .enumerate()
    {
        let (status, _) = send(
            &service,
            TestClient::put(format!(
                "{base}/rooms/{room}/delayed_event/m.room.message/invalid-{index}"
            ))
            .json(&json!({"delay_ms":60000, "content":{},
            "org.matrix.msc4354.sticky_duration_ms":invalid})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (status, body) = send(&service, TestClient::put(format!(
        "{base}/rooms/{room}/delayed_event/m.room.message/conflict?org.matrix.msc4354.sticky_duration_ms=30000"
    )).json(&json!({"delay_ms":60000,"content":{},
        "org.matrix.msc4354.sticky_duration_ms":60000}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["errcode"], "M_INVALID_PARAM");
}
