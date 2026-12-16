use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use diesel::prelude::*;
use horme::RunQueryDsl;
use lru_cache::LruCache;

use crate::DataResult;
use crate::core::UnixMillis;
use crate::core::identifiers::*;
use crate::schema::*;
use crate::user::{DbUser, DbUserDevice};

#[derive(Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = user_access_tokens)]
pub struct DbAccessToken {
    pub id: i64,
    pub user_id: OwnedUserId,
    pub device_id: OwnedDeviceId,
    pub token: String,
    pub puppets_user_id: Option<OwnedUserId>,
    pub last_validated: Option<UnixMillis>,
    pub refresh_token_id: Option<i64>,
    pub is_used: bool,
    pub expires_at: Option<UnixMillis>,
    pub created_at: UnixMillis,
}
#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = user_access_tokens)]
pub struct NewDbAccessToken {
    pub user_id: OwnedUserId,
    pub device_id: OwnedDeviceId,
    pub token: String,
    pub puppets_user_id: Option<OwnedUserId>,
    pub last_validated: Option<UnixMillis>,
    pub refresh_token_id: Option<i64>,
    pub is_used: bool,
    pub expires_at: Option<UnixMillis>,
    pub created_at: UnixMillis,
}

pub const SECRET_TOKEN_HASH_PREFIX: &str = "sha256:";

/// Compute the canonical SHA-256 digest representation (`"sha256:<lowercase-64-hex>"`)
/// for storing or looking up a secret token at rest.
///
/// Always hashes `raw` unconditionally (even when `raw` starts with `"sha256:"`),
/// ensuring stolen database digests cannot be replayed directly during lookup.
pub fn hash_secret_token(raw: &str) -> String {
    use std::fmt::Write as _;
    let digest = chksum::sha2_256::chksum(raw.as_bytes()).expect("in-memory sha256 cannot fail");
    let bytes = digest.as_bytes();
    let mut out = String::with_capacity(SECRET_TOKEN_HASH_PREFIX.len() + bytes.len() * 2);
    out.push_str(SECRET_TOKEN_HASH_PREFIX);
    for b in bytes {
        write!(out, "{b:02x}").expect("writing hex to String cannot fail");
    }
    out
}

/// Candidate database values to match when looking up a presented token:
/// - Always includes `hash_secret_token(presented)`.
/// - Includes `presented` as a legacy pre-upgrade plaintext fallback ONLY when
///   `!presented.starts_with("sha256:")`, blocking pass-the-hash attacks.
pub fn secret_token_lookup_candidates(presented: &str) -> Vec<String> {
    let digest = hash_secret_token(presented);
    if presented.starts_with(SECRET_TOKEN_HASH_PREFIX) {
        vec![digest]
    } else {
        vec![digest, presented.to_owned()]
    }
}

impl NewDbAccessToken {
    pub fn new(
        user_id: OwnedUserId,
        device_id: OwnedDeviceId,
        token: String,
        refresh_token_id: Option<i64>,
    ) -> Self {
        Self {
            user_id,
            device_id,
            token: hash_secret_token(&token),
            puppets_user_id: None,
            last_validated: None,
            refresh_token_id,
            is_used: false,
            expires_at: None,
            created_at: UnixMillis::now(),
        }
    }
}

/// A native access token resolved to the user, device and token id it
/// authenticates. Returned by [`authenticate_token`].
#[derive(Debug, Clone)]
pub struct TokenAuth {
    pub user: DbUser,
    pub device: DbUserDevice,
    pub access_token_id: i64,
    pub expires_at: Option<UnixMillis>,
}

struct CachedAuth {
    auth: TokenAuth,
    cached_at: Instant,
}

/// Maximum number of token authentications kept in memory.
const CACHE_CAPACITY: usize = 100_000;

static CACHE: LazyLock<Mutex<LruCache<String, CachedAuth>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(CACHE_CAPACITY)));

/// Bumped on every invalidation. A lookup captures this before it reads the
/// database and only writes its result back if the value is unchanged, so an
/// invalidation that races an in-flight (cache-missing) lookup cannot be undone
/// by that lookup re-populating a now-stale entry.
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn auth_generation() -> u64 {
    AtomicU64::load(&GENERATION, Ordering::Acquire)
}

/// Fence delegated identity and local-token miss observations on other workers.
pub fn advance_auth_generation() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

