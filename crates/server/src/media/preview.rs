use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex as StdMutex, OnceLock, RwLock};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use url::Url;

use crate::core::identifiers::*;
use crate::core::{MatrixError, UnixMillis};
use crate::data::media::{DbUrlPreview, NewDbMetadata, NewDbUrlPreview};
use crate::sending::resolver;
use crate::utils::url_guard;
use crate::{AppResult, TlsNameMap, config, data, storage, utils};

mod delegation;

// Includes requests waiting for the same URL, so both the lock table and the
// work admitted past a cache miss have a hard bound. Excess callers retry
// instead of building an unbounded semaphore/keyed-lock wait queue.
const MAX_PREVIEW_REQUESTS: usize = 16;
static PREVIEW_REQUESTS: LazyLock<PreviewRequests> =
    LazyLock::new(|| PreviewRequests::new(MAX_PREVIEW_REQUESTS));

struct PreviewRequests {
    slots: Arc<Semaphore>,
    locks: StdMutex<HashMap<String, PreviewLock>>,
}

struct PreviewLock {
    mutex: Arc<Mutex<()>>,
    leases: usize,
}

impl PreviewRequests {
    fn new(capacity: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(capacity)),
            locks: StdMutex::new(HashMap::new()),
        }
    }

    fn try_enter(&self, url: &str) -> AppResult<PreviewLease<'_>> {
        let permit = self.slots.clone().try_acquire_owned().map_err(|_| {
            MatrixError::limit_exceeded(
                "Too many URL previews. Please try again later.",
                Some(crate::core::error::RetryAfter::Delay(Duration::from_secs(
                    1,
                ))),
            )
        })?;
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        let entry = locks.entry(url.to_owned()).or_insert_with(|| PreviewLock {
            mutex: Arc::new(Mutex::new(())),
            leases: 0,
        });
        entry.leases += 1;
        let mutex = entry.mutex.clone();
        Ok(PreviewLease {
            requests: self,
            url: url.to_owned(),
            mutex,
            _permit: permit,
        })
    }
}

struct PreviewLease<'a> {
    requests: &'a PreviewRequests,
    url: String,
    mutex: Arc<Mutex<()>>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for PreviewLease<'_> {
    fn drop(&mut self) {
        // The URL lock is borrowed from this lease, so it is released before
        // the lease can be dropped. Registration and last-reference removal
        // use the same synchronous table lock, including on task cancellation.
        // Count registrations explicitly: Arc fields are dropped after the
        // Drop body, so their strong_count is not a safe concurrent lease count.
        let mut locks = self
            .requests
            .locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = locks
            .get_mut(&self.url)
            .expect("preview lease is registered");
        entry.leases -= 1;
        if entry.leases == 0 {
            locks.remove(&self.url);
        }
    }
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        // Reject redirects so that a public origin cannot 30x to an internal
        // address; install a CIDR-filtering DNS resolver so that hostnames
        // resolving to denylisted IPs (including DNS-rebinding attempts) are
        // refused at connect time. IP-literal hosts skip DNS resolution
        // and are rejected by `url_guard::ensure_safe_outbound_url`.
        let tls_name_override = Arc::new(RwLock::new(TlsNameMap::new()));
        reqwest::ClientBuilder::new()
            .no_proxy()
            .timeout(Duration::from_secs(20))
            .user_agent("Palpo")
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(resolver::Resolver::new_with_cidr_denylist(
                tls_name_override,
            )))
            .build()
            .expect("Failed to create reqwest client")
    })
}

