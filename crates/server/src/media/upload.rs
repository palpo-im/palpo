//! Publication of reserved uploads. Storage is written before publishing its
//! metadata. The media fence covers only the claim and the final publication;
//! the object write runs outside any transaction (see `coordination.rs`).

use std::time::{Duration, Instant};

use crate::core::{ServerName, UnixMillis, UserId};
use crate::data::media::{NewDbMetadata, UploadReservation};
use crate::{AppError, AppResult, MatrixError, data, storage};

/// A storage write slower than this fails the upload. It is far below
/// `CLAIM_LEASE`, so an abandoned write ends long before another attempt may
/// take over the claim and write the same object.
const WRITE_LIMIT: Duration = Duration::from_secs(10 * 60);
/// A claim older than this belongs to an attempt that died without releasing it.
const CLAIM_LEASE: Duration = Duration::from_secs(30 * 60);
const CLAIM_RETRY_MIN: Duration = Duration::from_millis(20);
const CLAIM_RETRY_MAX: Duration = Duration::from_millis(500);

fn authorize(
    reservation: Option<&UploadReservation>,
    owner: &UserId,
    started_at: UnixMillis,
) -> AppResult<()> {
    let reservation =
        reservation.ok_or_else(|| MatrixError::not_found("Media reservation not found"))?;
    if reservation.owner_id != owner {
        return Err(MatrixError::forbidden("Media belongs to another user", None).into());
    }
    if reservation.uploaded {
        return Err(MatrixError::cannot_overwrite_media("Media ID already has content").into());
    }
    if reservation.expires_at < started_at.0 as i64 {
        return Err(MatrixError::not_found("Media reservation expired").into());
    }
    Ok(())
}

pub(crate) async fn check_upload_reservation(
    server: &ServerName,
    media_id: &str,
    owner: &UserId,
    started_at: UnixMillis,
) -> AppResult<()> {
    let mut conn = data::connect();
    let reservation = data::media::upload_reservation(&mut conn, server, media_id).await?;
    authorize(reservation.as_ref(), owner, started_at)
}

pub(crate) async fn publish_reserved_upload(
    metadata: NewDbMetadata,
    payload: Vec<u8>,
    started_at: UnixMillis,
) -> AppResult<()> {
    let operator = storage::operator().clone();
    let storage_origin = super::effective_server_name(&metadata.origin_server).to_owned();
    // Once storage publication starts, finish even if the HTTP request is
    // cancelled. Otherwise the claim would stay held until its lease expires.
    tokio::spawn(async move {
        publish_with_operator(&operator, &storage_origin, metadata, &payload, started_at).await
    })
    .await
    .map_err(|error| AppError::internal(format!("media upload task failed: {error}")))?
}

async fn publish_with_operator(
    operator: &opendal::Operator,
    storage_origin: &str,
    metadata: NewDbMetadata,
    payload: &[u8],
    started_at: UnixMillis,
) -> AppResult<()> {
    let key = storage::media_key(storage_origin, &metadata.media_id);
    publish_with_write(operator, storage_origin, metadata, started_at, async {
        operator.write(&key, payload.to_vec()).await?;
        Ok(())
    })
    .await
}

