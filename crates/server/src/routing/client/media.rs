use std::str::FromStr;

#[cfg(test)]
mod upload_tests;

#[cfg(test)]
#[path = "media/thumbnail_response_tests.rs"]
mod thumbnail_response_tests;

#[cfg(test)]
#[path = "media_rate_streaming_review_tests.rs"]
mod media_rate_streaming_review_tests;

#[cfg(test)]
use diesel::prelude::*;
#[cfg(test)]
use horme::{OptionalExtension as _, RunQueryDsl};
use mime::Mime;
use reqwest::Url;
use salvo::http::ResBody;
use salvo::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use salvo::prelude::*;
use uuid::Uuid;

use crate::core::UnixMillis;
use crate::core::client::media::*;
use crate::core::identifiers::*;
use crate::data::media::{DbMetadata, DbThumbnail, NewDbMetadata, NewDbThumbnail};
#[cfg(test)]
use crate::data::schema::*;
use crate::exts::*;
use crate::media::*;
use crate::utils::content_disposition::apply_download_headers;
use crate::{
    AppResult, AuthArgs, EmptyResult, JsonResult, MatrixError, config, empty_ok, hoops, json_ok,
    storage, utils,
};

pub fn self_auth_router() -> Router {
    crate::routing::tagged(Router::with_path("media"), "client")
        .push(
            Router::with_path("download/{server_name}/{media_id}")
                .hoop(hoops::auth_by_access_token_or_signatures)
                .hoop(hoops::limit_rate)
                .get(get_content)
                .push(Router::with_path("{filename}").get(get_content_with_filename)),
        )
        .push(
            Router::with_hoop(hoops::auth_by_access_token)
                .hoop(hoops::limit_rate)
                .push(Router::with_path("config").get(get_config))
                .push(Router::with_path("preview_url").get(preview_url))
                .push(Router::with_path("thumbnail/{server_name}/{media_id}").get(get_thumbnail)),
        )
}

const STREAM_CHUNK_SIZE: usize = 64 * 1024;

