use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use diesel::prelude::*;
use futures_util::{Stream, StreamExt};
use horme::RunQueryDsl;
use salvo::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use salvo::http::{HeaderMap, ResBody, StatusCode};
use salvo::{Request, Response};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::{Dimension, FileMeta};
use crate::core::federation::media::{ContentReqArgs, FileOrLocation, try_from_multipart_mixed};
use crate::core::http_headers::ContentDisposition;
use crate::core::identifiers::*;
use crate::core::{MatrixError, Mxc, ServerName, UserId};
use crate::data::schema::*;
use crate::exts::*;
use crate::utils::read_response_limited;
use crate::{AppError, AppResult, config};

static REMOTE_DOWNLOADS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    Arc::new(Semaphore::new(
        config::get().media.max_concurrent_remote_downloads,
    ))
});

static UNAUTHENTICATED_REMOTE_DOWNLOADS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    Arc::new(Semaphore::new(
        config::get()
            .media
            .max_concurrent_unauthenticated_remote_downloads,
    ))
});

const MAX_LEGACY_REMOTE_RATE_BUCKETS: usize = 16_384;

struct LegacyRateBucket {
    tokens: f64,
    updated_at: Instant,
    expires_at: Option<Instant>,
}

#[derive(Default)]
struct LegacyRateBuckets {
    buckets: HashMap<String, LegacyRateBucket>,
    expiry: BTreeSet<(Instant, String)>,
}

struct LegacyRemoteRateLimiter {
    buckets: Mutex<LegacyRateBuckets>,
}

impl LegacyRemoteRateLimiter {
    fn new() -> Self {
        Self {
            buckets: Mutex::new(LegacyRateBuckets::default()),
        }
    }

    fn check(&self, key: &str, cfg: &crate::config::RateLimitConfig) -> AppResult<()> {
        if cfg.per_second <= 0.0 || cfg.burst == 0 {
            return Ok(());
        }
        if !cfg.per_second.is_finite() {
            return Err(Self::limited(None));
        }

        let now = Instant::now();
        let mut state = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        while state.expiry.first().is_some_and(|(at, _)| *at <= now) {
            let (_, expired_key) = state.expiry.pop_first().expect("expiry was checked");
            state.buckets.remove(&expired_key);
        }

        let burst = cfg.burst as f64;
        let Some(mut bucket) = state.buckets.remove(key) else {
            if state.buckets.len() >= MAX_LEGACY_REMOTE_RATE_BUCKETS {
                return Err(Self::limited(Some(Duration::from_secs(1))));
            }
            Self::store_bucket(&mut state, key, burst - 1.0, now, cfg);
            return Ok(());
        };
        if let Some(at) = bucket.expires_at {
            state.expiry.remove(&(at, key.to_owned()));
        }
        let now = now.max(bucket.updated_at);
        let elapsed = now.duration_since(bucket.updated_at).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * cfg.per_second).min(burst);
        let result = if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let delay = Duration::try_from_secs_f64((1.0 - bucket.tokens) / cfg.per_second).ok();
            Err(Self::limited(delay))
        };
        Self::store_bucket(&mut state, key, bucket.tokens, now, cfg);
        result
    }

    fn store_bucket(
        state: &mut LegacyRateBuckets,
        key: &str,
        tokens: f64,
        now: Instant,
        cfg: &crate::config::RateLimitConfig,
    ) {
        let deficit = cfg.burst as f64 - tokens;
        if deficit <= 0.0 {
            return;
        }
        let expires_at = Duration::try_from_secs_f64(deficit / cfg.per_second)
            .ok()
            .and_then(|delay| delay.checked_add(Duration::from_nanos(1)))
            .and_then(|delay| now.checked_add(delay));
        if let Some(at) = expires_at {
            state.expiry.insert((at, key.to_owned()));
        }
        state.buckets.insert(
            key.to_owned(),
            LegacyRateBucket {
                tokens,
                updated_at: now,
                expires_at,
            },
        );
    }

    fn limited(delay: Option<Duration>) -> AppError {
        MatrixError::limit_exceeded(
            "Too many unauthenticated remote media requests. Please try again later.",
            delay.map(crate::core::error::RetryAfter::Delay),
        )
        .into()
    }
}

static LEGACY_REMOTE_MEDIA_LIMITER: LazyLock<LegacyRemoteRateLimiter> =
    LazyLock::new(LegacyRemoteRateLimiter::new);

