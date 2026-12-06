use std::collections::BTreeSet;
use std::sync::Arc;

use diesel::prelude::*;
use diesel_async::SimpleAsyncConnection;
use horme::RunQueryDsl;
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use super::{CompressedEvent, CompressedState, STATE_INFO_CACHE, find_compressed_event};
use crate::core::events::{StateEventType, TimelineEventType};
use crate::core::{
    OwnedDeviceId, OwnedEventId, OwnedRoomId, RoomId, RoomVersionId, Seqnum, UnixMillis, UserId,
};
use crate::data::schema::{event_points, room_state_fields};
use crate::room::{self, timeline};
use crate::test_database::sql_spy::SqlSpy;
use crate::{PduBuilder, data};

fn app_queries(spy: &SqlSpy) -> Vec<String> {
    spy.snapshot()
        .into_iter()
        .filter(|q| !q.starts_with("SELECT $1 --"))
        .collect()
}

async fn send(request: RequestBuilder, service: &Service) -> Response {
    let router = service.router();
    tokio::spawn(async move { request.send(router).await })
        .await
        .unwrap()
}

async fn ok_json(mut response: Response) -> Value {
    let value = response.take_json::<Value>().await.unwrap();
    assert_eq!(response.status_code, Some(StatusCode::OK), "{value}");
    value
}

