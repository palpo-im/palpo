//! Process-local bounded diagnostics, separate from cheap readiness probes.
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use diesel::QueryableByName;
use diesel_async::SimpleAsyncConnection;
use horme::RunQueryDsl;
use serde::Serialize;
use tokio::sync::{AcquireError, Semaphore, SemaphorePermit};

use crate::data::telemetry::{WaitMetrics, WaitSnapshot, WaitTimer};
pub use crate::room::timeline::metrics::StageSnapshot;
use crate::{AppError, data};

const QUEUE_CACHE_TTL: Duration = Duration::from_secs(30);
const QUEUE_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
static QUEUE_SAMPLE: QueueSampler = QueueSampler::new();
static PERMIT_WAIT: WaitMetrics = WaitMetrics::new();
static FEDERATION_DEADLINES: AtomicU64 = AtomicU64::new(0);

const QUEUE_SQL: &str = r#"
WITH observed AS (
    SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::BIGINT AS now_ms
), media AS (
    SELECT count(*) AS pending, min(started_at) AS oldest FROM media_deletions
)
SELECT max(now_ms) AS observed_at_db_ms,
       max(media.pending) AS pending_media_deletions,
       CASE WHEN max(media.oldest) IS NOT NULL THEN
           GREATEST(0::numeric, LEAST(9223372036854775807::numeric,
               max(now_ms)::numeric - max(media.oldest)::numeric))::BIGINT
       END AS oldest_media_deletion_age_ms,
       count(q.id)::BIGINT AS total_rows,
       count(q.id) FILTER (WHERE q.state = 'created')::BIGINT AS queued_rows,
       count(q.id) FILTER (WHERE q.state = 'pending')::BIGINT AS claimed_rows,
       count(q.id) FILTER (WHERE q.retry_count > 0)::BIGINT AS retry_marked_rows,
       count(q.id) FILTER (WHERE q.enqueued_at IS NULL)::BIGINT AS unknown_age_rows,
       count(q.id) FILTER (WHERE q.enqueued_at > now_ms)::BIGINT AS future_timestamp_rows,
       CASE WHEN count(q.enqueued_at) > 0 THEN
         GREATEST(0::numeric, LEAST(9223372036854775807::numeric,
             max(now_ms)::numeric - min(q.enqueued_at)::numeric))::BIGINT
       END AS oldest_known_age_ms
FROM observed CROSS JOIN media LEFT JOIN outgoing_requests q ON true
"#;