fn extract_client_ip_key(req: &Request) -> Option<String> {
    let peer = match req.remote_addr() {
        salvo::conn::SocketAddr::IPv4(a) => IpAddr::V4(*a.ip()),
        salvo::conn::SocketAddr::IPv6(a) => IpAddr::V6(*a.ip()),
        _ => return None,
    };
    let forwarded = req
        .headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok());
    let trusted = &config::get().trusted_proxies;
    let ip = match forwarded {
        None => peer,
        Some(forwarded) => {
            let mut client = peer;
            for hop in forwarded.split(',').rev() {
                if !is_trusted_proxy_ip(client, trusted) {
                    break;
                }
                let Ok(next) = hop.trim().parse() else {
                    client = peer;
                    break;
                };
                client = next;
            }
            client
        }
    };
    Some(crate::hoops::rate_limit_ip_key(ip))
}

fn is_trusted_proxy_ip(ip: IpAddr, trusted_proxies: &[String]) -> bool {
    let cidrs: Vec<ipaddress::IPAddress> = trusted_proxies
        .iter()
        .filter_map(|cidr| ipaddress::IPAddress::parse(cidr).ok())
        .filter(|cidr| {
            (cidr.is_ipv4() && cidr.prefix.num <= 32) || (cidr.is_ipv6() && cidr.prefix.num <= 128)
        })
        .collect();
    if cidrs.is_empty() {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => !config::ip_is_allowed_by_cidrs(IpAddr::V6(v4.to_ipv6_mapped()), &cidrs),
        IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some() => {
            !config::ip_is_allowed_by_cidrs(IpAddr::V6(v6), &cidrs)
        }
        IpAddr::V6(v6) => {
            let v6_cidrs: Vec<ipaddress::IPAddress> =
                cidrs.into_iter().filter(|cidr| cidr.is_ipv6()).collect();
            !v6_cidrs.is_empty() && !config::ip_is_allowed_by_cidrs(IpAddr::V6(v6), &v6_cidrs)
        }
    }
}

async fn shares_joined_room_with_local_server(server_name: &ServerName) -> AppResult<bool> {
    #[derive(diesel::QueryableByName)]
    struct ExistsRow {
        #[diesel(sql_type = diesel::sql_types::Bool)]
        shared: bool,
    }
    let row = diesel::sql_query(
        "SELECT EXISTS( \
             SELECT 1 \
             FROM room_joined_servers AS r_remote \
             INNER JOIN room_joined_servers AS r_local \
                 ON r_local.room_id = r_remote.room_id \
             WHERE r_remote.server_id = $1 \
               AND r_local.server_id = $2 \
         ) AS shared",
    )
    .bind::<diesel::sql_types::Text, _>(server_name.as_str())
    .bind::<diesel::sql_types::Text, _>(config::server_name().as_str())
    .get_result::<ExistsRow>(&mut crate::data::db())
    .await?;
    Ok(row.shared)
}

pub(crate) fn admit_remote_download() -> AppResult<OwnedSemaphorePermit> {
    admit_download(REMOTE_DOWNLOADS.clone())
}

pub(crate) async fn admit_unauthenticated_remote_fetch(
    server_name: &ServerName,
    req: &Request,
) -> AppResult<OwnedSemaphorePermit> {
    let conf = config::get();
    if !conf.media.allow_unauthenticated_remote_fetch {
        return Err(MatrixError::not_found("Media not found.").into());
    }
    if conf.media.require_known_server_for_legacy_remote
        && !shares_joined_room_with_local_server(server_name).await?
    {
        warn!(
            %server_name,
            "Refusing unauthenticated legacy remote media fetch from server without shared room"
        );
        return Err(MatrixError::not_found("Media not found.").into());
    }
    let ip_key = extract_client_ip_key(req);
    LEGACY_REMOTE_MEDIA_LIMITER.check(
        ip_key.as_deref().unwrap_or("unknown"),
        &conf.media.rc_legacy_remote_media,
    )?;
    admit_download(UNAUTHENTICATED_REMOTE_DOWNLOADS.clone())
}

pub(crate) fn is_cachable_remote_thumbnail(content_type: &str, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let Ok(parsed_mime) = content_type.parse::<mime::Mime>() else {
        return false;
    };
    if parsed_mime.type_() != mime::IMAGE || parsed_mime.subtype() == mime::SVG {
        return false;
    }
    image::guess_format(bytes).is_ok()
}

fn admit_download(slots: Arc<Semaphore>) -> AppResult<OwnedSemaphorePermit> {
    slots.try_acquire_owned().map_err(|_| {
        MatrixError::limit_exceeded(
            "Too many remote downloads",
            Some(crate::core::error::RetryAfter::Delay(Duration::from_secs(
                1,
            ))),
        )
        .into()
    })
}

