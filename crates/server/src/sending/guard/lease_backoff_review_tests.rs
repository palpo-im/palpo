//! PostgreSQL integration coverage for active-active destination leases,
//! heartbeat renewals, fenced acknowledgements, and cross-instance monotonic
//! exponential backoff.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use diesel::prelude::*;
use horme::RunQueryDsl;
use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use super::*;
use crate::core::{EventId, OwnedDeviceId, OwnedEventId, ServerName, UnixMillis, UserId};
use crate::data::schema::{outgoing_destination_leases, outgoing_requests};

const LOCAL_SERVER: &str = "lease-review.example";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MockHttpMode {
    HoldUntilReleasedOk,
    ImmediateOk,
    ServiceUnavailable,
}

struct MockAppserviceServer {
    url: String,
    mode: Arc<Mutex<MockHttpMode>>,
    entered_hold: Arc<Notify>,
    release_hold: Arc<Notify>,
    request_count: Arc<AtomicUsize>,
    payloads: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl MockAppserviceServer {
    async fn start(initial_mode: MockHttpMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mode = Arc::new(Mutex::new(initial_mode));
        let entered_hold = Arc::new(Notify::new());
        let release_hold = Arc::new(Notify::new());
        let request_count = Arc::new(AtomicUsize::new(0));
        let payloads = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let task = {
            let mode = mode.clone();
            let entered_hold = entered_hold.clone();
            let release_hold = release_hold.clone();
            let request_count = request_count.clone();
            let payloads = payloads.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        res = listener.accept() => res,
                        _ = async {
                            while !stop.load(Ordering::Acquire) {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        } => break,
                    };
                    let Ok((mut socket, _)) = accepted else {
                        break;
                    };
                    let mut bytes = Vec::new();
                    let mut buf = [0_u8; 4096];
                    let mut aborted_early = false;
                    let (head_end, content_len) = loop {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            aborted_early = true;
                            break (0, 0);
                        }
                        bytes.extend_from_slice(&buf[..n]);
                        if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&bytes[..pos]);
                            let len = head
                                .lines()
                                .find_map(|line| {
                                    line.split_once(':')
                                        .filter(|(k, _)| {
                                            k.trim().eq_ignore_ascii_case("content-length")
                                        })
                                        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            break (pos + 4, len);
                        }
                    };
                    if aborted_early {
                        continue;
                    }
                    while bytes.len() < head_end + content_len {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        bytes.extend_from_slice(&buf[..n]);
                    }
                    if let Ok(body_json) =
                        serde_json::from_slice::<Value>(&bytes[head_end..head_end + content_len])
                    {
                        payloads.lock().unwrap().push(body_json);
                    }
                    request_count.fetch_add(1, Ordering::SeqCst);

                    let current_mode = *mode.lock().unwrap();
                    match current_mode {
                        MockHttpMode::HoldUntilReleasedOk => {
                            entered_hold.notify_waiters();
                            release_hold.notified().await;
                            let _ = socket
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                                )
                                .await;
                        }
                        MockHttpMode::ImmediateOk => {
                            let _ = socket
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                                )
                                .await;
                        }
                        MockHttpMode::ServiceUnavailable => {
                            let _ = socket
                                .write_all(
                                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                                )
                                .await;
                        }
                    }
                }
            })
        };

        Self {
            url,
            mode,
            entered_hold,
            release_hold,
            request_count,
            payloads,
            stop,
            task,
        }
    }

    fn set_mode(&self, next: MockHttpMode) {
        *self.mode.lock().unwrap() = next;
    }

    fn requests(&self) -> usize {
        self.request_count.load(Ordering::SeqCst)
    }

    async fn shutdown(self) {
        self.stop.store(true, Ordering::Release);
        self.release_hold.notify_waiters();
        self.task.abort();
        let _ = self.task.await;
    }
}