fn cache_get(token: &str, ttl: Duration) -> Option<TokenAuth> {
    let mut cache = CACHE.lock().ok()?;
    let fresh = match cache.get_mut(token) {
        Some(entry)
            if entry.cached_at.elapsed() < ttl
                && entry
                    .auth
                    .expires_at
                    .is_none_or(|expiry| expiry > UnixMillis::now()) =>
        {
            Some(entry.auth.clone())
        }
        Some(_) => None, // expired
        None => return None,
    };
    if fresh.is_none() {
        cache.remove(token);
    }
    fresh
}

/// Insert a freshly resolved authentication, unless an invalidation happened
/// since `generation` was captured (i.e. while this lookup was reading the
/// database) — in that case the result may already be stale, so it is dropped.
fn cache_put(token: &str, auth: TokenAuth, generation: u64) {
    if let Ok(mut cache) = CACHE.lock() {
        // Re-check under the lock. `invalidate_*` bump the generation while
        // holding this same lock before scanning, so either we observe the bump
        // here and skip, or we insert first and their scan removes our entry
        // afterwards.
        // Fully qualified: diesel's blanket `RunQueryDsl` impl otherwise shadows
        // `AtomicU64::load` via its by-value `.load()`.
        if AtomicU64::load(&GENERATION, Ordering::Acquire) != generation {
            return;
        }
        cache.insert(
            token.to_owned(),
            CachedAuth {
                auth,
                cached_at: Instant::now(),
            },
        );
    }
}

/// Drop every cached authentication that belongs to `user_id`.
///
/// Must be called whenever a user's access tokens are revoked or any
/// account-usability state changes, so that a logged-out / deactivated /
/// locked / suspended user can never keep authenticating from the cache.
pub fn invalidate_user(user_id: &UserId) {
    if let Ok(mut cache) = CACHE.lock() {
        advance_auth_generation();
        let stale: Vec<String> = cache
            .iter()
            .filter(|(_, v)| v.auth.user.id.as_str() == user_id.as_str())
            .map(|(k, _)| k.clone())
            .collect();
        for token in stale {
            cache.remove(&token);
        }
    }
}

/// Resolve a native access token to its user, device and token id.
///
/// When `cache_ttl` is non-zero, an in-memory cache keeps the authentication
/// hot path off the database (a cache hit avoids three round-trips per
/// request); entries older than `cache_ttl` are re-validated. `cache_ttl` of
/// zero disables the cache entirely (every call hits the database) — the safe
/// default for multi-instance deployments, since the cache is process-local.
///
/// Returns `Ok(None)` when `token` is not a known user access token, so the
/// caller can fall through to other schemes (e.g. appservice tokens).
pub async fn authenticate_token(token: &str, cache_ttl: Duration) -> DataResult<Option<TokenAuth>> {
    let cache_key = hash_secret_token(token);
    let caching = !cache_ttl.is_zero();
    if caching && let Some(hit) = cache_get(&cache_key, cache_ttl) {
        return Ok(Some(hit));
    }

    // Capture the generation before reading the database; `cache_put` will
    // refuse to store the result if an invalidation raced these reads.
    let generation = AtomicU64::load(&GENERATION, Ordering::Acquire);
    let candidates = secret_token_lookup_candidates(token);

    let access_token = match user_access_tokens::table
        .filter(user_access_tokens::token.eq_any(&candidates))
        .first::<DbAccessToken>(&mut crate::db())
        .await
    {
        Ok(access_token) => access_token,
        Err(horme::Error::Query(diesel::result::Error::NotFound)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    if access_token
        .expires_at
        .is_some_and(|expiry| expiry <= UnixMillis::now())
    {
        return Ok(None);
    }
    let user = match users::table
        .find(&access_token.user_id)
        .first::<DbUser>(&mut crate::db())
        .await
    {
        Ok(user) => user,
        Err(horme::Error::Query(diesel::result::Error::NotFound)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    let device = match user_devices::table
        .filter(user_devices::device_id.eq(&access_token.device_id))
        .filter(user_devices::user_id.eq(&user.id))
        .first::<DbUserDevice>(&mut crate::db())
        .await
    {
        Ok(device) => device,
        Err(horme::Error::Query(diesel::result::Error::NotFound)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    let auth = TokenAuth {
        user,
        device,
        access_token_id: access_token.id,
        expires_at: access_token.expires_at,
    };
    if caching {
        cache_put(&cache_key, auth.clone(), generation);
    }
    Ok(Some(auth))
}
