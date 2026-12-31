use diesel::prelude::*;
use diesel::sql_types::{BigInt, Json, Text};
use horme::RunQueryDsl;
use serde_json::json;

use super::batch::{CHUNK_SIZE, PduBatch};
use super::topolo;
use crate::core::serde::JsonValue;
use crate::core::{OwnedEventId, OwnedRoomId, UnixMillis};
use crate::data::connect;
use crate::data::schema::{event_datas, rooms};
use crate::test_database::sql_spy::SqlSpy;

#[tokio::test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
async fn review_timeline_batch_preserves_events_and_bounds_storage_queries() {
    crate::test_database::init();
    crate::config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": "timeline-perf.test", "db": {"url": "unused"},
                "auto_join_rooms": [], "ip_range_denylist": []
            }))
            .unwrap(),
        )
        .unwrap();
    let room: OwnedRoomId = "!batch:timeline-perf.test".try_into().unwrap();
    diesel::insert_into(rooms::table)
        .values(crate::data::room::NewDbRoom {
            id: room.clone(),
            version: "11".into(),
            is_public: false,
            min_depth: 0,
            has_auth_chain_index: false,
            created_at: UnixMillis(1),
        })
        .execute(&mut connect())
        .await
        .unwrap();
    let mut ids = Vec::new();
    for i in 0..260_i64 {
        let id: OwnedEventId = format!("$batch-{i}:timeline-perf.test").try_into().unwrap();
        let is_redaction = i > 0 && i % 13 == 0;
        let ty = if is_redaction {
            "m.room.redaction"
        } else {
            "m.room.message"
        };
        let content = if is_redaction {
            json!({
                "redacts": format!("$batch-{}:timeline-perf.test", i - 1),
                "reason": "cleanup"
            })
        } else {
            json!({"msgtype": "m.text", "body": format!("message {i}")})
        };
        let body = json!({
            "sender": "@owner:timeline-perf.test", "type": ty,
            "origin_server_ts": 1_700_000_000_000_u64, "depth": i + 1,
            "prev_events": [], "auth_events": [],
            "content": content,
            "hashes": {"sha256": "fixture"}, "signatures": {},
            "unsigned": if i == 0 { json!({"transaction_id": "perf-txn"}) } else { json!({}) }
        });
        diesel::sql_query("WITH stored AS (
            INSERT INTO events (id,sn,ty,room_id,sender_id,depth,topological_ordering,
                stream_ordering,origin_server_ts,contains_url,is_outlier,soft_failed,rejection_reason)
            VALUES ($1,$2,$5,$3,'@owner:timeline-perf.test',1,$2,
                CASE WHEN $2 % 3 = 0 THEN -$2 ELSE $2 END,1700000000000,false,$2 % 5 = 0,
                $2 % 7 = 0,CASE WHEN $2 % 11 = 0 THEN 'fixture rejection' END)
            ) INSERT INTO event_datas(event_id,event_sn,room_id,json_data) VALUES ($1,$2,$3,$4)")
            .bind::<Text,_>(id.as_str()).bind::<BigInt,_>(i + 1)
            .bind::<Text,_>(room.as_str()).bind::<Json,_>(body)
            .bind::<Text,_>(ty)
            .execute(&mut connect()).await.unwrap();
        ids.push(id);
    }
    diesel::update(event_datas::table.find(&ids[0]))
        .set(event_datas::internal_metadata.eq(json!({
            "transaction_user": "@owner:timeline-perf.test", "transaction_id": "perf-txn",
            "transaction_device": "PHONE"
        })))
        .execute(&mut connect())
        .await
        .unwrap();
    let spy = SqlSpy::install().await;
    spy.reset();
    for id in &ids[..20] {
        let _ = super::get_pdu(id).await.unwrap();
    }
    let storage_reads = || {
        spy.snapshot()
            .iter()
            .filter(|sql| {
                sql.contains("INNER JOIN")
                    && sql.contains("event_datas")
                    && sql.contains("\"events\"")
            })
            .count()
    };
    let room_version_reads = || {
        spy.snapshot()
            .iter()
            .filter(|sql| sql.contains("FROM \"rooms\""))
            .count()
    };
    let single_reads = storage_reads();
    assert_eq!(single_reads, 20);
    assert_eq!(room_version_reads(), 0);
    spy.reset();
    let page = topolo::load_pdus_backward(None, &room, None, None, None, 20)
        .await
        .unwrap();
    let batch_reads = storage_reads();
    assert_eq!(batch_reads, 1);
    assert_eq!(room_version_reads(), 0);
    let expected_page = ids
        .iter()
        .enumerate()
        .rev()
        .filter(|(i, _)| (i + 1) % 5 != 0 && (i + 1) % 7 != 0)
        .take(20)
        .map(|(_, id)| id);
    assert!(page.values().map(|pdu| &pdu.event_id).eq(expected_page));
    let mut saw_page_redaction = false;
    for pdu in page.values() {
        if pdu.event_ty.to_string() == "m.room.redaction" {
            saw_page_redaction = true;
            let client: JsonValue =
                serde_json::from_str(pdu.to_room_event_for(&pdu.sender, None).as_str()).unwrap();
            assert_eq!(client["redacts"], client["content"]["redacts"]);
        }
    }
    assert!(saw_page_redaction);
    println!("timeline page storage reads: single={single_reads}, batch={batch_reads}");
    ids.reverse();
    spy.reset();
    let mut batches = Vec::new();
    for chunk in ids.chunks(CHUNK_SIZE) {
        batches.push(PduBatch::load(chunk.iter().map(|id| &**id)).await.unwrap());
    }
    assert_eq!(
        storage_reads(),
        2,
        "260 unique events need two bounded reads"
    );
    spy.assert_coverage().await;
    for (i, id) in ids.iter().enumerate() {
        let expected = super::get_pdu(id).await.unwrap();
        let actual = batches[i / CHUNK_SIZE].take(id).await.unwrap();
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(actual.event_sn, expected.event_sn);
        assert_eq!(actual.is_outlier, expected.is_outlier);
        assert_eq!(actual.soft_failed, expected.soft_failed);
        assert_eq!(actual.is_backfill, expected.is_backfill);
        assert_eq!(actual.rejection_reason, expected.rejection_reason);
        assert_eq!(actual.transaction_device, expected.transaction_device);
        assert_eq!(actual.thread_participants, expected.thread_participants);
        assert_eq!(
            actual.redaction_room_version,
            expected.redaction_room_version
        );
        if actual.event_ty.to_string() == "m.room.redaction" {
            let client: JsonValue =
                serde_json::from_str(actual.to_room_event_for(&actual.sender, None).as_str())
                    .unwrap();
            assert_eq!(client["redacts"], client["content"]["redacts"]);
        }
        if id == ids.last().unwrap() {
            assert_eq!(
                actual.transaction_device.as_deref().map(|id| id.as_str()),
                Some("PHONE")
            );
            for (device, visible) in [("PHONE", true), ("LAPTOP", false)] {
                let response: JsonValue = serde_json::from_str(
                    actual
                        .to_room_event_for(&actual.sender, Some(device.into()))
                        .as_str(),
                )
                .unwrap();
                assert_eq!(
                    response.pointer("/unsigned/transaction_id").is_some(),
                    visible
                );
            }
        }
    }
    assert_eq!(room_version_reads(), 0);
    ids.reverse();
    #[cfg(feature = "unstable-msc1763")]
    {
        // Expiry committed after prefetch must scrub the already-fetched body.
        let mut stale = PduBatch::load(std::iter::once(&*ids[3])).await.unwrap();
        diesel::sql_query("INSERT INTO event_retention_expired(event_id,expired_at) VALUES ($1,1)")
            .bind::<Text, _>(ids[3].as_str())
            .execute(&mut connect())
            .await
            .unwrap();
        let expected = super::get_pdu(&ids[3]).await.unwrap();
        let actual = stale.take(&ids[3]).await.unwrap();
        assert_eq!(
            serde_json::from_str::<JsonValue>(actual.content.get()).unwrap(),
            json!({})
        );
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
    }
    // Prefetch does not eagerly decode later malformed JSON. Missing bodies and
    // unknown IDs retain the same not-found classification as the single loader.
    diesel::update(event_datas::table.find(&ids[1]))
        .set(event_datas::json_data.eq(json!({})))
        .execute(&mut connect())
        .await
        .unwrap();
    diesel::delete(event_datas::table.find(&ids[2]))
        .execute(&mut connect())
        .await
        .unwrap();
    let missing: OwnedEventId = "$absent:timeline-perf.test".try_into().unwrap();
    let mut batch = PduBatch::load([&*ids[0], &*ids[1], &*ids[2], &*missing, &*ids[0]].into_iter())
        .await
        .unwrap();
    assert!(batch.take(&ids[0]).await.is_ok());
    assert!(batch.take(&ids[1]).await.is_err());
    assert!(batch.take(&ids[2]).await.unwrap_err().is_not_found());
    assert!(batch.take(&missing).await.unwrap_err().is_not_found());
    let mut requested = ids.clone();
    requested.extend([ids[0].clone(), missing.clone()]);
    spy.reset();
    let (found, absent) = super::get_may_missing_pdus(&room, &requested)
        .await
        .unwrap();
    assert_eq!(storage_reads(), 2, "one joined read per chunk");
    assert_eq!(found.len(), ids.len() - 2);
    assert_eq!(found.iter().filter(|p| p.event_id == ids[0]).count(), 1);
    assert_eq!(
        absent.into_iter().collect::<std::collections::HashSet<_>>(),
        std::collections::HashSet::from([ids[1].clone(), ids[2].clone(), missing])
    );
    let other: OwnedRoomId = "!other:timeline-perf.test".try_into().unwrap();
    let (found, absent) = super::get_may_missing_pdus(&other, &ids[..1])
        .await
        .unwrap();
    assert!(found.is_empty());
    assert_eq!(absent, ids[..1]);
    spy.reset();
    let (found, absent) = super::get_may_missing_pdus(&room, &[]).await.unwrap();
    assert!(found.is_empty() && absent.is_empty());
    let _empty = PduBatch::load(std::iter::empty()).await.unwrap();
    assert!(!spy.snapshot().iter().any(|sql| sql.contains("event_datas")));
    spy.uninstall().await;
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn fanout_reuses_before_frame_and_bridge_inputs() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(fanout())
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn fanout() {
    use salvo::prelude::*;
    use salvo::test::{ResponseExt, TestClient};

    use crate::core::appservice::Registration;
    use crate::core::{OwnedDeviceId, UserId};
    crate::test_database::init();
    crate::config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": "fanout.test", "db":{"url":"unused"}, "auto_join_rooms":[],
                "rc_message":{"per_second":1000.0,"burst":1000}
            }))
            .unwrap(),
        )
        .unwrap();
    let service = Service::new(crate::routing::root());
    let mut members = Vec::new();
    for name in ["alice", "bob", "carol"] {
        let id = UserId::parse(format!("@{name}:fanout.test")).unwrap();
        crate::data::user::create_user(&crate::data::user::NewDbUser {
            id: id.clone(),
            ty: None,
            is_admin: false,
            is_guest: false,
            is_local: true,
            localpart: name.into(),
            server_name: id.server_name().to_owned(),
            appservice_id: None,
            created_at: UnixMillis::now(),
        })
        .await
        .unwrap();
        crate::data::user::device::create_device(&id, &OwnedDeviceId::from("D"), name, None, None)
            .await
            .unwrap();
        members.push(id);
    }
    let mut created = TestClient::post("http://localhost/_matrix/client/v3/createRoom")
        .add_header("Authorization", "Bearer alice", true)
        .json(&json!({"room_version":"11","preset":"public_chat"}))
        .send(&service)
        .await;
    let result = created.take_json::<JsonValue>().await.unwrap();
    let room: OwnedRoomId = result["room_id"].as_str().unwrap().try_into().unwrap();
    let old_frame = Box::pin(check_message_pages(&service, &room, &members[0])).await;
    Box::pin(check_append_rollback(&service, &room)).await;
    for name in ["bob", "carol"] {
        let joined = TestClient::post(format!("http://localhost/_matrix/client/v3/join/{room}"))
            .add_header("Authorization", format!("Bearer {name}"), true)
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(joined.status_code, Some(StatusCode::OK));
    }
    for (id, url) in [("inbound", None), ("blank", Some("  "))] {
        crate::appservice::register_appservice(
            serde_json::from_value(json!({
                "id": id, "url": url, "as_token": format!("as-{id}"),
                "hs_token": format!("hs-{id}"), "sender_localpart": id,
                "namespaces": {"rooms": [{"exclusive": false, "regex": ".*"}]}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        assert!(
            crate::appservice::all().await.unwrap()[id]
                .rooms
                .is_match(room.as_str())
        );
    }
    let mut response = TestClient::put(format!(
        "http://localhost/_matrix/client/v3/rooms/{room}/send/m.room.message/fanout"
    ))
    .add_header("Authorization", "Bearer alice", true)
    .json(&json!({"msgtype":"m.text","body":"fanout"}))
    .send(&service)
    .await;
    let result = response.take_json::<JsonValue>().await.unwrap();
    let event: OwnedEventId = result["event_id"].as_str().unwrap().try_into().unwrap();
    use crate::data::schema::outgoing_requests;
    let callbacks = outgoing_requests::table
        .filter(outgoing_requests::pdu_id.eq(event.as_str()))
        .filter(outgoing_requests::appservice_id.is_not_null())
        .count()
        .get_result::<i64>(&mut crate::data::db())
        .await
        .unwrap();
    assert_eq!(callbacks, 0);
    let pdu = super::get_pdu(&event).await.unwrap();
    let spy = SqlSpy::install().await;
    let view = pdu.fanout_visibility(&members);
    for user in &members {
        assert!(view.allows(user).await.unwrap());
    }
    let queries = spy.snapshot();
    assert_eq!(
        queries
            .iter()
            .filter(|sql| sql.contains("before_frame_id"))
            .count(),
        1,
        "{queries:?}"
    );
    spy.reset();
    for user in &members {
        assert!(view.allows(user).await.unwrap());
    }
    assert!(
        !spy.snapshot()
            .iter()
            .any(|sql| sql.contains("INNER JOIN") && sql.contains("event_datas"))
    );
    let outsider = UserId::parse("@other:fanout.test").unwrap();
    assert_eq!(
        view.allows(&outsider).await.unwrap(),
        pdu.user_can_see(&outsider).await.unwrap()
    );
    for user in &members {
        assert!(pdu.user_can_see(user).await.unwrap());
    }
    let snapshot = crate::room::AppserviceRoom::new(&room);
    spy.reset();
    for name in ["bob", "other", "carol"] {
        let registration: Registration = serde_json::from_value(json!({
            "id": name, "url":"http://127.0.0.1:65530", "as_token":"as", "hs_token":"hs",
            "sender_localpart":format!("bridge_{name}"),"rate_limited":false,
            "namespaces":{"users":[{"exclusive":true,"regex":format!("@{name}:fanout.test")}],"aliases":[],"rooms":[]}
        })).unwrap();
        let app = crate::appservice::RegistrationInfo::try_from(registration).unwrap();
        assert_eq!(snapshot.includes(&app).await.unwrap(), name != "other");
        assert!(!snapshot.matches_alias(&app).await);
    }
    let queries = spy.snapshot();
    for pattern in [
        "state_frame_id",
        "room_aliases",
        "SELECT \"room_users\".\"user_id\"",
    ] {
        assert_eq!(
            queries.iter().filter(|sql| sql.contains(pattern)).count(),
            1,
            "{queries:?}"
        );
    }
    spy.uninstall().await;
    // Inbound events may already have a resolved before-frame distinct
    // from the current state. Publishing must preserve that distinction.
    let current = crate::room::state::get_room_frame_id(&room, None)
        .await
        .unwrap();
    assert_ne!(old_frame, current);
    crate::event::update_before_frame_id(&event, old_frame)
        .await
        .unwrap();
    assert_eq!(
        crate::room::state::append_to_state(&pdu).await.unwrap(),
        current
    );
    assert_eq!(
        crate::room::state::get_pdu_before_frame_id(&event)
            .await
            .unwrap(),
        old_frame
    );
    assert_eq!(
        crate::room::state::get_pdu_frame_id(&event).await.unwrap(),
        current
    );
}

async fn check_append_rollback(service: &salvo::Service, room: &crate::core::RoomId) {
    use salvo::test::{ResponseExt, TestClient};

    use crate::data::schema::{event_edges, event_idempotents, event_points};
    use crate::room::state;

    let send = || {
        TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room}/send/m.room.message/retry"
        ))
        .add_header("Authorization", "Bearer alice", true)
        .json(&json!({"msgtype":"m.text","body":"retry"}))
    };
    let identities = || {
        event_points::table
            .filter(event_points::room_id.eq(room))
            .count()
    };
    let before: i64 = identities().get_result(&mut connect()).await.unwrap();
    let mut leaves = state::get_forward_extremities(room).await.unwrap();
    assert_eq!(leaves.len(), 1);
    // Seed a second known tip so a partial predecessor set cannot pass.
    let head = super::get_pdu(&leaves[0]).await.unwrap();
    leaves.push(head.prev_events[0].clone());
    leaves.sort();
    state::set_forward_extremities(
        room,
        leaves.iter().map(|id| &**id),
        &crate::room::lock_state(room).await,
    )
    .await
    .unwrap();
    let published = || {
        event_points::table
            .filter(event_points::room_id.eq(room))
            .filter(event_points::live_published_sn.is_not_null())
            .count()
    };
    let receipts = || {
        event_idempotents::table
            .filter(event_idempotents::room_id.eq(room))
            .filter(event_idempotents::txn_id.eq("retry"))
            .select(event_idempotents::event_id)
    };
    let live_before: i64 = published().get_result(&mut connect()).await.unwrap();
    // Fail each write without invalidating existing rows. An outlier may
    // survive a failed promotion, but a published event or receipt may not.
    for table in ["event_datas", "event_backward_extremities", "event_edges"] {
        diesel::sql_query(format!(
            "ALTER TABLE {table} ADD CONSTRAINT fail_append CHECK (false) NOT VALID"
        ))
        .execute(&mut connect())
        .await
        .unwrap();
        let before_error = super::metrics::snapshot();
        let response = send().send(service).await;
        diesel::sql_query(format!("ALTER TABLE {table} DROP CONSTRAINT fail_append"))
            .execute(&mut connect())
            .await
            .unwrap();
        assert!(response.status_code.unwrap().is_server_error(), "{table}");
        let failed = super::metrics::snapshot();
        for stage in ["client_room_hold", "local_append_hold"] {
            assert_eq!(
                failed[stage].samples,
                before_error[stage].samples + 1,
                "{stage}"
            );
        }
        if table == "event_datas" {
            assert_eq!(
                identities()
                    .get_result::<i64>(&mut connect())
                    .await
                    .unwrap(),
                before
            );
        }
        let mut current = state::get_forward_extremities(room).await.unwrap();
        current.sort();
        assert_eq!(current, leaves);
        assert_eq!(
            published().get_result::<i64>(&mut connect()).await.unwrap(),
            live_before
        );
        assert!(
            receipts()
                .load::<Option<OwnedEventId>>(&mut connect())
                .await
                .unwrap()
                .is_empty()
        );
    }
    let before_send = super::metrics::snapshot();
    let sent = send()
        .send(service)
        .await
        .take_json::<JsonValue>()
        .await
        .unwrap();
    let event: OwnedEventId = sent["event_id"].as_str().unwrap().try_into().unwrap();
    assert_eq!(
        state::get_forward_extremities(room).await.unwrap(),
        std::slice::from_ref(&event)
    );
    let after_send = super::metrics::snapshot();
    assert_eq!(after_send.len(), 7);
    for (stage, timing) in &after_send {
        assert_eq!(timing.samples, before_send[stage].samples + 1, "{stage}");
        assert_eq!(timing.bucket_counts.iter().sum::<u64>(), timing.samples);
    }
    let retry = send()
        .send(service)
        .await
        .take_json::<JsonValue>()
        .await
        .unwrap();
    assert_eq!(sent["event_id"], retry["event_id"]);
    let retried = super::metrics::snapshot();
    for stage in ["live_publication", "live_push"] {
        assert_eq!(retried[stage].samples, after_send[stage].samples, "{stage}");
    }
    assert_eq!(
        published().get_result::<i64>(&mut connect()).await.unwrap(),
        live_before + 1
    );
    assert_eq!(
        receipts()
            .load::<Option<OwnedEventId>>(&mut connect())
            .await
            .unwrap(),
        [Some(event.clone())]
    );
    let mut declared = super::get_pdu(&event).await.unwrap().prev_events.clone();
    declared.sort();
    assert_eq!(declared, leaves);
    let mut stored = event_edges::table
        .filter(event_edges::room_id.eq(room))
        .filter(event_edges::event_id.eq(&event))
        .select(event_edges::prev_id)
        .load::<OwnedEventId>(&mut connect())
        .await
        .unwrap();
    stored.sort();
    assert_eq!(stored, declared);
}