// The response body owns the permit until EOF, stream failure or client cancellation.
fn budgeted_stream<S, E>(
    source: S,
    permit: OwnedSemaphorePermit,
    max: usize,
) -> impl Stream<Item = std::io::Result<bytes::Bytes>> + Send
where
    S: Stream<Item = Result<bytes::Bytes, E>> + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    budgeted_stream_guarded(source, permit, max)
}

fn budgeted_stream_guarded<S, E, G>(
    source: S,
    guard: G,
    max: usize,
) -> impl Stream<Item = std::io::Result<bytes::Bytes>> + Send
where
    S: Stream<Item = Result<bytes::Bytes, E>> + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
    G: Send + 'static,
{
    futures_util::stream::try_unfold(
        (Box::pin(source), guard, 0usize),
        move |(mut source, guard, used)| async move {
            match source.next().await {
                None => Ok(None),
                Some(Err(error)) => Err(std::io::Error::other(error)),
                Some(Ok(chunk)) => {
                    if chunk.len() > max.saturating_sub(used) {
                        return Err(std::io::Error::other(
                            "Remote media exceeds download budget",
                        ));
                    }
                    let used = used + chunk.len();
                    Ok(Some((chunk, (source, guard, used))))
                }
            }
        },
    )
}

pub async fn fetch_remote_content(
    server_name: &ServerName,
    media_id: &str,
    requested_filename: Option<&str>,
    authenticated: bool,
    req: &Request,
    res: &mut Response,
) -> AppResult<()> {
    res.add_header("X-Content-Type-Options", "nosniff", true)?;
    crate::media::validate_media_id(media_id)?;
    check_fetch_authorized(&Mxc {
        server_name,
        media_id,
    })?;
    let unauthed_permit = if authenticated {
        None
    } else {
        Some(admit_unauthenticated_remote_fetch(server_name, req).await?)
    };
    let permit = admit_download(REMOTE_DOWNLOADS.clone())?;

    let content_req = crate::core::media::content_request(
        &server_name.origin().await,
        crate::core::media::ContentReqArgs {
            server_name: server_name.to_owned(),
            media_id: media_id.to_owned(),
            timeout_ms: Duration::from_secs(20),
            allow_remote: true,
            allow_redirect: true,
        },
    )?
    .into_inner();
    let content_response = if let Ok(content_response) =
        crate::sending::send_federation_request(server_name, content_req, None).await
    {
        content_response
    } else {
        let content_req = crate::core::federation::media::content_request(
            &server_name.origin().await,
            ContentReqArgs {
                media_id: media_id.to_owned(),
                timeout_ms: Duration::from_secs(20),
            },
        )?
        .into_inner();
        crate::sending::send_federation_request(server_name, content_req, None).await?
    };

    let media_conf = &config::get().media;
    let max = if authenticated {
        media_conf.max_remote_media_size
    } else {
        media_conf
            .max_remote_media_size
            .min(media_conf.max_unauthenticated_remote_fetch_size)
    };
    if content_response
        .content_length()
        .is_some_and(|length| length > max as u64)
    {
        return Err(MatrixError::too_large("Remote media exceeds download budget").into());
    }
    let Some(content_type_header) = response_content_type(&content_response)
        .filter(|content_type| is_multipart_mixed(content_type))
    else {
        // The legacy endpoint answers with the file itself. Do not forward
        // arbitrary response headers from a remote server under our origin.
        let status = content_response.status();
        apply_legacy_response_headers(content_response.headers(), status, requested_filename, res)?;
        res.status_code(status);
        res.stream(budgeted_stream_guarded(
            content_response.bytes_stream(),
            (permit, unauthed_permit),
            max,
        ));
        return Ok(());
    };

    let body = read_response_limited(content_response, max).await?;

    let content = match try_from_multipart_mixed(&content_type_header, &body) {
        Ok((_metadata, FileOrLocation::File(content))) => content,
        Ok((_metadata, FileOrLocation::Location(location))) => {
            // Following the location requires an outbound request to a server
            // controlled URL, which needs its own protections before we can
            // make it.
            warn!("remote media {media_id} on {server_name} is served from {location}");
            render_bad_gateway(
                res,
                "Remote media is served from an external location, which is not supported",
            );
            return Ok(());
        }
        Err(e) => {
            warn!("failed to parse media response from {server_name}: {e}");
            render_bad_gateway(res, "Failed to parse remote media response");
            return Ok(());
        }
    };

    let content_type = content
        .content_type
        .as_deref()
        .unwrap_or(mime::APPLICATION_OCTET_STREAM.as_ref());
    let filename = requested_filename.or_else(|| {
        content
            .content_disposition
            .as_ref()
            .and_then(|disposition| disposition.filename.as_deref())
    });
    crate::utils::content_disposition::apply_download_headers(res, content_type, filename)?;
    res.status_code(StatusCode::OK);
    let file = bytes::Bytes::from(content.file);
    res.stream(budgeted_stream_guarded(
        futures_util::stream::once(async move { Ok::<_, std::io::Error>(file) }),
        (permit, unauthed_permit),
        max,
    ));

    Ok(())
}

