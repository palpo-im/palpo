use std::time::Duration;

use deadpool::Runtime;
use deadpool::managed::{
    BuildError, Manager, Metrics, Object, Pool, PoolError as DeadpoolError, RecycleError,
    RecycleResult, Status, Timeouts,
};
use diesel::ConnectionError;
use diesel::connection::{Instrumentation, InstrumentationEvent, get_default_instrumentation};
use diesel_async::pooled_connection::{
    AsyncDieselConnectionManager, ManagerConfig, PoolError as DieselPoolError, PoolableConnection,
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use futures_util::FutureExt;
use thiserror::Error;

use super::{DbConfig, connection_url};

#[cfg(feature = "test-sql-spy")]
pub mod sql_spy;

pub struct IdleVerifiedManager {
    inner: AsyncDieselConnectionManager<AsyncPgConnection>,
    verify_idle: Duration,
    reconnect: Reconnect,
}

/// Healthy pools may open connections concurrently. After an establishment
/// failure, allow one probe at a time until PostgreSQL accepts a connection.
/// Deadpool's create timeout includes the wait and the probe. No caller SQL
/// has been submitted, so recovery cannot replay a transaction.
#[derive(Default)]
struct Reconnect(tokio::sync::Mutex<Recovery>);

#[derive(Default)]
struct Recovery {
    retry_at: Option<tokio::time::Instant>,
    generation: u64,
}

impl Reconnect {
    async fn connect<T, E, F: Future<Output = Result<T, E>>>(
        &self,
        mut open: impl FnMut() -> F,
    ) -> Result<T, E> {
        let mut state = self.0.lock().await;
        if state.retry_at.is_none() {
            let generation = state.generation;
            drop(state);
            match open().await {
                Ok(connection) => return Ok(connection),
                Err(_) => {
                    state = self.0.lock().await;
                    // This attempt can predate a successful probe by another
                    // caller. Rejoin normal concurrent creation in that case.
                    if generation != state.generation && state.retry_at.is_none() {
                        drop(state);
                        return open().await;
                    }
                    state.retry_at.get_or_insert_with(|| {
                        tokio::time::Instant::now() + Duration::from_millis(250)
                    });
                }
            }
        }
        // Keep the guard during recovery only. New attempts queue behind
        // the probe, while existing connections can still be checked out.
        if let Some(deadline) = state.retry_at {
            tokio::time::sleep_until(deadline).await;
        }
        let result = open().await;
        if result.is_ok() {
            state.generation = state.generation.wrapping_add(1);
            state.retry_at = None;
        } else {
            state.retry_at = Some(tokio::time::Instant::now() + Duration::from_secs(1));
        }
        result
    }
}

// A terminating PostgreSQL backend can report a query error before the driver
// observes EOF. During that interval is_broken() can still return false.
#[derive(Default)]
struct QueryHealth {
    failed: bool,
    #[cfg(feature = "test-sql-spy")]
    recorder: sql_spy::Recorder,
}

impl Instrumentation for QueryHealth {
    fn on_connection_event(&mut self, event: InstrumentationEvent<'_>) {
        #[cfg(feature = "test-sql-spy")]
        if let InstrumentationEvent::StartQuery { query, .. } = &event {
            self.recorder.record(query);
        }
        if matches!(
            event,
            InstrumentationEvent::FinishQuery { error: Some(_), .. }
        ) {
            self.failed = true;
        }
    }
}

fn should_verify_recycled_connection(last_used: Duration, verify_idle: Duration) -> bool {
    verify_idle.is_zero() || last_used >= verify_idle
}

impl Manager for IdleVerifiedManager {
    type Type = AsyncPgConnection;
    type Error = DieselPoolError;

    async fn create(&self) -> Result<Self::Type, Self::Error> {
        // Deadpool embeds the creation future in every checkout, even for
        // warm connections. Allocate the retry state only on a pool miss so
        // deeply nested room handlers keep their original stack footprint.
        Box::pin(self.reconnect.connect(|| self.inner.create())).await
    }

    async fn recycle(&self, obj: &mut Self::Type, metrics: &Metrics) -> RecycleResult<Self::Error> {
        if std::thread::panicking() || obj.is_broken() {
            return Err(RecycleError::message("Connection is broken"));
        }
        let failed = obj
            .instrumentation()
            .downcast_mut::<QueryHealth>()
            .is_none_or(|health| std::mem::take(&mut health.failed));
        if !failed && !should_verify_recycled_connection(metrics.last_used(), self.verify_idle) {
            return Ok(());
        }
        self.inner.recycle(obj, metrics).await
    }
}

pub type PgPool = Pool<IdleVerifiedManager>;
pub type PgPooledConnection = Object<IdleVerifiedManager>;

/// An inexpensive query provider. Holding it never reserves a pool connection.
#[derive(Clone, Debug)]
pub struct Db {
    pool: DieselPool,
}

impl Db {
    /// Hold one lease for the transaction; pass its connection to nested helpers.
    #[allow(
        clippy::manual_async_fn,
        reason = "Nested borrowed callbacks need the explicit Send + 'conn future bound"
    )]
    pub fn transaction<'a, 'conn, T, E, F>(
        &'conn mut self,
        callback: F,
    ) -> impl std::future::Future<Output = Result<T, E>> + Send + 'conn
    where
        for<'r> F: AsyncFnOnce(&'r mut AsyncPgConnection) -> Result<T, E>
            + horme::TransactionCallback<&'r mut AsyncPgConnection, Result<T, E>>
            + Send
            + 'a,
        T: Send + 'a,
        E: From<horme::Error> + From<diesel::result::Error> + Send + 'a,
        'a: 'conn,
    {
        async move {
            let lease = horme::GetConnection::get_mut_conn(self).await?;
            let mut transaction = TransactionConnection::new(lease);
            let result = horme::transaction(transaction.connection(), callback).await;
            transaction.mark_finished();
            result
        }
    }

    /// Configure a transaction without checking out a connection until `run`.
    pub fn build_transaction(&mut self) -> TransactionBuilder<'_> {
        TransactionBuilder {
            db: self,
            read_only: false,
            isolation: None,
        }
    }
}

