//! Cross-instance fence for a media object's storage and metadata lifecycle.
//!
//! The fence is a PostgreSQL transaction-scoped advisory lock per media. It only
//! covers short, database-only sections. Object-storage I/O and image work never
//! run inside it, so a slow storage backend cannot keep a transaction or a pooled
//! connection open, and nobody waits on the fence for longer than a few queries.
//!
//! The sections are ordered so that storage I/O outside the fence stays safe:
//!
//! - Deletion first records a marker in `media_deletions` (fenced), then deletes the stored objects
//!   (unfenced), then removes the thumbnail rows, metadata and marker in one fenced transaction. A
//!   storage failure leaves metadata, rows and the marker in place, so the deletion can be retried.
//! - Thumbnail publication claims a fresh ID, writes the object outside the transaction, then
//!   consumes the claim when inserting the row. Deletion revokes the claims before removing
//!   objects. This also protects remote thumbnails with no original metadata on this server.
//! - Upload publication claims the reservation (fenced), writes the object (unfenced) and publishes
//!   the metadata only while the claim is still held (fenced). See `upload.rs`.
//!
//! Waiting never fails with a statement timeout and never pins a connection:
//! waiters in this process queue on an in-process mutex per media, and the
//! database lock is taken with `pg_try_advisory_xact_lock`, retried with backoff
//! between short transactions.
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use diesel_async::AsyncPgConnection;
use horme::RunQueryDsl;

use crate::core::{ServerName, UnixMillis};
use crate::utils::MutexMap;
use crate::{AppError, AppResult, MatrixError, data, storage};

const MEDIA_LOCK_NAMESPACE: i64 = 7_252_664_865;
const RETRY_MIN: Duration = Duration::from_millis(5);
const RETRY_MAX: Duration = Duration::from_millis(200);
/// Fenced sections are a few queries long. Reaching this means another instance
/// stopped while holding the lock in an open transaction; report it instead of
/// waiting for ever.
const WAIT_LIMIT: Duration = Duration::from_secs(300);
const DELETE_LIMIT: Duration = Duration::from_secs(10 * 60);
pub(super) const RETRY_LEASE: Duration = Duration::from_secs(30 * 60);

static LOCAL_FENCES: LazyLock<MutexMap<String, ()>> = LazyLock::new(MutexMap::new);

fn fence_key(origin: &ServerName, media_id: &str) -> String {
    format!("{}:{origin}{media_id}", origin.as_str().len())
}

#[derive(diesel::QueryableByName)]
struct Acquired {
    #[diesel(sql_type = diesel::sql_types::Bool)]
    acquired: bool,
}