fn apply_legacy_response_headers(
    headers: &HeaderMap,
    status: StatusCode,
    requested_filename: Option<&str>,
    res: &mut Response,
) -> AppResult<()> {
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty());

    if !status.is_success() {
        let safe_ct = crate::utils::content_disposition::sanitize_media_content_type(content_type);
        res.add_header(CONTENT_TYPE, safe_ct, true)?;
        res.add_header(
            "Content-Security-Policy",
            crate::utils::content_disposition::MEDIA_CONTENT_SECURITY_POLICY,
            true,
        )?;
        res.add_header("X-Content-Type-Options", "nosniff", true)?;
        return Ok(());
    }

    let content_type = content_type.unwrap_or(mime::APPLICATION_OCTET_STREAM.as_ref());
    let remote_filename = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| ContentDisposition::from_str(value).ok())
        .and_then(|disposition| disposition.filename);
    crate::utils::content_disposition::apply_download_headers(
        res,
        content_type,
        requested_filename.or(remote_filename.as_deref()),
    )
}

/// Read a federation media response, unwrapping the `multipart/mixed` body the
/// authenticated endpoints answer with.
async fn read_media_response(response: reqwest::Response, max_size: usize) -> AppResult<FileMeta> {
    let content_type = response_content_type(&response);

    let Some(content_type) = content_type.filter(|content_type| is_multipart_mixed(content_type))
    else {
        return read_thumbnail_file(response, max_size).await;
    };

    let body = read_response_limited(response, max_size).await?;
    let (_metadata, content) = try_from_multipart_mixed(&content_type, &body)
        .map_err(|e| AppError::public(format!("Failed to parse remote media response: {e}")))?;

    match content {
        FileOrLocation::File(content) => Ok(FileMeta {
            content: Some(content.file),
            content_type: content.content_type,
            content_disposition: content.content_disposition,
        }),
        FileOrLocation::Location(location) => {
            // A Location is an independent, unsigned request. Keep the original
            // download permit and byte budget, and never resolve nested envelopes.
            let url = url::Url::parse(&location)
                .map_err(|_| AppError::public("Invalid thumbnail location"))?;
            if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
                return Err(AppError::public("Invalid thumbnail location"));
            }
            crate::utils::url_guard::ensure_safe_outbound_url(&url)?;
            let response = crate::sending::thumbnail_location_client()
                .get(url)
                .send()
                .await
                .map_err(|error| error.without_url())?;
            if response.status() != StatusCode::OK {
                return Err(AppError::public("Delegated thumbnail unavailable"));
            }
            read_thumbnail_file(response, max_size).await
        }
    }
}

async fn read_thumbnail_file(response: reqwest::Response, max_size: usize) -> AppResult<FileMeta> {
    let content_type = response_content_type(&response);
    let content_disposition = response
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| ContentDisposition::from_str(s).ok());
    let file = read_response_limited(response, max_size).await?.to_vec();

    Ok(FileMeta {
        content: Some(file),
        content_type,
        content_disposition,
    })
}

fn response_content_type(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned)
}

fn is_multipart_mixed(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .eq_ignore_ascii_case("multipart/mixed")
}

fn render_bad_gateway(res: &mut Response, error: &str) {
    res.status_code(StatusCode::BAD_GATEWAY);
    res.body = ResBody::Once(
        serde_json::json!({ "errcode": "M_UNKNOWN", "error": error })
            .to_string()
            .into(),
    );
}

pub async fn fetch_remote_thumbnail(
    mxc: &Mxc<'_>,
    user: Option<&UserId>,
    server: Option<&ServerName>,
    timeout_ms: Duration,
    dim: &Dimension,
) -> AppResult<FileMeta> {
    fetch_remote_thumbnail_with_cache(mxc, user, server, timeout_ms, dim, true).await
}

