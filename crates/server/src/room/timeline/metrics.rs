//! Process-local elapsed times. Each stage counts scope exits, including errors
//! and cancellations. No room, user, transaction or event identifiers are kept.
use std::collections::BTreeMap;

use diesel_async::AsyncPgConnection;
use serde::Serialize;

use crate::core::RoomId;
use crate::data::telemetry::{WaitMetrics, WaitTimer};
use crate::{AppError, AppResult, RoomMutexGuard, data};

static CLIENT_WAIT: WaitMetrics = WaitMetrics::new();
static CLIENT_HOLD: WaitMetrics = WaitMetrics::new();
static APPEND_WAIT: WaitMetrics = WaitMetrics::new();
static APPEND_HOLD: WaitMetrics = WaitMetrics::new();
pub(super) static PUBLICATION: WaitMetrics = WaitMetrics::new();
pub(super) static PUSH: WaitMetrics = WaitMetrics::new();
pub(super) static FEDERATION: WaitMetrics = WaitMetrics::new();

pub(crate) struct Stage(Option<WaitTimer<'static>>);

pub(super) fn measure(metrics: &'static WaitMetrics) -> Stage {
    Stage(Some(metrics.start()))
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Some(timer) = self.0.take() {
            timer.finish(true);
        }
    }
}

pub(crate) async fn lock_client_room(room_id: &RoomId) -> (RoomMutexGuard, Stage) {
    let wait = measure(&CLIENT_WAIT);
    let lock = crate::room::lock_state(room_id).await;
    drop(wait);
    (lock, measure(&CLIENT_HOLD))
}

/// Keep the returned timer outside the transaction callback so that it
/// includes commit or rollback and ends before any remote policy request.
pub(super) async fn lock_append(
    conn: &mut AsyncPgConnection,
    room_id: &RoomId,
) -> AppResult<Stage> {
    let wait = measure(&APPEND_WAIT);
    data::room::timeline::lock_event_append(conn, room_id)
        .await
        .map_err(|e| {
            AppError::internal(format!(
                "failed to acquire the event append lock for room {room_id}: {e}"
            ))
        })?;
    drop(wait);
    Ok(measure(&APPEND_HOLD))
}

#[derive(Debug, Serialize)]
pub struct StageSnapshot {
    pub samples: u64,
    pub total_us: u64,
    pub max_us: u64,
    pub bucket_counts: [u64; 7],
}

pub(crate) fn snapshot() -> BTreeMap<&'static str, StageSnapshot> {
    [
        ("client_room_wait", &CLIENT_WAIT),
        ("client_room_hold", &CLIENT_HOLD),
        ("local_append_wait", &APPEND_WAIT),
        ("local_append_hold", &APPEND_HOLD),
        ("live_publication", &PUBLICATION),
        ("live_push", &PUSH),
        ("local_federation_enqueue", &FEDERATION),
    ]
    .into_iter()
    .map(|(name, metrics)| {
        let snap = metrics.snapshot();
        (
            name,
            StageSnapshot {
                samples: snap.completed,
                total_us: snap.total_us,
                max_us: snap.max_us,
                bucket_counts: snap.bucket_counts,
            },
        )
    })
    .collect()
}
