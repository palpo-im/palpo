use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use salvo::http::{ParseError, ResBody};
use salvo::prelude::*;
use salvo::size_limiter;

use crate::AppResult;
use crate::core::MatrixError;
use crate::core::error::RetryAfter;
use crate::exts::DepotExt;

mod auth;
pub use auth::*;
pub mod introspection;
#[cfg(feature = "unstable-msc4363")]
mod step_up;

#[handler]
pub async fn ensure_accept(req: &mut Request) {
    if req.accept().is_empty() {
        req.headers_mut().insert(
            "Accept",
            "application/json".parse().expect("should not fail"),
        );
    }
}

#[handler]
pub async fn ensure_content_type(req: &mut Request) {
    if req.content_type().is_none() {
        req.headers_mut().insert(
            "Content-Type",
            "application/json".parse().expect("should not fail"),
        );
    }
}

#[handler]
pub async fn limit_size(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
) {
    let mut max_size = 1024 * 1024 * 16;
    if let Some(ctype) = req.content_type()
        && ctype.type_() == mime::MULTIPART
    {
        max_size = 1024 * 1024 * 1024;
    }
    let limiter = size_limiter::max_size(max_size);
    limiter.handle(req, depot, res, ctrl).await;
}

/// Do not evict depleted buckets (`tokens < 1.0`): that would give throttled
/// clients a new burst. At capacity, evict the oldest non-depleted bucket
/// (`tokens >= 1.0`), rejecting unknown clients only when every slot is depleted.
pub(crate) const MAX_RATE_LIMIT_BUCKETS: usize = 65_536;

struct RateBucket {
    tokens: f64,
    updated_at: Instant,
    expires_at: Option<Instant>,
}

#[derive(Default)]
struct RateBuckets {
    buckets: HashMap<String, RateBucket>,
    // One deadline per bucket, not one record per request. Forgetting a fully
    // refilled bucket is equivalent to retaining it with its entire burst.
    expiry: BTreeSet<(Instant, String)>,
    // Stored buckets that still have `tokens >= 1.0`, ordered by `updated_at`.
    // Single-hit subnet sprays leave `burst - 1 >= 1` tokens and can be evicted
    // FIFO under capacity pressure without ever resetting a depleted client.
    evictable: BTreeSet<(Instant, String)>,
}

/// A bounded token-bucket limiter with lazy full-refill reclamation and
/// non-depleted FIFO eviction under capacity pressure.
pub(crate) struct RateLimiter {
    buckets: Mutex<RateBuckets>,
    capacity: usize,
}