async fn seed_two_stored_events() -> (OwnedEventId, OwnedEventId) {
    let owner = UserId::parse(format!("@lease-tester:{LOCAL_SERVER}")).unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: owner.clone(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: true,
        localpart: "lease-tester".into(),
        server_name: owner.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::user::ensure_profile_exists(&owner).await.unwrap();
    data::user::device::create_device(
        &owner,
        &OwnedDeviceId::from("LEASEDEV"),
        "lease-review-token",
        None,
        None,
    )
    .await
    .unwrap();
    crate::user::get_push_rules(&owner).await.unwrap();

    let service = Service::new(crate::routing::root());
    let router = service.router();
    let created: Value = tokio::spawn({
        let router = router.clone();
        async move {
            let mut res = TestClient::post("http://localhost/_matrix/client/v3/createRoom")
                .add_header("authorization", "Bearer lease-review-token", true)
                .json(&json!({"room_version": "11", "preset": "private_chat"}))
                .send(router)
                .await;
            assert_eq!(res.status_code, Some(StatusCode::OK));
            res.take_json().await.unwrap()
        }
    })
    .await
    .unwrap();
    let room_id = created["room_id"].as_str().unwrap().to_owned();
    let send_url = format!(
        "http://localhost/_matrix/client/v3/rooms/{room_id}/send/m.room.message/txn-lease-1"
    );

    let sent: Value = tokio::spawn(async move {
        let mut res = TestClient::put(send_url)
            .add_header("authorization", "Bearer lease-review-token", true)
            .json(&json!({"msgtype": "m.text", "body": "active-active lease test"}))
            .send(router)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        res.take_json().await.unwrap()
    })
    .await
    .unwrap();

    #[derive(QueryableByName)]
    struct EventRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        id: String,
    }

    let create_ev = diesel::sql_query(
        "SELECT id FROM events WHERE room_id = $1 AND ty = 'm.room.create' LIMIT 1",
    )
    .bind::<diesel::sql_types::Text, _>(&room_id)
    .get_result::<EventRow>(&mut crate::data::db())
    .await
    .unwrap();

    (
        EventId::parse(&create_ev.id).unwrap(),
        EventId::parse(sent["event_id"].as_str().unwrap()).unwrap(),
    )
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_active_active_destination_leases_and_monotonic_backoff() {
    std::thread::Builder::new()
        .name("lease-backoff-review".into())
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
    crate::test_database::init();
    crate::config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": LOCAL_SERVER,
                "db": { "url": "unused" },
                "ip_range_denylist": [],
                "federation": { "enable": false },
                "presence": {
                    "allow_local": false,
                    "allow_incoming": false,
                    "allow_outgoing": false
                }
            }))
            .unwrap(),
        )
        .expect("run alone in an empty dedicated test process");

    let (event_1, event_2) = seed_two_stored_events().await;
    // Clear any incidental outgoing rows produced while creating the fixture room.
    diesel::delete(outgoing_requests::table)
        .execute(&mut crate::data::db())
        .await
        .unwrap();
    diesel::delete(outgoing_destination_leases::table)
        .execute(&mut crate::data::db())
        .await
        .unwrap();

    let server = MockAppserviceServer::start(MockHttpMode::HoldUntilReleasedOk).await;
    crate::appservice::register_appservice(
        serde_json::from_value(json!({
            "id": "lease-peer",
            "url": server.url,
            "as_token": "lease-as-token",
            "hs_token": "lease-hs-token",
            "sender_localpart": "leasebot",
            "namespaces": {}
        }))
        .unwrap(),
    )
    .await
    .unwrap();

    let as_kind = OutgoingKind::Appservice("lease-peer".to_owned());
    // Heartbeats run every TTL / 3. Leave room for scheduling and database
    // delays on CI while the assertions below span several round trips.
    let short_ttl = Duration::from_secs(1);

    // =========================================================================
    // 1. Concurrent workers never execute duplicate in-flight HTTP sends, heartbeat keeps long HTTP
    //    transactions leased past 1x TTL, and new rows enqueued mid-flight remain intact for the
    //    next batch.
    // =========================================================================
    let row_1 = super::super::queue_request(&as_kind, &SendingEventType::Pdu(event_1.clone()))
        .await
        .unwrap();

    let entered_fut = server.entered_hold.notified();
    let worker_a_kind = as_kind.clone();
    let worker_a = tokio::spawn(async move {
        destination_transaction_with_lease_options(&worker_a_kind, "instance-a", short_ttl, 0).await
    });

    tokio::time::timeout(Duration::from_secs(5), entered_fut)
        .await
        .expect("instance-a must enter HTTP delivery");
    assert_eq!(server.requests(), 1);

    let lease_before_heartbeat = data::sending::get_destination_lease(as_kind.as_destination())
        .await
        .unwrap()
        .expect("lease row must exist while instance-a is in flight");
    assert_eq!(lease_before_heartbeat.owner_id, "instance-a");

    // Enqueue a second event mid-flight while instance-a is still sending HTTP.
    let row_2 = super::super::queue_request(&as_kind, &SendingEventType::Pdu(event_2.clone()))
        .await
        .unwrap();

    // Hold instance-a open for 1.5x `short_ttl` so the background heartbeat
    // must renew `lease_until`, and prove instance-b still sees the active lease.
    tokio::time::sleep(short_ttl + short_ttl / 2).await;
    let lease_after_heartbeat = data::sending::get_destination_lease(as_kind.as_destination())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lease_after_heartbeat.owner_id, "instance-a");
    assert_eq!(
        lease_after_heartbeat.lease_token,
        lease_before_heartbeat.lease_token
    );
    assert!(
        lease_after_heartbeat.lease_until > lease_before_heartbeat.lease_until,
        "heartbeat task must advance lease_until during long legitimate HTTP sends"
    );

    let worker_b_attempt =
        destination_transaction_with_lease_options(&as_kind, "instance-b", short_ttl, 0)
            .await
            .expect("contended lease must defer cleanly without error");
    assert!(
        matches!(worker_b_attempt, DestinationOutcome::Deferred(_)),
        "instance-b must defer when instance-a holds an active lease, got {worker_b_attempt:?}"
    );
    assert_eq!(
        server.requests(),
        1,
        "instance-b must never execute a duplicate concurrent HTTP send"
    );

    // Mid-flight row_2 must remain unclaimed (`created`) while row_1 is `pending`.
    let midflight_rows: Vec<data::sending::DbOutgoingRequest> = outgoing_requests::table
        .order_by(outgoing_requests::id.asc())
        .load(&mut crate::data::db())
        .await
        .unwrap();
    assert_eq!(midflight_rows.len(), 2);
    assert!(
        super::super::queued_kinds_with_leases(true)
            .await
            .unwrap()
            .contains(&as_kind)
    );
    assert!(
        !super::super::queued_kinds()
            .await
            .unwrap()
            .contains(&as_kind)
    );
    assert_eq!(
        (midflight_rows[0].id, midflight_rows[0].state.as_str()),
        (row_1, "pending")
    );
    assert_eq!(
        (midflight_rows[1].id, midflight_rows[1].state.as_str()),
        (row_2, "created")
    );

    // Complete instance-a's HTTP exchange.
    server.release_hold.notify_waiters();
    let outcome_a = worker_a
        .await
        .unwrap()
        .expect("instance-a delivery must succeed");
    assert_eq!(outcome_a, DestinationOutcome::Sent);

    // row_1 was acknowledged and deleted; row_2 remains intact in `created` for the next batch!
    let remaining_rows: Vec<data::sending::DbOutgoingRequest> = outgoing_requests::table
        .order_by(outgoing_requests::id.asc())
        .load(&mut crate::data::db())
        .await
        .unwrap();
    assert_eq!(remaining_rows.len(), 1);
    assert_eq!(remaining_rows[0].id, row_2);
    assert_eq!(remaining_rows[0].state, "created");

    let released_lease = data::sending::get_destination_lease(as_kind.as_destination())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(released_lease.lease_until, 0);
    assert_eq!(released_lease.retry_count, 0);
    assert_eq!(released_lease.last_failed_at, None);

    // Instance-b can now immediately acquire the released lease and deliver row_2.
    server.set_mode(MockHttpMode::ImmediateOk);
    let outcome_b_next =
        destination_transaction_with_lease_options(&as_kind, "instance-b", short_ttl, 0)
            .await
            .expect("instance-b must deliver remaining mid-flight row after lease release");
    assert_eq!(outcome_b_next, DestinationOutcome::Sent);
    assert_eq!(server.requests(), 2);
    assert_eq!(
        outgoing_requests::table
            .count()
            .get_result::<i64>(&mut crate::data::db())
            .await
            .unwrap(),
        0
    );
    {
        let payloads = server.payloads.lock().unwrap();
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["events"][0]["event_id"], event_1.as_str());
        assert_eq!(payloads[1]["events"][0]["event_id"], event_2.as_str());
    }

    // =========================================================================
    // 2. Crash / drop without releasing lease: heartbeat stops on drop, stale/preempted lease_token
    //    cannot ACK, and once `lease_until` expires instance-b reclaims the `pending` row and
    //    delivers it cleanly.
    // =========================================================================
    server.set_mode(MockHttpMode::HoldUntilReleasedOk);
    let crash_row = super::super::queue_request(&as_kind, &SendingEventType::Pdu(event_1.clone()))
        .await
        .unwrap();

    let entered_crash = server.entered_hold.notified();
    let crash_kind = as_kind.clone();
    let crashing_worker = tokio::spawn(async move {
        destination_transaction_with_lease_options(&crash_kind, "crashed-instance-a", short_ttl, 0)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered_crash)
        .await
        .expect("crashing worker must claim row and enter HTTP");
    assert_eq!(server.requests(), 3);

    let crashed_lease_row = data::sending::get_destination_lease(as_kind.as_destination())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(crashed_lease_row.owner_id, "crashed-instance-a");
    let stale_lease = data::sending::DestinationLease {
        destination_key: crashed_lease_row.destination_key.clone(),
        owner_id: crashed_lease_row.owner_id.clone(),
        lease_token: crashed_lease_row.lease_token.clone(),
        lease_until: crashed_lease_row.lease_until,
        retry_count: crashed_lease_row.retry_count as u32,
    };

    // Simulate abrupt worker crash / SIGKILL by aborting the task mid-flight
    // (dropping LeaseHeartbeatGuard without releasing the DB lease).
    crashing_worker.abort();
    let _ = crashing_worker.await;
    server.release_hold.notify_waiters();

    // Immediately after crash (before `short_ttl` expires), the row is `pending`
    // and the lease is still active, so instance-b defers cleanly.
    assert_eq!(
        super::super::active_requests_for(&as_kind)
            .await
            .unwrap()
            .len(),
        1
    );
    let early_reclaim =
        destination_transaction_with_lease_options(&as_kind, "instance-b", short_ttl, 0)
            .await
            .unwrap();
    assert!(
        matches!(early_reclaim, DestinationOutcome::Deferred(_)),
        "instance-b must wait for crashed lease TTL to expire"
    );

    // Wait past expiry without allowing a running heartbeat to go unnoticed.
    tokio::time::sleep(short_ttl + short_ttl / 4).await;

    // A stale/expired worker attempting to acknowledge with the old `lease_token`
    // must be fenced out (`AckOutcome::LeaseLost`) without deleting `crash_row`!
    let fenced_ack =
        acknowledge_destination_with_lease(&as_kind, &stale_lease, None, &[crash_row], &[])
            .await
            .unwrap();
    assert_eq!(
        fenced_ack,
        AckOutcome::LeaseLost,
        "expired/preempted lease token must never acknowledge or delete pending rows"
    );
    assert_eq!(
        super::super::active_requests_for(&as_kind)
            .await
            .unwrap()
            .len(),
        1,
        "fenced stale ACK must leave pending rows untouched"
    );

    // Now instance-b reclaims the expired lease and delivers the preserved `pending` row.
    server.set_mode(MockHttpMode::ImmediateOk);
    let recovered =
        destination_transaction_with_lease_options(&as_kind, "instance-b", short_ttl, 0)
            .await
            .expect("instance-b must reclaim expired lease and deliver pending rows");
    assert_eq!(recovered, DestinationOutcome::Sent);
    assert_eq!(server.requests(), 4);
    assert!(
        super::super::active_requests_for(&as_kind)
            .await
            .unwrap()
            .is_empty()
    );
    let post_recovery_lease = data::sending::get_destination_lease(as_kind.as_destination())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(post_recovery_lease.owner_id, "instance-b");
    assert_eq!(post_recovery_lease.lease_until, 0);

    // =========================================================================
    // 3. Cross-instance monotonic exponential backoff (`3 -> 4`, never `3 -> 1`), `queued_kinds()`
    //    + sibling instance (`tries = 0`) backoff enforcement, and immediate
    //    `reset_destination_retry` clearing.
    // =========================================================================
    server.set_mode(MockHttpMode::ServiceUnavailable);
    let retry_as_row =
        super::super::queue_request(&as_kind, &SendingEventType::Pdu(event_2.clone()))
            .await
            .unwrap();

    // Instance-a fails once (HTTP 503), claiming `retry_as_row` into `pending`
    // and persisting `retry_count = 1, last_failed_at = now`.
    let (_, first_tries) =
        destination_transaction_with_lease_options(&as_kind, "instance-a", DEFAULT_LEASE_TTL, 0)
            .await
            .expect_err("HTTP 503 must fail delivery");
    assert_eq!(first_tries, 1);
    assert_eq!(server.requests(), 5);

    // Also create a federation (`Normal`) destination that fails delivery so we
    // exercise `data::sending::reset_destination_retry(&ServerName)` directly.
    let remote_server: &ServerName = "backoff-peer.example".try_into().unwrap();
    let normal_kind = OutgoingKind::Normal(remote_server.to_owned());
    let _retry_normal_row = super::super::queue_request(
        &normal_kind,
        &SendingEventType::Edu(br#"{"edu_type":"m.direct_to_device","content":{}}"#.to_vec()),
    )
    .await
    .unwrap();
    let (_, normal_first_tries) = destination_transaction_with_lease_options(
        &normal_kind,
        "instance-a",
        DEFAULT_LEASE_TTL,
        0,
    )
    .await
    .expect_err("disabled federation must fail normal destination delivery");
    assert_eq!(normal_first_tries, 1);

    // Advance persisted state on both destinations to `retry_count = 3, last_failed_at = now`
    // (270s quadratic backoff window) and also enqueue a fresh `created` row to verify
    // newly enqueued traffic cannot bypass an active destination backoff window.
    for kind in [&as_kind, &normal_kind] {
        diesel::sql_query(
            "UPDATE outgoing_destination_leases \
             SET retry_count = 3, \
                 last_failed_at = (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint \
             WHERE destination_key = $1",
        )
        .bind::<diesel::sql_types::Text, _>(kind.destination_key())
        .execute(&mut crate::data::db())
        .await
        .unwrap();

        diesel::sql_query(
            "UPDATE outgoing_requests \
             SET retry_count = 3, \
                 last_failed_at = (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint \
             WHERE kind = $1 AND state = 'pending'",
        )
        .bind::<diesel::sql_types::Text, _>(kind.name())
        .execute(&mut crate::data::db())
        .await
        .unwrap();
    }
    let _extra_created_row =
        super::super::queue_request(&as_kind, &SendingEventType::Pdu(event_1.clone()))
            .await
            .unwrap();

    // `queued_kinds()` must filter out both backed-off destinations.
    let sweep_during_backoff = super::super::queued_kinds().await.unwrap();
    assert!(
        !sweep_during_backoff.contains(&as_kind),
        "queued_kinds() must skip appservice destination during active backoff"
    );
    assert!(
        !sweep_during_backoff.contains(&normal_kind),
        "queued_kinds() must skip normal destination during active backoff"
    );

    // Sibling instance-b with fresh empty in-memory `statuses` (`prior_tries = 0`)
    // must respect the persisted backoff window and NOT send early!
    let requests_before_sibling = server.requests();
    for kind in [&as_kind, &normal_kind] {
        let early_sibling = destination_transaction_with_lease_options(
            kind,
            "sibling-instance-b",
            DEFAULT_LEASE_TTL,
            0,
        )
        .await
        .expect("backed-off destination must defer cleanly on sibling instance");
        match early_sibling {
            DestinationOutcome::Deferred(wait) => {
                assert!(
                    wait > Duration::from_secs(200),
                    "expected ~270s remaining backoff for retry_count=3, got {wait:?}"
                );
            }
            other => panic!("sibling instance must defer during backoff, got {other:?}"),
        }
    }
    assert_eq!(
        server.requests(),
        requests_before_sibling,
        "sibling instance with tries=0 must send zero HTTP requests during persisted backoff"
    );

    // Expire the 270s (`retry_backoff(3)`) window in PostgreSQL, then let sibling
    // instance-b (`prior_tries = 0`!) retry and fail again: `retry_count` must
    // increment monotonically `3 -> 4` (never resetting to `1`!).
    diesel::sql_query(
        "UPDATE outgoing_destination_leases SET last_failed_at = last_failed_at - 275000",
    )
    .execute(&mut crate::data::db())
    .await
    .unwrap();
    diesel::sql_query(
        "UPDATE outgoing_requests SET last_failed_at = last_failed_at - 275000 WHERE last_failed_at IS NOT NULL",
    )
    .execute(&mut crate::data::db())
    .await
    .unwrap();

    let sweep_after_expiry = super::super::queued_kinds().await.unwrap();
    assert!(sweep_after_expiry.contains(&as_kind));
    assert!(sweep_after_expiry.contains(&normal_kind));

    for kind in [&as_kind, &normal_kind] {
        let (_, monotonic_tries) = destination_transaction_with_lease_options(
            kind,
            "sibling-instance-b",
            DEFAULT_LEASE_TTL,
            0, // fresh sibling instance has in-memory tries = 0!
        )
        .await
        .expect_err("retry must fail so we observe monotonic retry_count persistence");
        assert_eq!(
            monotonic_tries, 4,
            "sibling instance with tries=0 must advance retry_count 3 -> 4, never 3 -> 1"
        );

        let lease_state = data::sending::get_destination_lease(kind.as_destination())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lease_state.retry_count, 4);
        assert!(lease_state.last_failed_at.is_some());
        assert_eq!(lease_state.lease_until, 0);
    }
    assert_eq!(
        server.requests(),
        requests_before_sibling + 1,
        "appservice HTTP retry must execute once after backoff expiry"
    );

    let pending_req: data::sending::DbOutgoingRequest = outgoing_requests::table
        .find(retry_as_row)
        .first(&mut crate::data::db())
        .await
        .unwrap();
    assert_eq!(pending_req.retry_count, 4);
    assert!(pending_req.last_failed_at.is_some());
    assert!(super::super::queued_kinds().await.unwrap().is_empty());

    // `reset_destination_retry` must clear persisted backoff immediately on both
    // `outgoing_destination_leases` and `outgoing_requests`!
    data::sending::reset_destination_retry(remote_server)
        .await
        .unwrap();
    let reset_normal_lease = data::sending::get_destination_lease(normal_kind.as_destination())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reset_normal_lease.retry_count, 0);
    assert_eq!(reset_normal_lease.last_failed_at, None);
    assert!(
        super::super::queued_kinds()
            .await
            .unwrap()
            .contains(&normal_kind),
        "reset_destination_retry must make the normal destination immediately eligible"
    );

    data::sending::reset_outgoing_destination_retry(as_kind.as_destination())
        .await
        .unwrap();
    let reset_as_lease = data::sending::get_destination_lease(as_kind.as_destination())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reset_as_lease.retry_count, 0);
    assert_eq!(reset_as_lease.last_failed_at, None);
    assert!(
        super::super::queued_kinds()
            .await
            .unwrap()
            .contains(&as_kind),
        "resetting appservice retry state must make it immediately eligible"
    );

    // Recover the appservice peer (`200 OK`) and verify immediate delivery drains
    // both the retried `pending` batch and the `created` row without waiting 480s.
    server.set_mode(MockHttpMode::ImmediateOk);
    for _ in 0..2 {
        let outcome = destination_transaction_with_lease_options(
            &as_kind,
            "sibling-instance-b",
            DEFAULT_LEASE_TTL,
            0,
        )
        .await
        .unwrap();
        assert_eq!(outcome, DestinationOutcome::Sent);
    }
    assert!(
        super::super::active_requests_for(&as_kind)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        super::super::queued_requests(&as_kind, 30)
            .await
            .unwrap()
            .is_empty()
    );

    // =========================================================================
    // 4. Review regressions: a) Lease loss during an in-flight HTTP send immediately cancels the
    //    destination future before the remote HTTP call finishes (`4821845701`). b) Sweep status
    //    reconciliation clears stale 24h `Deferred` deadlines once administrative
    //    `reset_destination_retry` clears DB backoff (`4821845707`).
    // =========================================================================
    {
        let mut statuses = HashMap::new();
        let mut queue = VecDeque::new();
        let mut queued = HashSet::new();
        let mut pending_wakeups = HashSet::new();
        let mut deadlines = RetryDeadlines::default();
        deadlines.schedule(
            &mut statuses,
            normal_kind.clone(),
            0,
            Instant::now() + Duration::from_secs(86_400),
        );
        deadlines.clear(&mut statuses, &normal_kind);
        assert_eq!(deadlines.next_delay(), None);
        enqueue_destination(
            normal_kind.clone(),
            &mut queue,
            &mut queued,
            &statuses,
            &mut pending_wakeups,
        );
        assert!(!statuses.contains_key(&normal_kind));
        assert_eq!(queue.pop_front(), Some(normal_kind.clone()));
    }

    server.set_mode(MockHttpMode::HoldUntilReleasedOk);
    let _preempt_row = super::super::queue_request(&as_kind, &SendingEventType::Pdu(event_1))
        .await
        .unwrap();
    let entered_preempt = server.entered_hold.notified();
    let preempt_kind = as_kind.clone();
    let in_flight_preempted = tokio::spawn(async move {
        destination_transaction_with_lease_options(
            &preempt_kind,
            "preempted-instance-a",
            Duration::from_millis(180),
            0,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered_preempt)
        .await
        .expect("worker must enter in-flight HTTP send");

    // Preempt the lease in PostgreSQL WITHOUT releasing the held HTTP response:
    // heartbeat renewal (`Ok(false)`) must immediately cancel the in-flight send!
    diesel::sql_query(
        "UPDATE outgoing_destination_leases \
         SET owner_id = 'instance-b', lease_token = 'preempted-tok', lease_until = 0 \
         WHERE destination_key = $1",
    )
    .bind::<diesel::sql_types::Text, _>(as_kind.destination_key())
    .execute(&mut crate::data::db())
    .await
    .unwrap();

    let cancelled_outcome = tokio::time::timeout(Duration::from_secs(2), in_flight_preempted)
        .await
        .expect("lease-lost heartbeat must cancel stalled in-flight HTTP future promptly")
        .unwrap()
        .unwrap();
    assert!(
        matches!(cancelled_outcome, DestinationOutcome::Deferred(_)),
        "preempted worker must stop immediately and defer without incrementing retry count"
    );
    server.release_hold.notify_waiters();

    // Pending row remains intact so instance-b can deliver and acknowledge it cleanly.
    server.set_mode(MockHttpMode::ImmediateOk);
    let delivered_after_preempt =
        destination_transaction_with_lease_options(&as_kind, "instance-b", DEFAULT_LEASE_TTL, 0)
            .await
            .unwrap();
    assert_eq!(delivered_after_preempt, DestinationOutcome::Sent);
    assert!(
        super::super::active_requests_for(&as_kind)
            .await
            .unwrap()
            .is_empty()
    );

    server.shutdown().await;
}
