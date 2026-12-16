use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use lru_cache::LruCache;
use reqwest::StatusCode;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::{AppResult, MatrixError, config, sending};

/// Subset of RFC 7662 introspection response.
#[derive(Debug, Clone, Deserialize)]
pub struct IntrospectionResult {
    pub active: bool,
    pub scope: Option<String>,
    pub username: Option<String>,
    pub sub: Option<String>,
    pub device_id: Option<String>,
    /// Unix seconds of the active authentication event, supplied by the trusted issuer.
    pub auth_time: Option<u64>,
    /// The authentication context of that event, supplied by the trusted issuer.
    pub acr: Option<String>,
    /// Token expiry in Unix seconds. Cached results may not outlive it.
    pub exp: Option<u64>,
}

impl IntrospectionResult {
    fn is_unexpired(&self) -> bool {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .is_ok_and(|now| self.is_unexpired_at(now))
    }

    fn is_unexpired_at(&self, now: Duration) -> bool {
        self.exp
            .is_none_or(|expiry| now < Duration::from_secs(expiry))
    }
}

struct CachedEntry {
    result: IntrospectionResult,
    cached_at: Instant,
}

/// Upper bound on cached introspection results. Without a bound the cache grew
/// without limit, since rotated/expired tokens were only ever evicted when the
/// exact same token hash was looked up again. The LRU bound keeps memory capped
/// regardless of how many distinct tokens are seen.
const CACHE_CAPACITY: usize = 100_000;

type IssuerResult = Result<IntrospectionResult, MatrixError>;
type Flight = watch::Receiver<Option<IssuerResult>>;

struct IntrospectionCache {
    entries: LruCache<[u8; 32], CachedEntry>,
    flights: HashMap<[u8; 32], Flight>,
}

static CACHE: LazyLock<Mutex<IntrospectionCache>> = LazyLock::new(|| {
    Mutex::new(IntrospectionCache {
        entries: LruCache::new(CACHE_CAPACITY),
        flights: HashMap::new(),
    })
});

// The caller performing the HTTP request owns the sender. On cancellation,
// remove the flight before closing the channel so waiters can elect a new caller.
struct FlightGuard([u8; 32]);

impl Drop for FlightGuard {
    fn drop(&mut self) {
        CACHE.lock().unwrap().flights.remove(&self.0);
    }
}

pub(super) fn token_cache_key(token: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hasher.finalize().into()
}

fn issuer_error(request_id: uuid::Uuid, status: StatusCode) -> MatrixError {
    let mut error = MatrixError::unknown(format!(
        "Authentication service unavailable (request {request_id})"
    ));
    error.status_code = Some(status);
    error
}

pub async fn introspect_token(token: &str) -> AppResult<IntrospectionResult> {
    introspect_token_with_cache(token, true).await
}

pub(super) async fn introspect_token_with_cache(
    token: &str,
    use_cache: bool,
) -> AppResult<IntrospectionResult> {
    let conf = config::get();
    let ttl = conf
        .delegated_auth
        .as_ref()
        .map(|da| da.introspection_cache_ttl)
        .unwrap_or(300);

    if !use_cache {
        return Ok(fetch_introspection(token).await?);
    }
    let key = token_cache_key(token);
    let mut result =
        cached_introspection(key, Duration::from_secs(ttl), || fetch_introspection(token)).await?;
    // A suspended waiter may resume after the shared result has expired.
    result.active &= result.is_unexpired();
    Ok(result)
}

