//! Isolated PostgreSQL coverage for account transitions and delayed-event dispatch.
use diesel::sql_types::{BigInt, Text};
use horme::RunQueryDsl;
use serde_json::json;

use super::*;
use crate::data::{self, user};
use crate::test_database::delayed_events::{run, setup};
use crate::test_database::sql_spy::SqlSpy;

async fn enqueue(user: &UserId, room: &RoomId, txn: &str, state: bool) -> AppResult<String> {
    let (ty, key, content) = if state {
        (
            TimelineEventType::RoomTopic,
            Some(String::new()),
            json!({"topic": txn}),
        )
    } else {
        (
            TimelineEventType::RoomMessage,
            None,
            json!({"msgtype":"m.text", "body":txn}),
        )
    };
    schedule(
        user,
        None,
        false,
        room,
        &ty,
        txn.into(),
        None,
        None,
        Duration::from_millis(1),
        key,
        content,
    )
    .await
}

async fn assert_cancelled(user: &UserId, id: &str) {
    let row = delayed_event::get_by_delay_id(user, id)
        .await
        .unwrap()
        .unwrap();
    assert!(row.finalized_at.is_some());
    assert!(row.event_id.is_none() && row.error.is_none());
    assert!(delayed_event::get_output(id).await.unwrap().is_none());
    assert!(matches!(send_now(user, id).await, Err(AppError::Matrix(e))
        if e.status_code == Some(StatusCode::CONFLICT)));
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn deactivation_cancels_message_and_state() {
    run(|| async {
        let (_, owner, room) = setup().await;
        let message = enqueue(&owner, &room, "message", false).await.unwrap();
        let state = enqueue(&owner, &room, "state", true).await.unwrap();
        user::deactivate(&owner).await.unwrap();
        assert_cancelled(&owner, &message).await;
        assert_cancelled(&owner, &state).await;
        user::reactivate(&owner).await.unwrap();
        assert!(!process_one_due_event().await.unwrap());
        for id in [message, state] {
            assert_cancelled(&owner, &id).await;
        }
        // An account deactivated before this change can still have a pending row.
        let legacy = enqueue(&owner, &room, "legacy", false).await.unwrap();
        diesel::sql_query("UPDATE users SET deactivated_at = 1 WHERE id = $1")
            .bind::<Text, _>(owner.as_str())
            .execute(&mut data::connect())
            .await
            .unwrap();
        user::reactivate(&owner).await.unwrap();
        assert_cancelled(&owner, &legacy).await;

        let new = enqueue(&owner, &room, "new", false).await.unwrap();
        user::reactivate(&owner).await.unwrap();
        send_now(&owner, &new).await.unwrap();
        assert!(delayed_event::get_output(&new).await.unwrap().is_some());
    });
}

// Wait for the actual PostgreSQL advisory-lock queue before releasing its holder.
// This exercises both commit orders without relying on task scheduling or sleeps.
async fn wait_for_waiters(conn: &mut AsyncPgConnection, count: i64) {
    #[derive(diesel::QueryableByName)]
    struct Waiters {
        #[diesel(sql_type = BigInt)]
        count: i64,
    }
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let waiting: Waiters = diesel::sql_query(
                "SELECT count(*) AS count FROM pg_locks h JOIN pg_locks w
                 USING (locktype, database, classid, objid, objsubid)
                 WHERE h.pid = pg_backend_pid() AND h.locktype = 'advisory'
                 AND h.granted AND NOT w.granted",
            )
            .get_result(&mut *conn)
            .await
            .unwrap();
            if waiting.count == count {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("requests should reach the scheduling lock");
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn scheduling_races_deactivation() {
    run(|| async {
        let (_, owner, room) = setup().await;
        for schedule_first in [true, false] {
            let txn = if schedule_first { "before" } else { "after" };
            let start_schedule = || {
                let owner = owner.clone();
                let room = room.clone();
                tokio::spawn(async move { enqueue(&owner, &room, txn, false).await })
            };
            let start_deactivation = || {
                let owner = owner.clone();
                tokio::spawn(async move { user::mark_deactivated(&owner).await.unwrap() })
            };
            let (scheduled, deactivated) = data::coordination_connect()
                .transaction::<_, AppError, _>(async |conn| {
                    diesel::sql_query("SELECT pg_advisory_xact_lock(hashtext($1))")
                        .bind::<Text, _>(owner.as_str())
                        .execute(&mut *conn)
                        .await?;
                    let handles = if schedule_first {
                        let first = start_schedule();
                        wait_for_waiters(conn, 1).await;
                        (first, start_deactivation())
                    } else {
                        let first = start_deactivation();
                        wait_for_waiters(conn, 1).await;
                        (start_schedule(), first)
                    };
                    wait_for_waiters(conn, 2).await;
                    Ok(handles)
                })
                .await
                .unwrap();
            deactivated.await.unwrap();
            let result = scheduled.await.unwrap();
            user::reactivate(&owner).await.unwrap();
            if schedule_first {
                assert_cancelled(&owner, &result.unwrap()).await;
            } else {
                assert!(
                    matches!(result, Err(AppError::Data(data::DataError::Matrix(e)))
                    if e.kind == ErrorKind::UserDeactivated)
                );
                assert!(
                    delayed_event::get_by_txn_id(&owner, None, txn.into())
                        .await
                        .unwrap()
                        .is_none()
                );
            }
        }
    });
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn interrupted_dispatch_preserves_delivery() {
    run(|| async {
        let (_, owner, room) = setup().await;
        let sent = enqueue(&owner, &room, "dispatch", false).await.unwrap();
        let pending = enqueue(&owner, &room, "pending", false).await.unwrap();
        let spy = SqlSpy::install().await;
        let (appended, wait_for_append) = tokio::sync::oneshot::channel();
        let (release, hold_row) = tokio::sync::oneshot::channel();
        let sender = tokio::spawn(async move {
            data::coordination_connect()
                .transaction::<(), AppError, _>(async move |conn| {
                    let row = delayed_event::lock_next_due(conn, i64::MAX).await?.unwrap();
                    let id = send_delayed_pdu(conn, &row).await?;
                    appended.send((row.delay_id, id)).unwrap();
                    hold_row.await.unwrap();
                    Err(diesel::result::Error::RollbackTransaction.into())
                })
                .await
        });
        let (delay_id, event_id) = wait_for_append.await.unwrap();
        assert_eq!(delay_id, sent);
        spy.reset();
        let deactivating = {
            let owner = owner.clone();
            tokio::spawn(async move { user::mark_deactivated(&owner).await.unwrap() })
        };
        tokio::time::timeout(Duration::from_secs(4), async {
            while !spy.snapshot().iter().any(|q| q.contains("SKIP LOCKED")) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("deactivation should encounter the in-flight row");
        assert!(!deactivating.is_finished());
        release.send(()).unwrap();
        assert!(matches!(
            sender.await.unwrap(),
            Err(AppError::Diesel(diesel::result::Error::RollbackTransaction))
        ));
        deactivating.await.unwrap();
        spy.uninstall().await;

        let row = delayed_event::get_by_delay_id(&owner, &sent)
            .await
            .unwrap()
            .unwrap();
        assert!(row.finalized_at.is_some() && row.error.is_none());
        assert_eq!(row.event_id.as_ref(), Some(&event_id));
        assert_eq!(
            delayed_event::get_output(&sent).await.unwrap(),
            Some(event_id.clone())
        );
        let pdu = timeline::get_pdu(&event_id).await.unwrap();
        assert_eq!(pdu.room_id, room);
        assert_eq!(
            delayed_event::pending_deliveries(None).await.unwrap(),
            [(event_id.clone(), room)]
        );
        user::reactivate(&owner).await.unwrap();
        assert_cancelled(&owner, &pending).await;
        send_now(&owner, &sent).await.unwrap();
        retry_pending_deliveries().await.unwrap();
        assert!(
            delayed_event::pending_deliveries(None)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            delayed_event::get_output(&sent).await.unwrap(),
            Some(event_id)
        );
    });
}
