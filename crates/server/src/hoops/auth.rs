use std::collections::BTreeMap;
use std::iter::FromIterator;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use lru_cache::LruCache;
use salvo::http::headers::HeaderMapExt;
use salvo::http::headers::authorization::Authorization;
use salvo::prelude::*;

use crate::core::error::AuthenticateError;
use crate::core::federation::authentication::XMatrix;
use crate::core::identifiers::*;
use crate::core::serde::CanonicalJsonValue;
use crate::core::{UnixMillis, signatures};
use crate::data::connect;
use crate::data::schema::*;
use crate::data::user::{DbUser, DbUserDevice, NewDbProfile, NewDbUser};
use crate::exts::DepotExt;
use crate::server_key::{PubKeyMap, PubKeys};
use crate::{AppError, AppResult, AuthArgs, AuthedInfo, MatrixError, config};

#[handler]
pub async fn auth_by_access_token_or_signatures(
    aa: AuthArgs,
    req: &mut Request,
    depot: &mut Depot,
) -> AppResult<()> {
    if aa.uses_access_token() {
        auth_by_access_token_inner(aa, depot).await
    } else if aa.authorization.is_some() {
        auth_by_signatures_inner(req, depot).await
    } else {
        Err(MatrixError::missing_token("missing token").into())
    }
}

#[handler]
pub async fn auth_by_access_token(aa: AuthArgs, depot: &mut Depot) -> AppResult<()> {
    auth_by_access_token_inner(aa, depot).await
}

/// Server-administration routes declare their OAuth policy independently of API routes.
#[handler]
pub async fn auth_by_admin_access_token(aa: AuthArgs, depot: &mut Depot) -> AppResult<()> {
    auth_by_access_token_for(aa, depot, AccessTokenPolicy::ServerAdministration).await
}

#[derive(Clone, Copy)]
enum AccessTokenPolicy {
    MatrixApi,
    ServerAdministration,
}

#[cfg(feature = "unstable-msc4484")]
pub(crate) const ADMIN_SCOPE: &str = "urn:matrix:client:cc.c10y.msc4484.server_administration";

impl AccessTokenPolicy {
    fn authorize_oauth(
        self,
        scopes: &super::introspection::OAuthScopes,
        is_admin: bool,
    ) -> Result<(), MatrixError> {
        #[cfg(feature = "unstable-msc4484")]
        if matches!(self, Self::ServerAdministration) {
            if !is_admin {
                return Err(MatrixError::forbidden(
                    "Requires server admin privileges",
                    None,
                ));
            }
            if !scopes.contains(ADMIN_SCOPE) {
                // Reuse the existing OAuth scope challenge. MSC4363 authentication-age
                // and assurance challenges are a separate policy.
                let mut error = MatrixError::forbidden(
                    "Token has no server administration scope",
                    Some(AuthenticateError::InsufficientScope {
                        scope: ADMIN_SCOPE.to_owned(),
                    }),
                );
                error.status_code = Some(StatusCode::UNAUTHORIZED);
                return Err(error);
            }
            return Ok(());
        }
        #[cfg(not(feature = "unstable-msc4484"))]
        let _ = (self, is_admin);
        if scopes.has_matrix_api_scope() {
            Ok(())
        } else {
            Err(MatrixError::unknown_token(
                "Token has no Matrix API scope",
                true,
            ))
        }
    }
}

/// Authenticates a route whose own query schema uses `user_id` for something other than
/// application-service masquerading.
///
/// Matrix's stable mutual-rooms endpoint names its target-user query parameter `user_id`,
/// which otherwise collides with the application-service impersonation parameter parsed
/// into [`AuthArgs`]. Such a route must authenticate the application service as its sender
/// and leave the target `user_id` for the endpoint extractor.
#[handler]
pub async fn auth_by_access_token_without_query_masquerade(
    mut aa: AuthArgs,
    depot: &mut Depot,
) -> AppResult<()> {
    aa.user_id = None;
    auth_by_access_token_inner(aa, depot).await
}