impl RateLimiter {
    pub(crate) fn new() -> Self {
        Self::with_capacity(MAX_RATE_LIMIT_BUCKETS)
    }

    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            buckets: Mutex::new(RateBuckets::default()),
            capacity,
        }
    }

    #[cfg(test)]
    pub(crate) fn stored_bucket_count(&self) -> usize {
        self.buckets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .buckets
            .len()
    }

    fn check(&self, key: &str, cfg: &crate::config::RateLimitConfig) -> AppResult<()> {
        self.check_with_cost(key, cfg, true)
    }

    fn probe(&self, key: &str, cfg: &crate::config::RateLimitConfig) -> AppResult<()> {
        self.check_with_cost(key, cfg, false)
    }

    fn check_with_cost(
        &self,
        key: &str,
        cfg: &crate::config::RateLimitConfig,
        consume: bool,
    ) -> AppResult<()> {
        self.check_at(key, cfg, consume, Instant::now())
    }

    pub(crate) fn check_at(
        &self,
        key: &str,
        cfg: &crate::config::RateLimitConfig,
        consume: bool,
        now: Instant,
    ) -> AppResult<()> {
        if cfg.per_second <= 0.0 || cfg.burst == 0 {
            return Ok(());
        }
        if !cfg.per_second.is_finite() {
            return Err(Self::limited(None));
        }

        let mut state = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        while state.expiry.first().is_some_and(|(at, _)| *at <= now) {
            let (_, expired_key) = state.expiry.pop_first().expect("expiry was checked");
            if let Some(expired_bucket) = state.buckets.remove(&expired_key) {
                state
                    .evictable
                    .remove(&(expired_bucket.updated_at, expired_key));
            }
        }

        let burst = cfg.burst as f64;
        let Some(mut bucket) = state.buckets.remove(key) else {
            if !consume {
                if state.buckets.len() >= self.capacity && state.evictable.is_empty() {
                    return Err(Self::limited(Some(Duration::from_secs(1))));
                }
                // A successful probe costs nothing, so it needs no stored bucket.
                return Ok(());
            }
            if state.buckets.len() >= self.capacity
                && !Self::evict_one_non_depleted(&mut state, now, cfg)
            {
                return Err(Self::limited(Some(Duration::from_secs(1))));
            }
            let tokens = burst - 1.0;
            Self::store_bucket(&mut state, key, tokens, now, cfg);
            return Ok(());
        };
        if let Some(at) = bucket.expires_at {
            state.expiry.remove(&(at, key.to_owned()));
        }
        state.evictable.remove(&(bucket.updated_at, key.to_owned()));
        // A thread may sample its clock before waiting for the state mutex.
        // Never move the refill clock backwards.
        let now = now.max(bucket.updated_at);
        let elapsed = now.duration_since(bucket.updated_at).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * cfg.per_second).min(burst);
        let result = if bucket.tokens >= 1.0 {
            if consume {
                bucket.tokens -= 1.0;
            }
            Ok(())
        } else {
            let delay = Duration::try_from_secs_f64((1.0 - bucket.tokens) / cfg.per_second).ok();
            Err(Self::limited(delay))
        };
        Self::store_bucket(&mut state, key, bucket.tokens, now, cfg);
        result
    }

    fn evict_one_non_depleted(
        state: &mut RateBuckets,
        now: Instant,
        cfg: &crate::config::RateLimitConfig,
    ) -> bool {
        let burst = cfg.burst as f64;
        while let Some((updated_at, candidate_key)) = state.evictable.pop_first() {
            let Some(candidate) = state.buckets.get(&candidate_key) else {
                continue;
            };
            if candidate.updated_at != updated_at {
                continue;
            }
            let effective_now = now.max(candidate.updated_at);
            let elapsed = effective_now
                .duration_since(candidate.updated_at)
                .as_secs_f64();
            let refilled = (candidate.tokens + elapsed * cfg.per_second).min(burst);
            if refilled >= 1.0 {
                if let Some(removed) = state.buckets.remove(&candidate_key)
                    && let Some(at) = removed.expires_at
                {
                    state.expiry.remove(&(at, candidate_key));
                }
                return true;
            }
        }
        false
    }

    fn store_bucket(
        state: &mut RateBuckets,
        key: &str,
        tokens: f64,
        now: Instant,
        cfg: &crate::config::RateLimitConfig,
    ) {
        let deficit = cfg.burst as f64 - tokens;
        if deficit <= 0.0 {
            return;
        }
        // Round conservatively, so sub-nanosecond truncation cannot reset a
        // bucket before all its tokens would actually have regenerated.
        let expires_at = Duration::try_from_secs_f64(deficit / cfg.per_second)
            .ok()
            .and_then(|delay| delay.checked_add(Duration::from_nanos(1)))
            .and_then(|delay| now.checked_add(delay));
        if let Some(at) = expires_at {
            state.expiry.insert((at, key.to_owned()));
        }
        if tokens >= 1.0 {
            state.evictable.insert((now, key.to_owned()));
        }
        state.buckets.insert(
            key.to_owned(),
            RateBucket {
                tokens,
                updated_at: now,
                expires_at,
            },
        );
    }

    fn limited(delay: Option<Duration>) -> crate::AppError {
        MatrixError::limit_exceeded(
            "Too many requests. Please try again later.",
            delay.map(RetryAfter::Delay),
        )
        .into()
    }
}

pub(crate) fn rate_limit_ip_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                v4.to_string()
            } else {
                let [a, b, c, d, ..] = v6.segments();
                format!("{}/64", Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
            }
        }
    }
}

fn extract_ip(req: &Request) -> Option<String> {
    let peer = match req.remote_addr() {
        salvo::conn::SocketAddr::IPv4(a) => IpAddr::V4(*a.ip()),
        salvo::conn::SocketAddr::IPv6(a) => IpAddr::V6(*a.ip()),
        _ => return None,
    };
    let forwarded = req
        .headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok());
    Some(rate_limit_ip_key(client_ip(
        peer,
        forwarded,
        &crate::config::get().trusted_proxies,
    )))
}

fn client_ip(peer: IpAddr, forwarded: Option<&str>, trusted_proxies: &[String]) -> IpAddr {
    let Some(forwarded) = forwarded else {
        return peer;
    };
    let mut client = peer;
    for hop in forwarded.split(',').rev() {
        if !is_trusted_proxy(client, trusted_proxies) {
            break;
        }
        let Ok(next) = hop.trim().parse() else {
            return peer;
        };
        client = next;
    }
    client
}