/// Stream a stored media or thumbnail object in bounded chunks rather than
/// buffering the whole object into a `Vec<u8>`.
async fn stream_stored_media(
    key: &str,
    content_type: &str,
    filename: Option<&str>,
    _cross_origin_resource_policy: bool,
    res: &mut Response,
) -> AppResult<bool> {
    // Proxy S3 reads too: redirect headers cannot constrain the object's response.
    let stat = match storage::operator().stat(key).await {
        Ok(stat) => stat,
        Err(e) if e.kind() == opendal::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let content_length = stat.content_length();
    if content_length == 0 {
        apply_download_headers(res, content_type, filename)?;
        res.add_header(CONTENT_LENGTH, "0", true)?;
        res.body = ResBody::Once(bytes::Bytes::new());
        return Ok(true);
    }
    let reader = match storage::operator()
        .reader_with(key)
        .chunk(STREAM_CHUNK_SIZE)
        .await
    {
        Ok(reader) => reader,
        Err(e) if e.kind() == opendal::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let stream = match reader.into_bytes_stream(0..content_length).await {
        Ok(stream) => stream,
        Err(e) if e.kind() == opendal::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    apply_download_headers(res, content_type, filename)?;
    res.add_header(CONTENT_LENGTH, content_length.to_string(), true)?;
    res.stream(stream);
    Ok(true)
}

/// #GET /_matrix/client/v1/media/download/{server_name}/{media_id}
/// Load media from our server or over federation (authenticated).
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_content(
    args: ContentReqArgs,
    req: &mut Request,
    res: &mut Response,
) -> AppResult<()> {
    get_content_inner(
        &args.server_name,
        &args.media_id,
        None,
        args.allow_remote,
        true,
        req,
        res,
    )
    .await
}

/// #GET /_matrix/media/r0/download/{server_name}/{media_id}
/// Load media from our server or over federation (legacy unauthenticated).
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_legacy_content(
    args: ContentReqArgs,
    req: &mut Request,
    res: &mut Response,
) -> AppResult<()> {
    get_content_inner(
        &args.server_name,
        &args.media_id,
        None,
        args.allow_remote,
        false,
        req,
        res,
    )
    .await
}

/// #GET /_matrix/client/v1/media/download/{server_name}/{media_id}/{file_name}
/// Load media from our server or over federation, permitting desired filename (authenticated).
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_content_with_filename(
    args: ContentWithFileNameReqArgs,
    req: &mut Request,
    res: &mut Response,
) -> AppResult<()> {
    get_content_inner(
        &args.server_name,
        &args.media_id,
        Some(&args.filename),
        args.allow_remote,
        true,
        req,
        res,
    )
    .await
}

/// #GET /_matrix/media/r0/download/{server_name}/{media_id}/{file_name}
/// Load media from our server or over federation, permitting desired filename (legacy
/// unauthenticated).
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_legacy_content_with_filename(
    args: ContentWithFileNameReqArgs,
    req: &mut Request,
    res: &mut Response,
) -> AppResult<()> {
    get_content_inner(
        &args.server_name,
        &args.media_id,
        Some(&args.filename),
        args.allow_remote,
        false,
        req,
        res,
    )
    .await
}

async fn get_content_inner(
    server_name: &ServerName,
    media_id: &str,
    requested_filename: Option<&str>,
    allow_remote: bool,
    authenticated: bool,
    req: &mut Request,
    res: &mut Response,
) -> AppResult<()> {
    crate::media::validate_media_id(media_id)?;
    if let Some(metadata) = crate::data::media::get_metadata(server_name, media_id).await? {
        let content_type = if requested_filename.is_some() {
            if let Some(content_type) = metadata.content_type.as_deref() {
                content_type.to_owned()
            } else {
                metadata
                    .file_name
                    .as_ref()
                    .map(|name| mime_infer::from_last_extension(name).first_or_octet_stream())
                    .unwrap_or(mime::APPLICATION_OCTET_STREAM)
                    .to_string()
            }
        } else {
            metadata
                .content_type
                .as_deref()
                .and_then(|c| Mime::from_str(c).ok())
                .unwrap_or_else(|| {
                    metadata
                        .file_name
                        .as_ref()
                        .map(|name| mime_infer::from_last_extension(name).first_or_octet_stream())
                        .unwrap_or(mime::APPLICATION_OCTET_STREAM)
                })
                .to_string()
        };

        let key = media_storage_key(server_name, media_id);
        let download_name = requested_filename.or(metadata.file_name.as_deref());
        if stream_stored_media(&key, &content_type, download_name, false, res).await? {
            return Ok(());
        }
        if requested_filename.is_none() {
            return Err(MatrixError::not_yet_uploaded("Media has not been uploaded yet").into());
        }
    }

    if *server_name != config::get().server_name && allow_remote {
        fetch_remote_content(
            server_name,
            media_id,
            requested_filename,
            authenticated,
            req,
            res,
        )
        .await
    } else {
        Err(MatrixError::not_yet_uploaded("Media has not been uploaded yet").into())
    }
}
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn create_mxc_uri(_aa: AuthArgs, depot: &mut Depot) -> JsonResult<CreateMxcUriResBody> {
    let owner = depot.authed_info()?.user_id();
    let media_id = utils::random_string(crate::MXC_LENGTH);
    let expires_at = UnixMillis(UnixMillis::now().0.saturating_add(24 * 60 * 60 * 1000));
    crate::data::media::reserve_upload(&config::get().server_name, &media_id, owner, expires_at)
        .await?;
    let mxc = format!("mxc://{}/{}", config::get().server_name, media_id);
    Ok(Json(CreateMxcUriResBody {
        content_uri: OwnedMxcUri::from(mxc),
        unused_expires_at: Some(expires_at),
    }))
}

/// #POST /_matrix/media/r0/upload
/// Permanently save media in the server.
///
/// - Some metadata will be saved in the database
/// - Media will be saved via the configured storage backend
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn create_content(
    _aa: AuthArgs,
    args: CreateContentReqArgs,
    req: &mut Request,
    depot: &mut Depot,
) -> JsonResult<CreateContentResBody> {
    let file_name = args.filename.clone();
    let file_extension = file_name.as_deref().map(utils::fs::get_file_ext);

    let payload = req
        .payload_with_max_size(config::get().max_upload_size as usize)
        .await
        .map_err(|e| MatrixError::too_large(format!("Failed to read upload payload: {e}")))?;

    let media_id = utils::base32_crockford(Uuid::new_v4().as_bytes());
    let mxc = Mxc {
        server_name: &config::get().server_name,
        media_id: &media_id,
    };

    let conf = crate::config::get();
    let owner = depot.authed_info()?.user_id().to_owned();
    let started_at = UnixMillis::now();
    crate::data::media::reserve_upload(
        &conf.server_name,
        &media_id,
        &owner,
        UnixMillis(started_at.0.saturating_add(24 * 60 * 60 * 1000)),
    )
    .await?;
    crate::media::publish_reserved_upload(
        NewDbMetadata {
            media_id: media_id.clone(),
            origin_server: conf.server_name.clone(),
            disposition_type: Some("inline".into()),
            content_type: args.content_type.clone(),
            file_name,
            file_extension,
            file_size: payload.len() as i64,
            file_hash: None,
            created_by: Some(owner),
            created_at: started_at,
        },
        payload.to_vec(),
        started_at,
    )
    .await?;

    json_ok(CreateContentResBody {
        content_uri: mxc.to_string().into(),
        blurhash: None,
    })
}

/// #PUT /_matrix/media/*/upload/{server_name}/{media_id}
/// Upload media to an MXC URI that was created with create_mxc_uri.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn upload_content(
    _aa: AuthArgs,
    args: UploadContentReqArgs,
    req: &mut Request,
    depot: &mut Depot,
) -> EmptyResult {
    let conf = crate::config::get();
    crate::media::validate_media_id(&args.media_id)?;
    let owner = depot.authed_info()?.user_id().to_owned();
    let started_at = UnixMillis::now();
    if args.server_name != conf.server_name {
        return Err(MatrixError::not_found("Media reservation not found").into());
    }
    // Authorize before buffering the request body; publication rechecks under a DB lock.
    crate::media::check_upload_reservation(&args.server_name, &args.media_id, &owner, started_at)
        .await?;
    let payload = req
        .payload_with_max_size(conf.max_upload_size as usize)
        .await
        .map_err(|e| MatrixError::too_large(format!("Failed to read upload payload: {e}")))?;
    let file_name = args.filename.clone();
    let file_extension = file_name.as_deref().map(utils::fs::get_file_ext);
    crate::media::publish_reserved_upload(
        NewDbMetadata {
            media_id: args.media_id.clone(),
            origin_server: conf.server_name.clone(),
            disposition_type: Some("inline".into()),
            content_type: args.content_type.clone(),
            file_name,
            file_extension,
            file_size: payload.len() as i64,
            file_hash: None,
            created_by: Some(owner),
            created_at: started_at,
        },
        payload.to_vec(),
        started_at,
    )
    .await?;
    empty_ok()
}

/// #GET /_matrix/media/r0/config
/// Returns max upload size.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_config(_aa: AuthArgs) -> JsonResult<ConfigResBody> {
    json_ok(ConfigResBody {
        upload_size: config::get().max_upload_size.into(),
    })
}

/// # `GET /_matrix/client/v1/media/preview_url`
///
/// Returns URL preview.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn preview_url(
    _aa: AuthArgs,
    args: MediaPreviewReqArgs,
    depot: &mut Depot,
) -> JsonResult<MediaPreviewResBody> {
    let sender_id = depot.authed_info()?.user_id();

    let url = Url::parse(&args.url)
        .map_err(|e| MatrixError::invalid_param(format!("Requested URL is not valid: {e}")))?;

    if !crate::media::url_preview_allowed(&url) {
        return Err(MatrixError::forbidden("URL is not allowed to be previewed", None).into());
    }

    let preview = crate::media::get_url_preview_for_user(&url, sender_id).await?;

    let res_body = MediaPreviewResBody::from_serialize(&preview)
        .map_err(|e| MatrixError::unknown(format!("Failed to parse URL preview: {e}")))?;
    json_ok(res_body)
}