async fn check_message_pages(
    service: &salvo::Service,
    room: &crate::core::RoomId,
    user: &crate::core::UserId,
) -> i64 {
    use salvo::test::{ResponseExt, TestClient};

    use crate::room::state;
    let frame = state::get_room_frame_id(room, None).await.unwrap();
    let spy = SqlSpy::install().await;
    let mut sent = Vec::new();
    for i in 0..100 {
        let mut response = TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room}/send/m.room.message/page-{i}"
        ))
        .add_header("Authorization", "Bearer alice", true)
        .json(&json!({"msgtype":"m.text","body":format!("page {i}")}))
        .send(service)
        .await;
        let body = response.take_json::<JsonValue>().await.unwrap();
        sent.push(OwnedEventId::try_from(body["event_id"].as_str().unwrap()).unwrap());
    }
    let writes = spy.snapshot();
    // One read for signing and one atomic update at publication. The
    // unfenced policy round trip is exercised separately by the race test.
    let tip_queries = writes
        .iter()
        .filter(|sql| sql.contains("event_forward_extremities"))
        .count();
    assert_eq!(tip_queries, 2 * sent.len(), "forward tip SQL statements");
    assert!(
        !writes
            .iter()
            .any(|sql| sql.contains("UPDATE \"rooms\" SET \"state_frame_id\""))
    );
    assert_eq!(state::get_room_frame_id(room, None).await.unwrap(), frame);
    assert_eq!(
        state::get_pdu_before_frame_id(&sent[0]).await.unwrap(),
        frame
    );
    assert_eq!(state::get_pdu_frame_id(&sent[0]).await.unwrap(), frame);

    for n in [20, 100] {
        spy.reset();
        let mut response = TestClient::get(format!(
            "http://localhost/_matrix/client/v3/rooms/{room}/messages?dir=b&limit={n}"
        ))
        .add_header("Authorization", "Bearer alice", true)
        .send(service)
        .await;
        let result = response.take_json::<JsonValue>().await.unwrap();
        let page = result["chunk"].as_array().unwrap();
        assert_eq!(page.len(), n);
        for (i, entry) in page.iter().enumerate() {
            assert_eq!(entry["event_id"], sent[99 - i].as_str());
            assert_eq!(
                entry["unsigned"]["transaction_id"],
                format!("page-{}", 99 - i)
            );
            assert_eq!(entry["unsigned"]["membership"], "join");
        }
        let queries = spy.snapshot();
        println!("authenticated page {n}: {} queries", queries.len());
        // Retention can perform additional per-event expiry checks, even
        // when metadata and membership lookups are fully batched.
        let budget = if cfg!(feature = "unstable-msc1763") {
            50 + n * 4
        } else {
            50
        };
        assert!(
            queries.len() <= budget,
            "page {n}: {} queries",
            queries.len()
        );
        assert!(
            !queries
                .iter()
                .any(|q| q.starts_with("SELECT \"event_datas\".\"internal_metadata\""))
        );
    }
    let page = super::stream::load_pdus_backward(Some(user), room, None, None, None, 20)
        .await
        .unwrap();
    assert_eq!(page.len(), 20);
    for event in page.values() {
        assert!(event.user_can_see(user).await.unwrap());
        let mut single = super::get_pdu(&event.event_id).await.unwrap();
        single.add_unsigned_membership(user).await.unwrap();
        assert_eq!(
            event.unsigned["membership"].get(),
            single.unsigned["membership"].get()
        );
    }

    // A warmed frame cannot override per-event rejection.
    let mut viewer =
        crate::event::TimelineViewer::load(user, room, sent.iter().map(|id| &**id).collect()).await;
    let first = super::get_pdu(&sent[0]).await.unwrap();
    assert!(viewer.allows(&first).await.unwrap());
    let mut next = super::get_pdu(&sent[1]).await.unwrap();
    next.rejection_reason = Some("refused".into());
    assert!(!viewer.allows(&next).await.unwrap());
    spy.uninstall().await;
    check_branch_tips(room, &sent).await;
    frame
}

async fn check_branch_tips(room: &crate::core::RoomId, sent: &[OwnedEventId]) {
    use crate::room::state;

    let lock = crate::room::lock_state(room).await;
    let head = super::get_pdu(sent.last().unwrap()).await.unwrap();
    let late = super::get_pdu(&sent[1]).await.unwrap();
    // A second branch is waiting on a late parent. Publishing the head
    // must leave that branch in place, including on a repeated promotion.
    state::set_forward_extremities(room, [&*sent[0], &*head.prev_events[0]].into_iter(), &lock)
        .await
        .unwrap();
    for pdu in [&head, &head, &late] {
        connect()
            .transaction::<_, crate::AppError, _>(async |conn| {
                crate::data::room::timeline::lock_event_append(conn, room).await?;
                state::advance_extremities(conn, pdu, &lock).await
            })
            .await
            .unwrap();
        let mut tips = state::get_forward_extremities(room).await.unwrap();
        tips.sort();
        let mut expected = vec![head.event_id.clone()];
        if pdu.event_id != late.event_id {
            expected.push(sent[0].clone());
        }
        expected.sort();
        assert_eq!(tips, expected);
    }
}
