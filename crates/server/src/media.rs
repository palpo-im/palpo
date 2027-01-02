mod coordination;
mod upload;
pub(crate) use upload::{check_upload_reservation, publish_reserved_upload};
mod preview;
mod remote;
pub(crate) mod thumbnail;
use std::cmp;
use std::num::Saturating;

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
pub use preview::*;
pub use remote::*;

use crate::core::http_headers::ContentDisposition;
use crate::core::media::ResizeMethod;
use crate::core::{Mxc, OwnedMxcUri, ServerName, UnixMillis, UserId};
use crate::data::media::{DbThumbnail, NewDbThumbnail};
use crate::data::schema::*;
use crate::{AppResult, config, data, storage};

#[derive(Debug)]
pub struct FileMeta {
    pub content: Option<Vec<u8>>,
    pub content_type: Option<String>,
    pub content_disposition: Option<ContentDisposition>,
}

/// Dimension specification for a thumbnail.
#[derive(Debug)]
pub struct Dimension {
    pub width: u32,
    pub height: u32,
    pub method: ResizeMethod,
}

impl Dimension {
    /// Instantiate a Dim with optional method
    #[inline]
    #[must_use]
    pub fn new(width: u32, height: u32, method: Option<ResizeMethod>) -> Self {
        Self {
            width,
            height,
            method: method.unwrap_or(ResizeMethod::Scale),
        }
    }

    pub fn scaled(&self, image: &Self) -> AppResult<Self> {
        let image_width = image.width;
        let image_height = image.height;

        let width = cmp::min(self.width, image_width);
        let height = cmp::min(self.height, image_height);

        let use_width = Saturating(width) * Saturating(image_height)
            < Saturating(height) * Saturating(image_width);

        let x = if use_width {
            let dividend = (Saturating(height) * Saturating(image_width)).0;
            dividend / image_height
        } else {
            width
        };

        let y = if !use_width {
            let dividend = (Saturating(width) * Saturating(image_height)).0;
            dividend / image_width
        } else {
            height
        };

        Ok(Self {
            width: x,
            height: y,
            method: ResizeMethod::Scale,
        })
    }

    /// Returns width, height of the thumbnail and whether it should be cropped.
    /// Returns None when the server should send the original file.
    /// Ignores the input Method.
    #[must_use]
    pub fn normalized(&self) -> Self {
        match (self.width, self.height) {
            (0..=32, 0..=32) => Self::new(32, 32, Some(ResizeMethod::Crop)),
            (0..=96, 0..=96) => Self::new(96, 96, Some(ResizeMethod::Crop)),
            (0..=320, 0..=240) => Self::new(320, 240, Some(ResizeMethod::Scale)),
            (0..=640, 0..=480) => Self::new(640, 480, Some(ResizeMethod::Scale)),
            (0..=800, 0..=600) => Self::new(800, 600, Some(ResizeMethod::Scale)),
            _ => Self::default(),
        }
    }

    /// Returns true if the method is Crop.
    #[inline]
    #[must_use]
    pub fn crop(&self) -> bool {
        self.method == ResizeMethod::Crop
    }
}

impl Default for Dimension {
    #[inline]
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            method: ResizeMethod::Scale,
        }
    }
}

/// Resolve the effective server_name string used in storage keys.
fn effective_server_name(server_name: &ServerName) -> &str {
    if server_name == config::server_name() {
        "_"
    } else {
        server_name.as_str()
    }
}

/// Build the storage key for a media file.
pub fn media_storage_key(server_name: &ServerName, media_id: &str) -> String {
    storage::media_key(effective_server_name(server_name), media_id)
}

pub(crate) fn start_deletion_recovery() {
    crate::supervisor::spawn_periodic(
        "media_deletion_recovery",
        std::time::Duration::from_secs(60),
        true,
        || async {
            if let Err(error) =
                coordination::recover_deletions(storage::operator(), config::server_name(), 16)
                    .await
            {
                tracing::warn!(?error, "media deletion recovery incomplete");
            }
        },
    );
}

/// Delete stored objects before discarding the metadata needed for retry.
/// Storage failures propagate; retrying after an error or restart is idempotent.
pub async fn delete_media(server_name: &ServerName, media_id: &str) -> AppResult<()> {
    delete_media_with_operator(
        storage::operator(),
        effective_server_name(server_name),
        server_name,
        media_id,
    )
    .await
}

async fn delete_media_with_operator(
    operator: &opendal::Operator,
    storage_origin: &str,
    server_name: &ServerName,
    media_id: &str,
) -> AppResult<()> {
    coordination::delete_media(operator, storage_origin, server_name, media_id).await
}

pub async fn delete_media_by_ids(
    server_name: &ServerName,
    media_ids: &[String],
) -> AppResult<(Vec<String>, i64)> {
    let mut deleted = Vec::new();
    for media_id in media_ids {
        if data::media::has_deletion_target(server_name, media_id).await? {
            delete_media(server_name, media_id).await?;
            deleted.push(media_id.clone());
        }
    }
    let total = deleted.len() as i64;
    Ok((deleted, total))
}

/// Protect retained user and room avatars. Historical room avatars are retained
/// conservatively: deleting them would also break profile rendering of old events.
async fn protected_profile_media() -> AppResult<std::collections::HashSet<String>> {
    #[derive(diesel::QueryableByName)]
    struct Reference {
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        url: Option<String>,
    }
    let rows = diesel::sql_query(
        "SELECT avatar_url AS url FROM user_profiles WHERE avatar_url IS NOT NULL UNION SELECT avatar_url AS url FROM room_users WHERE avatar_url IS NOT NULL UNION SELECT d.json_data->'content'->>'url' AS url FROM event_datas d JOIN events e ON e.id=d.event_id WHERE e.ty='m.room.avatar' AND e.state_key='' AND NOT e.is_outlier AND NOT e.is_rejected AND NOT e.soft_failed"
    ).load::<Reference>(&mut data::db()).await?;
    Ok(rows.into_iter().filter_map(|row| row.url).collect())
}

pub async fn delete_old_local_media(
    server_name: &ServerName,
    before_ts: i64,
    size_gt: i64,
    keep_profiles: bool,
) -> AppResult<(Vec<String>, i64)> {
    let protected = if keep_profiles {
        protected_profile_media().await?
    } else {
        Default::default()
    };
    let mut media_ids = media_metadatas::table
        .filter(media_metadatas::origin_server.eq(server_name))
        .filter(media_metadatas::created_at.lt(UnixMillis(before_ts as u64)))
        .filter(media_metadatas::file_size.gt(size_gt))
        .select(media_metadatas::media_id)
        .load::<String>(&mut crate::data::db())
        .await?;
    media_ids.retain(|id| !protected.contains(&format!("mxc://{server_name}/{id}")));
    delete_media_by_ids(server_name, &media_ids).await
}