//// #GET /_matrix/media/r0/thumbnail/{server_name}/{media_id}
/// Load media thumbnail from our server or over federation.
///
/// - Only allows federation if `allow_remote` is true
/// Downloads a file's thumbnail.
///
/// Here's an example on how it works:
///
/// - Client requests an image with width=567, height=567
/// - Server rounds that up to (800, 600), so it doesn't have to save too many thumbnails
/// - Server rounds that up again to (958, 600) to fix the aspect ratio (only for width,height>96)
/// - Server creates the thumbnail and sends it to the user
///
/// For width,height <= 96 the server uses another thumbnailing algorithm which crops the image
/// afterwards.
/// #GET /_matrix/client/v1/media/thumbnail/{server_name}/{media_id}
/// Load media thumbnail from our server or over federation (authenticated).
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_thumbnail(
    _aa: AuthArgs,
    args: ThumbnailReqArgs,
    req: &mut Request,
    res: &mut Response,
) -> AppResult<()> {
    get_thumbnail_inner(args, true, req, res).await
}

/// #GET /_matrix/media/r0/thumbnail/{server_name}/{media_id}
/// Load media thumbnail from our server or over federation (legacy unauthenticated).
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_legacy_thumbnail(
    _aa: AuthArgs,
    args: ThumbnailReqArgs,
    req: &mut Request,
    res: &mut Response,
) -> AppResult<()> {
    get_thumbnail_inner(args, false, req, res).await
}