pub async fn fetch_remote_thumbnail_with_cache(
    mxc: &Mxc<'_>,
    user: Option<&UserId>,
    server: Option<&ServerName>,
    timeout_ms: Duration,
    dim: &Dimension,
    persist_cache: bool,
) -> AppResult<FileMeta> {
    crate::media::validate_media_id(mxc.media_id)?;
    let _permit = admit_download(REMOTE_DOWNLOADS.clone())?;
    check_fetch_authorized(mxc)?;

    match fetch_thumbnail_authenticated(mxc, user, server, timeout_ms, dim, persist_cache).await {
        // Only an unsupported endpoint warrants a second request. In particular,
        // never retry a size rejection, a denial or malformed multipart as v3.
        Err(AppError::Matrix(error))
            if error.status_code == Some(StatusCode::NOT_FOUND)
                && matches!(
                    error.kind,
                    crate::core::error::ErrorKind::Unrecognized
                        | crate::core::error::ErrorKind::Unknown
                ) =>
        {
            fetch_thumbnail_unauthenticated(mxc, user, server, timeout_ms, dim, persist_cache).await
        }
        result => result,
    }
}

async fn fetch_thumbnail_authenticated(
    mxc: &Mxc<'_>,
    user: Option<&UserId>,
    server: Option<&ServerName>,
    timeout_ms: Duration,
    dim: &Dimension,
    persist_cache: bool,
) -> AppResult<FileMeta> {
    let target_server = server.unwrap_or(mxc.server_name);
    let origin = target_server.origin().await;

    // Build the federation thumbnail request using the authenticated media API (v1)
    let thumbnail_req = crate::core::federation::media::thumbnail_request(
        &origin,
        crate::core::federation::media::ThumbnailReqArgs {
            media_id: mxc.media_id.to_owned(),
            method: Some(dim.method.clone()),
            width: dim.width,
            height: dim.height,
            timeout_ms,
            // The shared cache does not distinguish animated variants.
            animated: Some(false),
        },
    )?
    .into_inner();

    // Send federation request. The authenticated endpoint answers with a
    // `multipart/mixed` body, which `read_media_response` unwraps for us.
    let response =
        crate::sending::send_federation_request(target_server, thumbnail_req, None).await?;
    let meta = read_media_response(response, config::get().media.max_remote_thumbnail_size).await?;

    if persist_cache {
        save_fetched_thumbnail(mxc, user, dim, &meta).await;
    }

    Ok(meta)
}

// async fn fetch_content_authenticated(
//     mxc: &Mxc<'_>,
//     user: Option<&UserId>,
//     server: Option<&ServerName>,
//     timeout_ms: Duration,
// ) -> AppResult<FileMeta> {
// use federation::authenticated_media::get_content::v1::{Request, Response};

// let request = Request {
// 	media_id: mxc.media_id.into(),
// 	timeout_ms,
// };

// let Response { content, .. } = self
// 	.federation_request(mxc, user, server, request)
// 	.await?;

// match content {
// 	| FileOrLocation::File(content) => self.handle_content_file(mxc, user, content).await,
// 	| FileOrLocation::Location(location) => self.handle_location(mxc, user, &location).await,
// }
// }

async fn fetch_thumbnail_unauthenticated(
    mxc: &Mxc<'_>,
    user: Option<&UserId>,
    server: Option<&ServerName>,
    timeout_ms: Duration,
    dim: &Dimension,
    persist_cache: bool,
) -> AppResult<FileMeta> {
    let target_server = server.unwrap_or(mxc.server_name);
    let origin = target_server.origin().await;

    // Build the legacy (unauthenticated) media thumbnail request (v3)
    let thumbnail_req = crate::core::media::thumbnail_request(
        &origin,
        mxc.server_name,
        crate::core::media::ThumbnailReqArgs {
            server_name: mxc.server_name.to_owned(),
            media_id: mxc.media_id.to_owned(),
            method: Some(dim.method.clone()),
            width: dim.width,
            height: dim.height,
            allow_remote: true,
            timeout_ms,
            allow_redirect: true,
        },
    )?
    .into_inner();

    // Send federation request
    let response =
        crate::sending::send_federation_request(target_server, thumbnail_req, None).await?;
    let meta = read_media_response(response, config::get().media.max_remote_thumbnail_size).await?;

    if persist_cache {
        save_fetched_thumbnail(mxc, user, dim, &meta).await;
    }

    Ok(meta)
}

/// Save a thumbnail fetched from a remote server locally, for caching.
async fn save_fetched_thumbnail(
    mxc: &Mxc<'_>,
    user: Option<&UserId>,
    dim: &Dimension,
    meta: &FileMeta,
) {
    let Some(file) = meta.content.as_deref() else {
        return;
    };
    let Some(content_type) = meta.content_type.as_deref() else {
        return;
    };
    if !is_cachable_remote_thumbnail(content_type, file) {
        return;
    }

    if let Err(e) = crate::media::save_thumbnail(
        mxc,
        user,
        Some(content_type),
        meta.content_disposition.as_ref(),
        dim,
        file,
    )
    .await
    {
        warn!("Failed to save fetched thumbnail locally: {e}");
    }
}

