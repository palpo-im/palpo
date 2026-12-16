//! Bounded readiness checks for standalone and embedded servers.
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use horme::RunQueryDsl;
use serde::Serialize;
use tokio::sync::Semaphore;

use crate::{data, sending};

const DATABASE_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_DATABASE_PROBES: usize = 4;
static DATABASE_PROBES: Semaphore = Semaphore::const_new(MAX_DATABASE_PROBES);
static STARTUP_COMPLETE: AtomicBool = AtomicBool::new(false);

pub(crate) fn mark_startup_complete() {
    STARTUP_COMPLETE.store(true, Ordering::Release);
}

/// A cheap connectivity result, without database URLs or internal error text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseProbe {
    NotInitialized,
    Ready,
    Failed,
    TimedOut,
    Busy,
}

#[derive(Clone, Debug, Serialize)]
pub struct PoolStatus {
    pub max_size: usize,
    pub size: usize,
    pub available: usize,
    pub waiting: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct DatabasePools {
    pub query: PoolStatus,
    pub coordination: PoolStatus,
}

#[derive(Clone, Debug, Serialize)]
pub struct OutboundWorker {
    pub running: bool,
    pub ready: bool,
    pub restart_count: u64,
}

/// Operational status suitable for a host application's own readiness route.
/// This does not assert that every federation destination is reachable, or
/// that all optional background tasks and external services are healthy.
#[derive(Clone, Debug, Serialize)]
pub struct Readiness {
    pub ready: bool,
    pub startup_complete: bool,
    pub shutting_down: bool,
    pub database: DatabaseProbe,
    pub outbound_worker: OutboundWorker,
    pub supervised_workers_healthy: bool,
    pub database_pools: Option<DatabasePools>,
}

impl Readiness {
    fn evaluate(&mut self) {
        self.ready = self.startup_complete
            && !self.shutting_down
            && self.database == DatabaseProbe::Ready
            && self.outbound_worker.running
            && self.outbound_worker.ready
            && self.supervised_workers_healthy;
    }
}

/// Check the ordinary query pool and `SELECT 1` within one second in total.
/// At most four probes run concurrently; excess probes fail immediately.
/// Pool telemetry and worker state are sampled after the database probe so an
/// observed worker exit during that await is reflected in the returned status.
pub async fn check() -> Readiness {
    check_with_query(async { diesel::sql_query("SELECT 1").execute(&mut data::db()).await })
        .await
        .0
}

/// Use the policy read itself as the admin probe so it shares the same bounds.
pub(crate) async fn check_with_policy() -> (Readiness, Option<data::room_creation_policy::Policy>) {
    check_with_query(data::room_creation_policy::read()).await
}

async fn check_with_query<T, E>(
    query: impl Future<Output = Result<T, E>>,
) -> (Readiness, Option<T>) {
    // Installation publishes the two OnceLocks in sequence. is_initialized()
    // deliberately detects either one for initialization safety, but readiness
    // requires both. Only poll the query once both pools are installed.
    let pools = data::DIESEL_POOL.get().zip(data::COORDINATION_POOL.get());
    let (database, value) = if pools.is_some() {
        probe(&DATABASE_PROBES, DATABASE_PROBE_TIMEOUT, query).await
    } else {
        (DatabaseProbe::NotInitialized, None)
    };
    let database_pools = pools.map(|(query, coordination)| {
        let query = query.status();
        let coordination = coordination.status();
        DatabasePools {
            query: PoolStatus {
                max_size: query.max_size,
                size: query.size,
                available: query.available,
                waiting: query.waiting,
            },
            coordination: PoolStatus {
                max_size: coordination.max_size,
                size: coordination.size,
                available: coordination.available,
                waiting: coordination.waiting,
            },
        }
    });
    let mut status = Readiness {
        ready: false,
        startup_complete: AtomicBool::load(&STARTUP_COMPLETE, Ordering::Acquire),
        shutting_down: AtomicBool::load(&crate::SHUTDOWN, Ordering::Acquire),
        database,
        outbound_worker: OutboundWorker {
            running: sending::guard::is_running(),
            ready: sending::guard::is_ready(),
            restart_count: sending::guard::restart_count(),
        },
        supervised_workers_healthy: crate::supervisor::all_healthy(),
        database_pools,
    };
    status.evaluate();
    (status, value)
}

async fn probe<T, E>(
    slots: &Semaphore,
    timeout: Duration,
    query: impl Future<Output = Result<T, E>>,
) -> (DatabaseProbe, Option<T>) {
    let Ok(_permit) = slots.try_acquire() else {
        return (DatabaseProbe::Busy, None);
    };
    match tokio::time::timeout(timeout, query).await {
        Ok(Ok(value)) => (DatabaseProbe::Ready, Some(value)),
        Ok(Err(_)) => (DatabaseProbe::Failed, None),
        Err(_) => (DatabaseProbe::TimedOut, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_readiness_requires_startup_database_and_worker() {
        let mut status = Readiness {
            ready: false,
            startup_complete: true,
            shutting_down: false,
            database: DatabaseProbe::Ready,
            outbound_worker: OutboundWorker {
                running: true,
                ready: true,
                restart_count: 0,
            },
            supervised_workers_healthy: true,
            database_pools: None,
        };
        status.evaluate();
        assert!(status.ready);
        for database in [
            DatabaseProbe::NotInitialized,
            DatabaseProbe::Failed,
            DatabaseProbe::TimedOut,
            DatabaseProbe::Busy,
        ] {
            let mut unhealthy = status.clone();
            unhealthy.database = database;
            unhealthy.evaluate();
            assert!(!unhealthy.ready);
        }
        for field in 0..5 {
            let mut unhealthy = status.clone();
            match field {
                0 => unhealthy.startup_complete = false,
                1 => unhealthy.shutting_down = true,
                2 => unhealthy.outbound_worker.running = false,
                3 => unhealthy.outbound_worker.ready = false,
                _ => unhealthy.supervised_workers_healthy = false,
            }
            unhealthy.evaluate();
            assert!(!unhealthy.ready);
        }
    }

    #[tokio::test]
    async fn review_readiness_probe_bounds_wait_and_concurrency_and_recovers() {
        let slots = Semaphore::new(1);
        let held = slots.acquire().await.unwrap();
        assert_eq!(
            probe::<bool, ()>(&slots, Duration::from_millis(10), async {
                panic!("busy probe must not poll its database future")
            })
            .await,
            (DatabaseProbe::Busy, None)
        );
        drop(held);
        assert_eq!(
            probe::<bool, ()>(&slots, Duration::from_millis(10), std::future::pending()).await,
            (DatabaseProbe::TimedOut, None)
        );
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(
            probe::<bool, _>(&slots, Duration::from_secs(1), async { Err(()) }).await,
            (DatabaseProbe::Failed, None)
        );
        assert_eq!(
            probe(&slots, Duration::from_secs(1), async { Ok::<_, ()>(false) }).await,
            (DatabaseProbe::Ready, Some(false))
        );
        assert_eq!(slots.available_permits(), 1);
    }
}