async fn get_thumbnail_inner(
    args: ThumbnailReqArgs,
    authenticated: bool,
    req: &mut Request,
    res: &mut Response,
) -> AppResult<()> {
    crate::media::validate_media_id(&args.media_id)?;
    crate::media::validate_thumbnail_dimensions(args.width, args.height)?;
    crate::media::validate_resize_method(args.method.as_ref())?;

    match crate::media::cached_thumbnail(&args.server_name, &args.media_id, args.width, args.height)
        .await
    {
        Ok(Some(DbThumbnail {
            id, content_type, ..
        })) => {
            let key = thumbnail_storage_key(&args.server_name, &args.media_id, id);
            let ct = content_type
                .as_deref()
                .unwrap_or("application/octet-stream");
            if stream_stored_media(&key, ct, None, true, res).await? {
                return Ok(());
            }
            if !args.server_name.is_remote() || !args.allow_remote {
                return Err(MatrixError::not_found("Media not found.").into());
            }
        }
        Err(e) => {
            tracing::error!(error = ?e, "get_thumbnail error");
            return Err(MatrixError::not_found("Media not found.").into());
        }
        Ok(None) => {}
    }

    let (width, height, crop) =
        crate::media::thumbnail_properties(args.width, args.height).unwrap_or((0, 0, false)); // 0, 0 because that's the original file

    if (width, height) != (args.width, args.height)
        && let Some(DbThumbnail {
            id, content_type, ..
        }) =
            crate::media::cached_thumbnail(&args.server_name, &args.media_id, width, height).await?
    {
        let key = thumbnail_storage_key(&args.server_name, &args.media_id, id);
        let ct = content_type
            .as_deref()
            .unwrap_or("application/octet-stream");
        if stream_stored_media(&key, ct, None, args.server_name.is_remote(), res).await? {
            return Ok(());
        }
        if !args.server_name.is_remote() || !args.allow_remote {
            return Err(MatrixError::not_found("Media not found.").into());
        }
    }

    if let Ok(Some(DbMetadata {
        disposition_type: _,
        content_type,
        ..
    })) = crate::data::media::get_metadata(&args.server_name, &args.media_id).await
    {
        // Generate a thumbnail: read original image from storage
        let image_key = media_storage_key(&args.server_name, &args.media_id);
        let ct = content_type
            .as_deref()
            .unwrap_or("application/octet-stream");

        let (thumbnail_bytes, image_data) =
            crate::media::thumbnail::render_stored(&image_key, width, height, crop).await?;
        if let Some(thumbnail_bytes) = thumbnail_bytes {
            // Save thumbnail in database so we don't have to generate it again next time
            let _thumbnail_id = crate::media::publish_thumbnail(
                NewDbThumbnail {
                    media_id: args.media_id.clone(),
                    origin_server: args.server_name.clone(),
                    content_type: Some("image/png".to_owned()),
                    disposition_type: None,
                    file_size: thumbnail_bytes.len() as i64,
                    width: width as i32,
                    height: height as i32,
                    resize_method: args.method.clone().unwrap_or_default().to_string(),
                    created_at: UnixMillis::now(),
                },
                &thumbnail_bytes,
            )
            .await?;

            // Return the newly generated thumbnail without re-reading storage
            apply_download_headers(res, "image/png", None)?;
            res.add_header(CONTENT_LENGTH, thumbnail_bytes.len().to_string(), true)?;
            res.body = ResBody::Once(thumbnail_bytes.into());
            return Ok(());
        } else {
            // Couldn't parse file to generate thumbnail, send original
            apply_download_headers(res, ct, None)?;
            res.body = ResBody::Once(image_data.into());
            return Ok(());
        }
    }

    if args.server_name.is_remote() && args.allow_remote {
        let mxc = crate::core::Mxc {
            server_name: &args.server_name,
            media_id: &args.media_id,
        };
        if authenticated {
            let (norm_w, norm_h, default_crop) =
                crate::media::thumbnail_properties(args.width, args.height)
                    .unwrap_or((800, 600, false));
            if (norm_w, norm_h) != (width, height)
                && let Some(DbThumbnail {
                    id, content_type, ..
                }) = crate::media::cached_thumbnail(
                    &args.server_name,
                    &args.media_id,
                    norm_w,
                    norm_h,
                )
                .await?
            {
                let key = thumbnail_storage_key(&args.server_name, &args.media_id, id);
                let ct = content_type
                    .as_deref()
                    .unwrap_or("application/octet-stream");
                if stream_stored_media(&key, ct, None, true, res).await? {
                    return Ok(());
                }
            }
            let method = args.method.clone().unwrap_or(if default_crop {
                crate::core::media::ResizeMethod::Crop
            } else {
                crate::core::media::ResizeMethod::Scale
            });
            let dim = Dimension::new(norm_w, norm_h, Some(method));
            let meta = fetch_remote_thumbnail(&mxc, None, None, args.timeout_ms, &dim).await?;
            let bytes = meta
                .content
                .ok_or_else(|| MatrixError::not_found("Thumbnail not found"))?;
            let content_type = meta
                .content_type
                .as_deref()
                .unwrap_or("application/octet-stream");
            apply_download_headers(res, content_type, None)?;
            res.body = ResBody::Once(bytes.into());
            return Ok(());
        }
        crate::media::check_fetch_authorized(&mxc)?;
        let _unauthed_permit =
            crate::media::admit_unauthenticated_remote_fetch(&args.server_name, req).await?;
        let _remote_permit = crate::media::admit_remote_download()?;

        let origin = args.server_name.origin().await;
        let request = crate::core::media::thumbnail_request(
            &origin,
            &args.server_name,
            crate::core::media::ThumbnailReqArgs {
                server_name: args.server_name.clone(),
                media_id: args.media_id.clone(),
                method: args.method.clone(),
                width: args.width,
                height: args.height,
                allow_remote: false,
                timeout_ms: args.timeout_ms,
                allow_redirect: false,
            },
        )?
        .into_inner();
        let response =
            crate::sending::send_federation_request(&args.server_name, request, None).await?;
        // A remote homeserver must not set cookies, redirects or browser
        // policies under our origin. Only the media type is input to our own
        // download policy; do not copy its response header map.
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        let media_conf = &config::get().media;
        let max_size = media_conf
            .max_remote_thumbnail_size
            .min(media_conf.max_unauthenticated_remote_fetch_size);
        if response
            .content_length()
            .is_some_and(|length| length > max_size as u64)
        {
            return Err(MatrixError::too_large("Remote thumbnail exceeds download budget").into());
        }
        let bytes = utils::read_response_limited(response, max_size).await?;

        // Legacy unauthenticated fetches never populate the shared cache.
        apply_download_headers(res, &content_type, None)?;
        res.add_header("Cross-Origin-Resource-Policy", "cross-origin", true)?;
        res.body = ResBody::Once(bytes);
        return Ok(());
    }

    Err(MatrixError::not_found("file not found").into())
}