// async fn fetch_content_unauthenticated(
//     mxc: &Mxc<'_>,
//     user: Option<&UserId>,
//     server: Option<&ServerName>,
//     timeout_ms: Duration,
// ) -> AppResult<FileMeta> {
// use media::get_content::v3::{Request, Response};

// let request = Request {
// 	allow_remote: true,
// 	allow_redirect: true,
// 	server_name: mxc.server_name.into(),
// 	media_id: mxc.media_id.into(),
// 	timeout_ms,
// };

// let Response {
// 	file, content_type, content_disposition, ..
// } = self
// 	.federation_request(mxc, user, server, request)
// 	.await?;

// let content = Content { file, content_type, content_disposition };

// handle_content_file(mxc, user, content).await
// }

// async fn handle_thumbnail_file(
//     mxc: &Mxc<'_>,
//     user: Option<&UserId>,
//     dim: &Dimension,
//     content: Content,
// ) -> AppResult<FileMeta> {
//     let content_disposition = make_content_disposition(
//         content.content_disposition,
//         content.content_type.as_deref(),
//         None,
//     );

//     crate::media::save_thumbnail(
//         mxc,
//         user,
//         content.content_type.as_deref(),
//         Some(&content_disposition),
//         dim,
//         &content.file,
//     )
//     .await
//     .map(|()| FileMeta {
//         content: Some(content.file),
//         content_type: content.content_type.map(Into::into),
//         content_disposition: Some(content_disposition),
//     })
// }

// async fn handle_content_file(
//     mxc: &Mxc<'_>,
//     user: Option<&UserId>,
//     content: Content,
// ) -> AppResult<FileMeta> {
// let content_disposition = make_content_disposition(
// 	content.content_disposition.as_ref(),
// 	content.content_type.as_deref(),
// 	None,
// );

// create(
// 	mxc,
// 	user,
// 	Some(&content_disposition),
// 	content.content_type.as_deref(),
// 	&content.file,
// )
// .await
// .map(|()| FileMeta {
// 	content: Some(content.file),
// 	content_type: content.content_type.map(Into::into),
// 	content_disposition: Some(content_disposition),
// })
// }

// async fn handle_location(
//     mxc: &Mxc<'_>,
//     user: Option<&UserId>,
//     location: &str,
// ) -> AppResult<FileMeta> {
//     location_request(location)
//         .await
//         .map_err(|error| AppError::public("fetching media from location failed"))
// }

// async fn location_request(location: &str) -> AppResult<FileMeta> {
// let response = self
// 	.services
// 	.client
// 	.extern_media
// 	.get(location)
// 	.send()
// 	.await?;

// let content_type = response
// 	.headers()
// 	.get(CONTENT_TYPE)
// 	.map(HeaderValue::to_str)
// 	.and_then(Result::ok)
// 	.map(str::to_owned);

// let content_disposition = response
// 	.headers()
// 	.get(CONTENT_DISPOSITION)
// 	.map(HeaderValue::as_bytes)
// 	.map(TryFrom::try_from)
// 	.and_then(Result::ok);

// response
// 	.bytes()
// 	.await
// 	.map(Vec::from)
// 	.map_err(Into::into)
// 	.map(|content| FileMeta {
// 		content: Some(content),
// 		content_type: content_type.clone(),
// 		content_disposition: Some(make_content_disposition(
// 			content_disposition.as_ref(),
// 			content_type.as_deref(),
// 			None,
// 		)),
// 	})
// }

// async fn federation_request<Request>(
//     mxc: &Mxc<'_>,
//     user: Option<&UserId>,
//     server: Option<&ServerName>,
//     request: Request,
// ) -> Result<Request::IncomingResponse>
// where
//     Request: OutgoingRequest + Send + Debug,
// {
//     unimplemented!()
// self.services
// 	.sending
// 	.send_federation_request(server.unwrap_or(mxc.server_name), request)
// 	.await
// }

// pub async fn fetch_remote_thumbnail_legacy(
//     body: &media::get_content_thumbnail::v3::Request,
// ) -> AppResult<media::get_content_thumbnail::v3::Response> {
//     unimplemented!()
// let mxc = Mxc {
// 	server_name: &body.server_name,
// 	media_id: &body.media_id,
// };

// self.check_legacy_freeze()?;
// self.check_fetch_authorized(&mxc)?;
// let response = self
// 	.services
// 	.sending
// 	.send_federation_request(mxc.server_name, media::get_content_thumbnail::v3::Request {
// 		allow_remote: body.allow_remote,
// 		height: body.height,
// 		width: body.width,
// 		method: body.method.clone(),
// 		server_name: body.server_name.clone(),
// 		media_id: body.media_id.clone(),
// 		timeout_ms: body.timeout_ms,
// 		allow_redirect: body.allow_redirect,
// 		animated: body.animated,
// 	})
// 	.await?;