/// Run `operation` in a transaction on a coordination connection that holds this
/// media's fence. `operation` must only run database statements on the given
/// connection: anything slow inside it delays every other user of the fence.
pub(super) async fn with_lock<T, F>(
    origin: &ServerName,
    media_id: &str,
    operation: F,
) -> AppResult<T>
where
    for<'r> F: AsyncFnOnce(&'r mut AsyncPgConnection) -> AppResult<T>
        + horme::TransactionCallback<&'r mut AsyncPgConnection, AppResult<T>>
        + Send,
    T: Send,
{
    let key = fence_key(origin, media_id);
    let _local = LOCAL_FENCES.lock(key.as_str()).await;
    let started = Instant::now();
    let mut delay = RETRY_MIN;
    let mut operation = Some(operation);
    loop {
        let mut connection = data::coordination_connect();
        let result = connection
            .transaction::<_, AppError, _>(async |connection| {
                let lock = diesel::sql_query(
                    "SELECT pg_try_advisory_xact_lock(hashtextextended($1, $2)) AS acquired",
                )
                .bind::<diesel::sql_types::Text, _>(&key)
                .bind::<diesel::sql_types::BigInt, _>(MEDIA_LOCK_NAMESPACE)
                .get_result::<Acquired>(&mut *connection)
                .await?;
                if !lock.acquired {
                    return Ok(None);
                }
                let operation = operation
                    .take()
                    .expect("media fence operation runs at most once");
                operation(connection).await.map(Some)
            })
            .await?;
        if let Some(result) = result {
            return Ok(result);
        }
        if started.elapsed() >= WAIT_LIMIT {
            return Err(AppError::internal(
                "media is locked by another instance for too long",
            ));
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(RETRY_MAX);
    }
}

/// Delete a media's stored objects, then its thumbnail rows and metadata.
/// Storage failures propagate before any metadata is discarded; retrying after an
/// error or restart is idempotent.
pub(super) async fn delete_media(
    operator: &opendal::Operator,
    storage_origin: &str,
    server_name: &ServerName,
    media_id: &str,
) -> AppResult<()> {
    let attempt = begin_deletion(server_name, media_id).await?;
    complete_deletion(operator, storage_origin, server_name, media_id, &attempt).await
}

async fn complete_deletion(
    operator: &opendal::Operator,
    storage_origin: &str,
    server_name: &ServerName,
    media_id: &str,
    attempt: &str,
) -> AppResult<()> {
    // Bound both foreground and recovery storage passes well below takeover.
    tokio::time::timeout(
        DELETE_LIMIT,
        delete_objects(operator, storage_origin, server_name, media_id),
    )
    .await
    .map_err(|_| AppError::internal("media deletion storage pass timed out"))??;
    finish_deletion(server_name, media_id, attempt).await
}

/// Claim one marker at a time so leases never run down while waiting for
/// earlier items. The marker already blocks new publications and the original
/// deletion revoked thumbnail claims. Never recreate a completed marker here.
pub(super) async fn recover_deletions(
    operator: &opendal::Operator,
    local: &ServerName,
    limit: usize,
) -> AppResult<usize> {
    let mut completed = 0;
    let mut failure = None;
    for _ in 0..limit {
        let attempt = uuid::Uuid::new_v4().to_string();
        let Some(retry) =
            data::media::claim_deletion_retry(RETRY_LEASE.as_millis() as i64, &attempt).await?
        else {
            break;
        };
        let server = &retry.origin_server;
        let origin = if server.as_str() == local.as_str() {
            "_"
        } else {
            server.as_str()
        };
        // Recovery reads durable IDs rather than a validated request path.
        let result = if matches!(retry.media_id.as_str(), "" | "." | "..")
            || retry.media_id.contains(['/', '\\', '\0'])
        {
            Err(AppError::internal("invalid stored media ID"))
        } else {
            complete_deletion(operator, origin, server, &retry.media_id, &attempt).await
        };
        if let Err(error) = result {
            data::media::release_deletion_retry(&retry, &attempt).await?;
            failure = Some(error);
        } else {
            completed += 1;
        }
    }
    failure.map_or(Ok(completed), Err)
}

/// From here on, publications of this media are refused.
pub(super) async fn begin_deletion(server_name: &ServerName, media_id: &str) -> AppResult<String> {
    let attempt = uuid::Uuid::new_v4().to_string();
    with_lock(server_name, media_id, async |connection| {
        data::media::begin_deletion(
            connection,
            server_name,
            media_id,
            UnixMillis::now(),
            &attempt,
        )
        .await?;
        Ok(attempt)
    })
    .await
}

pub(super) async fn finish_deletion(
    server_name: &ServerName,
    media_id: &str,
    attempt: &str,
) -> AppResult<()> {
    with_lock(server_name, media_id, async |connection| {
        data::media::finish_deletion(connection, server_name, media_id, attempt).await?;
        Ok(())
    })
    .await
}

/// Whether a publication may insert rows for this media. Fenced callers only.
pub(super) async fn publication_allowed(
    connection: &mut AsyncPgConnection,
    server_name: &ServerName,
    media_id: &str,
    require_original: bool,
) -> AppResult<bool> {
    if data::media::deletion_pending(connection, server_name, media_id).await? {
        return Ok(false);
    }
    if require_original && !data::media::metadata_exists(connection, server_name, media_id).await? {
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn deleted_error() -> AppError {
    MatrixError::not_found("Original media was deleted before thumbnail publication.").into()
}

/// Storage half of a deletion. Runs outside the fence, after `begin_deletion`.
async fn delete_objects(
    operator: &opendal::Operator,
    storage_origin: &str,
    server_name: &ServerName,
    media_id: &str,
) -> AppResult<()> {
    use diesel::{ExpressionMethods, QueryDsl};

    use crate::data::schema::*;

    // Include objects left unreferenced by interrupted thumbnail publication.
    let key = storage::media_key(storage_origin, media_id);
    operator
        .delete_with(&format!("{key}.thumbnails/"))
        .recursive(true)
        .await?;
    // Older federation code stored dimension-keyed files. Delete only dimensions
    // represented in this media's rows, never an arbitrary media-ID prefix.
    // No new rows appear once the deletion marker exists.
    let dimensions = media_thumbnails::table
        .filter(media_thumbnails::origin_server.eq(server_name))
        .filter(media_thumbnails::media_id.eq(media_id))
        .select((media_thumbnails::width, media_thumbnails::height))
        .distinct()
        .load::<(i32, i32)>(&mut crate::data::db())
        .await?;
    for (width, height) in dimensions {
        let legacy_id = format!("{media_id}.{width}x{height}");
        // A legitimate separately uploaded media ID takes precedence over an
        // ambiguous old cache filename.
        if data::media::get_metadata(server_name, &legacy_id)
            .await?
            .is_none()
        {
            operator
                .delete(&storage::media_key(storage_origin, &legacy_id))
                .await?;
        }
    }
    operator.delete(&key).await?;
    Ok(())
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;

    /// Hold the fence the way another instance would: a separate connection in an
    /// open transaction, without this process's in-process mutex.
    pub(in crate::media) async fn hold_fence_elsewhere(
        origin: crate::core::OwnedServerName,
        media_id: String,
        hold: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let holder = tokio::spawn(async move {
            data::connect()
                .transaction::<_, AppError, _>(async |connection| {
                    diesel::sql_query("SELECT pg_advisory_xact_lock(hashtextextended($1, $2))")
                        .bind::<diesel::sql_types::Text, _>(fence_key(&origin, &media_id))
                        .bind::<diesel::sql_types::BigInt, _>(MEDIA_LOCK_NAMESPACE)
                        .execute(&mut *connection)
                        .await?;
                    let _ = locked_tx.send(());
                    tokio::time::sleep(hold).await;
                    Ok(())
                })
                .await
                .unwrap();
        });
        locked_rx.await.unwrap();
        holder
    }

    /// Advisory locks on this media's fence currently granted to any session.
    pub(in crate::media) async fn granted_fence_locks(origin: &ServerName, media_id: &str) -> i64 {
        #[derive(diesel::QueryableByName)]
        struct Count {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            count: i64,
        }
        diesel::sql_query(
            "SELECT COUNT(*) AS count FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND objsubid = 1 \
             AND ((classid::bigint << 32) | objid::bigint) = hashtextextended($1, $2)",
        )
        .bind::<diesel::sql_types::Text, _>(fence_key(origin, media_id))
        .bind::<diesel::sql_types::BigInt, _>(MEDIA_LOCK_NAMESPACE)
        .get_result::<Count>(&mut data::db())
        .await
        .unwrap()
        .count
    }
}

#[cfg(test)]
mod database_media_fence_tests {
    use super::test_support::*;
    use super::*;

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_media_fence_waits_past_statement_timeout_without_failing() {
        crate::test_database::init();
        let origin = crate::core::OwnedServerName::try_from("fence-wait.test").unwrap();
        let media_id = format!("fence-wait-{}", uuid::Uuid::new_v4());
        // The test pool's statement_timeout is 5 s. A blocking advisory lock
        // statement would be cancelled; the fence must keep waiting instead.
        let hold = Duration::from_millis(6_500);
        let started = Instant::now();
        let holder = hold_fence_elsewhere(origin.clone(), media_id.clone(), hold).await;
        let entered = with_lock(&origin, &media_id, async |_connection| Ok(Instant::now()))
            .await
            .expect("waiting on another holder must not fail");
        holder.await.unwrap();
        assert!(
            entered.duration_since(started) >= hold,
            "fence entered while another instance held it"
        );
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_media_fence_waiters_do_not_pin_coordination_connections() {
        crate::test_database::init();
        let origin = crate::core::OwnedServerName::try_from("fence-pool.test").unwrap();
        let media_id = format!("fence-pool-{}", uuid::Uuid::new_v4());
        let holder =
            hold_fence_elsewhere(origin.clone(), media_id.clone(), Duration::from_secs(2)).await;
        let waiters = (0..8)
            .map(|_| {
                let (origin, media_id) = (origin.clone(), media_id.clone());
                tokio::spawn(async move {
                    with_lock(&origin, &media_id, async |_connection| Ok(())).await
                })
            })
            .collect::<Vec<_>>();
        tokio::time::sleep(Duration::from_millis(300)).await;
        // The test pool has two coordination connections. Waiters for a busy
        // fence must leave them available to unrelated coordinated work.
        let other = format!("fence-pool-other-{}", uuid::Uuid::new_v4());
        tokio::time::timeout(
            Duration::from_secs(1),
            with_lock(&origin, &other, async |_connection| Ok(())),
        )
        .await
        .expect("an unrelated fence must not queue behind waiters")
        .unwrap();
        for waiter in waiters {
            waiter.await.unwrap().unwrap();
        }
        holder.await.unwrap();
    }
}