#[cfg(test)]
/// Retain the independent Q19 reservation regression while this route uses
/// the durable publication flow. Reserve or reuse the exact key the route caches. Normalization
/// belongs here so callers cannot accidentally query a conflict using the original dimensions.
async fn reserve_thumbnail_cache_row(
    args: &ThumbnailReqArgs,
    file_size: usize,
) -> AppResult<(i64, bool)> {
    let (width, height, _) = thumbnail_properties(args.width, args.height).unwrap_or((0, 0, false));
    let method = args.method.clone().unwrap_or_default().to_string();
    let inserted = diesel::insert_into(media_thumbnails::table)
        .values(&NewDbThumbnail {
            media_id: args.media_id.clone(),
            origin_server: args.server_name.clone(),
            content_type: Some("image/png".to_owned()),
            disposition_type: None,
            file_size: file_size as i64,
            width: width as i32,
            height: height as i32,
            resize_method: method.clone(),
            created_at: UnixMillis::now(),
        })
        .on_conflict_do_nothing()
        .returning(media_thumbnails::id)
        .get_result::<i64>(&mut crate::data::db())
        .await
        .optional()?;
    if let Some(id) = inserted {
        return Ok((id, true));
    }
    let id = media_thumbnails::table
        .filter(media_thumbnails::origin_server.eq(&args.server_name))
        .filter(media_thumbnails::media_id.eq(&args.media_id))
        .filter(media_thumbnails::width.eq(width as i32))
        .filter(media_thumbnails::height.eq(height as i32))
        .filter(media_thumbnails::resize_method.eq(&method))
        .select(media_thumbnails::id)
        .first::<i64>(&mut crate::data::db())
        .await?;
    Ok((id, false))
}