#[derive(Serialize, Default, Clone, Debug)]
pub struct UrlPreviewData {
    #[serde(skip_serializing_if = "Option::is_none", rename(serialize = "og:url"))]
    pub og_url: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename(serialize = "og:title")
    )]
    pub og_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename(serialize = "og:type"))]
    pub og_type: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename(serialize = "og:description")
    )]
    pub og_description: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename(serialize = "og:image")
    )]
    pub og_image: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename(serialize = "matrix:image:size")
    )]
    pub image_size: Option<u64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename(serialize = "og:image:width")
    )]
    pub og_image_width: Option<u32>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename(serialize = "og:image:height")
    )]
    pub og_image_height: Option<u32>,
}
impl UrlPreviewData {
    pub fn into_new_db_url_preview(self, url: impl Into<String>) -> NewDbUrlPreview {
        let Self {
            og_title,
            og_type,
            og_url,
            og_description,
            og_image,
            image_size,
            og_image_width,
            og_image_height,
            ..
        } = self;
        NewDbUrlPreview {
            url: url.into(),
            og_title,
            og_type,
            og_url,
            og_description,
            og_image,
            image_size: image_size.map(|s| s as i64),
            og_image_width: og_image_width.map(|w| w as i32),
            og_image_height: og_image_height.map(|h| h as i32),
            created_at: UnixMillis::now(),
        }
    }
}
impl From<DbUrlPreview> for UrlPreviewData {
    fn from(preview: DbUrlPreview) -> Self {
        let DbUrlPreview {
            og_title,
            og_type,
            og_url,
            og_description,
            og_image,
            image_size,
            og_image_width,
            og_image_height,
            ..
        } = preview;
        Self {
            og_title,
            og_type,
            og_url,
            og_description,
            og_image,
            image_size: image_size.map(|s| s as u64),
            og_image_width: og_image_width.map(|w| w as u32),
            og_image_height: og_image_height.map(|h| h as u32),
        }
    }
}

fn contains_wildcard(values: &[String]) -> bool {
    values.iter().any(|value| value == "*")
}

fn value_contains_any_non_empty(value: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|pattern| !pattern.is_empty() && value.contains(pattern))
}

pub(crate) fn url_preview_allowed_by_config(url: &Url, conf: &config::UrlPreviewConfig) -> bool {
    if ["http", "https"]
        .iter()
        .all(|&scheme| scheme != url.scheme().to_lowercase())
    {
        debug!("Ignoring non-HTTP/HTTPS URL to preview: {}", url);
        return false;
    }

    let host = match url.host_str() {
        None => {
            debug!(
                "Ignoring URL preview for a URL that does not have a host (?): {}",
                url
            );
            return false;
        }
        Some(h) => h.to_owned(),
    };

    let allowlist_domain_contains = &conf.domain_contains_allowlist;
    let allowlist_domain_explicit = &conf.domain_explicit_allowlist;
    let denylist_domain_explicit = &conf.domain_explicit_denylist;
    let allowlist_url_contains = &conf.url_contains_allowlist;

    if !host.is_empty() {
        if denylist_domain_explicit.contains(&host) {
            debug!(
                "Host {} is not allowed by url_preview_domain_explicit_denylist (check 1/4)",
                &host
            );
            return false;
        }

        let root_domain = if conf.check_root_domain {
            debug!("Checking root domain");
            host.split_once('.').map(|(_, root_domain)| root_domain)
        } else {
            None
        };

        if let Some(root_domain) = root_domain
            && denylist_domain_explicit.contains(&root_domain.to_owned())
        {
            debug!(
                "Root domain {} is not allowed by url_preview_domain_explicit_denylist",
                &root_domain
            );
            return false;
        }

        if contains_wildcard(allowlist_domain_contains)
            || contains_wildcard(allowlist_domain_explicit)
            || contains_wildcard(allowlist_url_contains)
        {
            debug!(
                "Config key contains * which is allowing all URL previews. Allowing URL {}",
                url
            );
            return true;
        }

        if allowlist_domain_explicit.contains(&host) {
            debug!(
                "Host {} is allowed by url_preview_domain_explicit_allowlist (check 2/4)",
                &host
            );
            return true;
        }

        if value_contains_any_non_empty(&host, allowlist_domain_contains) {
            debug!(
                "Host {} is allowed by url_preview_domain_contains_allowlist (check 3/4)",
                &host
            );
            return true;
        }

        if value_contains_any_non_empty(url.as_str(), allowlist_url_contains) {
            debug!(
                "URL {} is allowed by url_preview_url_contains_allowlist (check 4/4)",
                &host
            );
            return true;
        }

        // check root domain if available and if user has root domain checks
        if let Some(root_domain) = root_domain {
            if allowlist_domain_explicit.contains(&root_domain.to_owned()) {
                debug!(
                    "Root domain {} is allowed by url_preview_domain_explicit_allowlist \
    						 (check 2/3)",
                    &root_domain
                );
                return true;
            }

            if value_contains_any_non_empty(root_domain, allowlist_domain_contains) {
                debug!(
                    "Root domain {} is allowed by url_preview_domain_contains_allowlist \
    						 (check 3/3)",
                    &root_domain
                );
                return true;
            }
        }
    }

    false
}