pub async fn purge_remote_media_cache(local_server: &ServerName, before_ts: i64) -> AppResult<i64> {
    let originals = media_metadatas::table
        .filter(media_metadatas::origin_server.ne(local_server))
        .filter(media_metadatas::created_at.lt(UnixMillis(before_ts as u64)))
        .select((media_metadatas::origin_server, media_metadatas::media_id))
        .load::<(crate::core::OwnedServerName, String)>(&mut crate::data::db())
        .await?;
    let mut deleted = 0;
    for (origin, media_id) in originals {
        delete_media(&origin, &media_id).await?;
        deleted += 1;
    }
    // Old thumbnails of newer originals can be evicted without removing the original.
    let thumbnails = media_thumbnails::table
        .filter(media_thumbnails::origin_server.ne(local_server))
        .filter(media_thumbnails::created_at.lt(UnixMillis(before_ts as u64)))
        .load::<data::media::DbThumbnail>(&mut crate::data::db())
        .await?;
    for thumbnail in thumbnails {
        // No fence: the object key belongs to this row's ID alone, and a row whose
        // object is already gone is discarded by `validate_cached_thumbnail`.
        let key =
            thumbnail_storage_key(&thumbnail.origin_server, &thumbnail.media_id, thumbnail.id);
        storage::delete(&key).await?;
        let legacy_id = format!(
            "{}.{}x{}",
            thumbnail.media_id, thumbnail.width, thumbnail.height
        );
        if data::media::get_metadata(&thumbnail.origin_server, &legacy_id)
            .await?
            .is_none()
        {
            storage::delete(&media_storage_key(&thumbnail.origin_server, &legacy_id)).await?;
        }
        diesel::delete(media_thumbnails::table.filter(media_thumbnails::id.eq(thumbnail.id)))
            .execute(&mut crate::data::db())
            .await?;
        deleted += 1;
    }
    Ok(deleted)
}

/// Returns width, height of the thumbnail and whether it should be cropped. Returns None when
/// the server should send the original file.
pub fn thumbnail_properties(width: u32, height: u32) -> Option<(u32, u32, bool)> {
    match (width, height) {
        (0..=32, 0..=32) => Some((32, 32, true)),
        (0..=96, 0..=96) => Some((96, 96, true)),
        (0..=320, 0..=240) => Some((320, 240, false)),
        (0..=640, 0..=480) => Some((640, 480, false)),
        (0..=800, 0..=600) => Some((800, 600, false)),
        _ => None,
    }
}

const REMOTE_CROP_CACHE_BUCKETS: &[(u32, u32)] = &[
    (32, 32),
    (96, 96),
    (320, 240),
    (320, 320),
    (640, 480),
    (640, 640),
    (800, 600),
    (800, 800),
];

/// Normalize remote thumbnail dimensions while preserving the requested aspect
/// ratio for explicit `crop` requests. Returns `(dimension, persist_to_cache)`
/// so custom non-bucket crop ratios never amplify persistent disk cache rows.
pub fn normalize_remote_thumbnail_dimension(
    width: u32,
    height: u32,
    method: Option<&ResizeMethod>,
) -> (Dimension, bool) {
    if matches!(method, Some(ResizeMethod::Crop)) {
        if width > 0 && height > 0 {
            if let Some(&(bw, bh)) = REMOTE_CROP_CACHE_BUCKETS.iter().find(|&&(bw, bh)| {
                bw >= width
                    && bh >= height
                    && u64::from(width) * u64::from(bh) == u64::from(height) * u64::from(bw)
            }) {
                return (Dimension::new(bw, bh, Some(ResizeMethod::Crop)), true);
            }
            if let Some(&(bw, bh)) = REMOTE_CROP_CACHE_BUCKETS.iter().rev().find(|&&(bw, bh)| {
                u64::from(width) * u64::from(bh) == u64::from(height) * u64::from(bw)
            }) {
                return (Dimension::new(bw, bh, Some(ResizeMethod::Crop)), true);
            }
        }
        return (
            Dimension::new(width, height, Some(ResizeMethod::Crop)),
            false,
        );
    }

    let (norm_w, norm_h, default_crop) =
        thumbnail_properties(width, height).unwrap_or((800, 600, false));
    let resolved_method = method.cloned().unwrap_or(if default_crop {
        ResizeMethod::Crop
    } else {
        ResizeMethod::Scale
    });
    (Dimension::new(norm_w, norm_h, Some(resolved_method)), true)
}

/// Upper bound on `width` / `height` accepted from a thumbnail request.
///
/// `ThumbnailReqArgs::{width,height}` are `u32`, which means a remote can
/// ask for `4_294_967_295 x 4_294_967_295` and the server will at least
/// do a database lookup with those values before falling back. Clamp the
/// request at the boundary so neither the DB nor the image decoder has
/// to defend against absurd inputs.
pub const MAX_THUMBNAIL_DIMENSION: u32 = 2048;

/// Upper bound on `media_id` byte length accepted at HTTP boundaries.
pub const MAX_MEDIA_ID_LEN: usize = 255;

/// Validate an incoming `media_id` path segment so it cannot contain URL or
/// storage traversal characters (`/`, `\`, `?`, `#`, `%`, `.` or `..`).
pub fn validate_media_id(media_id: &str) -> AppResult<()> {
    if media_id.is_empty()
        || media_id.len() > MAX_MEDIA_ID_LEN
        || media_id == "."
        || media_id == ".."
        || !media_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
    {
        return Err(crate::MatrixError::invalid_param("Invalid media ID.").into());
    }
    Ok(())
}

/// Reject custom/unrecognized thumbnail resize methods so callers cannot
/// multiply cache rows with arbitrary strings.
pub fn validate_resize_method(method: Option<&crate::core::media::ResizeMethod>) -> AppResult<()> {
    if matches!(method, Some(crate::core::media::ResizeMethod::_Custom(_))) {
        return Err(
            crate::MatrixError::invalid_param("Unsupported thumbnail resize method.").into(),
        );
    }
    Ok(())
}

/// Reject thumbnail requests whose declared width or height is implausibly
/// large. Returns `Err(M_INVALID_PARAM)` if either dimension exceeds
/// [`MAX_THUMBNAIL_DIMENSION`].
pub fn validate_thumbnail_dimensions(width: u32, height: u32) -> AppResult<()> {
    if width > MAX_THUMBNAIL_DIMENSION || height > MAX_THUMBNAIL_DIMENSION {
        return Err(crate::MatrixError::invalid_param(format!(
            "thumbnail dimensions must be <= {MAX_THUMBNAIL_DIMENSION} \
             (requested {width}x{height})"
        ))
        .into());
    }
    Ok(())
}