/// A transaction configuration which holds only a borrowed pool handle.
pub struct TransactionBuilder<'db> {
    db: &'db mut Db,
    read_only: bool,
    isolation: Option<IsolationLevel>,
}

enum IsolationLevel {
    RepeatableRead,
    ReadCommitted,
}

impl TransactionBuilder<'_> {
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    pub fn repeatable_read(mut self) -> Self {
        self.isolation = Some(IsolationLevel::RepeatableRead);
        self
    }

    pub fn read_committed(mut self) -> Self {
        self.isolation = Some(IsolationLevel::ReadCommitted);
        self
    }

    #[allow(
        clippy::manual_async_fn,
        reason = "Nested borrowed callbacks need the explicit Send + 'conn future bound"
    )]
    pub fn run<'a, 'conn, T, E, F>(
        &'conn mut self,
        callback: F,
    ) -> impl std::future::Future<Output = Result<T, E>> + Send + 'conn
    where
        for<'r> F: AsyncFnOnce(&'r mut AsyncPgConnection) -> Result<T, E>
            + horme::TransactionCallback<&'r mut AsyncPgConnection, Result<T, E>>
            + Send
            + 'a,
        T: Send + 'a,
        E: From<horme::Error> + From<diesel::result::Error> + Send + 'a,
        'a: 'conn,
    {
        async move {
            let lease = horme::GetConnection::get_mut_conn(self.db).await?;
            let mut transaction = TransactionConnection::new(lease);
            let mut builder = transaction.connection().build_transaction();
            if self.read_only {
                builder = builder.read_only();
            }
            builder = match self.isolation {
                Some(IsolationLevel::RepeatableRead) => builder.repeatable_read(),
                Some(IsolationLevel::ReadCommitted) => builder.read_committed(),
                None => builder,
            };
            let result = builder.run(callback).await;
            transaction.mark_finished();
            result
        }
    }
}

/// Own a transaction's lease until commit/rollback has completed. Cancellation,
/// including during BEGIN, closes its backend immediately instead of returning
/// a connection with uncertain lock state to the idle pool.
#[doc(hidden)]
pub struct TransactionConnection {
    connection: Option<PgPooledConnection>,
    finished: bool,
}