// let dim = Dim::from_ruma(body.width, body.height, body.method.clone())?;
// self.upload_thumbnail(
// 	&mxc,
// 	None,
// 	None,
// 	response.content_type.as_deref(),
// 	&dim,
// 	&response.file,
// )
// .await?;

// Ok(response)
// }

// pub async fn fetch_remote_content_legacy(
//     mxc: &Mxc<'_>,
//     allow_redirect: bool,
//     timeout_ms: Duration,
// ) -> AppResult<media::get_content::v3::Response> {
//     unimplemented!()
// self.check_legacy_freeze()?;
// self.check_fetch_authorized(mxc)?;
// let response = self
// 	.services
// 	.sending
// 	.send_federation_request(mxc.server_name, media::get_content::v3::Request {
// 		allow_remote: true,
// 		server_name: mxc.server_name.into(),
// 		media_id: mxc.media_id.into(),
// 		timeout_ms,
// 		allow_redirect,
// 	})
// 	.await?;

// let content_disposition = make_content_disposition(
// 	response.content_disposition.as_ref(),
// 	response.content_type.as_deref(),
// 	None,
// );

// create(
// 	mxc,
// 	None,
// 	Some(&content_disposition),
// 	response.content_type.as_deref(),
// 	&response.file,
// )
// .await?;

// Ok(response)
// }

pub(crate) fn check_fetch_authorized(mxc: &Mxc<'_>) -> AppResult<()> {
    let conf = config::get();
    let raw_host = mxc.server_name.host();
    let normalized = raw_host.trim_end_matches('.').to_ascii_lowercase();
    let blocked = [&raw_host, &normalized.as_str()].iter().any(|host| {
        conf.media.prevent_downloads_from.is_match(host)
            || conf.forbidden_remote_server_names.is_match(host)
    });
    if blocked {
        // we'll lie to the client and say the blocked server's media was not found and
        // log. the client has no way of telling anyways so this is a security bonus.
        warn!(%mxc, "Received request for media on blocklisted server");
        return Err(MatrixError::not_found("Media not found.").into());
    }

    Ok(())
}

// fn check_legacy_freeze() -> AppResult<()> {
//     unimplemented!()
// self.services
// 	.server
// 	.config
// 	.freeze_legacy_media
// 	.then_some(())
// 	.ok_or(err!(Request(NotFound("Remote media is frozen."))))
// }

pub async fn delete_past_remote_media(
    time: SystemTime,
    before: bool,
    after: bool,
    yes_i_want_to_delete_local_media: bool,
) -> AppResult<u64> {
    if before && after {
        return Err(AppError::public(
            "Please only pick one argument, --before or --after.",
        ));
    }
    if !(before || after) {
        return Err(AppError::public(
            "Please pick one argument, --before or --after.",
        ));
    }

    let time = time.duration_since(UNIX_EPOCH)?.as_millis();

    let mut query = media_metadatas::table.into_boxed();
    if !yes_i_want_to_delete_local_media {
        query = query.filter(media_metadatas::origin_server.ne(config::server_name()));
    }
    query = if before {
        query.filter(media_metadatas::created_at.lt(time as i64))
    } else {
        query.filter(media_metadatas::created_at.gt(time as i64))
    };
    let mxcs = query
        .select((media_metadatas::origin_server, media_metadatas::media_id))
        .load::<(OwnedServerName, String)>(&mut crate::data::db())
        .await?;

    let mut count = 0;
    for (origin_server, media_id) in &mxcs {
        delete_remote_media(origin_server, media_id, yes_i_want_to_delete_local_media).await?;
        count += 1;
    }
    Ok(count)
}

