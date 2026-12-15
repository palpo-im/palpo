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
        self.inner.create().await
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