fn is_trusted_proxy(ip: IpAddr, trusted_proxies: &[String]) -> bool {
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
        IpAddr::V4(v4) => {
            !crate::config::ip_is_allowed_by_cidrs(IpAddr::V6(v4.to_ipv6_mapped()), &cidrs)
        }
        IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some() => {
            !crate::config::ip_is_allowed_by_cidrs(IpAddr::V6(v6), &cidrs)
        }
        IpAddr::V6(v6) => {
            let v6_cidrs: Vec<ipaddress::IPAddress> =
                cidrs.into_iter().filter(|cidr| cidr.is_ipv6()).collect();
            !v6_cidrs.is_empty()
                && !crate::config::ip_is_allowed_by_cidrs(IpAddr::V6(v6), &v6_cidrs)
        }
    }
}

static LOGIN_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
static REFRESH_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
static INVALID_REFRESH_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
static LOGIN_TOKEN_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
static REGISTRATION_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
static REGISTRATION_AVAILABLE_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
static REGISTRATION_TOKEN_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
static PASSWORD_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
static MESSAGE_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
static READ_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
static USER_DIRECTORY_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);

pub fn check_login_rate(req: &Request) -> AppResult<()> {
    if let Some(ip) = extract_ip(req) {
        LOGIN_LIMITER.check(&ip, &crate::config::get().rc_login)?;
    }
    Ok(())
}

// Allow early refreshes and retries throughout even short configured lifetimes.
fn refresh_rate_config(access_ttl_ms: u64, refresh_ttl_ms: u64) -> crate::config::RateLimitConfig {
    crate::config::RateLimitConfig {
        per_second: 4_000.0 / access_ttl_ms.min(refresh_ttl_ms).max(1) as f64,
        burst: 5,
    }
}

pub fn check_refresh_rate(user_id: &str, device_id: &str) -> AppResult<()> {
    let config = crate::config::get();
    let key = serde_json::to_string(&(user_id, device_id)).expect("string tuple serializes");
    REFRESH_LIMITER.check(
        &key,
        &refresh_rate_config(config.access_token_ttl, config.refresh_token_ttl),
    )
}

pub fn check_invalid_refresh_rate(req: &Request) -> AppResult<()> {
    if let Some(ip) = extract_ip(req) {
        INVALID_REFRESH_LIMITER.check(&ip, &crate::config::get().rc_login)?;
    }
    Ok(())
}

pub fn check_login_token_rate(user_id: &str) -> AppResult<()> {
    LOGIN_TOKEN_LIMITER.check(
        user_id,
        &crate::config::RateLimitConfig {
            per_second: 1.0 / 60.0,
            burst: 1,
        },
    )
}

pub fn check_registration_rate(req: &Request) -> AppResult<()> {
    if let Some(ip) = extract_ip(req) {
        REGISTRATION_LIMITER.check(&ip, &crate::config::get().rc_registration)?;
    }
    Ok(())
}

pub fn check_registration_available_rate(req: &Request) -> AppResult<()> {
    if let Some(ip) = extract_ip(req) {
        REGISTRATION_AVAILABLE_LIMITER
            .check(&ip, &crate::config::get().rc_registration_available)?;
    }
    Ok(())
}

pub fn check_registration_token_rate(req: &Request) -> AppResult<()> {
    if let Some(ip) = extract_ip(req) {
        REGISTRATION_TOKEN_LIMITER
            .check(&ip, &crate::config::get().rc_registration_token_validity)?;
    }
    Ok(())
}

pub fn check_password_attempt(user_id: &str) -> AppResult<()> {
    PASSWORD_LIMITER.probe(user_id, &crate::config::get().rc_password)
}

pub fn record_password_failure(user_id: &str) -> AppResult<()> {
    PASSWORD_LIMITER.check(user_id, &crate::config::get().rc_password)
}

/// Per-IP preview budget, including requests without authentication.
#[cfg(feature = "unstable-msc4560")]
#[handler]
pub async fn limit_stripped_state(req: &mut Request) -> AppResult<()> {
    static LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
    let ip = extract_ip(req).unwrap_or_else(|| "unknown".to_owned());
    LIMITER.check(&ip, &crate::config::get().rc_message)
}