fn increment(value: &AtomicU64) {
    let mut current = AtomicU64::load(value, Ordering::Relaxed);
    loop {
        match value.compare_exchange_weak(
            current,
            current.saturating_add(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}

fn milliseconds(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

#[derive(Default)]
struct WorkerState {
    last_heartbeat: Option<Instant>,
    recovery_started: Option<Instant>,
    completed_recoveries: u64,
    last_recovery_ms: Option<u64>,
    longest_recovery_ms: u64,
}

static WORKER: Mutex<WorkerState> = Mutex::new(WorkerState {
    last_heartbeat: None,
    recovery_started: None,
    completed_recoveries: 0,
    last_recovery_ms: None,
    longest_recovery_ms: 0,
});

pub(crate) fn worker_started() {
    worker_unready();
    worker_heartbeat();
}

pub(crate) fn worker_stopped() {
    worker_unready();
}

pub(crate) fn worker_unready() {
    let mut state = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    state.recovery_started.get_or_insert_with(Instant::now);
}

pub(crate) fn worker_heartbeat() {
    WORKER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last_heartbeat = Some(Instant::now());
}

pub(crate) fn worker_ready() {
    let mut state = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    state.last_heartbeat = Some(Instant::now());
    if let Some(started) = state.recovery_started.take() {
        let elapsed = milliseconds(started.elapsed());
        state.completed_recoveries = state.completed_recoveries.saturating_add(1);
        state.last_recovery_ms = Some(elapsed);
        state.longest_recovery_ms = state.longest_recovery_ms.max(elapsed);
    }
}

#[derive(Debug, Serialize)]
pub struct WorkerSnapshot {
    pub heartbeat_age_ms: Option<u64>,
    pub recovering_for_ms: Option<u64>,
    pub completed_recoveries: u64,
    pub last_recovery_ms: Option<u64>,
    pub longest_recovery_ms: u64,
}

fn worker_snapshot() -> WorkerSnapshot {
    let state = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    WorkerSnapshot {
        heartbeat_age_ms: state.last_heartbeat.map(|at| milliseconds(at.elapsed())),
        recovering_for_ms: state.recovery_started.map(|at| milliseconds(at.elapsed())),
        completed_recoveries: state.completed_recoveries,
        last_recovery_ms: state.last_recovery_ms,
        longest_recovery_ms: state.longest_recovery_ms,
    }
}

pub(crate) async fn acquire_outbound_permit(
    semaphore: &Semaphore,
) -> Result<SemaphorePermit<'_>, AcquireError> {
    let timer = PERMIT_WAIT.start();
    let result = semaphore.acquire().await;
    timer.finish(result.is_ok());
    result
}

pub(crate) fn federation_deadline() {
    increment(&FEDERATION_DEADLINES);
}

struct SendMetrics {
    latency: WaitMetrics,
    active: AtomicU64,
    outcomes: [AtomicU64; 8],
}

impl SendMetrics {
    const fn new() -> Self {
        Self {
            latency: WaitMetrics::new(),
            active: AtomicU64::new(0),
            outcomes: [const { AtomicU64::new(0) }; 8],
        }
    }
}

static SENDS: [SendMetrics; 3] = [const { SendMetrics::new() }; 3];

/// Fixed error families, not URL text or per-server labels.
pub const OUTCOME_NAMES: [&str; 8] = [
    "success",
    "storage",
    "transport_timeout",
    "transport",
    "decode",
    "matrix",
    "application",
    "cancelled",
];

pub(crate) struct SendAttempt {
    metrics: &'static SendMetrics,
    timer: Option<WaitTimer<'static>>,
    finished: bool,
}

impl SendAttempt {
    pub(crate) fn start(kind: &crate::sending::OutgoingKind) -> Self {
        let index = match kind {
            crate::sending::OutgoingKind::Normal(_) => 0,
            crate::sending::OutgoingKind::Appservice(_) => 1,
            crate::sending::OutgoingKind::Push(..) => 2,
        };
        let metrics = &SENDS[index];
        increment(&metrics.active);
        Self {
            metrics,
            timer: Some(metrics.latency.start()),
            finished: false,
        }
    }

    pub(crate) fn finish(mut self, error: Option<&AppError>) {
        let category = match error {
            None => 0,
            Some(AppError::Pool(_) | AppError::Data(_) | AppError::Diesel(_)) => 1,
            Some(AppError::Reqwest(error)) if error.is_timeout() => 2,
            Some(AppError::Reqwest(_) | AppError::ReqwestMiddleware(_) | AppError::Send(_)) => 3,
            Some(AppError::SerdeJson(_) | AppError::CanonicalJson(_) | AppError::Decoding(_)) => 4,
            Some(AppError::Matrix(_)) => 5,
            Some(_) => 6,
        };
        increment(&self.metrics.outcomes[category]);
        self.finished = true;
        self.timer.take().unwrap().finish(error.is_none());
    }
}

impl Drop for SendAttempt {
    fn drop(&mut self) {
        if !self.finished {
            increment(&self.metrics.outcomes[7]);
        }
        let active = &self.metrics.active;
        let mut current = AtomicU64::load(active, Ordering::Relaxed);
        loop {
            match active.compare_exchange_weak(
                current,
                current.saturating_sub(1),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SendSnapshot {
    pub kind: &'static str,
    pub active_attempts: u64,
    pub latency: WaitSnapshot,
    pub outcome_counts: [u64; 8],
}

#[derive(Clone, Debug, QueryableByName, Serialize)]
pub struct QueueSnapshot {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub observed_at_db_ms: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub pending_media_deletions: i64,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::BigInt>)]
    pub oldest_media_deletion_age_ms: Option<i64>,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub total_rows: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub queued_rows: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub claimed_rows: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub retry_marked_rows: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub unknown_age_rows: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub future_timestamp_rows: i64,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::BigInt>)]
    pub oldest_known_age_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QueueSampleState {
    NotInitialized,
    Fresh,
    Cached,
    Stale,
    Failed,
    TimedOut,
    Busy,
}

#[derive(Debug, Serialize)]
pub struct QueueReport {
    pub state: QueueSampleState,
    pub snapshot_age_ms: Option<u64>,
    pub snapshot: Option<QueueSnapshot>,
}

struct CachedQueue {
    last_attempt: Option<Instant>,
    last_success: Option<Instant>,
    failed: bool,
    snapshot: Option<QueueSnapshot>,
}

struct QueueSampler {
    cache: Mutex<CachedQueue>,
    slot: Semaphore,
}

impl QueueSampler {
    const fn new() -> Self {
        Self {
            cache: Mutex::new(CachedQueue {
                last_attempt: None,
                last_success: None,
                failed: false,
                snapshot: None,
            }),
            slot: Semaphore::const_new(1),
        }
    }

    fn report(&self, state: QueueSampleState) -> QueueReport {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        QueueReport {
            state,
            snapshot_age_ms: cache.last_success.map(|at| milliseconds(at.elapsed())),
            snapshot: cache.snapshot.clone(),
        }
    }

    async fn sample(&self, ttl: Duration) -> QueueReport {
        if data::DIESEL_POOL.get().is_none() {
            return self.report(QueueSampleState::NotInitialized);
        }
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.last_attempt.is_some_and(|at| at.elapsed() < ttl) {
                let state = if cache.failed {
                    if cache.snapshot.is_some() {
                        QueueSampleState::Stale
                    } else {
                        QueueSampleState::Failed
                    }
                } else {
                    QueueSampleState::Cached
                };
                drop(cache);
                return self.report(state);
            }
        }
        let Ok(_slot) = self.slot.try_acquire() else {
            return self.report(QueueSampleState::Busy);
        };
        // No await separates admission and recording the refresh attempt.
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.last_attempt = Some(Instant::now());
            cache.failed = true;
        }
        let result = tokio::time::timeout(QUEUE_PROBE_TIMEOUT, async {
            data::connect()
                .transaction::<_, AppError, _>(async |conn| {
                    conn.batch_execute("SET LOCAL statement_timeout = '500ms'")
                        .await?;
                    Ok(diesel::sql_query(QUEUE_SQL)
                        .get_result::<QueueSnapshot>(conn)
                        .await?)
                })
                .await
        })
        .await;
        match result {
            Ok(Ok(snapshot)) => {
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.snapshot = Some(snapshot);
                cache.last_success = Some(Instant::now());
                cache.failed = false;
                drop(cache);
                self.report(QueueSampleState::Fresh)
            }
            failure => {
                let state = if failure.is_err() {
                    QueueSampleState::TimedOut
                } else {
                    QueueSampleState::Failed
                };
                self.cache.lock().unwrap_or_else(|e| e.into_inner()).failed = true;
                self.report(state)
            }
        }
    }
}

#[cfg(test)]
#[path = "observability_tests.rs"]
mod tests;

#[derive(Debug, Serialize)]
pub struct Diagnostics {
    pub readiness: crate::readiness::Readiness,
    pub worker: WorkerSnapshot,
    pub supervised_workers: Vec<crate::supervisor::SupervisedWorkerSnapshot>,
    pub queue: QueueReport,
    pub timeline_stages: std::collections::BTreeMap<&'static str, StageSnapshot>,
    pub query_pool_wait: WaitSnapshot,
    pub coordination_pool_wait: WaitSnapshot,
    pub outbound_permit_wait: WaitSnapshot,
    pub outbound: [SendSnapshot; 3],
    pub outcome_names: [&'static str; 8],
    pub latency_bucket_upper_us: [u64; 6],
    pub federation_deadline_exceeded: u64,
}

/// Structured process-local metrics. Queue sampling is cached and bounded;
/// the ordinary readiness endpoint does not call this queue aggregation.
pub async fn check() -> Diagnostics {
    let readiness = crate::readiness::check().await;
    let queue = QUEUE_SAMPLE.sample(QUEUE_CACHE_TTL).await;
    Diagnostics {
        readiness,
        worker: worker_snapshot(),
        supervised_workers: crate::supervisor::snapshots(),
        queue,
        timeline_stages: crate::room::timeline::metrics::snapshot(),
        query_pool_wait: data::telemetry::QUERY_POOL_WAIT.snapshot(),
        coordination_pool_wait: data::telemetry::COORDINATION_POOL_WAIT.snapshot(),
        outbound_permit_wait: PERMIT_WAIT.snapshot(),
        outbound: std::array::from_fn(|index| SendSnapshot {
            kind: ["federation", "appservice", "push"][index],
            active_attempts: AtomicU64::load(&SENDS[index].active, Ordering::Relaxed),
            latency: SENDS[index].latency.snapshot(),
            outcome_counts: std::array::from_fn(|category| {
                AtomicU64::load(&SENDS[index].outcomes[category], Ordering::Relaxed)
            }),
        }),
        outcome_names: OUTCOME_NAMES,
        latency_bucket_upper_us: data::telemetry::LATENCY_BUCKET_UPPER_US,
        federation_deadline_exceeded: AtomicU64::load(&FEDERATION_DEADLINES, Ordering::Relaxed),
    }
}

fn escape_prometheus_label(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

/// Render bounded process-local diagnostics in Prometheus text exposition format.
pub async fn prometheus_metrics() -> String {
    let diag = check().await;
    let mut out = String::with_capacity(2048);
    #[cfg(feature = "unstable-msc1763")]
    if crate::retention::enabled() {
        crate::retention::append_metrics(&mut out);
    }

    let bool_gauge = |flag: bool| u8::from(flag);

    let _ = writeln!(
        out,
        "# HELP palpo_ready Overall homeserver readiness status (1 = ready, 0 = not ready)."
    );
    let _ = writeln!(out, "# TYPE palpo_ready gauge");
    let _ = writeln!(out, "palpo_ready {}", bool_gauge(diag.readiness.ready));

    let _ = writeln!(
        out,
        "# HELP palpo_startup_complete Whether startup initialization has completed."
    );
    let _ = writeln!(out, "# TYPE palpo_startup_complete gauge");
    let _ = writeln!(
        out,
        "palpo_startup_complete {}",
        bool_gauge(diag.readiness.startup_complete)
    );

    let _ = writeln!(
        out,
        "# HELP palpo_shutting_down Whether graceful shutdown is in progress."
    );
    let _ = writeln!(out, "# TYPE palpo_shutting_down gauge");
    let _ = writeln!(
        out,
        "palpo_shutting_down {}",
        bool_gauge(diag.readiness.shutting_down)
    );

    let _ = writeln!(
        out,
        "# HELP palpo_database_ready Whether the bounded PostgreSQL readiness probe succeeded."
    );
    let _ = writeln!(out, "# TYPE palpo_database_ready gauge");
    let _ = writeln!(
        out,
        "palpo_database_ready {}",
        bool_gauge(diag.readiness.database == crate::readiness::DatabaseProbe::Ready)
    );

    let _ = writeln!(
        out,
        "# HELP palpo_outbound_worker_running Whether the durable outbound sender worker is running."
    );
    let _ = writeln!(out, "# TYPE palpo_outbound_worker_running gauge");
    let _ = writeln!(
        out,
        "palpo_outbound_worker_running {}",
        bool_gauge(diag.readiness.outbound_worker.running)
    );

    let _ = writeln!(
        out,
        "# HELP palpo_outbound_worker_ready Whether the durable outbound sender worker completed startup recovery."
    );
    let _ = writeln!(out, "# TYPE palpo_outbound_worker_ready gauge");
    let _ = writeln!(
        out,
        "palpo_outbound_worker_ready {}",
        bool_gauge(diag.readiness.outbound_worker.ready)
    );

    let _ = writeln!(
        out,
        "# HELP palpo_outbound_worker_restarts_total Total restarts of the durable outbound sender worker."
    );
    let _ = writeln!(out, "# TYPE palpo_outbound_worker_restarts_total counter");
    let _ = writeln!(
        out,
        "palpo_outbound_worker_restarts_total {}",
        diag.readiness.outbound_worker.restart_count
    );

    let _ = writeln!(
        out,
        "# HELP palpo_supervised_workers_healthy Whether all started supervised background workers are healthy."
    );
    let _ = writeln!(out, "# TYPE palpo_supervised_workers_healthy gauge");
    let _ = writeln!(
        out,
        "palpo_supervised_workers_healthy {}",
        bool_gauge(diag.readiness.supervised_workers_healthy)
    );

    let _ = writeln!(
        out,
        "# HELP palpo_db_pool_connections PostgreSQL connection pool state by pool and connection state."
    );
    let _ = writeln!(out, "# TYPE palpo_db_pool_connections gauge");
    if let Some(pools) = &diag.readiness.database_pools {
        for (pool_name, status) in [
            ("query", &pools.query),
            ("coordination", &pools.coordination),
        ] {
            let _ = writeln!(
                out,
                "palpo_db_pool_connections{{pool=\"{pool_name}\",state=\"max\"}} {}",
                status.max_size
            );
            let _ = writeln!(
                out,
                "palpo_db_pool_connections{{pool=\"{pool_name}\",state=\"size\"}} {}",
                status.size
            );
            let _ = writeln!(
                out,
                "palpo_db_pool_connections{{pool=\"{pool_name}\",state=\"available\"}} {}",
                status.available
            );
            let _ = writeln!(
                out,
                "palpo_db_pool_connections{{pool=\"{pool_name}\",state=\"waiting\"}} {}",
                status.waiting
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP palpo_outbound_queue_rows Durable outgoing_requests row counts by state."
    );
    let _ = writeln!(out, "# TYPE palpo_outbound_queue_rows gauge");
    if let Some(queue) = &diag.queue.snapshot {
        let _ = writeln!(
            out,
            "# HELP palpo_media_deletions_pending Media deletions awaiting completion, including active attempts."
        );
        let _ = writeln!(out, "# TYPE palpo_media_deletions_pending gauge");
        let _ = writeln!(
            out,
            "palpo_media_deletions_pending {}",
            queue.pending_media_deletions
        );
        if let Some(age) = queue.oldest_media_deletion_age_ms {
            let _ = writeln!(
                out,
                "# HELP palpo_media_deletion_oldest_age_ms Age of the oldest pending media deletion in milliseconds."
            );
            let _ = writeln!(out, "# TYPE palpo_media_deletion_oldest_age_ms gauge");
            let _ = writeln!(out, "palpo_media_deletion_oldest_age_ms {age}");
        }
        for (state, count) in [
            ("total", queue.total_rows),
            ("queued", queue.queued_rows),
            ("claimed", queue.claimed_rows),
            ("retry_marked", queue.retry_marked_rows),
            ("unknown_age", queue.unknown_age_rows),
            ("future_timestamp", queue.future_timestamp_rows),
        ] {
            let _ = writeln!(
                out,
                "palpo_outbound_queue_rows{{state=\"{state}\"}} {count}"
            );
        }
        if let Some(oldest_ms) = queue.oldest_known_age_ms {
            let _ = writeln!(
                out,
                "# HELP palpo_outbound_queue_oldest_age_ms Age in milliseconds of the oldest queued request."
            );
            let _ = writeln!(out, "# TYPE palpo_outbound_queue_oldest_age_ms gauge");
            let _ = writeln!(out, "palpo_outbound_queue_oldest_age_ms {oldest_ms}");
        }
    }

    let _ = writeln!(
        out,
        "# HELP palpo_outbound_active_attempts In-flight outbound delivery attempts by destination kind."
    );
    let _ = writeln!(out, "# TYPE palpo_outbound_active_attempts gauge");
    for send in &diag.outbound {
        let _ = writeln!(
            out,
            "palpo_outbound_active_attempts{{kind=\"{}\"}} {}",
            send.kind, send.active_attempts
        );
    }

    let _ = writeln!(
        out,
        "# HELP palpo_outbound_outcomes_total Total outbound delivery outcomes by destination kind and outcome."
    );
    let _ = writeln!(out, "# TYPE palpo_outbound_outcomes_total counter");
    for send in &diag.outbound {
        for (idx, outcome) in diag.outcome_names.iter().enumerate() {
            let _ = writeln!(
                out,
                "palpo_outbound_outcomes_total{{kind=\"{}\",outcome=\"{outcome}\"}} {}",
                send.kind, send.outcome_counts[idx]
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP palpo_federation_deadline_exceeded_total Total federation requests that exceeded their deadline."
    );
    let _ = writeln!(
        out,
        "# TYPE palpo_federation_deadline_exceeded_total counter"
    );
    let _ = writeln!(
        out,
        "palpo_federation_deadline_exceeded_total {}",
        diag.federation_deadline_exceeded
    );

    let _ = writeln!(
        out,
        "# HELP palpo_supervised_worker_running Whether a supervised background worker is running."
    );
    let _ = writeln!(out, "# TYPE palpo_supervised_worker_running gauge");
    for worker in &diag.supervised_workers {
        let label = escape_prometheus_label(&worker.name);
        let _ = writeln!(
            out,
            "palpo_supervised_worker_running{{worker=\"{label}\"}} {}",
            bool_gauge(worker.running)
        );
    }

    let _ = writeln!(
        out,
        "# HELP palpo_supervised_worker_degraded Whether a supervised background worker is in a crash-loop degraded state."
    );
    let _ = writeln!(out, "# TYPE palpo_supervised_worker_degraded gauge");
    for worker in &diag.supervised_workers {
        let label = escape_prometheus_label(&worker.name);
        let _ = writeln!(
            out,
            "palpo_supervised_worker_degraded{{worker=\"{label}\"}} {}",
            bool_gauge(worker.degraded)
        );
    }

    let _ = writeln!(
        out,
        "# HELP palpo_supervised_worker_consecutive_errors Returned errors since the last successful step."
    );
    let _ = writeln!(
        out,
        "# TYPE palpo_supervised_worker_consecutive_errors gauge"
    );
    for worker in &diag.supervised_workers {
        let label = escape_prometheus_label(&worker.name);
        let _ = writeln!(
            out,
            "palpo_supervised_worker_consecutive_errors{{worker=\"{label}\"}} {}",
            worker.consecutive_errors
        );
    }

    let _ = writeln!(
        out,
        "# HELP palpo_supervised_worker_last_success_age_seconds Seconds since a worker last completed a successful step, absent until its first success."
    );
    let _ = writeln!(
        out,
        "# TYPE palpo_supervised_worker_last_success_age_seconds gauge"
    );
    for worker in &diag.supervised_workers {
        if let Some(ms) = worker.last_success_age_ms {
            let label = escape_prometheus_label(&worker.name);
            let _ = writeln!(
                out,
                "palpo_supervised_worker_last_success_age_seconds{{worker=\"{label}\"}} {}",
                ms as f64 / 1000.0
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP palpo_supervised_worker_panics_total Total caught panics for each supervised background worker."
    );
    let _ = writeln!(out, "# TYPE palpo_supervised_worker_panics_total counter");
    for worker in &diag.supervised_workers {
        let label = escape_prometheus_label(&worker.name);
        let _ = writeln!(
            out,
            "palpo_supervised_worker_panics_total{{worker=\"{label}\"}} {}",
            worker.panic_count
        );
    }

    let _ = writeln!(
        out,
        "# HELP palpo_supervised_worker_restarts_total Total panic-triggered restarts for each supervised background worker."
    );
    let _ = writeln!(out, "# TYPE palpo_supervised_worker_restarts_total counter");
    for worker in &diag.supervised_workers {
        let label = escape_prometheus_label(&worker.name);
        let _ = writeln!(
            out,
            "palpo_supervised_worker_restarts_total{{worker=\"{label}\"}} {}",
            worker.restart_count
        );
    }

    out
}