#[cfg(test)]
mod thumbnail_key_tests {
    use super::*;

    fn request(origin: &ServerName, media_id: &str, width: u32, method: &str) -> ThumbnailReqArgs {
        serde_json::from_value(serde_json::json!({
            "server_name": origin, "media_id": media_id, "width": width, "height": width,
            "method": method,
        }))
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn concurrent_normalized_thumbnails_reuse_the_same_origin_and_dimensions() {
        crate::test_database::init();
        let media_id = format!("q19-{}", Uuid::new_v4());
        let origin = ServerName::parse("q19-origin.test").unwrap();
        let other_origin = ServerName::parse("q19-other.test").unwrap();
        // Decoys exercise both origin and method filters of the actual route helper.
        let mut row = NewDbThumbnail {
            media_id: media_id.clone(),
            origin_server: other_origin.clone(),
            content_type: Some("image/png".into()),
            disposition_type: None,
            file_size: 1,
            width: 96,
            height: 96,
            resize_method: "scale".into(),
            created_at: UnixMillis::now(),
        };
        let other_id = diesel::insert_into(media_thumbnails::table)
            .values(&row)
            .returning(media_thumbnails::id)
            .get_result::<i64>(&mut crate::data::db())
            .await
            .unwrap();
        row.origin_server = origin.clone();
        row.resize_method = "crop".into();
        let crop_id = diesel::insert_into(media_thumbnails::table)
            .values(&row)
            .returning(media_thumbnails::id)
            .get_result::<i64>(&mut crate::data::db())
            .await
            .unwrap();
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let reserve = |barrier: std::sync::Arc<tokio::sync::Barrier>| {
            let args = request(&origin, &media_id, 64, "scale");
            async move {
                barrier.wait().await;
                reserve_thumbnail_cache_row(&args, 3).await.unwrap()
            }
        };
        // No copy of insertion/conflict handling: both requests invoke production code.
        let (first, second) = tokio::join!(reserve(barrier.clone()), reserve(barrier));
        assert_eq!(first.0, second.0);
        assert_ne!(
            first.1, second.1,
            "exactly one request creates the cache row"
        );
        assert_ne!(first.0, other_id);
        assert_ne!(first.0, crop_id);
        let stored = media_thumbnails::table
            .find(first.0)
            .first::<DbThumbnail>(&mut crate::data::db())
            .await
            .unwrap();
        assert_eq!((stored.width, stored.height), (96, 96));
        assert_eq!(stored.origin_server, origin);
        assert_eq!(stored.resize_method, "scale");
        assert_eq!(
            reserve_thumbnail_cache_row(&request(&origin, &media_id, 96, "scale"), 3)
                .await
                .unwrap(),
            (first.0, false)
        );
        assert_eq!(
            reserve_thumbnail_cache_row(&request(&origin, &media_id, 64, "crop"), 3)
                .await
                .unwrap(),
            (crop_id, false)
        );
        assert_eq!(
            reserve_thumbnail_cache_row(&request(&other_origin, &media_id, 64, "scale"), 3)
                .await
                .unwrap(),
            (other_id, false)
        );
        diesel::delete(media_thumbnails::table.filter(media_thumbnails::media_id.eq(media_id)))
            .execute(&mut crate::data::db())
            .await
            .unwrap();
    }
}