impl TransactionConnection {
    pub fn new(connection: PgPooledConnection) -> Self {
        Self {
            connection: Some(connection),
            finished: false,
        }
    }

    pub fn connection(&mut self) -> &mut AsyncPgConnection {
        self.connection
            .as_mut()
            .expect("transaction connection is present")
    }

    pub fn mark_finished(&mut self) {
        self.finished = true;
    }
}

impl Drop for TransactionConnection {
    fn drop(&mut self) {
        let Some(mut connection) = self.connection.take() else {
            return;
        };
        if !self.finished
            || diesel_async::pooled_connection::PoolableConnection::is_broken(&mut *connection)
        {
            drop(PgPooledConnection::take(connection));
        }
    }
}

impl horme::GetConnection for Db {
    type Connection = AsyncPgConnection;
    type Lease<'a> = PgPooledConnection;

    async fn get_mut_conn(&mut self) -> horme::Result<Self::Lease<'_>> {
        let wait = self.pool.wait_metrics.start();
        let result = self.pool.checkout().await;
        wait.finish(result.is_ok());
        result.map_err(|error| {
            tracing::error!(%error, coordination = self.pool.coordination, "db connect error");
            horme::Error::Acquire(Box::new(error))
        })
    }
}

#[derive(Clone)]
pub struct DieselPool {
    inner: PgPool,
    #[cfg(feature = "test-sql-spy")]
    recorder: sql_spy::Recorder,
    wait_metrics: &'static super::telemetry::WaitMetrics,
    coordination: bool,
}

impl std::fmt::Debug for DieselPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DieselPool").finish_non_exhaustive()
    }
}

impl DieselPool {
    pub fn db(&self) -> Db {
        Db { pool: self.clone() }
    }

    pub(crate) fn new(
        url: &str,
        config: &DbConfig,
        max_size: usize,
        purpose: &str,
    ) -> Result<DieselPool, PoolError> {
        let conn_url = connection_url(config, url)?;

        // PostgreSQL `SET` does not support bind parameters, so the value is
        // formatted into the statement. `statement_timeout` is a `u64` clamped to
        // one hour, so no injection is possible.
        let statement_timeout = config.statement_timeout.min(3_600_000);

        #[cfg(feature = "test-sql-spy")]
        let recorder = sql_spy::Recorder::default();
        #[cfg(feature = "test-sql-spy")]
        let pool_recorder = recorder.clone();
        let mut manager_config = ManagerConfig::default();
        manager_config.custom_setup = Box::new(move |url: &str| {
            let url = url.to_owned();
            #[cfg(feature = "test-sql-spy")]
            let recorder = pool_recorder.clone();
            async move {
                let mut conn = AsyncPgConnection::establish(&url).await?;
                // Preserve custom instrumentation and always probe untracked connections.
                if get_default_instrumentation().is_none() {
                    conn.set_instrumentation(QueryHealth {
                        failed: false,
                        #[cfg(feature = "test-sql-spy")]
                        recorder,
                    });
                }
                diesel::sql_query(format!("SET statement_timeout = {statement_timeout}"))
                    .execute(&mut conn)
                    .await
                    .map_err(ConnectionError::CouldntSetupConfiguration)?;
                Ok(conn)
            }
            .boxed()
        });

        let inner_manager = AsyncDieselConnectionManager::<AsyncPgConnection>::new_with_config(
            conn_url,
            manager_config,
        );
        let manager = IdleVerifiedManager {
            inner: inner_manager,
            verify_idle: Duration::from_millis(config.recycle_verify_idle_ms),
            reconnect: Reconnect::default(),
        };

        let timeout = Duration::from_millis(config.connection_timeout);
        let inner = Pool::builder(manager)
            .max_size(max_size)
            .runtime(Runtime::Tokio1)
            .timeouts(Timeouts {
                wait: Some(timeout),
                create: Some(timeout),
                recycle: Some(timeout),
            })
            .build()?;

        tracing::info!(max_size, purpose, "Database pool is created");
        let coordination = purpose == "coordination";
        let wait_metrics = if coordination {
            &super::telemetry::COORDINATION_POOL_WAIT
        } else {
            &super::telemetry::QUERY_POOL_WAIT
        };
        Ok(DieselPool {
            inner,
            #[cfg(feature = "test-sql-spy")]
            recorder,
            wait_metrics,
            coordination,
        })
    }