#[handler]
pub async fn auth_by_signatures(
    aa: AuthArgs,
    req: &mut Request,
    depot: &mut Depot,
) -> AppResult<()> {
    if aa.uses_access_token() {
        return Err(MatrixError::unauthorized("Federation requires X-Matrix credentials.").into());
    }
    if aa.authorization.is_none() {
        return Err(MatrixError::missing_token("missing token").into());
    }
    auth_by_signatures_inner(req, depot).await
}

async fn auth_by_access_token_inner(aa: AuthArgs, depot: &mut Depot) -> AppResult<()> {
    auth_by_access_token_for(aa, depot, AccessTokenPolicy::MatrixApi).await
}

/// Optional authentication must still reject supplied invalid credentials.
#[cfg(feature = "unstable-msc4560")]
#[handler]
pub async fn optional_access_token(aa: AuthArgs, depot: &mut Depot) -> AppResult<()> {
    if aa.authorization.is_some() || aa.access_token.is_some() {
        tokio::time::timeout(
            Duration::from_secs(2),
            auth_by_access_token_inner(aa, depot),
        )
        .await
        .map_err(|_| optional_auth_deadline())??;
    }
    Ok(())
}

#[cfg(feature = "unstable-msc4560")]
#[handler]
pub async fn optional_server_signatures(
    aa: AuthArgs,
    req: &mut Request,
    depot: &mut Depot,
) -> AppResult<()> {
    if aa.authorization.is_some() {
        tokio::time::timeout(Duration::from_secs(2), auth_by_signatures_inner(req, depot))
            .await
            .map_err(|_| optional_auth_deadline())??;
    } else if aa.access_token.is_some() {
        return Err(
            MatrixError::forbidden("Federation requires X-Matrix credentials", None).into(),
        );
    }
    Ok(())
}

#[cfg(feature = "unstable-msc4560")]
fn optional_auth_deadline() -> MatrixError {
    let mut error = MatrixError::unknown("Stripped-state authentication deadline exceeded");
    error.status_code = Some(StatusCode::SERVICE_UNAVAILABLE);
    error
}

async fn auth_by_access_token_for(
    aa: AuthArgs,
    depot: &mut Depot,
    policy: AccessTokenPolicy,
) -> AppResult<()> {
    let token = aa.require_access_token()?;

    if let Some(da) = config::get().enabled_delegated_auth() {
        #[cfg(feature = "unstable-msc4363")]
        let use_cache = !matches!(policy, AccessTokenPolicy::ServerAdministration)
            || (da.admin_max_age.is_none() && da.admin_acr_values.is_none());
        #[cfg(not(feature = "unstable-msc4363"))]
        let use_cache = true;
        let ttl = Duration::from_secs(da.introspection_cache_ttl.min(5));
        let lookup = if use_cache && !ttl.is_zero() && crate::watcher::auth_cache_ready() {
            Some(IdentityLookup::new(token, ttl))
        } else {
            None
        };
        let cached = lookup.as_ref().and_then(IdentityLookup::get);
        // Only a previous successful local miss and delegated lookup can skip
        // the local schemes. Recheck after any credential or account change.
        if cached.is_none() && auth_by_local_token(token, &aa, depot).await? {
            return Ok(());
        }
        return auth_by_delegated_token(token, policy, depot, use_cache, lookup, cached).await;
    }
    if auth_by_local_token(token, &aa, depot).await? {
        return Ok(());
    }

    Err(MatrixError::unknown_token("unknown access token", true).into())
}