pub async fn delete_remote_media(
    server_name: &ServerName,
    media_id: &str,
    yes_i_want_to_delete_local_media: bool,
) -> AppResult<()> {
    if server_name == config::server_name() && !yes_i_want_to_delete_local_media {
        return Err(AppError::public(
            "Deleting local media requires explicit confirmation.",
        ));
    }
    crate::media::delete_media(server_name, media_id).await
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use salvo::Response;
    use salvo::http::header::{
        CONNECTION, CONTENT_DISPOSITION, CONTENT_TYPE, LOCATION, SET_COOKIE,
    };
    use salvo::http::{HeaderMap, HeaderValue, StatusCode};

    use super::apply_legacy_response_headers;
    use crate::core::http_headers::{ContentDisposition, ContentDispositionType};

    #[test]
    fn legacy_media_only_forwards_rebuilt_safe_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/html"));
        headers.insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static("inline; filename=remote.html"),
        );
        headers.insert(SET_COOKIE, HeaderValue::from_static("session=attacker"));
        headers.insert(LOCATION, HeaderValue::from_static("https://attacker.test"));
        headers.insert(CONNECTION, HeaderValue::from_static("close"));

        let mut response = Response::new();
        apply_legacy_response_headers(
            &headers,
            StatusCode::OK,
            Some("requested.html"),
            &mut response,
        )
        .unwrap();

        assert_eq!(response.headers().get(CONTENT_TYPE).unwrap(), "text/html");
        let disposition = response
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| ContentDisposition::from_str(value).ok())
            .unwrap();
        assert_eq!(
            disposition.disposition_type,
            ContentDispositionType::Attachment
        );
        assert_eq!(disposition.filename.as_deref(), Some("requested.html"));
        assert_eq!(
            response
                .headers()
                .get("Cross-Origin-Resource-Policy")
                .unwrap(),
            "cross-origin"
        );
        assert!(!response.headers().contains_key(SET_COOKIE));
        assert!(!response.headers().contains_key(LOCATION));
        assert!(!response.headers().contains_key(CONNECTION));
    }

    #[test]
    fn legacy_media_keeps_a_remote_filename_when_none_was_requested() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("image/png"));
        headers.insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=remote.png"),
        );

        let mut response = Response::new();
        apply_legacy_response_headers(&headers, StatusCode::OK, None, &mut response).unwrap();

        let disposition = response
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| ContentDisposition::from_str(value).ok())
            .unwrap();
        assert_eq!(disposition.disposition_type, ContentDispositionType::Inline);
        assert_eq!(disposition.filename.as_deref(), Some("remote.png"));
    }

    #[test]
    fn legacy_media_without_a_content_type_uses_safe_defaults() {
        let headers = HeaderMap::new();
        let mut response = Response::new();

        apply_legacy_response_headers(&headers, StatusCode::OK, None, &mut response).unwrap();

        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "application/octet-stream"
        );
        let disposition = response
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| ContentDisposition::from_str(value).ok())
            .unwrap();
        assert_eq!(
            disposition.disposition_type,
            ContentDispositionType::Attachment
        );
        assert!(disposition.filename.is_none());
    }

    #[test]
    fn legacy_error_responses_only_keep_the_content_type() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(SET_COOKIE, HeaderValue::from_static("session=attacker"));

        let mut response = Response::new();
        apply_legacy_response_headers(&headers, StatusCode::NOT_FOUND, None, &mut response)
            .unwrap();

        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "application/json"
        );
        assert!(!response.headers().contains_key(CONTENT_DISPOSITION));
        assert!(!response.headers().contains_key(SET_COOKIE));
    }
}

#[cfg(test)]
mod download_budget_tests {
    use futures_util::{StreamExt, stream};

    use super::*;

    #[tokio::test]
    async fn download_budget_releases_admission_on_eof_error_and_cancellation() {
        let slots = Arc::new(Semaphore::new(1));
        let permit = admit_download(slots.clone()).unwrap();
        assert!(admit_download(slots.clone()).is_err());
        let chunks = stream::iter([
            Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"ab")),
            Ok(bytes::Bytes::from_static(b"cd")),
        ]);
        let mut body = Box::pin(budgeted_stream(chunks, permit, 3));
        assert_eq!(body.next().await.unwrap().unwrap().as_ref(), b"ab");
        assert!(body.next().await.unwrap().is_err());
        assert_eq!(slots.available_permits(), 1);
        let permit = admit_download(slots.clone()).unwrap();
        let body = Box::pin(budgeted_stream(
            stream::pending::<Result<bytes::Bytes, std::io::Error>>(),
            permit,
            3,
        ));
        drop(body);
        assert_eq!(slots.available_permits(), 1);
        let permit = admit_download(slots.clone()).unwrap();
        let mut body = Box::pin(budgeted_stream(
            stream::empty::<Result<bytes::Bytes, std::io::Error>>(),
            permit,
            3,
        ));
        assert!(body.next().await.is_none());
        assert_eq!(slots.available_permits(), 1);
        let permit = admit_download(slots.clone()).unwrap();
        let mut body = Box::pin(budgeted_stream(
            stream::iter([Err::<bytes::Bytes, _>(std::io::Error::other("upstream"))]),
            permit,
            3,
        ));
        assert!(body.next().await.unwrap().is_err());
        assert_eq!(slots.available_permits(), 1);
    }
}