async fn publish_with_write(
    operator: &opendal::Operator,
    storage_origin: &str,
    metadata: NewDbMetadata,
    started_at: UnixMillis,
    write: impl Future<Output = AppResult<()>>,
) -> AppResult<()> {
    let server = metadata.origin_server.clone();
    let media_id = metadata.media_id.clone();
    let owner = metadata
        .created_by
        .clone()
        .ok_or_else(|| AppError::internal("upload owner missing"))?;
    let token = uuid::Uuid::new_v4().to_string();

    // Claim the reservation. Another attempt for the same media ID (a client
    // retry, usually) is waited for, then re-evaluated: once it has published,
    // this one fails with M_CANNOT_OVERWRITE_MEDIA, as before.
    let waiting_since = Instant::now();
    let mut delay = CLAIM_RETRY_MIN;
    loop {
        let claimed = super::coordination::with_lock(&server, &media_id, async |conn| {
            // Never replace an already published object, including legacy metadata.
            if data::media::metadata_exists(conn, &server, &media_id).await? {
                return Err(
                    MatrixError::cannot_overwrite_media("Media ID already has content").into(),
                );
            }
            if data::media::deletion_pending(conn, &server, &media_id).await? {
                return Err(MatrixError::not_found("Media reservation not found").into());
            }
            let reservation =
                data::media::lock_upload_reservation(conn, &server, &media_id).await?;
            authorize(reservation.as_ref(), &owner, started_at)?;
            let now = UnixMillis::now();
            let stale_before = UnixMillis(now.0.saturating_sub(CLAIM_LEASE.as_millis() as u64));
            Ok(data::media::claim_upload_publication(
                conn,
                &server,
                &media_id,
                &token,
                now,
                stale_before,
            )
            .await?)
        })
        .await?;
        if claimed {
            break;
        }
        if waiting_since.elapsed() >= CLAIM_LEASE {
            return Err(AppError::internal(
                "another upload to this media ID is still in progress",
            ));
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(CLAIM_RETRY_MAX);
    }

    // Only the claim holder writes this key. A failed or crashed earlier attempt
    // can leave an unreferenced object here. It is not downloadable without
    // metadata and is overwritten by the next attempt.
    let written = tokio::time::timeout(WRITE_LIMIT, write)
        .await
        .unwrap_or_else(|_| Err(AppError::internal("media upload storage write timed out")));
    if let Err(error) = written {
        release_claim(&server, &media_id, &token).await;
        return Err(error);
    }

    enum Outcome {
        Published,
        Deleted,
        ClaimLost,
    }
    let outcome = super::coordination::with_lock(&server, &media_id, async |conn| {
        if data::media::deletion_pending(conn, &server, &media_id).await? {
            return Ok(Outcome::Deleted);
        }
        let reservation = data::media::lock_upload_reservation(conn, &server, &media_id).await?;
        // A deletion can finish while the write is in flight. Its final
        // transaction retires the reservation together with the marker.
        if reservation.is_none() {
            return Ok(Outcome::Deleted);
        }
        authorize(reservation.as_ref(), &owner, started_at)?;
        if data::media::complete_claimed_upload(conn, &metadata, &token).await? {
            Ok(Outcome::Published)
        } else {
            Ok(Outcome::ClaimLost)
        }
    })
    .await;
    match outcome {
        Ok(Outcome::Published) => Ok(()),
        Ok(Outcome::Deleted) => {
            // An earlier storage pass may have missed this write. Start a new
            // durable pass so failure leaves an ID for an administrator to retry,
            // even when the original pass already retired the reservation.
            super::coordination::delete_media(operator, storage_origin, &server, &media_id).await?;
            Err(MatrixError::not_found("Media reservation not found").into())
        }
        // Leave the object: it may already be the next claim holder's.
        Ok(Outcome::ClaimLost) => Err(AppError::internal("media upload claim expired")),
        // On an ambiguous commit failure the metadata may be published, so the
        // object stays. Releasing a claim that was consumed does nothing.
        Err(error) => {
            release_claim(&server, &media_id, &token).await;
            Err(error)
        }
    }
}

async fn release_claim(server: &ServerName, media_id: &str, token: &str) {
    if let Err(error) = data::media::release_upload_publication(server, media_id, token).await {
        tracing::warn!(%error, %server, media_id, "failed to release media upload claim");
    }
}

#[cfg(test)]
mod tests {
    use horme::RunQueryDsl;

    use super::*;

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
    async fn review_reserved_upload_serializes_and_recovers_storage_and_db_failures() {
        crate::test_database::init();
        let dir = tempfile::tempdir().unwrap();
        let operator = opendal::Operator::new(
            opendal::services::Fs::default().root(dir.path().to_str().unwrap()),
        )
        .unwrap();
        let server: crate::core::OwnedServerName = "media.example".try_into().unwrap();
        let owner: crate::core::OwnedUserId = "@owner:media.example".try_into().unwrap();
        let now = UnixMillis::now();
        let metadata = NewDbMetadata {
            media_id: "reserved".into(),
            origin_server: server.clone(),
            content_type: Some("text/plain".into()),
            disposition_type: Some("inline".into()),
            file_name: None,
            file_extension: None,
            file_size: 3,
            file_hash: None,
            created_by: Some(owner.clone()),
            created_at: now,
        };
        data::media::reserve_upload(&server, "reserved", &owner, UnixMillis(now.0 + 60_000))
            .await
            .unwrap();
        let bad = opendal::Operator::new(
            opendal::services::Fs::default().root(dir.path().join("blocked").to_str().unwrap()),
        )
        .unwrap();
        bad.write("media", b"file blocks storage directory".to_vec())
            .await
            .unwrap();
        assert!(
            publish_with_operator(&bad, "_", metadata.clone(), b"one", now)
                .await
                .is_err()
        );
        assert!(
            data::media::get_metadata(&server, "reserved")
                .await
                .unwrap()
                .is_none()
        );
        check_upload_reservation(&server, "reserved", &owner, now)
            .await
            .unwrap();

        // A DB failure after the object write must not publish a successful upload.
        diesel::sql_query("CREATE FUNCTION reject_media_upload() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected metadata failure'; END $$")
            .execute(&mut crate::data::db()).await.unwrap();
        diesel::sql_query("CREATE TRIGGER reject_media_upload BEFORE INSERT ON media_metadatas FOR EACH ROW EXECUTE FUNCTION reject_media_upload()")
            .execute(&mut crate::data::db()).await.unwrap();
        assert!(
            publish_with_operator(&operator, "_", metadata.clone(), b"old", now)
                .await
                .is_err()
        );
        assert!(
            data::media::get_metadata(&server, "reserved")
                .await
                .unwrap()
                .is_none()
        );
        check_upload_reservation(&server, "reserved", &owner, now)
            .await
            .unwrap();
        diesel::sql_query("DROP TRIGGER reject_media_upload ON media_metadatas")
            .execute(&mut crate::data::db())
            .await
            .unwrap();

        let (first, second) = tokio::join!(
            publish_with_operator(&operator, "_", metadata.clone(), b"one", now),
            publish_with_operator(&operator, "_", metadata, b"two", now),
        );
        assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
        let bytes = operator
            .read(&storage::media_key("_", "reserved"))
            .await
            .unwrap()
            .to_vec();
        assert_eq!(bytes, if first.is_ok() { b"one" } else { b"two" });
        let saved = data::media::get_metadata(&server, "reserved")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.created_by, Some(owner.clone()));
        assert_eq!(saved.file_size, bytes.len() as i64);
        assert!(
            check_upload_reservation(&server, "reserved", &owner, now)
                .await
                .is_err()
        );
    }

    /// A stalled storage write must hold neither the media fence nor a database
    /// transaction. Let a competing deletion finish before the write returns.
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_upload_storage_write_holds_no_fence_or_transaction() {
        use std::time::Duration;

        use crate::media::coordination::test_support::granted_fence_locks;

        crate::test_database::init();
        let dir = tempfile::tempdir().unwrap();
        let operator = opendal::Operator::new(
            opendal::services::Fs::default().root(dir.path().to_str().unwrap()),
        )
        .unwrap();
        let server: crate::core::OwnedServerName = "stalled-upload.test".try_into().unwrap();
        let owner: crate::core::OwnedUserId = "@owner:stalled-upload.test".try_into().unwrap();
        let media_id = format!("stalled-{}", uuid::Uuid::new_v4().simple());
        let now = UnixMillis::now();
        data::media::reserve_upload(&server, &media_id, &owner, UnixMillis(now.0 + 60_000))
            .await
            .unwrap();
        let metadata = NewDbMetadata {
            media_id: media_id.clone(),
            origin_server: server.clone(),
            content_type: Some("text/plain".into()),
            disposition_type: Some("inline".into()),
            file_name: None,
            file_extension: None,
            file_size: 7,
            file_hash: None,
            created_by: Some(owner.clone()),
            created_at: now,
        };
        let key = storage::media_key("_", &media_id);
        let result = publish_with_write(&operator, "_", metadata.clone(), now, async {
            assert_eq!(granted_fence_locks(&server, &media_id).await, 0);
            tokio::time::timeout(
                Duration::from_secs(2),
                crate::media::coordination::delete_media(&operator, "_", &server, &media_id),
            )
            .await
            .expect("a stalled write must not block a competing deletion")?;
            operator.write(&key, b"payload".to_vec()).await?;
            Ok(())
        })
        .await;
        assert!(result.unwrap_err().is_not_found());
        assert!(!operator.exists(&key).await.unwrap());
        assert!(
            data::media::get_metadata(&server, &media_id)
                .await
                .unwrap()
                .is_none()
        );

        // A late write can also fail to clean up. Leave no reservation or
        // metadata for the retry to rely on, just the durable deletion marker.
        let media_id = format!("late-cleanup-{}", uuid::Uuid::new_v4().simple());
        let key = storage::media_key("_", &media_id);
        let blocker = format!("{key}/blocker");
        data::media::reserve_upload(&server, &media_id, &owner, UnixMillis(now.0 + 60_000))
            .await
            .unwrap();
        let metadata = NewDbMetadata {
            media_id: media_id.clone(),
            ..metadata
        };
        let result = publish_with_write(&operator, "_", metadata, now, async {
            crate::media::coordination::delete_media(&operator, "_", &server, &media_id).await?;
            // A nonempty directory at the key makes the filesystem DELETE fail.
            operator.write(&blocker, b"block".to_vec()).await?;
            Ok(())
        })
        .await;
        assert!(!result.unwrap_err().is_not_found());
        assert!(
            data::media::upload_reservation(&mut data::connect(), &server, &media_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            data::media::deletion_pending(&mut data::connect(), &server, &media_id)
                .await
                .unwrap()
        );
        assert!(
            data::media::has_deletion_target(&server, &media_id)
                .await
                .unwrap()
        );
        operator
            .delete_with(&format!("{key}/"))
            .recursive(true)
            .await
            .unwrap();
        operator.write(&key, b"late".to_vec()).await.unwrap();
        crate::media::coordination::delete_media(&operator, "_", &server, &media_id)
            .await
            .unwrap();
        assert!(!operator.exists(&key).await.unwrap());
        assert!(
            !data::media::has_deletion_target(&server, &media_id)
                .await
                .unwrap()
        );
        assert!(
            !data::media::deletion_pending(&mut data::connect(), &server, &media_id)
                .await
                .unwrap()
        );
    }
}