/// General rate limiter for API endpoints.
#[handler]
pub async fn limit_rate(req: &mut Request, depot: &mut Depot) -> AppResult<()> {
    if matches!(
        *req.method(),
        salvo::http::Method::HEAD | salvo::http::Method::OPTIONS | salvo::http::Method::TRACE
    ) {
        return Ok(());
    }
    if *req.method() == salvo::http::Method::GET {
        let key = depot
            .authed_info()
            .ok()
            .map(|authed| format!("u:{}", authed.user_id()))
            .or_else(|| depot.origin().ok().map(|origin| format!("s:{origin}")))
            .or_else(|| extract_ip(req).map(|ip| format!("ip:{ip}")));
        if let Some(key) = key {
            READ_LIMITER.check(&key, &crate::config::get().rc_read)?;
        }
        return Ok(());
    }
    if let Ok(authed) = depot.authed_info() {
        let user_id = authed.user_id().to_string();
        MESSAGE_LIMITER.check(&user_id, &crate::config::get().rc_message)?;
    } else if let Ok(origin) = depot.origin() {
        let key = format!("s:{origin}");
        MESSAGE_LIMITER.check(&key, &crate::config::get().rc_message)?;
    } else if let Some(ip) = extract_ip(req) {
        let key = format!("ip:{ip}");
        MESSAGE_LIMITER.check(&key, &crate::config::get().rc_message)?;
    } else {
        depot.authed_info()?;
    }
    Ok(())
}

#[handler]
pub async fn limit_rate_user_directory(depot: &mut Depot) -> AppResult<()> {
    let user_id = depot.authed_info()?.user_id().to_string();
    USER_DIRECTORY_LIMITER.check(&user_id, &crate::config::get().rc_user_directory)
}

/// Apply the normal per-user message rate to an event emitted later by the
/// delayed-event scheduler, which has no originating HTTP request.
pub fn limit_delayed_message(user_id: &crate::core::UserId) -> AppResult<()> {
    MESSAGE_LIMITER.check(user_id.as_str(), &crate::config::get().rc_message)
}

#[cfg(test)]
mod rate_limit_tests {
    use std::net::IpAddr;

    use super::{RateLimiter, client_ip};
    use crate::config::RateLimitConfig;

    #[test]
    fn refresh_rate_sustains_sessions_and_bounds_retry_bursts() {
        use std::time::{Duration, Instant};
        for (access, refresh) in [(60_000, 120_000), (10, 20), (120_000, 30_000)] {
            let config = super::refresh_rate_config(access, refresh);
            let limiter = RateLimiter::new();
            let start = Instant::now();
            // Early refresh every half lifetime remains sustainable long after
            // the old shared login bucket's initial burst would be exhausted.
            for i in 0..1_000 {
                let at = start + Duration::from_millis(i * access.min(refresh) / 2);
                assert!(limiter.check_at("device-a", &config, true, at).is_ok());
                assert!(limiter.check_at("device-b", &config, true, at).is_ok());
            }
            let limiter = RateLimiter::new();
            for _ in 0..config.burst {
                assert!(limiter.check_at("device-a", &config, true, start).is_ok());
            }
            assert!(limiter.check_at("device-a", &config, true, start).is_err());
            assert!(limiter.check_at("device-b", &config, true, start).is_ok());
            assert!(
                limiter
                    .check_at(
                        "device-a",
                        &config,
                        true,
                        start + Duration::from_millis(access.min(refresh))
                    )
                    .is_ok()
            );
        }
    }

    #[test]
    fn forwarded_chain_stops_at_first_untrusted_hop() {
        let proxies = vec!["172.16.0.0/12".to_owned()];
        let peer: IpAddr = "172.18.0.2".parse().unwrap();
        let actual: IpAddr = "198.51.100.7".parse().unwrap();
        assert_eq!(
            client_ip(peer, Some("203.0.113.9, 198.51.100.7"), &proxies),
            actual
        );
        assert_eq!(client_ip(peer, Some("invalid"), &proxies), peer);
        assert_eq!(client_ip(peer, Some("198.51.100.7"), &[]), peer);
    }

    #[test]
    fn probing_failed_attempt_limit_does_not_charge_successful_requests() {
        let limiter = RateLimiter::new();
        let config = RateLimitConfig {
            per_second: 0.000001,
            burst: 2,
        };
        for _ in 0..3 {
            assert!(limiter.probe("alice", &config).is_ok());
        }
        assert!(limiter.check("alice", &config).is_ok());
        assert!(limiter.check("alice", &config).is_ok());
        assert!(limiter.probe("alice", &config).is_err());
        assert!(limiter.probe("bob", &config).is_ok());
    }