pub fn url_preview_allowed(url: &Url) -> bool {
    url_preview_allowed_by_config(url, &config::get().url_preview)
}

pub async fn get_url_preview(url: &Url) -> AppResult<UrlPreviewData> {
    if let Ok(preview) = data::media::get_url_preview(url.as_str()).await {
        return Ok(preview.into());
    }

    // ensure that only one request is made per URL
    let lease = PREVIEW_REQUESTS.try_enter(url.as_str())?;
    let _request_lock = lease.mutex.lock().await;

    match data::media::get_url_preview(url.as_str()).await {
        Ok(preview) => Ok(preview.into()),
        Err(_) => request_url_preview(url).await,
    }
}

/// Delegated results stay outside the shared, URL-only local preview cache.
pub async fn get_url_preview_for_user(url: &Url, user: &UserId) -> AppResult<serde_json::Value> {
    if !config::get().url_preview.appservice_providers.is_empty()
        && let Some(preview) = delegation::preview(url, user).await?
    {
        return Ok(preview);
    }
    Ok(serde_json::to_value(get_url_preview(url).await?)?)
}

async fn fetch_checked_preview_response(url: &Url) -> AppResult<reqwest::Response> {
    // Reject IP-literal hosts that fall inside the denylist — those bypass
    // DNS resolution and so are not caught by the resolver below.
    url_guard::ensure_safe_outbound_url(url)?;
    let denylist_configured = !config::get().ip_range_denylist.is_empty();

    let response = client().get(url.clone()).send().await?;
    debug!(
        ?url,
        "URL preview response headers: {:?}",
        response.headers()
    );

    if let Some(remote_addr) = response.remote_addr() {
        debug!(
            ?url,
            "URL preview response remote address: {:?}", remote_addr
        );
        if denylist_configured
            && !config::ip_is_allowed_by_cidrs(remote_addr.ip(), config::cidr_range_denylist())
        {
            return Err(
                MatrixError::forbidden("Requesting from this address is forbidden.", None).into(),
            );
        }
    }

    Ok(response)
}

async fn request_url_preview(url: &Url) -> AppResult<UrlPreviewData> {
    // Fetch and inspect in a single bounded GET so an origin cannot return
    // one Content-Type on a probe and swap payloads on a follow-up request.
    let response = fetch_checked_preview_response(url).await?;

    let Some(content_type) = response.headers().get(reqwest::header::CONTENT_TYPE) else {
        return Err(MatrixError::unknown("unknown or invalid content-type header").into());
    };

    let content_type = content_type
        .to_str()
        .map_err(|e| MatrixError::unknown(format!("unknown or invalid content-type header: {e}")))?
        .to_owned();
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or(&content_type)
        .trim()
        .to_ascii_lowercase();

    let data = if media_type.starts_with("text/html") {
        read_html_preview(url, response).await?
    } else if media_type.starts_with("image/") {
        store_image_preview(response, Some(content_type)).await?
    } else {
        return Err(MatrixError::unknown("unsupported content-type").into());
    };
    crate::data::media::set_url_preview(&data.clone().into_new_db_url_preview(url.as_str()))
        .await?;

    Ok(data)
}

async fn download_image(url: &Url) -> AppResult<UrlPreviewData> {
    // The URL here can come from an attacker-controlled OpenGraph `og:image`
    // tag, so re-apply the boundary and remote-address checks on the single GET.
    let response = fetch_checked_preview_response(url).await?;
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|ct| ct.to_str().ok())
        .map(ToOwned::to_owned);
    store_image_preview(response, content_type).await
}