pub async fn get_all_mxcs() -> AppResult<Vec<OwnedMxcUri>> {
    let mxcs = media_metadatas::table
        .select((media_metadatas::origin_server, media_metadatas::media_id))
        .load::<(String, String)>(&mut crate::data::db())
        .await?
        .into_iter()
        .map(|(origin_server, media_id)| {
            OwnedMxcUri::from(format!("mxc://{origin_server}/{media_id}"))
        })
        .collect();
    Ok(mxcs)
}

/// Save or replaces a file thumbnail.
#[allow(clippy::too_many_arguments)]
pub async fn save_thumbnail(
    mxc: &Mxc<'_>,
    _user: Option<&UserId>,
    content_type: Option<&str>,
    content_disposition: Option<&ContentDisposition>,
    dim: &Dimension,
    file: &[u8],
) -> AppResult<()> {
    let db_thumbnail = NewDbThumbnail {
        media_id: mxc.media_id.to_owned(),
        origin_server: mxc.server_name.to_owned(),
        content_type: content_type.map(|c| c.to_owned()),
        disposition_type: content_disposition.map(|d| d.to_string()),
        file_size: file.len() as i64,
        width: dim.width as i32,
        height: dim.height as i32,
        resize_method: dim.method.to_string(),
        created_at: UnixMillis::now(),
    };
    publish_thumbnail(db_thumbnail, file).await?;

    Ok(())
}

/// Build the storage key for a thumbnail file.
pub fn thumbnail_storage_key(
    server_name: &ServerName,
    media_id: &str,
    thumbnail_id: i64,
) -> String {
    storage::thumbnail_key(effective_server_name(server_name), media_id, thumbnail_id)
}

pub async fn save_thumbnail_file(
    server_name: &ServerName,
    media_id: &str,
    thumbnail_id: i64,
    file: &[u8],
) -> AppResult<String> {
    let key = thumbnail_storage_key(server_name, media_id, thumbnail_id);
    storage::write(&key, file).await?;
    Ok(key)
}

/// Missing cache objects from interrupted older writes must not remain cache hits.
pub async fn cached_thumbnail(
    origin: &ServerName,
    media_id: &str,
    width: u32,
    height: u32,
) -> AppResult<Option<DbThumbnail>> {
    cached_thumbnail_with_method(origin, media_id, width, height, None).await
}

pub async fn cached_thumbnail_with_method(
    origin: &ServerName,
    media_id: &str,
    width: u32,
    height: u32,
    resize_method: Option<&str>,
) -> AppResult<Option<DbThumbnail>> {
    let Some(thumbnail) = data::media::get_thumbnail_by_dimension_and_method(
        origin,
        media_id,
        width,
        height,
        resize_method,
    )
    .await?
    else {
        return Ok(None);
    };
    validate_cached_thumbnail(
        storage::operator(),
        effective_server_name(origin),
        thumbnail,
    )
    .await
}

async fn validate_cached_thumbnail(
    operator: &opendal::Operator,
    storage_origin: &str,
    thumbnail: DbThumbnail,
) -> AppResult<Option<DbThumbnail>> {
    // No fence: publishers write a thumbnail's object before inserting its row and
    // never reuse an ID, so a row whose object is missing can only be stale or
    // already being deleted. Removing exactly that row is always safe.
    let key = storage::thumbnail_key(storage_origin, &thumbnail.media_id, thumbnail.id);
    if operator.exists(&key).await? {
        return Ok(Some(thumbnail));
    }
    // Only NotFound invalidates metadata. Permission/network errors propagate above.
    diesel::delete(media_thumbnails::table.filter(media_thumbnails::id.eq(thumbnail.id)))
        .execute(&mut crate::data::db())
        .await?;
    Ok(None)
}

pub(crate) async fn publish_thumbnail(record: NewDbThumbnail, bytes: &[u8]) -> AppResult<i64> {
    let storage_origin = effective_server_name(&record.origin_server).to_owned();
    let require_original = record.origin_server.as_str() == config::server_name().as_str();
    publish_thumbnail_with_operator(
        storage::operator(),
        &storage_origin,
        record,
        bytes,
        require_original,
    )
    .await
}

enum Publication {
    Inserted(i64),
    Conflict,
    Refused,
}

async fn claim_thumbnail(
    origin: &ServerName,
    media_id: &str,
    require_original: bool,
) -> AppResult<i64> {
    coordination::with_lock(origin, media_id, async |conn| {
        if !coordination::publication_allowed(conn, origin, media_id, require_original).await? {
            return Err(coordination::deleted_error());
        }
        Ok(data::media::claim_thumbnail(conn, origin, media_id).await?)
    })
    .await
}

async fn commit_thumbnail(
    record: &NewDbThumbnail,
    id: i64,
    require_original: bool,
) -> AppResult<Publication> {
    let origin = &record.origin_server;
    let media_id = &record.media_id;
    coordination::with_lock(origin, media_id, async |conn| {
        if !data::media::take_thumbnail_claim(conn, origin, media_id, id).await?
            || !coordination::publication_allowed(conn, origin, media_id, require_original).await?
        {
            return Ok(Publication::Refused);
        }
        let inserted = diesel::insert_into(media_thumbnails::table)
            .values((media_thumbnails::id.eq(id), record))
            .on_conflict_do_nothing()
            .returning(media_thumbnails::id)
            .get_result::<i64>(conn)
            .await
            .optional()?;
        Ok(inserted.map_or(Publication::Conflict, Publication::Inserted))
    })
    .await
}

/// Write the object outside the media fence, then insert its row inside it. The
/// fenced insert refuses once a deletion of the media has started or, for local
/// media (`require_original`), once the original's metadata is gone. Remote-only
/// thumbnail caches intentionally do not require an original on this server.
async fn publish_thumbnail_with_operator(
    operator: &opendal::Operator,
    storage_origin: &str,
    record: NewDbThumbnail,
    bytes: &[u8],
    require_original: bool,
) -> AppResult<i64> {
    let origin = record.origin_server.clone();
    let media_id = record.media_id.clone();
    for _ in 0..3 {
        let existing = media_thumbnails::table
            .filter(media_thumbnails::origin_server.eq(&record.origin_server))
            .filter(media_thumbnails::media_id.eq(&record.media_id))
            .filter(media_thumbnails::width.eq(record.width))
            .filter(media_thumbnails::height.eq(record.height))
            .filter(media_thumbnails::resize_method.eq(&record.resize_method))
            .first::<DbThumbnail>(&mut crate::data::db())
            .await
            .optional()?;
        if let Some(existing) = existing {
            let key = storage::thumbnail_key(storage_origin, &record.media_id, existing.id);
            if operator.exists(&key).await? {
                return Ok(existing.id);
            }
            // Heal an exact-key winner left by an older interrupted publication.
            diesel::delete(media_thumbnails::table.filter(media_thumbnails::id.eq(existing.id)))
                .execute(&mut crate::data::db())
                .await?;
        }
        let id = claim_thumbnail(&origin, &media_id, require_original).await?;
        let key = storage::thumbnail_key(storage_origin, &record.media_id, id);
        if let Err(error) = operator.write(&key, bytes.to_vec()).await {
            data::media::take_thumbnail_claim(&mut data::connect(), &origin, &media_id, id).await?;
            return Err(error.into());
        }
        let publication = commit_thumbnail(&record, id, require_original).await?;
        // On an ambiguous SQL error the ? above keeps the possibly published file.
        match publication {
            Publication::Inserted(id) => return Ok(id),
            Publication::Refused => {
                operator.delete(&key).await?;
                return Err(coordination::deleted_error());
            }
            // Another publisher won. Remove only our unused object, then recheck
            // the winner's file on the next iteration.
            Publication::Conflict => operator.delete(&key).await?,
        }
    }
    Err(crate::AppError::internal(
        "Thumbnail cache changed repeatedly during publication",
    ))
}