    /// Explicit session lease for instrumentation and database coordination.
    /// Business queries and transactions use `db()` instead.
    pub(crate) async fn checkout(&self) -> Result<PgPooledConnection, PoolError> {
        Ok(self.inner.get().await?)
    }

    pub fn status(&self) -> Status {
        self.inner.status()
    }
}

#[derive(Debug, Error)]
pub enum PoolError {
    #[error(transparent)]
    Acquire(horme::Error),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Build(#[from] BuildError),
    #[error(transparent)]
    Get(#[from] DeadpoolError<DieselPoolError>),
}

#[cfg(test)]
mod recycle_tests {
    use super::*;

    #[tokio::test]
    async fn a_brief_outage_retries_creation_and_resets_the_gate() {
        let reconnect = Reconnect::default();
        let mut attempts = 0;
        let result = reconnect
            .connect(|| {
                attempts += 1;
                std::future::ready(if attempts == 1 { Err(()) } else { Ok(42) })
            })
            .await;
        assert_eq!(result, Ok(42));
        assert_eq!(attempts, 2);
        assert!(reconnect.0.lock().await.retry_at.is_none());
    }

    #[tokio::test]
    async fn concurrent_failures_do_not_rearm_backoff_after_recovery() {
        let reconnect = Reconnect::default();
        let failures = tokio::sync::Barrier::new(3);
        let recovered = tokio::sync::Barrier::new(2);
        let retries = std::sync::atomic::AtomicUsize::new(0);
        let caller = async || {
            let mut first = true;
            reconnect
                .connect(|| {
                    let initial = std::mem::take(&mut first);
                    let (failures, recovered, retries) = (&failures, &recovered, &retries);
                    async move {
                        if initial {
                            failures.wait().await;
                            return Err(());
                        }
                        // One caller restores the pool. The other two must be
                        // able to retry concurrently without holding the gate.
                        if retries.fetch_add(1, std::sync::atomic::Ordering::Relaxed) != 0 {
                            recovered.wait().await;
                        }
                        Ok(())
                    }
                })
                .await
                .unwrap();
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(caller(), caller(), caller());
        })
        .await
        .expect("waiters serialized after successful recovery");
        assert_eq!(reconnect.0.lock().await.generation, 1);
    }

    #[tokio::test]
    async fn a_failed_probe_spaces_out_waiters_and_cancellation_releases_the_gate() {
        let reconnect = Reconnect::default();
        reconnect.0.lock().await.retry_at = Some(tokio::time::Instant::now());
        let failed = || std::future::ready(Err::<(), _>("offline"));
        assert_eq!(reconnect.connect(failed).await, Err("offline"));
        let waiting = reconnect.connect(failed);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), waiting)
                .await
                .is_err()
        );
        assert!(reconnect.0.try_lock().unwrap().retry_at.is_some());
    }

    #[test]
    fn idle_threshold_controls_recycle_verification() {
        // 0 ms threshold always verifies (legacy RecyclingMethod::Verified behavior).
        assert!(should_verify_recycled_connection(
            Duration::ZERO,
            Duration::ZERO
        ));
        assert!(should_verify_recycled_connection(
            Duration::from_millis(1),
            Duration::ZERO
        ));

        // Positive threshold skips SELECT 1 while recently active, verifies once idle >= threshold.
        let threshold = Duration::from_secs(5);
        assert!(!should_verify_recycled_connection(
            Duration::from_millis(10),
            threshold
        ));
        assert!(!should_verify_recycled_connection(
            Duration::from_millis(4_999),
            threshold
        ));
        assert!(should_verify_recycled_connection(
            Duration::from_secs(5),
            threshold
        ));
        assert!(should_verify_recycled_connection(
            Duration::from_secs(30),
            threshold
        ));
    }
}

#[cfg(test)]
mod tests;