async fn auth_by_local_token(token: &str, aa: &AuthArgs, depot: &mut Depot) -> AppResult<bool> {
    // Native auth: resolve the token to its user/device, optionally via an
    // in-memory cache (disabled when native_token_cache_ttl is 0). `None` means
    // it isn't a user access token, so we fall through to the appservice token
    // scheme below.
    let cache_ttl = Duration::from_secs(config::get().native_token_cache_ttl);
    let token_auth = crate::data::user::authenticate_token(token, cache_ttl)
        .await
        .map_err(|e| -> AppError {
            if matches!(e, crate::data::DataError::Pool(_)) {
                return e.into();
            }
            tracing::error!("failed to query access token: {e}");
            MatrixError::unknown("Internal server error during authentication").into()
        })?;
    if let Some(crate::data::user::TokenAuth {
        user,
        device,
        access_token_id,
        ..
    }) = token_auth
    {
        crate::user::ensure_account_usable(&user)?;
        depot.insert_typed(AuthedInfo {
            user,
            user_device: Some(device),
            access_token_id: Some(access_token_id),
            appservice: None,
            oauth_scopes: None,
        });
        Ok(true)
    } else {
        // Import file-backed registrations once, then authenticate against the
        // enabled database registrations. The startup list excludes registrations
        // added through the admin API and cannot reflect disable/delete changes.
        crate::appservices().await;
        if let Some(appservice_info) = crate::appservice::find_from_token(token).await? {
            let appservice = &appservice_info.registration;
            let user_id = if let Some(ref user_id_str) = aa.user_id {
                let user_id = UserId::parse(user_id_str)
                    .map_err(|_| MatrixError::invalid_param("Invalid user_id"))?;
                if !appservice_info.is_user_match(&user_id) {
                    return Err(MatrixError::forbidden(
                        "User is not in appservice's namespace",
                        None,
                    )
                    .into());
                }
                user_id
            } else {
                // A dynamically registered service may not have a sender account
                // yet. Resolve the exact sender, never an arbitrary virtual user.
                UserId::parse_with_server_name(
                    appservice.sender_localpart.as_str(),
                    &config::get().server_name,
                )
                .map_err(|_| MatrixError::invalid_param("Invalid appservice sender_localpart"))?
            };
            let user_device = resolve_appservice_device(&user_id, aa.device_id.as_deref()).await?;
            let user = get_or_create_appservice_user(&user_id, &appservice.id).await?;

            crate::user::ensure_account_usable(&user)?;
            depot.insert_typed(AuthedInfo {
                user,
                user_device,
                access_token_id: None,
                appservice: Some(appservice_info),
                oauth_scopes: None,
            });
            return Ok(true);
        }
        Ok(false)
    }
}

struct CachedIdentity {
    user: DbUser,
    device: DbUserDevice,
    generation: (u64, u64),
    at: Instant,
}

static IDENTITIES: LazyLock<Mutex<LruCache<[u8; 32], Arc<CachedIdentity>>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(100_000)));

struct IdentityLookup {
    key: [u8; 32],
    generation: (u64, u64),
    ttl: Duration,
}

impl IdentityLookup {
    fn new(token: &str, ttl: Duration) -> Self {
        Self {
            key: super::introspection::token_cache_key(token),
            generation: Self::generation(),
            ttl,
        }
    }

    fn generation() -> (u64, u64) {
        (
            crate::data::user::auth_generation(),
            crate::data::appservice::registration_generation(),
        )
    }

    fn fresh(&self, hit: &CachedIdentity) -> bool {
        hit.generation == Self::generation() && hit.at.elapsed() < self.ttl
    }

    fn get(&self) -> Option<Arc<CachedIdentity>> {
        let mut cache = IDENTITIES.lock().unwrap();
        let hit = cache.get_mut(&self.key)?;
        self.fresh(hit).then(|| hit.clone())
    }

    fn store(self, user: DbUser, device: DbUserDevice) {
        IDENTITIES.lock().unwrap().insert(
            self.key,
            Arc::new(CachedIdentity {
                user,
                device,
                generation: self.generation,
                at: Instant::now(),
            }),
        );
    }
}

