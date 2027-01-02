use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};

use crate::core::UnixMillis;
use crate::core::identifiers::*;
use crate::schema::*;
use crate::{DataResult, connect};

#[derive(Insertable, Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = media_metadatas)]
pub struct DbMetadata {
    pub id: i64,
    pub media_id: String,
    pub origin_server: OwnedServerName,
    pub content_type: Option<String>,
    pub disposition_type: Option<String>,
    pub file_name: Option<String>,
    pub file_extension: Option<String>,
    pub file_size: i64,
    pub file_hash: Option<String>,
    pub created_by: Option<OwnedUserId>,
    pub created_at: UnixMillis,
}
#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = media_metadatas)]
pub struct NewDbMetadata {
    pub media_id: String,
    pub origin_server: OwnedServerName,
    pub content_type: Option<String>,
    pub disposition_type: Option<String>,
    pub file_name: Option<String>,
    pub file_extension: Option<String>,
    pub file_size: i64,
    pub file_hash: Option<String>,
    pub created_by: Option<OwnedUserId>,
    pub created_at: UnixMillis,
}

#[derive(diesel::QueryableByName, Debug)]
pub struct UploadReservation {
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub owner_id: OwnedUserId,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub expires_at: i64,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    pub uploaded: bool,
}

pub async fn reserve_upload(
    server: &ServerName,
    media_id: &str,
    owner: &UserId,
    expires_at: UnixMillis,
) -> DataResult<()> {
    diesel::sql_query("INSERT INTO media_upload_reservations (origin_server, media_id, owner_id, expires_at) VALUES ($1, $2, $3, $4)")
        .bind::<diesel::sql_types::Text, _>(server.as_str())
        .bind::<diesel::sql_types::Text, _>(media_id)
        .bind::<diesel::sql_types::Text, _>(owner.as_str())
        .bind::<diesel::sql_types::BigInt, _>(expires_at.0 as i64)
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

/// Read a reservation without retaining a connection between business calls.
pub async fn upload_reservation(
    db: &mut impl horme::GetConnection<Connection = diesel_async::AsyncPgConnection>,
    server: &ServerName,
    media_id: &str,
) -> DataResult<Option<UploadReservation>> {
    read_upload_reservation(db, server, media_id, false).await
}

/// Hold the reservation row lock until the caller's transaction finishes.
pub async fn lock_upload_reservation(
    conn: &mut diesel_async::AsyncPgConnection,
    server: &ServerName,
    media_id: &str,
) -> DataResult<Option<UploadReservation>> {
    read_upload_reservation(conn, server, media_id, true).await
}

async fn read_upload_reservation(
    db: &mut impl horme::GetConnection<Connection = diesel_async::AsyncPgConnection>,
    server: &ServerName,
    media_id: &str,
    lock: bool,
) -> DataResult<Option<UploadReservation>> {
    let sql = if lock {
        "SELECT owner_id, expires_at, uploaded FROM media_upload_reservations WHERE origin_server=$1 AND media_id=$2 FOR UPDATE"
    } else {
        "SELECT owner_id, expires_at, uploaded FROM media_upload_reservations WHERE origin_server=$1 AND media_id=$2"
    };
    diesel::sql_query(sql)
        .bind::<diesel::sql_types::Text, _>(server.as_str())
        .bind::<diesel::sql_types::Text, _>(media_id)
        .get_result(db)
        .await
        .optional()
        .map_err(Into::into)
}

#[derive(diesel::QueryableByName)]
struct Found {
    #[diesel(sql_type = diesel::sql_types::Bool)]
    found: bool,
}

/// Claim a reserved upload for one publication attempt. Returns `false` while
/// another attempt holds a claim that started at or after `stale_before`.
/// The caller must hold the reservation row lock or the media fence.
pub async fn claim_upload_publication(
    conn: &mut diesel_async::AsyncPgConnection,
    server: &ServerName,
    media_id: &str,
    token: &str,
    now: UnixMillis,
    stale_before: UnixMillis,
) -> DataResult<bool> {
    let claimed = diesel::sql_query(
        "UPDATE media_upload_reservations SET publishing_token=$3, publishing_since=$4 \
         WHERE origin_server=$1 AND media_id=$2 AND NOT uploaded \
         AND (publishing_token IS NULL OR publishing_token=$3 OR publishing_since < $5)",
    )
    .bind::<diesel::sql_types::Text, _>(server.as_str())
    .bind::<diesel::sql_types::Text, _>(media_id)
    .bind::<diesel::sql_types::Text, _>(token)
    .bind::<diesel::sql_types::BigInt, _>(now.0 as i64)
    .bind::<diesel::sql_types::BigInt, _>(stale_before.0 as i64)
    .execute(conn)
    .await?;
    Ok(claimed == 1)
}

/// Publish an upload whose object was written under `token`'s claim. Returns
/// `false`, without writing anything, if the claim is no longer held.
pub async fn complete_claimed_upload(
    conn: &mut diesel_async::AsyncPgConnection,
    metadata: &NewDbMetadata,
    token: &str,
) -> DataResult<bool> {
    let finished = diesel::sql_query(
        "UPDATE media_upload_reservations \
         SET uploaded=TRUE, publishing_token=NULL, publishing_since=NULL \
         WHERE origin_server=$1 AND media_id=$2 AND publishing_token=$3 AND NOT uploaded",
    )
    .bind::<diesel::sql_types::Text, _>(metadata.origin_server.as_str())
    .bind::<diesel::sql_types::Text, _>(&metadata.media_id)
    .bind::<diesel::sql_types::Text, _>(token)
    .execute(&mut *conn)
    .await?;
    if finished != 1 {
        return Ok(false);
    }
    diesel::insert_into(media_metadatas::table)
        .values(metadata)
        .execute(conn)
        .await?;
    Ok(true)
}

/// Drop an unfinished claim so another attempt can publish without waiting for
/// the lease to expire. Releasing a claim that is no longer held does nothing.
pub async fn release_upload_publication(
    server: &ServerName,
    media_id: &str,
    token: &str,
) -> DataResult<()> {
    diesel::sql_query(
        "UPDATE media_upload_reservations SET publishing_token=NULL, publishing_since=NULL \
         WHERE origin_server=$1 AND media_id=$2 AND publishing_token=$3",
    )
    .bind::<diesel::sql_types::Text, _>(server.as_str())
    .bind::<diesel::sql_types::Text, _>(media_id)
    .bind::<diesel::sql_types::Text, _>(token)
    .execute(&mut crate::db())
    .await?;
    Ok(())
}

/// A failed cleanup can outlive both the metadata and the upload reservation.
pub async fn has_deletion_target(server: &ServerName, media_id: &str) -> DataResult<bool> {
    let row: Found = diesel::sql_query(
        "SELECT EXISTS (SELECT 1 FROM media_metadatas WHERE origin_server=$1 AND media_id=$2 \
         UNION ALL SELECT 1 FROM media_deletions WHERE origin_server=$1 AND media_id=$2) AS found",
    )
    .bind::<diesel::sql_types::Text, _>(server.as_str())
    .bind::<diesel::sql_types::Text, _>(media_id)
    .get_result(&mut crate::db())
    .await?;
    Ok(row.found)
}

/// Whether a deletion or retry is still pending.
pub async fn deletion_pending(
    conn: &mut impl horme::GetConnection<Connection = diesel_async::AsyncPgConnection>,
    server: &ServerName,
    media_id: &str,
) -> DataResult<bool> {
    let row: Found = diesel::sql_query(
        "SELECT EXISTS (SELECT 1 FROM media_deletions WHERE origin_server=$1 AND media_id=$2) AS found",
    )
    .bind::<diesel::sql_types::Text, _>(server.as_str())
    .bind::<diesel::sql_types::Text, _>(media_id)
    .get_result(conn)
    .await?;
    Ok(row.found)
}

/// Register a unique object ID before writing a thumbnail. Caller holds the media lock.
pub async fn claim_thumbnail(
    conn: &mut diesel_async::AsyncPgConnection,
    server: &ServerName,
    media_id: &str,
) -> DataResult<i64> {
    #[derive(diesel::QueryableByName)]
    struct Claim {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        thumbnail_id: i64,
    }
    let claim = diesel::sql_query(
        "INSERT INTO media_thumbnail_publications (origin_server, media_id, thumbnail_id) \
         VALUES ($1, $2, nextval(pg_get_serial_sequence('media_thumbnails', 'id'))) \
         RETURNING thumbnail_id",
    )
    .bind::<diesel::sql_types::Text, _>(server.as_str())
    .bind::<diesel::sql_types::Text, _>(media_id)
    .get_result::<Claim>(conn)
    .await?;
    Ok(claim.thumbnail_id)
}

/// Consume in the same transaction as the metadata insert. A missing claim
/// means deletion intervened, even if its marker has already been removed.
pub async fn take_thumbnail_claim(
    conn: &mut impl horme::GetConnection<Connection = diesel_async::AsyncPgConnection>,
    server: &ServerName,
    media_id: &str,
    id: i64,
) -> DataResult<bool> {
    let taken = diesel::sql_query(
        "DELETE FROM media_thumbnail_publications \
         WHERE origin_server=$1 AND media_id=$2 AND thumbnail_id=$3",
    )
    .bind::<diesel::sql_types::Text, _>(server.as_str())
    .bind::<diesel::sql_types::Text, _>(media_id)
    .bind::<diesel::sql_types::BigInt, _>(id)
    .execute(conn)
    .await?;
    Ok(taken == 1)
}

/// Revoke outstanding thumbnail writes before the storage pass. Each pass
/// gets its own ID so an older completion cannot retire a newer cleanup.
pub async fn begin_deletion(
    conn: &mut diesel_async::AsyncPgConnection,
    server: &ServerName,
    media_id: &str,
    started_at: UnixMillis,
    attempt_id: &str,
) -> DataResult<()> {
    let claimed = diesel::sql_query(
        "INSERT INTO media_deletions (origin_server, media_id, started_at, attempt_id) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (origin_server, media_id) DO UPDATE \
         SET started_at=EXCLUDED.started_at, attempt_id=EXCLUDED.attempt_id, \
             retry_active=FALSE, retry_after=NULL \
         WHERE NOT media_deletions.retry_active OR media_deletions.retry_after <= \
             floor(extract(epoch FROM statement_timestamp()) * 1000)::BIGINT",
    )
    .bind::<diesel::sql_types::Text, _>(server.as_str())
    .bind::<diesel::sql_types::Text, _>(media_id)
    .bind::<diesel::sql_types::BigInt, _>(started_at.0 as i64)
    .bind::<diesel::sql_types::Text, _>(attempt_id)
    .execute(&mut *conn)
    .await?;
    if claimed == 0 {
        return Err(crate::DataError::internal(
            "media deletion recovery in progress",
        ));
    }
    diesel::sql_query(
        "DELETE FROM media_thumbnail_publications WHERE origin_server=$1 AND media_id=$2",
    )
    .bind::<diesel::sql_types::Text, _>(server.as_str())
    .bind::<diesel::sql_types::Text, _>(media_id)
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(diesel::QueryableByName)]
pub struct DeletionRetry {
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub origin_server: OwnedServerName,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub media_id: String,
}

/// Claim exactly one existing marker. The row lock covers only this statement,
/// and an expired lease can be taken over after an interrupted storage pass.
pub async fn claim_deletion_retry(
    lease_ms: i64,
    attempt: &str,
) -> DataResult<Option<DeletionRetry>> {
    diesel::sql_query(
        "WITH clock AS (
            SELECT floor(extract(epoch FROM statement_timestamp()) * 1000)::BIGINT AS now_ms
         ), candidate AS (
            SELECT origin_server, media_id FROM media_deletions CROSS JOIN clock
            WHERE started_at <= now_ms - $1 AND (retry_after IS NULL OR retry_after <= now_ms)
            ORDER BY COALESCE(retry_after, started_at), origin_server, media_id
            LIMIT 1 FOR UPDATE OF media_deletions SKIP LOCKED
         )
         UPDATE media_deletions d
         SET attempt_id=$2, retry_active=TRUE, retry_after=now_ms + $1
         FROM candidate c CROSS JOIN clock
         WHERE d.origin_server=c.origin_server AND d.media_id=c.media_id
         RETURNING d.origin_server, d.media_id",
    )
    .bind::<diesel::sql_types::BigInt, _>(lease_ms)
    .bind::<diesel::sql_types::Text, _>(attempt)
    .get_result(&mut crate::db())
    .await
    .optional()
    .map_err(Into::into)
}