async fn store_image_preview(
    response: reqwest::Response,
    content_type: Option<String>,
) -> AppResult<UrlPreviewData> {
    use image::ImageReader;

    let conf = crate::config::get();
    let image = utils::read_response_limited(response, conf.url_preview.max_image_size).await?;
    let mxc = Mxc {
        server_name: &conf.server_name,
        media_id: &utils::random_string(crate::MXC_LENGTH),
    };

    let key = crate::media::media_storage_key(&conf.server_name, mxc.media_id);
    if !storage::exists(&key).await? {
        storage::write(&key, &image).await?;
        let metadata = NewDbMetadata {
            media_id: mxc.media_id.to_string(),
            origin_server: conf.server_name.clone(),
            disposition_type: Some("inline".into()),
            content_type,
            file_name: None,
            file_extension: None,
            file_size: image.len() as i64,
            file_hash: None,
            created_by: None,
            created_at: UnixMillis::now(),
        };

        crate::data::media::insert_metadata(&metadata).await?;
    }

    let cursor = std::io::Cursor::new(&image);
    let (width, height) = match ImageReader::new(cursor).with_guessed_format() {
        Err(_) => (None, None),
        Ok(reader) => match reader.into_dimensions() {
            Err(_) => (None, None),
            Ok((width, height)) => (Some(width), Some(height)),
        },
    };

    Ok(UrlPreviewData {
        og_image: Some(mxc.to_string()),
        image_size: Some(image.len() as u64),
        og_image_width: width,
        og_image_height: height,
        ..Default::default()
    })
}

async fn read_html_preview(
    url: &Url,
    mut response: reqwest::Response,
) -> AppResult<UrlPreviewData> {
    use webpage::HTML;

    let conf = crate::config::get();
    let max_spider_size = conf.url_preview.max_spider_size;

    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let remaining = max_spider_size.saturating_sub(bytes.len());
        if chunk.len() > remaining {
            bytes.extend_from_slice(&chunk[..remaining]);
            debug!(
                "Response body from URL {} exceeds url_preview.max_spider_size ({}), not \
				 processing the rest of the response body and assuming our necessary data is in \
				 this range.",
                url, max_spider_size
            );
            break;
        }
        bytes.extend_from_slice(&chunk);
        if bytes.len() >= max_spider_size {
            break;
        }
    }
    let body = String::from_utf8_lossy(&bytes);
    let Ok(html) = HTML::from_string(body.to_string(), Some(url.to_string())) else {
        return Err(MatrixError::unknown("Failed to parse HTML").into());
    };

    let mut data = match html.opengraph.images.first() {
        None => UrlPreviewData::default(),
        Some(obj) => download_image(&url.join(&obj.url)?).await?,
    };

    data.og_type = Some(html.opengraph.og_type);
    let props = html.opengraph.properties;
    // use OpenGraph title/description, but fall back to HTML if not available
    data.og_url = props.get("url").cloned().or(Some(url.to_string()));
    data.og_title = props.get("title").cloned().or(html.title);
    data.og_description = props.get("description").cloned().or(html.description);

    Ok(data)
}

#[cfg(test)]
mod resource_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(url: &str, preview: config::UrlPreviewConfig) -> bool {
        url_preview_allowed_by_config(&Url::parse(url).unwrap(), &preview)
    }

    #[test]
    fn domain_contains_allowlist_matches_hosts_that_contain_pattern() {
        let preview = config::UrlPreviewConfig {
            domain_contains_allowlist: vec!["google.com".to_owned()],
            ..Default::default()
        };

        assert!(allowed("https://www.google.com/path", preview.clone()));
        assert!(allowed(
            "https://mymaliciousdomainexamplegoogle.com/path",
            preview.clone()
        ));
        assert!(!allowed("https://example.org/path", preview));
    }

    #[test]
    fn explicit_denylist_wins_over_wildcard_allowlist() {
        let preview = config::UrlPreviewConfig {
            domain_explicit_allowlist: vec!["*".to_owned()],
            domain_explicit_denylist: vec!["blocked.example".to_owned()],
            ..Default::default()
        };

        assert!(!allowed("https://blocked.example/path", preview.clone()));
        assert!(allowed("https://allowed.example/path", preview));
    }

    #[test]
    fn empty_contains_entries_do_not_allow_everything() {
        let preview = config::UrlPreviewConfig {
            domain_contains_allowlist: vec![String::new()],
            url_contains_allowlist: vec![String::new()],
            ..Default::default()
        };

        assert!(!allowed("https://example.org/path", preview));
    }
}