/// Validate a token via the external authorization server's introspection endpoint.
async fn auth_by_delegated_token(
    token: &str,
    policy: AccessTokenPolicy,
    depot: &mut Depot,
    use_cache: bool,
    lookup: Option<IdentityLookup>,
    cached: Option<Arc<CachedIdentity>>,
) -> AppResult<()> {
    let result = super::introspection::introspect_token_with_cache(token, use_cache).await?;

    if !result.active {
        let mut error = MatrixError::unknown_token("Token is not active", true);
        error.authenticate = Some(AuthenticateError::InvalidToken);
        return Err(error.into());
    }

    let scopes = result
        .scope
        .as_deref()
        .and_then(super::introspection::OAuthScopes::parse)
        .ok_or_else(|| MatrixError::unknown_token("Token has invalid OAuth scopes", true))?;
    let device_id_str = scopes
        .device_id()
        .ok_or_else(|| MatrixError::unknown_token("Token has no unique Matrix device", true))?;
    if result
        .device_id
        .as_deref()
        .is_some_and(|device_id| device_id != device_id_str)
    {
        return Err(MatrixError::unknown_token("Token has mismatched Matrix device", true).into());
    }

    let username = result
        .username
        .as_deref()
        .ok_or_else(|| MatrixError::unknown_token("No username in introspection response", true))?;

    let conf = config::get();
    let user_id = UserId::parse_with_server_name(username, &conf.server_name)
        .map_err(|_| MatrixError::unknown_token("Invalid username in token", true))?;

    let device_id: OwnedDeviceId = device_id_str.into();
    let (mut user, user_device) = if let Some(identity) = cached
        && lookup.as_ref().is_some_and(|key| key.fresh(&identity))
        && identity.user.id == user_id
        && identity.device.device_id == device_id
    {
        crate::user::ensure_account_usable(&identity.user)?;
        (identity.user.clone(), identity.device.clone())
    } else {
        // User should already be provisioned by the auth service via MAS admin endpoints
        let user = users::table
            .find(&user_id)
            .first::<DbUser>(&mut crate::data::db())
            .await
            .map_err(|_| {
                MatrixError::unknown_token("User not found (not yet provisioned?)", true)
            })?;
        crate::user::ensure_account_usable(&user)?;

        let user_device = user_devices::table
            .filter(user_devices::user_id.eq(&user_id))
            .filter(user_devices::device_id.eq(&device_id))
            .first::<DbUserDevice>(&mut crate::data::db())
            .await
            .map_err(|_| {
                MatrixError::unknown_token("Device not found (not yet provisioned?)", true)
            })?;

        if let Some(lookup) = lookup {
            lookup.store(user.clone(), user_device.clone());
        }
        (user, user_device)
    };

    // Challenge only a verified, provisioned identity, before changing account state.
    #[cfg(feature = "unstable-msc4363")]
    if matches!(policy, AccessTokenPolicy::ServerAdministration) {
        super::step_up::authorize_admin(
            &scopes,
            user.is_admin,
            &result,
            conf.enabled_delegated_auth()
                .expect("delegated auth enabled"),
            super::step_up::now(),
        )?;
    }
    policy.authorize_oauth(&scopes, user.is_admin)?;
    if user.is_guest {
        crate::data::user::set_guest(&user_id, false).await?;
        user.is_guest = false;
    }
    depot.insert_typed(AuthedInfo {
        user,
        user_device: Some(user_device),
        access_token_id: None,
        appservice: None,
        oauth_scopes: Some(scopes),
    });
    Ok(())
}