#[cfg(test)]
mod thumbnail_publication_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn storage_failure_and_missing_legacy_thumbnail_can_be_retried() {
        crate::test_database::init();
        let dir = tempfile::tempdir().unwrap();
        let operator = opendal::Operator::new(
            opendal::services::Fs::default().root(dir.path().to_str().unwrap()),
        )
        .unwrap();
        let media_id = format!("q18-{}", uuid::Uuid::new_v4());
        let record = NewDbThumbnail {
            media_id: media_id.clone(),
            origin_server: ServerName::parse("q18.test").unwrap(),
            content_type: Some("image/png".into()),
            disposition_type: None,
            file_size: 3,
            width: 96,
            height: 96,
            resize_method: "scale".into(),
            created_at: UnixMillis::now(),
        };
        // Make the expected object prefix a file so the first write deterministically fails.
        operator
            .write("media", b"not a directory".to_vec())
            .await
            .unwrap();
        assert!(
            publish_thumbnail_with_operator(&operator, "_", record.clone(), b"png", false)
                .await
                .is_err()
        );
        assert!(
            data::media::get_thumbnail_by_dimension(&record.origin_server, &media_id, 96, 96)
                .await
                .unwrap()
                .is_none()
        );
        operator.delete("media").await.unwrap();
        let id = publish_thumbnail_with_operator(&operator, "_", record.clone(), b"png", false)
            .await
            .unwrap();
        let row = data::media::get_thumbnail_by_dimension(&record.origin_server, &media_id, 96, 96)
            .await
            .unwrap()
            .unwrap();
        assert!(
            validate_cached_thumbnail(&operator, "_", row.clone())
                .await
                .unwrap()
                .is_some()
        );
        // Simulate a legacy cache row committed before the interrupted object write.
        operator
            .delete(&storage::thumbnail_key("_", &media_id, id))
            .await
            .unwrap();
        assert!(
            validate_cached_thumbnail(&operator, "_", row)
                .await
                .unwrap()
                .is_none()
        );
        let next = publish_thumbnail_with_operator(&operator, "_", record.clone(), b"new", false)
            .await
            .unwrap();
        assert_ne!(id, next);
        assert_eq!(
            operator
                .read(&storage::thumbnail_key("_", &media_id, next))
                .await
                .unwrap()
                .to_vec(),
            b"new"
        );
        let (left, right) = tokio::join!(
            publish_thumbnail_with_operator(&operator, "_", record.clone(), b"new", false),
            publish_thumbnail_with_operator(&operator, "_", record, b"new", false),
        );
        assert_eq!(left.unwrap(), next);
        assert_eq!(right.unwrap(), next);
        diesel::delete(media_thumbnails::table.filter(media_thumbnails::id.eq(next)))
            .execute(&mut crate::data::db())
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn stale_winner_is_repaired_and_delayed_local_publication_does_not_resurrect_media() {
        crate::test_database::init();
        let directory = tempfile::tempdir().unwrap();
        let operator = opendal::Operator::new(
            opendal::services::Fs::default().root(directory.path().to_str().unwrap()),
        )
        .unwrap();
        let origin = ServerName::parse("q18-fence.test").unwrap();
        let media_id = format!("q18-fence-{}", uuid::Uuid::new_v4());
        let record = NewDbThumbnail {
            media_id: media_id.clone(),
            origin_server: origin.clone(),
            content_type: Some("image/png".into()),
            disposition_type: None,
            file_size: 3,
            width: 96,
            height: 96,
            resize_method: "scale".into(),
            created_at: UnixMillis::now(),
        };
        // Remote-only thumbnail caches remain supported without original metadata.
        let missing_id = diesel::insert_into(media_thumbnails::table)
            .values(&record)
            .returning(media_thumbnails::id)
            .get_result::<i64>(&mut crate::data::db())
            .await
            .unwrap();
        let valid_id = publish_thumbnail_with_operator(
            &operator,
            "q18-fence.test",
            record.clone(),
            b"png",
            false,
        )
        .await
        .unwrap();
        assert_ne!(valid_id, missing_id);
        assert!(
            operator
                .exists(&storage::thumbnail_key(
                    "q18-fence.test",
                    &media_id,
                    valid_id
                ))
                .await
                .unwrap()
        );
        // Local publication must observe deletion while waiting for the same DB fence.
        data::media::insert_metadata(&data::media::NewDbMetadata {
            media_id: media_id.clone(),
            origin_server: origin.clone(),
            content_type: None,
            disposition_type: None,
            file_name: None,
            file_extension: None,
            file_size: 4,
            file_hash: None,
            created_by: None,
            created_at: UnixMillis::now(),
        })
        .await
        .unwrap();
        let original = storage::media_key("_", &media_id);
        operator.write(&original, b"file".to_vec()).await.unwrap();
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let (delete_origin, delete_id, delete_operator) =
            (origin.clone(), media_id.clone(), operator.clone());
        let deletion = tokio::spawn(async move {
            // Start the deletion while the test controls the moment it releases
            // the shared fence, then finish it with the real Q06 service.
            coordination::with_lock(&delete_origin, &delete_id, async |connection| {
                data::media::begin_deletion(
                    connection,
                    &delete_origin,
                    &delete_id,
                    UnixMillis::now(),
                    "test-pending-delete",
                )
                .await?;
                let _ = locked_tx.send(());
                finish_rx.await.unwrap();
                Ok(())
            })
            .await?;
            delete_media_with_operator(&delete_operator, "_", &delete_origin, &delete_id).await
        });
        locked_rx.await.unwrap();
        let (publish_operator, publish_record) = (operator.clone(), record.clone());
        let publisher = tokio::spawn(async move {
            publish_thumbnail_with_operator(&publish_operator, "_", publish_record, b"png", true)
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !publisher.is_finished(),
            "publisher bypassed deletion fence"
        );
        finish_tx.send(()).unwrap();
        deletion.await.unwrap().unwrap();
        assert!(publisher.await.unwrap().is_err());
        assert!(!operator.exists(&original).await.unwrap());
        assert!(
            data::media::get_thumbnail_by_dimension(&origin, &media_id, 96, 96)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            operator
                .list(&format!(
                    "{}.thumbnails/",
                    storage::media_key("_", &media_id)
                ))
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[cfg(test)]
mod deletion_tests {
    use super::*;

    const INTERRUPTED: i32 = 73;

    // Start the real embedded server twice, with fresh process globals and
    // the same isolated PostgreSQL database and filesystem on both starts.
    async fn deletion_child(phase: &str) {
        let media_id = std::env::var("PALPO_TEST_DELETION_ID").unwrap();
        let mut conf: crate::config::ServerConfig = serde_json::from_value(serde_json::json!({
            "server_name": "q06.test",
            "db": {"url": std::env::var("PALPO_TEST_DATABASE_URL").unwrap()},
        }))
        .unwrap();
        conf.well_known.client = Some("https://q06.test".to_owned());
        conf.storage = config::StorageConfig::Fs {
            root: std::env::var("PALPO_TEST_DELETION_ROOT").unwrap(),
        };
        let _server = crate::MatrixServer::initialize(conf).await.unwrap();
        let origin = config::server_name();
        if phase == "interrupt" {
            coordination::begin_deletion(origin, &media_id)
                .await
                .unwrap();
            // Stop after the commit, before any storage I/O or graceful shutdown.
            std::process::exit(INTERRUPTED);
        }
        assert_eq!(phase, "restart");
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while data::media::has_deletion_target(origin, &media_id)
                .await
                .unwrap()
            {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("startup worker did not finish the interrupted deletion");
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn deletion_removes_objects_and_retains_metadata_until_storage_succeeds() {
        if let Ok(phase) = std::env::var("PALPO_TEST_DELETION_PHASE") {
            return deletion_child(&phase).await;
        }
        crate::test_database::init();
        let directory = tempfile::tempdir().unwrap();
        let operator = opendal::Operator::new(
            opendal::services::Fs::default().root(directory.path().to_str().unwrap()),
        )
        .unwrap();
        let origin = ServerName::parse("q06.test").unwrap();
        let media_id = format!("q06-{}", uuid::Uuid::new_v4());
        data::media::insert_metadata(&data::media::NewDbMetadata {
            media_id: media_id.clone(),
            origin_server: origin.clone(),
            content_type: None,
            disposition_type: None,
            file_name: None,
            file_extension: None,
            file_size: 4,
            file_hash: None,
            created_by: None,
            created_at: UnixMillis::now(),
        })
        .await
        .unwrap();
        let thumbnail_id = diesel::insert_into(media_thumbnails::table)
            .values(NewDbThumbnail {
                media_id: media_id.clone(),
                origin_server: origin.clone(),
                content_type: None,
                disposition_type: None,
                file_size: 5,
                width: 96,
                height: 96,
                resize_method: "scale".into(),
                created_at: UnixMillis::now(),
            })
            .returning(media_thumbnails::id)
            .get_result::<i64>(&mut crate::data::db())
            .await
            .unwrap();
        let original = storage::media_key("_", &media_id);
        let thumbnail = storage::thumbnail_key("_", &media_id, thumbnail_id);
        let orphan = storage::thumbnail_key("_", &media_id, thumbnail_id + 1);
        let legacy = storage::media_key("_", &format!("{media_id}.96x96"));
        let other_origin = storage::media_key("other.test", &media_id);
        let other_media = storage::media_key("_", &format!("{media_id}-other"));
        for key in [&thumbnail, &orphan, &legacy, &other_origin, &other_media] {
            operator.write(key, b"bytes".to_vec()).await.unwrap();
        }
        // A nonempty directory at the original file key deterministically fails DELETE.
        operator
            .write(&format!("{original}/blocker"), b"fail".to_vec())
            .await
            .unwrap();
        assert!(
            delete_media_with_operator(&operator, "_", &origin, &media_id)
                .await
                .is_err()
        );
        assert!(
            data::media::get_metadata(&origin, &media_id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            data::media::get_thumbnail_by_dimension(&origin, &media_id, 96, 96)
                .await
                .unwrap()
                .is_some()
        );
        // Storage was partly removed, but persistent DB identities survive a new attempt.
        operator
            .delete_with(&format!("{original}/"))
            .recursive(true)
            .await
            .unwrap();
        operator.write(&original, b"file".to_vec()).await.unwrap();
        let run = |phase: &str| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored", "--exact", "--nocapture",
                    "media::deletion_tests::deletion_removes_objects_and_retains_metadata_until_storage_succeeds",
                ])
                .env("PALPO_TEST_DELETION_PHASE", phase)
                .env("PALPO_TEST_DELETION_ID", &media_id)
                .env("PALPO_TEST_DELETION_ROOT", directory.path())
                .status()
                .unwrap()
        };
        assert_eq!(run("interrupt").code(), Some(INTERRUPTED));
        assert!(operator.exists(&original).await.unwrap());
        // Only advance the marker's age. The new process must discover it
        // and finish deletion without a second request from this caller.
        assert_eq!(
            diesel::sql_query(
                "UPDATE media_deletions SET started_at=0 WHERE origin_server=$1 AND media_id=$2"
            )
            .bind::<diesel::sql_types::Text, _>(origin.as_str())
            .bind::<diesel::sql_types::Text, _>(&media_id)
            .execute(&mut data::db())
            .await
            .unwrap(),
            1
        );
        assert!(run("restart").success());
        assert!(
            !data::media::has_deletion_target(&origin, &media_id)
                .await
                .unwrap()
        );
        assert!(!operator.exists(&original).await.unwrap());
        let restarted_operator = opendal::Operator::new(
            opendal::services::Fs::default().root(directory.path().to_str().unwrap()),
        )
        .unwrap();
        delete_media_with_operator(&restarted_operator, "_", &origin, &media_id)
            .await
            .unwrap();
        for key in [&original, &thumbnail, &orphan, &legacy] {
            assert!(!operator.exists(key).await.unwrap());
        }
        for key in [&other_origin, &other_media] {
            assert!(operator.exists(key).await.unwrap());
        }
        assert!(
            data::media::get_metadata(&origin, &media_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            data::media::get_thumbnail_by_dimension(&origin, &media_id, 96, 96)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn deletion_waits_for_cross_instance_thumbnail_publication() {
        crate::test_database::init();
        let directory = tempfile::tempdir().unwrap();
        let operator = opendal::Operator::new(
            opendal::services::Fs::default().root(directory.path().to_str().unwrap()),
        )
        .unwrap();
        let origin = ServerName::parse("q06-fence.test").unwrap();
        let media_id = format!("q06-fence-{}", uuid::Uuid::new_v4());
        data::media::insert_metadata(&data::media::NewDbMetadata {
            media_id: media_id.clone(),
            origin_server: origin.clone(),
            content_type: None,
            disposition_type: None,
            file_name: None,
            file_extension: None,
            file_size: 4,
            file_hash: None,
            created_by: None,
            created_at: UnixMillis::now(),
        })
        .await
        .unwrap();
        let original_key = storage::media_key("_", &media_id);
        operator
            .write(&original_key, b"file".to_vec())
            .await
            .unwrap();
        let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (write_origin, write_id, write_operator) =
            (origin.clone(), media_id.clone(), operator.clone());
        let publisher = tokio::spawn(async move {
            coordination::with_lock(&write_origin, &write_id, async |connection| {
                let _ = acquired_tx.send(());
                release_rx.await.unwrap();
                // Exercise the publication protocol using a different coordination
                // connection from the real deletion service below.
                let id = diesel::insert_into(media_thumbnails::table)
                    .values(NewDbThumbnail {
                        media_id: write_id.clone(),
                        origin_server: write_origin.clone(),
                        content_type: None,
                        disposition_type: None,
                        file_size: 3,
                        width: 96,
                        height: 96,
                        resize_method: "scale".into(),
                        created_at: UnixMillis::now(),
                    })
                    .returning(media_thumbnails::id)
                    .get_result::<i64>(connection)
                    .await?;
                let thumbnail_key = storage::thumbnail_key("_", &write_id, id);
                write_operator
                    .write(&thumbnail_key, b"png".to_vec())
                    .await?;
                Ok(thumbnail_key)
            })
            .await
        });
        acquired_rx.await.unwrap();
        let (delete_origin, delete_id, delete_operator) =
            (origin.clone(), media_id.clone(), operator.clone());
        let deletion = tokio::spawn(async move {
            delete_media_with_operator(&delete_operator, "_", &delete_origin, &delete_id).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !deletion.is_finished(),
            "deletion bypassed the publisher's database fence"
        );
        release_tx.send(()).unwrap();
        let thumbnail_key = publisher.await.unwrap().unwrap();
        deletion.await.unwrap().unwrap();
        assert!(!operator.exists(&original_key).await.unwrap());
        assert!(!operator.exists(&thumbnail_key).await.unwrap());
        assert!(
            data::media::get_metadata(&origin, &media_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            data::media::get_thumbnail_by_dimension(&origin, &media_id, 96, 96)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(test)]
mod database_media_publication_tests {
    use std::time::{Duration, Instant};

    use super::coordination::test_support::*;
    use super::*;

    fn fs_operator(directory: &tempfile::TempDir) -> opendal::Operator {
        opendal::Operator::new(
            opendal::services::Fs::default().root(directory.path().to_str().unwrap()),
        )
        .unwrap()
    }

    async fn stored_files(operator: &opendal::Operator, prefix: &str) -> usize {
        // Listing a directory also returns the directory itself.
        operator
            .list(prefix)
            .await
            .unwrap_or_default()
            .iter()
            .filter(|entry| entry.metadata().is_file())
            .count()
    }

    fn thumbnail_record(origin: &ServerName, media_id: &str) -> NewDbThumbnail {
        NewDbThumbnail {
            media_id: media_id.to_owned(),
            origin_server: origin.to_owned(),
            content_type: Some("image/png".into()),
            disposition_type: None,
            file_size: 3,
            width: 96,
            height: 96,
            resize_method: "scale".into(),
            created_at: UnixMillis::now(),
        }
    }

    async fn insert_original(
        operator: &opendal::Operator,
        origin: &ServerName,
        media_id: &str,
    ) -> String {
        data::media::insert_metadata(&data::media::NewDbMetadata {
            media_id: media_id.to_owned(),
            origin_server: origin.to_owned(),
            content_type: None,
            disposition_type: None,
            file_name: None,
            file_extension: None,
            file_size: 4,
            file_hash: None,
            created_by: None,
            created_at: UnixMillis::now(),
        })
        .await
        .unwrap();
        let original = storage::media_key("_", media_id);
        operator.write(&original, b"file".to_vec()).await.unwrap();
        original
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_interrupted_media_deletion_retries_after_lease_expiry() {
        crate::test_database::init();
        let directory = tempfile::tempdir().unwrap();
        let operator = fs_operator(&directory);
        let origin = ServerName::parse("recovery.test").unwrap();
        let media_id = format!("recover-{}", uuid::Uuid::new_v4());
        let original = insert_original(&operator, &origin, &media_id).await;
        let remote = storage::media_key("other.test", &media_id);
        operator.write(&remote, b"keep".to_vec()).await.unwrap();
        let previous = coordination::begin_deletion(&origin, &media_id)
            .await
            .unwrap();
        let recover = || coordination::recover_deletions(&operator, &origin, 1);
        assert_eq!(recover().await.unwrap(), 0, "fresh foreground marker");
        diesel::sql_query("UPDATE media_deletions SET started_at=0 WHERE attempt_id=$1")
            .bind::<diesel::sql_types::Text, _>(&previous)
            .execute(&mut crate::data::db())
            .await
            .unwrap();

        let lease = coordination::RETRY_LEASE.as_millis() as i64;
        let (a, b) = tokio::join!(
            data::media::claim_deletion_retry(lease, "retry-a"),
            data::media::claim_deletion_retry(lease, "retry-b")
        );
        let winner = match (a.unwrap(), b.unwrap()) {
            (Some(_), None) => "retry-a",
            (None, Some(_)) => "retry-b",
            _ => panic!("exactly one worker must take over the stale marker"),
        };
        coordination::finish_deletion(&origin, &media_id, &previous)
            .await
            .unwrap();
        assert!(
            coordination::begin_deletion(&origin, &media_id)
                .await
                .is_err()
        );
        assert_eq!(recover().await.unwrap(), 0, "live recovery lease");
        assert!(operator.exists(&original).await.unwrap());

        // Simulate a worker dying before its storage pass. A new worker can
        // take over using only the durable row, without the original caller.
        diesel::sql_query("UPDATE media_deletions SET retry_after=0 WHERE attempt_id=$1")
            .bind::<diesel::sql_types::Text, _>(winner)
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        assert_eq!(recover().await.unwrap(), 1);
        assert_eq!(recover().await.unwrap(), 0);
        assert!(!operator.exists(&original).await.unwrap());
        assert!(operator.exists(&remote).await.unwrap());
        assert!(
            !data::media::has_deletion_target(&origin, &media_id)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_completed_deletion_revokes_remote_thumbnail_writes() {
        crate::test_database::init();
        let directory = tempfile::tempdir().unwrap();
        let operator = fs_operator(&directory);
        let origin = ServerName::parse("remote-publication.test").unwrap();
        let media_id = format!("remote-{}", uuid::Uuid::new_v4());
        let record = thumbnail_record(&origin, &media_id);
        let id = claim_thumbnail(&origin, &media_id, false).await.unwrap();
        let key = storage::thumbnail_key(origin.as_str(), &media_id, id);
        operator.write(&key, b"png".to_vec()).await.unwrap();

        // No original metadata exists here. The deletion starts AND finishes
        // between the remote cache write and its database publication.
        delete_media_with_operator(&operator, origin.as_str(), &origin, &media_id)
            .await
            .unwrap();
        assert!(!operator.exists(&key).await.unwrap());
        assert!(
            !data::media::deletion_pending(&mut data::connect(), &origin, &media_id)
                .await
                .unwrap()
        );
        assert!(matches!(
            commit_thumbnail(&record, id, false).await.unwrap(),
            Publication::Refused
        ));
        assert!(
            data::media::get_thumbnail_by_dimension(&origin, &media_id, 96, 96)
                .await
                .unwrap()
                .is_none()
        );

        let fresh =
            publish_thumbnail_with_operator(&operator, origin.as_str(), record, b"new", false)
                .await
                .unwrap();
        assert_ne!(fresh, id);
        assert!(
            operator
                .exists(&storage::thumbnail_key(origin.as_str(), &media_id, fresh))
                .await
                .unwrap()
        );
    }

    /// The hardest interleaving once object writes run outside the fence: the
    /// thumbnail object lands after the deletion's storage pass. The publisher
    /// must see the pending deletion, refuse, and remove its own object.
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_thumbnail_written_after_deletion_storage_pass_is_refused_and_removed() {
        crate::test_database::init();
        let directory = tempfile::tempdir().unwrap();
        let operator = fs_operator(&directory);
        let origin = ServerName::parse("late-publish.test").unwrap();
        let origin: &ServerName = &origin;
        let media_id = format!("late-publish-{}", uuid::Uuid::new_v4());
        let original = insert_original(&operator, origin, &media_id).await;

        coordination::begin_deletion(origin, &media_id)
            .await
            .unwrap();
        // Simulate the storage pass having finished before the publisher writes.
        operator.delete(&original).await.unwrap();
        let refused = publish_thumbnail_with_operator(
            &operator,
            "_",
            thumbnail_record(origin, &media_id),
            b"png",
            true,
        )
        .await;
        assert!(
            refused.is_err(),
            "publication during deletion must be refused"
        );
        // Remote-only caches are refused too while a deletion is pending.
        assert!(
            publish_thumbnail_with_operator(
                &operator,
                "_",
                thumbnail_record(origin, &media_id),
                b"png",
                false,
            )
            .await
            .is_err()
        );
        let thumbnails = format!("{original}.thumbnails/");
        assert!(
            stored_files(&operator, &thumbnails).await == 0,
            "refused publisher left its object behind"
        );
        delete_media_with_operator(&operator, "_", origin, &media_id)
            .await
            .unwrap();
        assert!(
            data::media::get_metadata(origin, &media_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            data::media::get_thumbnail_by_dimension(origin, &media_id, 96, 96)
                .await
                .unwrap()
                .is_none()
        );
        // A local thumbnail is never republished after its original is deleted.
        assert!(
            publish_thumbnail_with_operator(
                &operator,
                "_",
                thumbnail_record(origin, &media_id),
                b"png",
                true,
            )
            .await
            .is_err()
        );
        assert!(stored_files(&operator, &thumbnails).await == 0);
    }

    /// A failed storage pass keeps the deletion pending: publications stay refused
    /// and metadata stays for the retry.
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_failed_deletion_keeps_refusing_publication_until_retried() {
        crate::test_database::init();
        let directory = tempfile::tempdir().unwrap();
        let operator = fs_operator(&directory);
        let origin = ServerName::parse("failed-delete.test").unwrap();
        let origin: &ServerName = &origin;
        let media_id = format!("failed-delete-{}", uuid::Uuid::new_v4());
        let original = insert_original(&operator, origin, &media_id).await;
        operator.delete(&original).await.unwrap();
        let older = coordination::begin_deletion(origin, &media_id)
            .await
            .unwrap();
        // A nonempty directory at the original file key deterministically fails DELETE.
        operator
            .write(&format!("{original}/blocker"), b"fail".to_vec())
            .await
            .unwrap();
        assert!(
            delete_media_with_operator(&operator, "_", origin, &media_id)
                .await
                .is_err()
        );
        // The earlier storage pass cannot clear a newer retry's failed marker.
        coordination::finish_deletion(origin, &media_id, &older)
            .await
            .unwrap();
        diesel::sql_query(
            "UPDATE media_deletions SET started_at=0 WHERE origin_server=$1 AND media_id=$2",
        )
        .bind::<diesel::sql_types::Text, _>(origin.as_str())
        .bind::<diesel::sql_types::Text, _>(&media_id)
        .execute(&mut crate::data::db())
        .await
        .unwrap();
        assert!(
            coordination::recover_deletions(&operator, origin, 1)
                .await
                .is_err()
        );
        assert_eq!(
            coordination::recover_deletions(&operator, origin, 1)
                .await
                .unwrap(),
            0,
            "a failed attempt must back off without blocking an explicit retry"
        );
        assert!(
            data::media::deletion_pending(&mut data::connect(), origin, &media_id)
                .await
                .unwrap()
        );
        assert!(
            data::media::get_metadata(origin, &media_id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            publish_thumbnail_with_operator(
                &operator,
                "_",
                thumbnail_record(origin, &media_id),
                b"png",
                true,
            )
            .await
            .is_err()
        );
        operator
            .delete_with(&format!("{original}/"))
            .recursive(true)
            .await
            .unwrap();
        delete_media_with_operator(&operator, "_", origin, &media_id)
            .await
            .unwrap();
        assert!(
            data::media::get_metadata(origin, &media_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_thumbnail_publication_waits_for_another_instance_past_statement_timeout() {
        crate::test_database::init();
        let directory = tempfile::tempdir().unwrap();
        let operator = fs_operator(&directory);
        let origin = ServerName::parse("publish-wait.test").unwrap();
        let origin: &ServerName = &origin;
        let media_id = format!("publish-wait-{}", uuid::Uuid::new_v4());
        // The test pool's statement_timeout is 5 s.
        let hold = Duration::from_millis(6_500);
        let started = Instant::now();
        let holder = hold_fence_elsewhere(origin.to_owned(), media_id.clone(), hold).await;
        let id = publish_thumbnail_with_operator(
            &operator,
            "_",
            thumbnail_record(origin, &media_id),
            b"png",
            false,
        )
        .await
        .expect("waiting for another instance's fence must not fail the request");
        assert!(started.elapsed() >= hold);
        holder.await.unwrap();
        assert!(
            operator
                .exists(&storage::thumbnail_key("_", &media_id, id))
                .await
                .unwrap()
        );
    }

    /// Serving a cached thumbnail never waits for the media fence.
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_cached_thumbnail_validation_does_not_wait_for_the_fence() {
        crate::test_database::init();
        let directory = tempfile::tempdir().unwrap();
        let operator = fs_operator(&directory);
        let origin = ServerName::parse("cache-hit.test").unwrap();
        let origin: &ServerName = &origin;
        let media_id = format!("cache-hit-{}", uuid::Uuid::new_v4());
        let id = publish_thumbnail_with_operator(
            &operator,
            "_",
            thumbnail_record(origin, &media_id),
            b"png",
            false,
        )
        .await
        .unwrap();
        let row = data::media::get_thumbnail_by_dimension(origin, &media_id, 96, 96)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.id, id);
        let holder =
            hold_fence_elsewhere(origin.to_owned(), media_id.clone(), Duration::from_secs(3)).await;
        let validated = tokio::time::timeout(
            Duration::from_secs(1),
            validate_cached_thumbnail(&operator, "_", row),
        )
        .await
        .expect("cache hit waited for the media fence")
        .unwrap();
        assert_eq!(validated.map(|row| row.id), Some(id));
        holder.await.unwrap();

        // Coexisting crop and scale variants for the same dimensions must each be
        // addressable directly by resize_method without shadowing one another.
        let mut alt_record = thumbnail_record(origin, &media_id);
        let first_method = alt_record.resize_method.clone();
        let second_method = if first_method == "crop" {
            "scale"
        } else {
            "crop"
        };
        alt_record.resize_method = second_method.to_owned();
        let second_id = publish_thumbnail_with_operator(&operator, "_", alt_record, b"png2", false)
            .await
            .unwrap();
        assert_ne!(id, second_id);
        assert_eq!(
            data::media::get_thumbnail_by_dimension_and_method(
                origin,
                &media_id,
                96,
                96,
                Some(&first_method),
            )
            .await
            .unwrap()
            .map(|r| r.id),
            Some(id)
        );
        assert_eq!(
            data::media::get_thumbnail_by_dimension_and_method(
                origin,
                &media_id,
                96,
                96,
                Some(second_method),
            )
            .await
            .unwrap()
            .map(|r| r.id),
            Some(second_id)
        );
    }

    #[test]
    fn media_id_and_resize_method_validation_rejects_traversal_and_custom_methods() {
        for valid in ["abcDEF_123-xyz~9", "file.01", "a"] {
            assert!(super::validate_media_id(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "",
            ".",
            "..",
            "../state",
            "a/b",
            "a\\b",
            "id?foo=1",
            "id#frag",
            "id%2f..",
            &"a".repeat(super::MAX_MEDIA_ID_LEN + 1),
        ] {
            assert!(super::validate_media_id(invalid).is_err(), "{invalid}");
        }

        let req = crate::core::media::content_request(
            "https://peer.example",
            crate::core::media::ContentReqArgs {
                server_name: ServerName::parse("peer.example").unwrap().to_owned(),
                media_id: "../../federation/v1/state/!room:peer.example?x=1#".to_owned(),
                allow_remote: true,
                timeout_ms: Duration::from_secs(20),
                allow_redirect: true,
            },
        )
        .unwrap()
        .into_inner();
        assert!(
            req.url()
                .path()
                .starts_with("/_matrix/media/v3/download/peer.example/"),
            "unexpected traversed path: {}",
            req.url()
        );

        assert!(super::validate_resize_method(None).is_ok());
        assert!(
            super::validate_resize_method(Some(&crate::core::media::ResizeMethod::Crop)).is_ok()
        );
        assert!(
            super::validate_resize_method(Some(&crate::core::media::ResizeMethod::Scale)).is_ok()
        );
        let custom = crate::core::media::ResizeMethod::from("arbitrary_bucket_spam");
        assert!(super::validate_resize_method(Some(&custom)).is_err());
    }

    #[test]
    fn remote_crop_thumbnails_preserve_requested_aspect_ratio_without_unbounded_cache_buckets() {
        use crate::core::media::ResizeMethod;

        // Non-square crop requests like 96x48 (2:1) and 48x96 (1:2) must not be
        // collapsed onto the square 96x96 avatar bucket, and must not populate
        // arbitrary persistent cache rows.
        let (rect_landscape, cache_landscape) =
            super::normalize_remote_thumbnail_dimension(96, 48, Some(&ResizeMethod::Crop));
        assert_eq!((rect_landscape.width, rect_landscape.height), (96, 48));
        assert_eq!(rect_landscape.method, ResizeMethod::Crop);
        assert!(!cache_landscape);

        let (rect_portrait, cache_portrait) =
            super::normalize_remote_thumbnail_dimension(48, 96, Some(&ResizeMethod::Crop));
        assert_eq!((rect_portrait.width, rect_portrait.height), (48, 96));
        assert_eq!(rect_portrait.method, ResizeMethod::Crop);
        assert!(!cache_portrait);

        // Square crop requests above 96x96 (e.g. 100x100) must remain 1:1 rather
        // than turning into a 320x240 4:3 crop, while reusing a bounded square bucket.
        let (square_100, cache_square_100) =
            super::normalize_remote_thumbnail_dimension(100, 100, Some(&ResizeMethod::Crop));
        assert_eq!((square_100.width, square_100.height), (320, 320));
        assert_eq!(square_100.method, ResizeMethod::Crop);
        assert!(cache_square_100);

        // 4:3 crop requests still reuse the matching 4:3 bucket.
        let (four_by_three, cache_4x3) =
            super::normalize_remote_thumbnail_dimension(400, 300, Some(&ResizeMethod::Crop));
        assert_eq!((four_by_three.width, four_by_three.height), (640, 480));
        assert_eq!(four_by_three.method, ResizeMethod::Crop);
        assert!(cache_4x3);

        // Scale / unspecified method requests continue using the standard buckets.
        let (scaled_100, cache_scaled) =
            super::normalize_remote_thumbnail_dimension(100, 100, Some(&ResizeMethod::Scale));
        assert_eq!((scaled_100.width, scaled_100.height), (320, 240));
        assert_eq!(scaled_100.method, ResizeMethod::Scale);
        assert!(cache_scaled);
    }
}