    #[test]
    fn review_rate_limit_reclaims_only_fully_refilled_buckets_and_bounds_keys() {
        use std::time::{Duration, Instant};

        let limiter = RateLimiter::with_capacity(2);
        let config = RateLimitConfig {
            per_second: 1.0,
            burst: 2,
        };
        let start = Instant::now();
        // Alice exhausts her burst (`tokens = 0.0`, depleted); Bob makes one hit
        // (`tokens = 1.0`, non-depleted). Spraying 10,000 single-hit keys must
        // evict only non-depleted buckets while retaining Alice's debt.
        assert!(limiter.check_at("alice", &config, true, start).is_ok());
        assert!(limiter.check_at("alice", &config, true, start).is_ok());
        assert!(limiter.check_at("bob", &config, true, start).is_ok());
        assert!(
            limiter
                .check_at("probe-while-evictable", &config, false, start)
                .is_ok()
        );
        for index in 0..10_000 {
            assert!(
                limiter
                    .check_at(&format!("spray-{index}"), &config, true, start)
                    .is_ok()
            );
        }
        assert!(limiter.check_at("alice", &config, true, start).is_err());

        // Once the second slot (`spray-9999`) is also depleted, ALL capacity
        // slots have `tokens < 1.0` and unknown clients/probes must be rejected.
        assert!(limiter.check_at("spray-9999", &config, true, start).is_ok());
        for index in 0..10_000 {
            assert!(
                limiter
                    .check_at(&format!("new-{index}"), &config, true, start)
                    .is_err()
            );
        }
        {
            let state = limiter.buckets.lock().unwrap();
            assert_eq!(state.buckets.len(), 2);
            assert_eq!(state.expiry.len(), 2);
            assert!(state.evictable.is_empty());
        }
        // Capacity pressure must not evict an exhausted client or reset debt.
        assert!(limiter.check_at("alice", &config, true, start).is_err());
        assert!(
            limiter
                .check_at("new-probe", &config, false, start)
                .is_err()
        );
        let half = start + Duration::from_millis(500);
        assert!(limiter.check_at("charlie", &config, true, half).is_err());
        assert!(limiter.check_at("alice", &config, true, half).is_err());

        let later = start + Duration::from_millis(1100);
        assert!(limiter.check_at("alice", &config, true, later).is_ok());
        assert!(limiter.check_at("alice", &config, true, later).is_err());
        let full = later + Duration::from_secs(3);
        assert!(limiter.check_at("probe-only", &config, false, full).is_ok());
        let state = limiter.buckets.lock().unwrap();
        assert!(state.buckets.is_empty());
        assert!(state.expiry.is_empty());
        assert!(state.evictable.is_empty());
    }

    #[test]
    fn review_rate_limit_expiry_index_stays_bounded_and_clock_never_regresses() {
        use std::time::{Duration, Instant};

        let limiter = RateLimiter::with_capacity(1);
        let config = RateLimitConfig {
            per_second: 1.0,
            burst: 2,
        };
        let start = Instant::now();
        assert!(limiter.check_at("alice", &config, true, start).is_ok());
        let later = start + Duration::from_millis(500);
        assert!(limiter.check_at("alice", &config, true, later).is_ok());
        for _ in 0..10_000 {
            assert!(limiter.check_at("alice", &config, true, start).is_err());
        }
        assert!(limiter.check_at("alice", &config, true, later).is_err());
        let state = limiter.buckets.lock().unwrap();
        assert_eq!(state.buckets.len(), 1);
        assert_eq!(state.expiry.len(), 1);
    }