/// Get or create a user for an appservice
async fn get_or_create_appservice_user(user_id: &UserId, appservice_id: &str) -> AppResult<DbUser> {
    // Try to get existing user
    if let Some(user) = users::table
        .find(user_id)
        .first::<DbUser>(&mut crate::data::db())
        .await
        .optional()?
    {
        return Ok(user);
    }

    // Create new user for the appservice
    let new_user = NewDbUser {
        id: user_id.to_owned(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: user_id.server_name() == config::get().server_name,
        localpart: user_id.localpart().to_owned(),
        server_name: user_id.server_name().to_owned(),
        appservice_id: Some(appservice_id.to_owned()),
        created_at: UnixMillis::now(),
    };

    let user = connect()
        .transaction::<_, AppError, _>(async |conn| {
            // The upsert locks the user row until this transaction commits. Concurrent
            // first requests for the same virtual user therefore serialize before the
            // profile existence check, despite NULL room IDs not being unique in Postgres.
            let user = diesel::insert_into(users::table)
                .values(&new_user)
                .on_conflict(users::id)
                .do_update()
                .set(&new_user)
                .get_result::<DbUser>(conn)
                .await?;

            let profile_exists = user_profiles::table
                .filter(user_profiles::user_id.eq(user_id))
                .filter(user_profiles::room_id.is_null())
                .select(user_profiles::id)
                .first::<i64>(conn)
                .await
                .optional()?
                .is_some();
            if !profile_exists {
                diesel::insert_into(user_profiles::table)
                    .values(&NewDbProfile {
                        user_id: user_id.to_owned(),
                        room_id: None,
                        display_name: Some(user_id.localpart().to_owned()),
                        avatar_url: None,
                        blurhash: None,
                    })
                    .execute(conn)
                    .await?;
            }

            Ok(user)
        })
        .await?;
    crate::data::user::invalidate_user(user_id);
    Ok(user)
}

/// Resolve an asserted device without provisioning or creating any device.
async fn resolve_appservice_device(
    user_id: &UserId,
    device_id: Option<&str>,
) -> AppResult<Option<DbUserDevice>> {
    let Some(device_id) = device_id else {
        return Ok(None);
    };
    let device_id: OwnedDeviceId = device_id.into();
    let device = user_devices::table
        .filter(user_devices::user_id.eq(user_id))
        .filter(user_devices::device_id.eq(&device_id))
        .first::<DbUserDevice>(&mut crate::data::db())
        .await
        .optional()?;
    device.map(Some).ok_or_else(|| {
        MatrixError::unknown_device("The asserted device does not belong to this user.").into()
    })
}
async fn auth_by_signatures_inner(req: &mut Request, depot: &mut Depot) -> AppResult<()> {
    let Some(Authorization(x_matrix)) = req.headers().typed_get::<Authorization<XMatrix>>() else {
        warn!("missing or invalid Authorization header");
        return Err(
            MatrixError::unauthorized("Missing or invalid X-Matrix authorization header.").into(),
        );
    };

    let conf = config::get();
    if let Some(dest) = &x_matrix.destination
        && dest != &conf.server_name
    {
        warn!(
            origin = %x_matrix.origin,
            destination = %dest,
            expected = %conf.server_name,
            "rejecting X-Matrix request addressed to mismatched destination"
        );
        return Err(
            MatrixError::unauthorized("X-Matrix destination does not match this server.").into(),
        );
    }

    let origin_signatures = BTreeMap::from_iter([(
        x_matrix.key.as_str().to_owned(),
        CanonicalJsonValue::String(x_matrix.sig.to_string()),
    )]);

    let origin = &x_matrix.origin;
    if !conf.federation.is_server_allowed(origin) || conf.is_forbidden_remote_server(origin) {
        return Err(
            MatrixError::forbidden("Federation with this server is not allowed.", None).into(),
        );
    }

    let signatures = BTreeMap::from_iter([(
        origin.as_str().to_owned(),
        CanonicalJsonValue::Object(origin_signatures),
    )]);

    let mut authorization = BTreeMap::from_iter([
        (
            "destination".to_owned(),
            CanonicalJsonValue::String(conf.server_name.as_str().to_owned()),
        ),
        (
            "method".to_owned(),
            CanonicalJsonValue::String(req.method().to_string()),
        ),
        (
            "origin".to_owned(),
            CanonicalJsonValue::String(origin.as_str().to_owned()),
        ),
        (
            "uri".to_owned(),
            format!(
                "{}{}",
                req.uri().path(),
                req.uri()
                    .query()
                    .map(|q| format!("?{q}"))
                    .unwrap_or_default()
            )
            .into(),
        ),
        (
            "signatures".to_owned(),
            CanonicalJsonValue::Object(signatures),
        ),
    ]);

    let payload = req.payload().await.map_err(|e| {
        debug!("failed to read federation request payload: {e}");
        MatrixError::bad_json("Failed to read federation request payload.")
    })?;
    if !payload.iter().all(u8::is_ascii_whitespace) {
        let json_body = serde_json::from_slice::<CanonicalJsonValue>(payload).map_err(|e| {
            debug!("failed to parse federation request body as JSON: {e}");
            MatrixError::bad_json("Federation request body is not valid canonical JSON.")
        })?;
        authorization.insert("content".to_owned(), json_body);
    }

    let key = crate::server_key::get_verify_key(origin, &x_matrix.key).await?;

    let keys: PubKeys = [(x_matrix.key.to_string(), key.key)].into();
    let keys: PubKeyMap = [(origin.as_str().into(), keys)].into();
    if let Err(e) = signatures::verify_json(&keys, &authorization) {
        warn!(
            "Failed to verify json request from {}: {}\n{:?}",
            x_matrix.origin, e, authorization
        );

        if req.uri().to_string().contains('@') {
            warn!(
                "Request uri contained '@' character. Make sure your \
                                         reverse proxy gives Palpo the raw uri (apache: use \
                                         nocanon)"
            );
        }

        Err(MatrixError::forbidden("Failed to verify X-Matrix signatures.", None).into())
    } else {
        depot.set_origin(origin.to_owned());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::appservice::Registration;
    use crate::core::error::ErrorKind;

    async fn authenticate_fixture(token: &str, user_id: Option<&str>) -> AppResult<AuthedInfo> {
        authenticate_fixture_device(token, user_id, None).await
    }

    async fn authenticate_fixture_device(
        token: &str,
        user_id: Option<&str>,
        device_id: Option<&str>,
    ) -> AppResult<AuthedInfo> {
        let args = AuthArgs {
            user_id: user_id.map(ToOwned::to_owned),
            device_id: device_id.map(ToOwned::to_owned),
            access_token: None,
            authorization: Some(format!("Bearer {token}")),
            from_appservice: false,
        };
        let mut depot = Depot::new();
        auth_by_access_token_inner(args, &mut depot).await?;
        depot.take_authed_info()
    }

    fn assert_unknown_token(result: AppResult<AuthedInfo>) {
        assert!(matches!(
            result,
            Err(AppError::Matrix(MatrixError {
                kind: ErrorKind::UnknownToken { .. },
                ..
            }))
        ));
    }

    #[test]
    fn endpoint_oauth_policies_do_not_confuse_api_and_administration() {
        use super::super::introspection::OAuthScopes;
        let api = OAuthScopes::parse("urn:matrix:client:api:*").unwrap();
        let admin =
            OAuthScopes::parse("urn:matrix:client:cc.c10y.msc4484.server_administration").unwrap();
        assert!(
            AccessTokenPolicy::MatrixApi
                .authorize_oauth(&api, false)
                .is_ok()
        );
        assert!(
            AccessTokenPolicy::MatrixApi
                .authorize_oauth(&admin, true)
                .is_err()
        );
        #[cfg(feature = "unstable-msc4484")]
        {
            assert!(
                AccessTokenPolicy::ServerAdministration
                    .authorize_oauth(&api, true)
                    .is_err()
            );
            assert!(
                AccessTokenPolicy::ServerAdministration
                    .authorize_oauth(&admin, true)
                    .is_ok()
            );
            assert!(
                AccessTokenPolicy::ServerAdministration
                    .authorize_oauth(&admin, false)
                    .is_err()
            );
            for lookalike in [
                "urn:matrix:client:server_administration",
                "urn:matrix:client:cc.c10y.msc4484.server_administration:extra",
            ] {
                assert!(
                    AccessTokenPolicy::ServerAdministration
                        .authorize_oauth(&OAuthScopes::parse(lookalike).unwrap(), true)
                        .is_err()
                );
            }
        }
        #[cfg(not(feature = "unstable-msc4484"))]
        {
            assert!(
                AccessTokenPolicy::ServerAdministration
                    .authorize_oauth(&api, true)
                    .is_ok()
            );
            assert!(
                AccessTokenPolicy::ServerAdministration
                    .authorize_oauth(&admin, true)
                    .is_err()
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_dynamic_appservice_auth() {
        crate::test_database::init();
        config::CONFIG.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "server_name": "dynamic.example", "db": { "url": "unused-test-config" }
            }))
            .unwrap()
        });
        // Reproduce a running server whose file registration list was initialized
        // before an administrator installs an application service.
        assert!(crate::appservices().await.is_empty());
        tokio::time::timeout(Duration::from_secs(3), async {
            while !crate::watcher::auth_cache_ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let empty = crate::appservice::all().await.unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &empty,
            &crate::appservice::all().await.unwrap()
        ));
        let token = "unprefixed_base64url-fixture-token_123";
        assert_unknown_token(authenticate_fixture(token, None).await);
        let registration: Registration = serde_json::from_value(serde_json::json!({
            "id": "dynamic-auth-fixture", "url": null,
            "as_token": token, "hs_token": "fixture-homeserver-token",
            "sender_localpart": "dynamic_sender",
            "namespaces": { "users": [{ "exclusive": true, "regex": "^@dynamic_.*:dynamic\\.example$" }], "aliases": [], "rooms": [] }
        })).unwrap();
        crate::appservice::register_appservice(registration.clone())
            .await
            .unwrap();
        assert!(
            crate::appservice::all()
                .await
                .unwrap()
                .contains_key(&registration.id)
        );
        let url = "https://bridge.example/new";
        crate::appservice::update_appservice_url(&registration.id, None, url)
            .await
            .unwrap();
        assert_eq!(
            crate::appservice::all().await.unwrap()[&registration.id]
                .registration
                .url
                .as_deref(),
            Some(url)
        );
        let stored = crate::appservice::get_registration(&registration.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.as_token, crate::utils::hash_secret_token(token));
        assert_eq!(stored.hs_token, "fixture-homeserver-token");
        assert_unknown_token(authenticate_fixture(&stored.as_token, None).await);

        // Create a virtual user first: a request without user_id must still use
        // sender_localpart, not whichever appservice user the database finds first.
        let child = authenticate_fixture(token, Some("@dynamic_child:dynamic.example"))
            .await
            .unwrap();
        assert_eq!(child.user_id().as_str(), "@dynamic_child:dynamic.example");
        assert_eq!(child.appservice().unwrap().registration.id, registration.id);
        let sender = authenticate_fixture(token, None).await.unwrap();
        assert_eq!(sender.user_id().as_str(), "@dynamic_sender:dynamic.example");
        assert_eq!(
            sender.user.appservice_id.as_deref(),
            Some(registration.id.as_str())
        );
        assert!(sender.access_token_id().is_none());
        let repeated = authenticate_fixture(token, None).await.unwrap();
        assert!(repeated.user_device.is_none());
        assert!(sender.user_device.is_none());

        assert!(
            crate::data::user::device::get_devices(sender.user_id())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            crate::data::user::device::get_devices(child.user_id())
                .await
                .unwrap()
                .is_empty()
        );
        for (user_id, device_id) in [(sender.user_id(), "SENDER"), (child.user_id(), "CHILD")] {
            diesel::insert_into(user_devices::table)
                .values(crate::data::user::NewDbUserDevice {
                    user_id: user_id.to_owned(),
                    device_id: device_id.into(),
                    display_name: None,
                    user_agent: None,
                    is_hidden: false,
                    last_seen_ip: None,
                    last_seen_at: None,
                    created_at: UnixMillis::now(),
                })
                .execute(&mut crate::data::db())
                .await
                .unwrap();
        }
        let asserted =
            authenticate_fixture_device(token, Some(child.user_id().as_str()), Some("CHILD"))
                .await
                .unwrap();
        assert_eq!(asserted.device_id().unwrap().as_str(), "CHILD");
        let asserted_sender = authenticate_fixture_device(token, None, Some("SENDER"))
            .await
            .unwrap();
        assert_eq!(asserted_sender.device_id().unwrap().as_str(), "SENDER");
        for (user_id, device_id) in [
            (None, "CHILD"),
            (Some(child.user_id().as_str()), "SENDER"),
            (Some("@dynamic_new:dynamic.example"), "UNKNOWN"),
        ] {
            assert!(matches!(
                authenticate_fixture_device(token, user_id, Some(device_id)).await,
                Err(AppError::Matrix(MatrixError {
                    kind: ErrorKind::UnknownDevice,
                    ..
                }))
            ));
        }
        assert!(
            !crate::data::user::user_exists(
                &UserId::parse("@dynamic_new:dynamic.example").unwrap()
            )
            .await
            .unwrap()
        );

        use salvo::test::{ResponseExt, TestClient};
        let service = Service::new(crate::routing::root());
        let whoami = "http://localhost/_matrix/client/v3/account/whoami";
        let mut response = TestClient::get(whoami)
            .add_header("Authorization", format!("Bearer {token}"), true)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        let json = response.take_json::<serde_json::Value>().await.unwrap();
        assert_eq!(json["user_id"], sender.user_id().as_str());
        assert!(json.get("device_id").is_none());
        let mut unknown = TestClient::get(format!("{whoami}?device_id=CHILD"))
            .add_header("Authorization", format!("Bearer {token}"), true)
            .send(&service)
            .await;
        assert_eq!(unknown.status_code, Some(StatusCode::BAD_REQUEST));
        assert_eq!(
            unknown.take_json::<serde_json::Value>().await.unwrap()["errcode"],
            "M_UNKNOWN_DEVICE"
        );
        let mut keys = TestClient::post("http://localhost/_matrix/client/v3/keys/upload")
            .json(&serde_json::json!({}))
            .add_header("Authorization", format!("Bearer {token}"), true)
            .send(&service)
            .await;
        assert_eq!(keys.status_code, Some(StatusCode::BAD_REQUEST));
        assert_eq!(
            keys.take_json::<serde_json::Value>().await.unwrap()["errcode"],
            "M_MISSING_PARAM"
        );
        assert_eq!(
            crate::data::user::device::get_devices(sender.user_id())
                .await
                .unwrap()
                .len(),
            1
        );
        // Ordinary tokens retain their real device even when assertion query parameters exist.
        crate::data::user::device::create_device(
            sender.user_id(),
            &OwnedDeviceId::from("NATIVE"),
            "native-device-fixture-token",
            None,
            None,
        )
        .await
        .unwrap();
        let mut native = TestClient::get(format!("{whoami}?device_id=UNKNOWN"))
            .add_header("Authorization", "Bearer native-device-fixture-token", true)
            .send(&service)
            .await;
        assert_eq!(native.status_code, Some(StatusCode::OK));
        assert_eq!(
            native.take_json::<serde_json::Value>().await.unwrap()["device_id"],
            "NATIVE"
        );

        assert_unknown_token(authenticate_fixture("wrong-fixture-token", None).await);
        assert!(matches!(
            authenticate_fixture(token, Some("@outside:dynamic.example")).await,
            Err(AppError::Matrix(MatrixError {
                kind: ErrorKind::Forbidden,
                ..
            }))
        ));
        assert!(
            crate::appservice::set_appservice_disabled(&registration.id, true)
                .await
                .unwrap()
        );
        assert_unknown_token(authenticate_fixture(token, None).await);
        assert_unknown_token(
            authenticate_fixture(token, Some("@dynamic_child:dynamic.example")).await,
        );
        assert!(
            crate::appservice::set_appservice_disabled(&registration.id, false)
                .await
                .unwrap()
        );
        assert_eq!(
            authenticate_fixture(token, None).await.unwrap().user_id(),
            sender.user_id()
        );
        crate::appservice::unregister_appservice(&registration.id)
            .await
            .unwrap();
        assert_unknown_token(authenticate_fixture(token, None).await);
    }
}