#[test]
fn compressed_event_range_covers_positive_zero_and_negative_seqnums() {
    let cases: &[(i64, Seqnum)] = &[
        (i64::MIN, i64::MIN),
        (-7, -999_999),
        (-1, -1),
        (0, 0),
        (1, 1),
        (42, -500),
        (43, 999_999),
        (i64::MAX, i64::MAX),
    ];
    let mut state = CompressedState::new();
    for &(field_id, sn) in cases {
        state.insert(CompressedEvent::new(field_id, sn));
    }

    for &(field_id, expected_sn) in cases {
        let found = find_compressed_event(&state, field_id)
            .unwrap_or_else(|| panic!("expected CompressedEvent for field_id={field_id}"));
        assert_eq!(found.field_id(), field_id);
        assert_eq!(found.event_sn(), expected_sn);
    }

    for absent_field_id in [-8, -2, 2, 41, 44, 1_000_000] {
        assert_eq!(find_compressed_event(&state, absent_field_id), None);
    }
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run this test alone"]
fn review_compressed_state_auth_lookup_frame_batch_and_indexes() {
    std::thread::Builder::new()
        .name("pr9-state-auth-indexes".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_review())
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn run_review() {
    compressed_event_range_covers_positive_zero_and_negative_seqnums();

    crate::test_database::init();
    crate::config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": "pr9.example",
                "db": { "url": "unused-test-config" },
                "ip_range_denylist": []
            }))
            .unwrap(),
        )
        .unwrap();

    // 1. Verify database index and redundant-UDX migration state in pg_indexes / pg_constraint.
    #[derive(diesel::QueryableByName)]
    struct NameRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        name: String,
    }

    let index_rows: Vec<NameRow> =
        diesel::sql_query("SELECT indexname AS name FROM pg_indexes WHERE schemaname = 'public'")
            .load(&mut data::db())
            .await
            .unwrap();
    let indexes: BTreeSet<String> = index_rows.into_iter().map(|r| r.name).collect();

    for dropped in [
        "events_id_sn_udx",
        "event_datas_udx",
        "event_points_udx",
        "media_url_previews_index",
    ] {
        assert!(
            !indexes.contains(dropped),
            "redundant index/constraint {dropped} must be dropped: {indexes:?}"
        );
    }

    let constraint_rows: Vec<NameRow> = diesel::sql_query(
        "SELECT c.conname AS name
         FROM pg_constraint c
         JOIN pg_namespace n ON n.oid = c.connamespace
         WHERE n.nspname = 'public'
           AND c.conname IN ('events_id_sn_udx', 'event_datas_udx', 'event_points_udx')",
    )
    .load(&mut data::db())
    .await
    .unwrap();
    assert!(
        constraint_rows.is_empty(),
        "redundant unique constraints must be dropped"
    );

    for expected in [
        "events_pkey",
        "event_datas_pkey",
        "event_points_pkey",
        "media_url_previews_ukey",
        "event_points_event_sn_idx",
        "events_sn_idx",
        "event_datas_event_sn_idx",
        "room_users_user_room_id_desc_idx",
        "room_users_room_user_id_desc_idx",
        "outgoing_requests_pending_server_id_idx",
        "outgoing_requests_pending_appservice_id_idx",
        "outgoing_requests_pending_pusher_idx",
    ] {
        assert!(
            indexes.contains(expected),
            "expected index {expected} missing from pg_indexes: {indexes:?}"
        );
    }

    // Verify reversible down.sql -> up.sql round-trip cleanly restores and re-applies DDL.
    let down_sql = include_str!(
        "../../../../data/migrations/2026-12-06-000004_drop_redundant_udx_and_add_composite_indexes/down.sql"
    );
    let up_sql = include_str!(
        "../../../../data/migrations/2026-12-06-000004_drop_redundant_udx_and_add_composite_indexes/up.sql"
    );
    data::checkout()
        .await
        .unwrap()
        .batch_execute(down_sql)
        .await
        .unwrap();
    let reverted_rows: Vec<NameRow> =
        diesel::sql_query("SELECT indexname AS name FROM pg_indexes WHERE schemaname = 'public'")
            .load(&mut data::db())
            .await
            .unwrap();
    let reverted_indexes: BTreeSet<String> = reverted_rows.into_iter().map(|r| r.name).collect();
    for restored in [
        "events_id_sn_udx",
        "event_datas_udx",
        "event_points_udx",
        "media_url_previews_index",
    ] {
        assert!(
            reverted_indexes.contains(restored),
            "down.sql must restore {restored}"
        );
    }
    data::checkout()
        .await
        .unwrap()
        .batch_execute(up_sql)
        .await
        .unwrap();

    // Verify media_url_previews ON CONFLICT (url) upsert works cleanly without
    // media_url_previews_index (including large descriptions that previously hit btree row limits).
    let long_description = "x".repeat(12_000);
    let preview_url = "https://pr9.example/article";
    data::media::set_url_preview(&data::media::NewDbUrlPreview {
        url: preview_url.to_owned(),
        og_title: Some("Initial Title".to_owned()),
        og_type: Some("website".to_owned()),
        og_url: Some(preview_url.to_owned()),
        og_description: Some(long_description.clone()),
        og_image: None,
        image_size: None,
        og_image_width: None,
        og_image_height: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::media::set_url_preview(&data::media::NewDbUrlPreview {
        url: preview_url.to_owned(),
        og_title: Some("Updated Title".to_owned()),
        og_type: Some("article".to_owned()),
        og_url: Some(preview_url.to_owned()),
        og_description: Some(long_description.clone()),
        og_image: None,
        image_size: None,
        og_image_width: None,
        og_image_height: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    let stored_preview = data::media::get_url_preview(preview_url).await.unwrap();
    assert_eq!(stored_preview.og_title.as_deref(), Some("Updated Title"));
    assert_eq!(
        stored_preview.og_description.as_deref(),
        Some(long_description.as_str())
    );

    // 2. Seed users and a room with 220+ custom state events.
    let alice = UserId::parse("@alice:pr9.example").unwrap();
    let bob = UserId::parse("@bob:pr9.example").unwrap();
    for (localpart, user_id) in [("alice", &alice), ("bob", &bob)] {
        data::user::create_user(&data::user::NewDbUser {
            id: user_id.clone(),
            ty: None,
            is_admin: false,
            is_guest: false,
            is_local: true,
            localpart: localpart.to_owned(),
            server_name: user_id.server_name().to_owned(),
            appservice_id: None,
            created_at: UnixMillis::now(),
        })
        .await
        .unwrap();
        data::user::device::create_device(
            user_id,
            &OwnedDeviceId::from("D"),
            localpart,
            None,
            None,
        )
        .await
        .unwrap();
    }

    let service = Service::new(crate::routing::root());
    let create_res = ok_json(
        send(
            TestClient::post("http://localhost/_matrix/client/v3/createRoom")
                .add_header("Authorization", "Bearer alice", true)
                .json(&json!({
                    "room_version": "11",
                    "preset": "public_chat",
                    "name": "PR9 Auth & State Batch Room"
                })),
            &service,
        )
        .await,
    )
    .await;
    let room_id: OwnedRoomId = RoomId::parse(create_res["room_id"].as_str().unwrap()).unwrap();

    ok_json(
        send(
            TestClient::post(format!("http://localhost/_matrix/client/v3/join/{room_id}"))
                .add_header("Authorization", "Bearer bob", true)
                .json(&json!({})),
            &service,
        )
        .await,
    )
    .await;

    for idx in 0..220 {
        timeline::build_and_append_pdu(
            PduBuilder {
                event_type: "org.example.custom".into(),
                content: serde_json::value::to_raw_value(&json!({ "idx": idx })).unwrap(),
                state_key: Some(format!("k{idx}")),
                ..Default::default()
            },
            &alice,
            &room_id,
            &RoomVersionId::V11,
            &room::lock_state(&room_id).await,
        )
        .await
        .unwrap();
    }

    let current_frame_id = super::get_room_frame_id(&room_id, None).await.unwrap();
    let full_state = super::load_frame_info(current_frame_id)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .full_state;
    assert!(
        full_state.len() >= 225,
        "expected >= 225 compressed state entries, got {}",
        full_state.len()
    );

    // 3. Prove get_auth_events executes <= 10 SQL queries (both cold and warm frame cache) and
    //    never mutates room_state_fields on nonexistent auth state keys.
    let auth_rules = room::get_version_rules(&RoomVersionId::V11)
        .unwrap()
        .authorization;
    let msg_content =
        serde_json::value::to_raw_value(&json!({ "msgtype": "m.text", "body": "hello" })).unwrap();
    let invite_content =
        serde_json::value::to_raw_value(&json!({ "membership": "invite" })).unwrap();

    let fields_before: i64 = room_state_fields::table
        .count()
        .get_result(&mut data::db())
        .await
        .unwrap();

    // Clear frame cache first to measure worst-case cold-cache query count.
    STATE_INFO_CACHE.lock().unwrap().clear();

    let spy = SqlSpy::install().await;
    let msg_auth = super::get_auth_events(
        &room_id,
        &TimelineEventType::RoomMessage,
        &alice,
        None,
        &msg_content,
        &auth_rules,
    )
    .await
    .unwrap();
    let cold_queries = app_queries(&spy);
    assert!(
        cold_queries.len() <= 10,
        "cold-cache get_auth_events on 225-state room must execute <= 10 SQL queries, got {}: {cold_queries:#?}",
        cold_queries.len()
    );
    assert!(
        cold_queries
            .iter()
            .all(|q| !q.contains("INSERT INTO \"room_state_fields\"")),
        "get_auth_events must not insert into room_state_fields: {cold_queries:#?}"
    );
    assert!(msg_auth.contains_key(&(StateEventType::RoomCreate, String::new())));
    assert!(msg_auth.contains_key(&(StateEventType::RoomPowerLevels, String::new())));
    assert!(msg_auth.contains_key(&(StateEventType::RoomMember, alice.to_string())));
    assert_eq!(msg_auth.len(), 3);

    // Measure warm-cache invite auth lookup targeting a brand-new user absent from
    // room_state_fields.
    spy.reset();
    let unseen_invitee = "@never-seen-invitee:remote.example";
    let invite_auth = super::get_auth_events(
        &room_id,
        &TimelineEventType::RoomMember,
        &alice,
        Some(unseen_invitee),
        &invite_content,
        &auth_rules,
    )
    .await
    .unwrap();
    let invite_queries = app_queries(&spy);
    assert!(
        invite_queries.len() <= 10,
        "get_auth_events for unseen invitee on 225-state room must execute <= 10 SQL queries, got {}: {invite_queries:#?}",
        invite_queries.len()
    );
    assert!(
        invite_queries
            .iter()
            .all(|q| !q.contains("INSERT INTO \"room_state_fields\"")),
        "get_auth_events must remain read-only for missing state_key: {invite_queries:#?}"
    );
    assert!(invite_auth.contains_key(&(StateEventType::RoomCreate, String::new())));
    assert!(invite_auth.contains_key(&(StateEventType::RoomPowerLevels, String::new())));
    assert!(invite_auth.contains_key(&(StateEventType::RoomJoinRules, String::new())));
    assert!(invite_auth.contains_key(&(StateEventType::RoomMember, alice.to_string())));
    assert!(
        !invite_auth.contains_key(&(StateEventType::RoomMember, unseen_invitee.to_owned())),
        "unseen invitee cannot be in auth state"
    );

    spy.assert_coverage().await;
    spy.uninstall().await;

    let fields_after: i64 = room_state_fields::table
        .count()
        .get_result(&mut data::db())
        .await
        .unwrap();
    assert_eq!(
        fields_after, fields_before,
        "get_auth_events must not insert rows into room_state_fields for nonexistent auth keys"
    );

    // 4. Prove save_state on a 225+ state room executes <= 2 UPDATE event_points queries and binds
    //    NULL frame_ids without overwriting established historical frame_ids.
    let retained_sn = full_state.iter().next().unwrap().event_sn();
    let retained_frame_before: Option<i64> = event_points::table
        .filter(event_points::event_sn.eq(retained_sn))
        .select(event_points::frame_id)
        .first(&mut data::db())
        .await
        .unwrap();
    assert!(
        retained_frame_before.is_some(),
        "existing state event should already have an established frame_id"
    );

    let outlier_event_id: OwnedEventId = "$pr9-imported-outlier".try_into().unwrap();
    let (outlier_sn, outlier_guard) = crate::event::ensure_event_sn(&room_id, &outlier_event_id)
        .await
        .unwrap();
    drop(outlier_guard);
    let outlier_field_id =
        super::ensure_field_id(&"org.example.custom".into(), "imported_outlier_key")
            .await
            .unwrap();

    let mut next_state = (*full_state).clone();
    next_state.insert(CompressedEvent::new(outlier_field_id, outlier_sn));
    assert!(next_state.len() >= 226);

    let spy = SqlSpy::install().await;
    let delta = super::save_state(&room_id, Arc::new(next_state))
        .await
        .unwrap();
    let save_queries = app_queries(&spy);
    spy.assert_coverage().await;
    spy.uninstall().await;

    let event_point_updates = save_queries
        .iter()
        .filter(|q| q.starts_with("UPDATE \"event_points\""))
        .count();
    assert!(
        (1..=2).contains(&event_point_updates),
        "save_state on 226-state room must batch event_points frame_id updates into <= 2 statements, got {event_point_updates}: {save_queries:#?}"
    );

    let outlier_frame_after: Option<i64> = event_points::table
        .find(&outlier_event_id)
        .select(event_points::frame_id)
        .first(&mut data::db())
        .await
        .unwrap();
    assert_eq!(
        outlier_frame_after,
        Some(delta.frame_id),
        "newly imported state event with NULL frame_id must receive new_frame_id"
    );

    let retained_frame_after: Option<i64> = event_points::table
        .filter(event_points::event_sn.eq(retained_sn))
        .select(event_points::frame_id)
        .first(&mut data::db())
        .await
        .unwrap();
    assert_eq!(
        retained_frame_after, retained_frame_before,
        "retained state event must preserve its original historical frame_id"
    );
}