/// Permit an explicit retry after a failed storage pass while retaining the
/// delay before the next automatic attempt.
pub async fn release_deletion_retry(retry: &DeletionRetry, attempt: &str) -> DataResult<()> {
    diesel::sql_query(
        "UPDATE media_deletions SET retry_active=FALSE \
         WHERE origin_server=$1 AND media_id=$2 AND attempt_id=$3",
    )
    .bind::<diesel::sql_types::Text, _>(retry.origin_server.as_str())
    .bind::<diesel::sql_types::Text, _>(&retry.media_id)
    .bind::<diesel::sql_types::Text, _>(attempt)
    .execute(&mut crate::db())
    .await?;
    Ok(())
}

/// Remove the media's thumbnail rows, metadata and deletion marker atomically.
/// The caller must have removed the stored objects first.
pub async fn finish_deletion(
    conn: &mut diesel_async::AsyncPgConnection,
    server: &ServerName,
    media_id: &str,
    attempt_id: &str,
) -> DataResult<()> {
    let current = diesel::sql_query(
        "DELETE FROM media_deletions WHERE origin_server=$1 AND media_id=$2 AND attempt_id=$3",
    )
    .bind::<diesel::sql_types::Text, _>(server.as_str())
    .bind::<diesel::sql_types::Text, _>(media_id)
    .bind::<diesel::sql_types::Text, _>(attempt_id)
    .execute(&mut *conn)
    .await?;
    if current == 0 {
        return Ok(());
    }
    diesel::delete(
        media_thumbnails::table
            .filter(media_thumbnails::origin_server.eq(server))
            .filter(media_thumbnails::media_id.eq(media_id)),
    )
    .execute(&mut *conn)
    .await?;
    diesel::delete(
        media_metadatas::table
            .filter(media_metadatas::origin_server.eq(server))
            .filter(media_metadatas::media_id.eq(media_id)),
    )
    .execute(&mut *conn)
    .await?;
    // An outstanding upload must not publish after the marker is gone.
    // Keep spent reservations so their IDs still cannot be overwritten.
    diesel::sql_query(
        "DELETE FROM media_upload_reservations WHERE origin_server=$1 AND media_id=$2 AND NOT uploaded",
    )
    .bind::<diesel::sql_types::Text, _>(server.as_str())
    .bind::<diesel::sql_types::Text, _>(media_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Whether metadata for this media exists, read on the caller's connection.
pub async fn metadata_exists(
    conn: &mut diesel_async::AsyncPgConnection,
    server: &ServerName,
    media_id: &str,
) -> DataResult<bool> {
    diesel::select(diesel::dsl::exists(
        media_metadatas::table
            .filter(media_metadatas::origin_server.eq(server))
            .filter(media_metadatas::media_id.eq(media_id)),
    ))
    .get_result(conn)
    .await
    .map_err(Into::into)
}

/// List `(origin_server, media_id)` for every media item created by a user.
pub async fn list_media_created_by(user_id: &UserId) -> DataResult<Vec<(OwnedServerName, String)>> {
    media_metadatas::table
        .filter(media_metadatas::created_by.eq(user_id))
        .select((media_metadatas::origin_server, media_metadatas::media_id))
        .load::<(OwnedServerName, String)>(&mut crate::db())
        .await
        .map_err(Into::into)
}

pub async fn get_metadata(
    server_name: &ServerName,
    media_id: &str,
) -> DataResult<Option<DbMetadata>> {
    media_metadatas::table
        .filter(media_metadatas::media_id.eq(media_id))
        .filter(media_metadatas::origin_server.eq(server_name))
        .first::<DbMetadata>(&mut crate::db())
        .await
        .optional()
        .map_err(Into::into)
}

/// Remove metadata only, after the server storage service confirms object deletion.
/// Keep both tables atomic so a retry retains the thumbnail cleanup identities.
pub async fn delete_media(server_name: &ServerName, media_id: &str) -> DataResult<()> {
    connect()
        .transaction::<_, crate::DataError, _>(async |conn| {
            diesel::delete(
                media_thumbnails::table
                    .filter(media_thumbnails::media_id.eq(media_id))
                    .filter(media_thumbnails::origin_server.eq(server_name)),
            )
            .execute(conn)
            .await?;
            diesel::delete(
                media_metadatas::table
                    .filter(media_metadatas::media_id.eq(media_id))
                    .filter(media_metadatas::origin_server.eq(server_name)),
            )
            .execute(conn)
            .await?;
            Ok(())
        })
        .await?;
    Ok(())
}

#[derive(Insertable, Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = media_thumbnails)]
pub struct DbThumbnail {
    pub id: i64,
    pub media_id: String,
    pub origin_server: OwnedServerName,
    pub content_type: Option<String>,
    pub disposition_type: Option<String>,
    pub file_size: i64,
    pub width: i32,
    pub height: i32,
    pub resize_method: String,
    pub created_at: UnixMillis,
}
#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = media_thumbnails)]
pub struct NewDbThumbnail {
    pub media_id: String,
    pub origin_server: OwnedServerName,
    pub content_type: Option<String>,
    pub disposition_type: Option<String>,
    pub file_size: i64,
    pub width: i32,
    pub height: i32,
    pub resize_method: String,
    pub created_at: UnixMillis,
}

pub async fn get_thumbnail_by_dimension(
    origin_server: &ServerName,
    media_id: &str,
    width: u32,
    height: u32,
) -> DataResult<Option<DbThumbnail>> {
    get_thumbnail_by_dimension_and_method(origin_server, media_id, width, height, None).await
}

pub async fn get_thumbnail_by_dimension_and_method(
    origin_server: &ServerName,
    media_id: &str,
    width: u32,
    height: u32,
    resize_method: Option<&str>,
) -> DataResult<Option<DbThumbnail>> {
    let mut query = media_thumbnails::table
        .filter(media_thumbnails::origin_server.eq(origin_server))
        .filter(media_thumbnails::media_id.eq(media_id))
        .filter(media_thumbnails::width.eq(width as i32))
        .filter(media_thumbnails::height.eq(height as i32))
        .into_boxed();
    if let Some(method) = resize_method {
        query = query.filter(media_thumbnails::resize_method.eq(method));
    }
    query
        .first::<DbThumbnail>(&mut crate::db())
        .await
        .optional()
        .map_err(Into::into)
}

#[derive(Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = media_url_previews)]
pub struct DbUrlPreview {
    pub id: i64,
    pub url: String,
    pub og_title: Option<String>,
    pub og_type: Option<String>,
    pub og_url: Option<String>,
    pub og_description: Option<String>,
    pub og_image: Option<String>,
    pub image_size: Option<i64>,
    pub og_image_width: Option<i32>,
    pub og_image_height: Option<i32>,
    pub created_at: UnixMillis,
}

#[derive(Insertable, AsChangeset, Debug, Clone)]
#[diesel(table_name = media_url_previews)]
pub struct NewDbUrlPreview {
    pub url: String,
    pub og_title: Option<String>,
    pub og_type: Option<String>,
    pub og_url: Option<String>,
    pub og_description: Option<String>,
    pub og_image: Option<String>,
    pub image_size: Option<i64>,
    pub og_image_width: Option<i32>,
    pub og_image_height: Option<i32>,
    pub created_at: UnixMillis,
}

pub async fn get_url_preview(url: &str) -> DataResult<DbUrlPreview> {
    media_url_previews::table
        .filter(media_url_previews::url.eq(url))
        .first::<DbUrlPreview>(&mut crate::db())
        .await
        .map_err(Into::into)
}

pub async fn set_url_preview(preview: &NewDbUrlPreview) -> DataResult<()> {
    diesel::insert_into(media_url_previews::table)
        .values(preview)
        .on_conflict(media_url_previews::url)
        .do_update()
        .set(preview)
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

pub async fn insert_metadata(metadata: &NewDbMetadata) -> DataResult<()> {
    diesel::insert_into(media_metadatas::table)
        .values(metadata)
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

/// List media uploaded by a user with pagination
pub async fn list_media_by_user(
    user_id: &UserId,
    from: i64,
    limit: i64,
    order_by: Option<&str>,
    direction: Option<&str>,
) -> DataResult<(Vec<DbMetadata>, i64)> {
    // Get total count
    let total = media_metadatas::table
        .filter(media_metadatas::created_by.eq(user_id.as_str()))
        .count()
        .get_result::<i64>(&mut crate::db())
        .await?;

    // Build query with ordering
    let direction_desc = direction.map(|d| d == "b").unwrap_or(true);
    let mut query = media_metadatas::table
        .filter(media_metadatas::created_by.eq(user_id.as_str()))
        .into_boxed();

    query = match order_by {
        Some("media_id") => {
            if direction_desc {
                query.order(media_metadatas::media_id.desc())
            } else {
                query.order(media_metadatas::media_id.asc())
            }
        }
        Some("upload_name") => {
            if direction_desc {
                query.order(media_metadatas::file_name.desc())
            } else {
                query.order(media_metadatas::file_name.asc())
            }
        }
        Some("media_length") => {
            if direction_desc {
                query.order(media_metadatas::file_size.desc())
            } else {
                query.order(media_metadatas::file_size.asc())
            }
        }
        Some("media_type") => {
            if direction_desc {
                query.order(media_metadatas::content_type.desc())
            } else {
                query.order(media_metadatas::content_type.asc())
            }
        }
        _ => {
            // Default: created_ts
            if direction_desc {
                query.order(media_metadatas::created_at.desc())
            } else {
                query.order(media_metadatas::created_at.asc())
            }
        }
    };

    let media = query
        .offset(from)
        .limit(limit)
        .load::<DbMetadata>(&mut crate::db())
        .await?;

    Ok((media, total))
}

/// Delete multiple media items by their IDs
/// Returns the list of deleted media IDs and total count
pub async fn delete_media_by_ids(
    server_name: &ServerName,
    media_ids: &[String],
) -> DataResult<(Vec<String>, i64)> {
    let mut deleted = Vec::new();

    for media_id in media_ids {
        let rows = diesel::delete(
            media_metadatas::table
                .filter(media_metadatas::media_id.eq(media_id))
                .filter(media_metadatas::origin_server.eq(server_name)),
        )
        .execute(&mut crate::db())
        .await?;

        if rows > 0 {
            // Also delete thumbnails
            diesel::delete(
                media_thumbnails::table
                    .filter(media_thumbnails::media_id.eq(media_id))
                    .filter(media_thumbnails::origin_server.eq(server_name)),
            )
            .execute(&mut crate::db())
            .await?;
            deleted.push(media_id.clone());
        }
    }

    let total = deleted.len() as i64;
    Ok((deleted, total))
}

/// Purge old remote media cache (media from other servers)
/// Returns the count of deleted items
pub async fn purge_remote_media_cache(
    local_server: &ServerName,
    before_ts: i64,
) -> DataResult<i64> {
    let before_ts = UnixMillis(before_ts as u64);

    // Delete thumbnails first
    let deleted_thumbnails = diesel::delete(
        media_thumbnails::table
            .filter(media_thumbnails::origin_server.ne(local_server))
            .filter(media_thumbnails::created_at.lt(before_ts)),
    )
    .execute(&mut crate::db())
    .await? as i64;

    // Delete metadata
    let deleted_metadata = diesel::delete(
        media_metadatas::table
            .filter(media_metadatas::origin_server.ne(local_server))
            .filter(media_metadatas::created_at.lt(before_ts)),
    )
    .execute(&mut crate::db())
    .await? as i64;

    Ok(deleted_metadata + deleted_thumbnails)
}

/// Delete old local media before a timestamp and larger than size_gt
pub async fn delete_old_local_media(
    local_server: &ServerName,
    before_ts: i64,
    size_gt: i64,
) -> DataResult<(Vec<String>, i64)> {
    let before_ts = UnixMillis(before_ts as u64);

    // Get media IDs to delete
    let media_ids = media_metadatas::table
        .filter(media_metadatas::origin_server.eq(local_server))
        .filter(media_metadatas::created_at.lt(before_ts))
        .filter(media_metadatas::file_size.gt(size_gt))
        .select(media_metadatas::media_id)
        .load::<String>(&mut crate::db())
        .await?;

    if media_ids.is_empty() {
        return Ok((vec![], 0));
    }

    // Delete thumbnails
    diesel::delete(
        media_thumbnails::table
            .filter(media_thumbnails::origin_server.eq(local_server))
            .filter(media_thumbnails::media_id.eq_any(&media_ids)),
    )
    .execute(&mut crate::db())
    .await?;

    // Delete metadata
    diesel::delete(
        media_metadatas::table
            .filter(media_metadatas::origin_server.eq(local_server))
            .filter(media_metadatas::media_id.eq_any(&media_ids)),
    )
    .execute(&mut crate::db())
    .await?;

    let total = media_ids.len() as i64;
    Ok((media_ids, total))
}

#[derive(diesel::QueryableByName)]
pub struct UserMediaStatsRow {
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub user_id: String,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub media_count: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub media_length: i64,
}

pub async fn get_user_media_statistics(
    offset: i64,
    limit: i64,
    search_term: Option<&str>,
    order_by: Option<&str>,
    dir: Option<&str>,
) -> DataResult<(Vec<UserMediaStatsRow>, i64)> {
    let mut conn = crate::db();
    let order_col = match order_by {
        Some("media_count") => "media_count",
        _ => "media_length",
    };
    let order_dir = match dir {
        Some("f") => "ASC",
        _ => "DESC",
    };

    let (rows, total) = if let Some(term) = search_term {
        let like_pattern = format!("%{}%", term);

        let count_sql = "SELECT COUNT(*) AS count FROM (\
                SELECT created_by FROM media_metadatas \
                WHERE created_by IS NOT NULL AND created_by LIKE $1 \
                GROUP BY created_by\
            ) sub"
            .to_string();
        let total: i64 = diesel::sql_query(&count_sql)
            .bind::<diesel::sql_types::Text, _>(&like_pattern)
            .get_result::<CountResult>(&mut conn)
            .await?
            .count;

        let data_sql = format!(
            "SELECT created_by AS user_id, \
                COUNT(*) AS media_count, \
                COALESCE(SUM(file_size), 0) AS media_length \
            FROM media_metadatas \
            WHERE created_by IS NOT NULL AND created_by LIKE $1 \
            GROUP BY created_by \
            ORDER BY {} {} \
            LIMIT {} OFFSET {}",
            order_col, order_dir, limit, offset
        );
        let rows = diesel::sql_query(&data_sql)
            .bind::<diesel::sql_types::Text, _>(&like_pattern)
            .load::<UserMediaStatsRow>(&mut conn)
            .await?;
        (rows, total)
    } else {
        let count_sql = "SELECT COUNT(*) AS count FROM (\
                SELECT created_by FROM media_metadatas \
                WHERE created_by IS NOT NULL \
                GROUP BY created_by\
            ) sub";
        let total: i64 = diesel::sql_query(count_sql)
            .get_result::<CountResult>(&mut conn)
            .await?
            .count;

        let data_sql = format!(
            "SELECT created_by AS user_id, \
                COUNT(*) AS media_count, \
                COALESCE(SUM(file_size), 0) AS media_length \
            FROM media_metadatas \
            WHERE created_by IS NOT NULL \
            GROUP BY created_by \
            ORDER BY {} {} \
            LIMIT {} OFFSET {}",
            order_col, order_dir, limit, offset
        );
        let rows = diesel::sql_query(&data_sql)
            .load::<UserMediaStatsRow>(&mut conn)
            .await?;
        (rows, total)
    };

    Ok((rows, total))
}

#[derive(diesel::QueryableByName)]
struct CountResult {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    count: i64,
}