    #[test]
    fn review_rate_limit_ipv6_prefix_bucketing_and_ipv4_mapped_canonicalization() {
        let v4: IpAddr = "198.51.100.7".parse().unwrap();
        let v4_mapped: IpAddr = "::ffff:198.51.100.7".parse().unwrap();
        assert_eq!(super::rate_limit_ip_key(v4), "198.51.100.7");
        assert_eq!(super::rate_limit_ip_key(v4_mapped), "198.51.100.7");

        let limiter = RateLimiter::with_capacity(4);
        let config = RateLimitConfig {
            per_second: 0.001,
            burst: 2,
        };
        assert!(
            limiter
                .check(&super::rate_limit_ip_key(v4), &config)
                .is_ok()
        );
        assert!(
            limiter
                .check(&super::rate_limit_ip_key(v4_mapped), &config)
                .is_ok()
        );
        assert!(
            limiter
                .check(&super::rate_limit_ip_key(v4), &config)
                .is_err()
        );

        for host in 1..=1_000u16 {
            let rotated: IpAddr = format!("2001:db8:abcd:1234::{host:x}").parse().unwrap();
            let key = super::rate_limit_ip_key(rotated);
            assert_eq!(key, "2001:db8:abcd:1234::/64");
            let res = limiter.check(&key, &config);
            if host <= 2 {
                assert!(res.is_ok());
            } else {
                assert!(res.is_err());
            }
        }
        let other_subnet: IpAddr = "2001:db8:abcd:1235::1".parse().unwrap();
        assert_eq!(
            super::rate_limit_ip_key(other_subnet),
            "2001:db8:abcd:1235::/64"
        );
        assert!(
            limiter
                .check(&super::rate_limit_ip_key(other_subnet), &config)
                .is_ok()
        );

        let proxies = vec!["172.16.0.0/12".to_owned(), "fd00::/8".to_owned()];
        let mapped_proxy: IpAddr = "::ffff:172.18.0.2".parse().unwrap();
        assert_eq!(
            client_ip(mapped_proxy, Some("203.0.113.9, 198.51.100.7"), &proxies),
            v4
        );
        let six_to_four_untrusted: IpAddr = "2002:ac12:0002::1".parse().unwrap();
        assert_eq!(
            client_ip(six_to_four_untrusted, Some("198.51.100.7"), &proxies),
            six_to_four_untrusted
        );
    }
}

// utf8 will cause complement testing fail.
#[handler]
pub async fn remove_json_utf8(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
) {
    ctrl.call_next(req, depot, res).await;
    if let Some(true) = res.headers().get("content-type").map(|h| {
        let h = h.to_str().unwrap_or_default();
        h.contains("application/json") && h.contains(";")
    }) {
        res.add_header("content-type", "application/json", true)
            .expect("should not fail");
    }
}

#[handler]
pub async fn default_accept_json(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
) {
    if !req.headers().contains_key("accept") {
        req.add_header("accept", "application/json", true)
            .expect("should not fail");
    }
    ctrl.call_next(req, depot, res).await;
}

#[handler]
pub async fn catch_status_error(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
) {
    if let ResBody::Error(e) = &res.body {
        if let Some(e) = &e.cause {
            if let Some(error) = e.downcast_ref::<ParseError>() {
                let matrix = if cfg!(debug_assertions) {
                    MatrixError::bad_json(error.to_string())
                } else {
                    MatrixError::bad_json("bad json")
                };
                matrix.write(req, depot, res).await;
                ctrl.skip_rest();
            }
        } else {
            let matrix = MatrixError::unrecognized(e.brief.clone());
            matrix.write(req, depot, res).await;
            ctrl.skip_rest();
        }
    } else if res.status_code == Some(StatusCode::METHOD_NOT_ALLOWED) {
        let matrix = MatrixError::unrecognized("method not allowed");
        matrix.write(req, depot, res).await;
        ctrl.skip_rest();
    }
}

#[cfg(test)]
mod tests {
    use super::RateLimiter;
    use crate::config::RateLimitConfig;

    #[test]
    fn rate_limit_buckets_are_isolated_by_key() {
        let limiter = RateLimiter::new();
        let config = RateLimitConfig {
            per_second: 1.0,
            burst: 2,
        };

        assert!(limiter.check("alice", &config).is_ok());
        assert!(limiter.check("alice", &config).is_ok());
        assert!(limiter.check("alice", &config).is_err());
        assert!(limiter.check("bob", &config).is_ok());
    }
}

static EMAIL_SEND_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);
static EMAIL_VERIFY_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);

pub fn check_email_send_rate(req: &Request) -> AppResult<()> {
    if let Some(ip) = extract_ip(req) {
        EMAIL_SEND_LIMITER.check(
            &ip,
            &crate::config::RateLimitConfig {
                per_second: 1.0 / 60.0,
                burst: 6,
            },
        )?;
    }
    Ok(())
}
pub fn check_email_verify_rate(req: &Request) -> AppResult<()> {
    if let Some(ip) = extract_ip(req) {
        EMAIL_VERIFY_LIMITER.check(
            &ip,
            &crate::config::RateLimitConfig {
                per_second: 0.5,
                burst: 15,
            },
        )?;
    }
    Ok(())
}