async fn cached_introspection<F: Future<Output = IssuerResult>>(
    key: [u8; 32],
    ttl: Duration,
    fetch: impl FnOnce() -> F,
) -> IssuerResult {
    loop {
        let mut leader = None;
        let mut waiter = {
            let mut cache = CACHE.lock().unwrap();
            if let Some(entry) = cache.entries.get_mut(&key)
                && entry.cached_at.elapsed() < ttl
                && entry.result.is_unexpired()
            {
                return Ok(entry.result.clone());
            }
            cache
                .flights
                .entry(key)
                .or_insert_with(|| {
                    let (tx, rx) = watch::channel(None);
                    leader = Some((FlightGuard(key), tx));
                    rx
                })
                .clone()
        };
        if let Some((_guard, tx)) = leader {
            let result = fetch().await;
            if !ttl.is_zero()
                && let Ok(result) = &result
            {
                CACHE.lock().unwrap().entries.insert(
                    key,
                    CachedEntry {
                        result: result.clone(),
                        cached_at: Instant::now(),
                    },
                );
            }
            tx.send_replace(Some(result.clone()));
            return result;
        }
        if waiter.changed().await.is_ok()
            && let Some(result) = waiter.borrow().clone()
        {
            return result;
        }
    }
}

async fn fetch_introspection(token: &str) -> IssuerResult {
    let conf = config::get();
    let introspection_url = conf
        .introspection_endpoint()
        .ok_or_else(|| MatrixError::unknown("Delegated auth not configured"))?;
    let mas_secret = conf
        .admin
        .mas_secret
        .as_ref()
        .ok_or_else(|| MatrixError::unknown("admin.mas_secret not configured"))?;

    let request_id = uuid::Uuid::new_v4();
    let client = sending::default_client();
    let response = client
        .post(&introspection_url)
        .header("x-request-id", request_id.to_string())
        .bearer_auth(mas_secret)
        .form(&[("token", token)])
        .send()
        .await
        .map_err(|error| {
            let timed_out = error.is_timeout();
            tracing::error!(%request_id, timed_out, "Introspection request failed");
            let status = if timed_out {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            issuer_error(request_id, status)
        })?;

    if !response.status().is_success() {
        let status = response.status();
        tracing::error!(%request_id, %status, "Introspection returned an error");
        let status = match status {
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            StatusCode::GATEWAY_TIMEOUT => StatusCode::GATEWAY_TIMEOUT,
            _ => StatusCode::BAD_GATEWAY,
        };
        return Err(issuer_error(request_id, status));
    }

    let mut result: IntrospectionResult = response.json().await.map_err(|error| {
        let timed_out = error.is_timeout();
        tracing::error!(%request_id, timed_out, "Could not read introspection response");
        let status = if timed_out {
            StatusCode::GATEWAY_TIMEOUT
        } else {
            StatusCode::BAD_GATEWAY
        };
        issuer_error(request_id, status)
    })?;
    if !result.is_unexpired() {
        result.active = false;
    }

    Ok(result)
}

/// Validated, space-delimited OAuth scopes (RFC 6749 section 3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthScopes(std::collections::BTreeSet<String>);

impl OAuthScopes {
    pub fn parse(scope: &str) -> Option<Self> {
        let mut scopes = std::collections::BTreeSet::new();
        for part in scope.split(' ') {
            if part.is_empty()
                || !part
                    .bytes()
                    .all(|b| matches!(b, 0x21 | 0x23..=0x5b | 0x5d..=0x7e))
            {
                return None;
            }
            scopes.insert(part.to_owned());
        }
        Some(Self(scopes))
    }

    pub fn contains(&self, scope: &str) -> bool {
        self.0.contains(scope)
    }

    pub fn has_matrix_api_scope(&self) -> bool {
        self.contains("urn:matrix:client:api:*")
            || self.contains("urn:matrix:org.matrix.msc2967.client:api:*")
    }

    /// Require one unambiguous device, allowing stable and unstable aliases.
    pub fn device_id(&self) -> Option<&str> {
        let mut device_id = None;
        for part in &self.0 {
            if let Some(id) = part
                .strip_prefix("urn:matrix:client:device:")
                .or_else(|| part.strip_prefix("urn:matrix:org.matrix.msc2967.client:device:"))
            {
                if id.is_empty() || device_id.is_some_and(|previous| previous != id) {
                    return None;
                }
                device_id = Some(id);
            }
        }
        device_id
    }
}

pub fn device_id_from_scope(scope: &str) -> Option<String> {
    OAuthScopes::parse(scope)?
        .device_id()
        .map(ToOwned::to_owned)
}

pub fn has_matrix_api_scope(scope: &str) -> bool {
    OAuthScopes::parse(scope).is_some_and(|scopes| scopes.has_matrix_api_scope())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_waiters_share_fetch_and_recover_from_cancellation() {
        use futures_util::FutureExt;
        let key = token_cache_key("coalescing-fixture");
        let ttl = Duration::from_secs(60);
        let mut cancelled = Box::pin(cached_introspection(key, ttl, std::future::pending));
        assert!(cancelled.as_mut().now_or_never().is_none());

        let (release, gate) = tokio::sync::oneshot::channel();
        let mut retry = Box::pin(cached_introspection(key, ttl, || async {
            gate.await.unwrap();
            Ok(serde_json::from_value(serde_json::json!({"active": true})).unwrap())
        }));
        assert!(retry.as_mut().now_or_never().is_none());
        drop(cancelled);
        assert!(retry.as_mut().now_or_never().is_none());
        let mut follower = Box::pin(cached_introspection(key, ttl, || async {
            panic!("duplicate fetch")
        }));
        assert!(follower.as_mut().now_or_never().is_none());
        release.send(()).unwrap();
        assert!(retry.await.unwrap().active);
        assert!(follower.await.unwrap().active);
    }

    #[tokio::test]
    async fn issuer_failure_renders_matrix_error_with_request_id() {
        use salvo::Scribe;
        use salvo::test::ResponseExt;
        let id = uuid::Uuid::new_v4();
        for status in [
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::GATEWAY_TIMEOUT,
        ] {
            let e = super::issuer_error(id, status);
            let mut response = salvo::Response::new();
            e.render(&mut response);
            assert_eq!(response.status_code, Some(status));
            let json: serde_json::Value = response.take_json().await.unwrap();
            assert_eq!(json["errcode"], "M_UNKNOWN");
            assert_eq!(
                json["error"],
                format!("Authentication service unavailable (request {id})")
            );
        }
    }

    #[test]
    fn cached_introspection_may_not_outlive_token_expiry() {
        let result: IntrospectionResult =
            serde_json::from_value(serde_json::json!({"active":true, "exp":1000})).unwrap();
        assert!(result.is_unexpired_at(Duration::from_millis(999_999)));
        assert!(!result.is_unexpired_at(Duration::from_secs(1000)));
        assert!(!result.is_unexpired_at(Duration::from_secs(1001)));
    }

    #[test]
    fn oauth_scope_syntax_is_strict_and_matches_exact_tokens() {
        for invalid in [
            "",
            " openid",
            "openid ",
            "openid  email",
            "openid\temail",
            "openid\nemail",
            "é",
            "a\\b",
            "a\"b",
            "a\0b",
        ] {
            assert!(OAuthScopes::parse(invalid).is_none(), "{invalid:?}");
            assert!(!has_matrix_api_scope(invalid));
        }
        let scopes = OAuthScopes::parse("openid openid ! # [ ] ~").unwrap();
        assert!(scopes.contains("openid"));
        assert!(!scopes.contains("open"));
        assert!(!has_matrix_api_scope("urn:matrix:client:api:*:extra"));
        assert_eq!(device_id_from_scope("urn:matrix:client:device:"), None);
        assert_eq!(
            device_id_from_scope("urn:matrix:client:device:DEV\topenid"),
            None
        );
    }

    #[test]
    fn matrix_scope_requires_api_access_and_unambiguous_device() {
        assert!(!has_matrix_api_scope("openid email"));
        assert!(has_matrix_api_scope("openid urn:matrix:client:api:*"));
        assert!(has_matrix_api_scope(
            "urn:matrix:org.matrix.msc2967.client:api:*"
        ));
        assert_eq!(
            device_id_from_scope(
                "urn:matrix:client:device:DEV urn:matrix:org.matrix.msc2967.client:device:DEV"
            ),
            Some("DEV".to_owned())
        );
        assert_eq!(
            device_id_from_scope("urn:matrix:client:device:DEV urn:matrix:client:device:OTHER"),
            None
        );
    }
}
