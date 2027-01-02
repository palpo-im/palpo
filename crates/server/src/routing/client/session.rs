use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use base64::Engine as _;
use cookie::time::Duration as CookieDuration;
use diesel::{ExpressionMethods, QueryDsl};
use horme::RunQueryDsl;
use palpo_data::user::set_display_name;
use salvo::extract::*;
use salvo::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::core::UnixMillis;
use crate::core::client::session::*;
use crate::core::client::uiaa::{AuthFlow, AuthType, UiaaInfo, UserIdentifier};
use crate::core::error::ErrorKind;
use crate::core::identifiers::*;
use crate::core::serde::CanonicalJsonValue;
use crate::data::schema::*;
use crate::data::user::{DbUser, DbUserDevice, NewDbUser};
use crate::exts::*;
use crate::{
    AppError, AppResult, AuthArgs, DEVICE_ID_LENGTH, DepotExt, EmptyResult, JsonResult,
    MatrixError, SESSION_ID_LENGTH, TOKEN_LENGTH, config, data, empty_ok, hoops, json_ok, user,
    utils,
};

pub fn public_router() -> Router {
    Router::new()
        .push(Router::with_path("refresh").post(refresh_access_token))
        .push(
            Router::with_path("login")
                .get(login_types)
                .post(login)
                .push(
                    Router::with_path("sso/redirect")
                        .get(redirect)
                        .push(Router::with_path("{idp_id}").get(provider_url)),
                )
                .push(Router::with_path("sso/callback").get(delegated_sso_callback)),
        )
}
pub fn authed_router() -> Router {
    Router::new()
        .push(
            Router::with_path("login").push(Router::with_path("get_token").post(get_access_token)),
        )
        .push(
            Router::with_path("logout")
                .post(logout)
                .push(Router::with_path("all").post(logout_all)),
        )
}

/// #GET /_matrix/client/r0/login
/// Get the supported login types of this server. One of these should be used as the `type` field
/// when logging in.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn login_types(_aa: AuthArgs) -> JsonResult<LoginTypesResBody> {
    let conf = config::get();
    let delegated_auth = conf.enabled_delegated_auth();
    let oidc_providers = conf
        .enabled_oidc()
        .map(oidc_identity_providers)
        .unwrap_or_default();
    Ok(Json(LoginTypesResBody::new(supported_login_flows(
        delegated_auth.is_some(),
        delegated_auth.is_some_and(|da| {
            da.sso_callback_url.is_some() && !da.sso_allowed_redirect_origins.is_empty()
        }),
        delegated_auth
            .map(config::DelegatedAuthConfig::password_login_enabled)
            .unwrap_or(false),
        oidc_providers,
        get_login_token_enabled(conf.login_via_existing_session, delegated_auth.is_some()),
    ))))
}

// The standard /login/get_token endpoint rejects delegated authentication.
// This flag describes that endpoint, not the admin or SSO token issuers.
fn get_login_token_enabled(login_via_existing_session: bool, delegated_auth_enabled: bool) -> bool {
    login_via_existing_session && !delegated_auth_enabled
}

fn supported_login_flows(
    delegated_auth_enabled: bool,
    delegated_sso_enabled: bool,
    delegated_password_login_enabled: bool,
    oidc_providers: Vec<IdentityProvider>,
    get_login_token_enabled: bool,
) -> Vec<LoginType> {
    let mut flows = Vec::new();
    // The delegated issuer presents its own provider chooser. Palpo's local
    // OIDC configuration is unrelated to that issuer's upstream providers.
    let oidc_providers = if delegated_auth_enabled {
        Vec::new()
    } else {
        oidc_providers
    };
    let oidc_sso_enabled = !oidc_providers.is_empty();
    if !delegated_auth_enabled || delegated_password_login_enabled {
        flows.push(LoginType::password());
    }
    flows.push(LoginType::appservice());
    if delegated_sso_enabled || oidc_sso_enabled {
        flows.push(LoginType::Sso(SsoLoginType {
            identity_providers: oidc_providers,
            oauth_aware_preferred: delegated_sso_enabled,
        }));
    }
    // `POST /login` accepts `m.login.token` unconditionally, no matter who
    // minted the token: the SSO callback, `POST /login/get_token`, or the admin
    // API. Advertise the flow whenever the server would honour it so clients
    // stop treating token login as SSO-only. `get_login_token` still reports
    // only whether clients may mint their own token from an existing session.
    flows.push(LoginType::Token(TokenLoginType {
        get_login_token: get_login_token_enabled,
    }));
    flows
}

/// #POST /_matrix/client/r0/login
/// Authenticates the user and returns an access token it can use in subsequent requests.
///
/// - The user needs to authenticate using their password (or if enabled using a json web token)
/// - If `device_id` is known: invalidates old access token of that device
/// - If `device_id` is unknown: creates a new device
/// - Returns access token that is associated with the user and device
///
/// Note: You can use [`GET /_matrix/client/r0/login`](fn.get_supported_versions_route.html) to see
/// supported login types.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn login(
    aa: AuthArgs,
    body: JsonBody<LoginReqBody>,
    req: &mut Request,
    res: &mut Response,
) -> JsonResult<LoginResBody> {
    // Only login submissions consume the per-IP login allowance. Discovery and
    // SSO redirects are GET requests under /login and must remain available.
    hoops::check_login_rate(req)?;

    // Validate login method
    // TODO: Other login methods
    let user_id = match &body.login_info {
        LoginInfo::Password(Password {
            identifier,
            password,
        }) => {
            let username = if let UserIdentifier::Matrix(user_id) = identifier {
                user_id.user.to_lowercase()
            } else {
                warn!("Bad login type: {:?}", &body.login_info);
                return Err(MatrixError::forbidden("Bad login type.", None).into());
            };
            let user_id = UserId::parse_with_server_name(username, &config::get().server_name)
                .map_err(|_| MatrixError::invalid_username("Username is invalid."))?;

            if let Some(da) = config::get().enabled_delegated_auth() {
                let device_id = body
                    .device_id
                    .clone()
                    .unwrap_or_else(|| utils::random_string(DEVICE_ID_LENGTH).into());
                return delegated_password_login(
                    da,
                    &user_id,
                    password,
                    device_id,
                    body.initial_device_display_name.clone(),
                )
                .await;
            }

            // if let Some(ldap) = config::enabled_ldap() {
            //     let (user_dn, is_ldap_admin) = match ldap.bind_dn.as_ref() {
            //         Some(bind_dn) if bind_dn.contains("{username}") => {
            //             (bind_dn.replace("{username}", user_id.localpart()), false)
            //         }
            //         _ => {
            //             debug!("searching user in LDAP");

            //             let dns = user::search_ldap(&user_id).await?;
            //             if dns.len() >= 2 {
            //                 return Err(MatrixError::forbidden("LDAP search returned two or more
            // results", None).into());             }

            //             if let Some((user_dn, is_admin)) = dns.first() {
            //                 (user_dn.clone(), *is_admin)
            //             } else {
            //                 let Ok(user) = data::user::get_user(&user_id)? else {
            //                     return Err(MatrixError::forbidden("user not found.",
            // None).into());                 };
            //                 if let Err(_e) = user::vertify_password(&user, password) {
            //                     res.status_code(StatusCode::FORBIDDEN); //for complement testing:
            // TestLogin/parallel/POST_/login_wrong_password_is_rejected
            // return Err(MatrixError::forbidden("wrong username or password.", None).into());
            //                 }
            //                 (user_id.to_string(), false)
            //             }
            //         }
            //     };

            //     let user_id = user::auth_ldap(&user_dn, password).await.map(|()|
            // user_id.to_owned())?;

            //     // LDAP users are automatically created on first login attempt. This is a very
            //     // common feature that can be seen on many services using a LDAP provider for
            //     // their users (synapse, Nextcloud, Jellyfin, ...).
            //     //
            //     // LDAP users are crated with a dummy password but non empty because an empty
            //     // password is reserved for deactivated accounts. The palpo password field
            //     // will never be read to login a LDAP user so it's not an issue.
            //     if !data::user::user_exists(&user_id)? {
            //         let new_user = NewDbUser {
            //             id: user_id.clone(),
            //             ty: Some("ldap".to_owned()),
            //             is_admin: false,
            //             is_guest: false,
            //             appservice_id: None,
            //             created_at: UnixMillis::now(),
            //         };
            //         let user = diesel::insert_into(users::table)
            //             .values(&new_user)
            //             .on_conflict(users::id)
            //             .do_update()
            //             .set(&new_user)
            //             .get_result::<DbUser>(&mut connect()?)?;
            //     }

            //     let is_palpo_admin = data::user::is_admin(&user_id)?;
            //     if is_ldap_admin && !is_palpo_admin {
            //         admin::make_admin(&user_id).await?;
            //     } else if !is_ldap_admin && is_palpo_admin {
            //         admin::revoke_admin(&user_id).await?;
            //     }
            // } else {
            let Ok(user) = data::user::get_user(&user_id).await else {
                utils::hash::verify_dummy_password(password).await;
                return Err(MatrixError::forbidden("User not found.", None).into());
            };
            if let Err(e) = user::verify_password(&user, password).await {
                res.status_code(StatusCode::FORBIDDEN); //for complement testing: TestLogin/parallel/POST_/login_wrong_password_is_rejected
                if let AppError::Matrix(matrix) = e
                    && matches!(
                        matrix.kind,
                        ErrorKind::UserDeactivated
                            | ErrorKind::UserLocked
                            | ErrorKind::UserSuspended
                    )
                {
                    return Err(matrix.into());
                }
                return Err(MatrixError::forbidden("Wrong username or password.", None).into());
            }
            // }

            user_id
        }
        LoginInfo::Token(Token { token }) => user::take_login_token(token).await?,
        LoginInfo::Jwt(info) => {
            let conf = config::get();
            let jwt_conf = conf
                .enabled_jwt()
                .ok_or_else(|| MatrixError::unknown("JWT login is not enabled."))?;

            let claim = user::session::validate_jwt_token(jwt_conf, &info.token)?;
            let local = claim.sub.to_lowercase();
            let user_id =
                UserId::parse_with_server_name(local, &conf.server_name).map_err(|e| {
                    MatrixError::invalid_username(format!(
                        "JWT subject is not a valid user MXID: {e}"
                    ))
                })?;

            if !data::user::user_exists(&user_id).await? {
                if !conf.registration_policy().jwt_enabled() {
                    return Err(
                        MatrixError::not_found("user is not registered on this server.").into(),
                    );
                }

                let new_user = NewDbUser {
                    id: user_id.clone(),
                    ty: Some("jwt".to_owned()),
                    is_admin: false,
                    is_guest: false,
                    is_local: user_id.server_name().is_local(),
                    localpart: user_id.localpart().to_string(),
                    server_name: user_id.server_name().to_owned(),
                    appservice_id: None,
                    created_at: UnixMillis::now(),
                };
                let user = diesel::insert_into(users::table)
                    .values(&new_user)
                    .on_conflict(users::id)
                    .do_update()
                    .set(&new_user)
                    .get_result::<DbUser>(&mut crate::data::db())
                    .await?;

                data::user::invalidate_user(&user.id);

                // Set initial user profile
                if let Err(e) = set_display_name(&user.id, user.id.localpart()).await {
                    tracing::warn!("failed to set profile for new user (non-fatal): {}", e);
                }
            }
            user_id
        }
        LoginInfo::Appservice(Appservice { identifier }) => {
            authenticate_appservice_login(identifier, &aa).await?
        }
        _ => {
            warn!("Unsupported or unknown login type: {:?}", &body.login_info);
            return Err(MatrixError::unknown("Unsupported login type.").into());
        }
    };

    // Generate new device id if the user didn't specify one
    let device_id = body
        .device_id
        .clone()
        .unwrap_or_else(|| utils::random_string(DEVICE_ID_LENGTH).into());

    // Generate a new token for the device
    let access_token = utils::random_string(TOKEN_LENGTH);

    let refresh_token = body
        .refresh_token
        .then(|| utils::random_string(TOKEN_LENGTH));
    let refresh = refresh_token
        .as_deref()
        .map(|token| data::user::device::LoginRefresh {
            token,
            access_token_ttl: config::get().access_token_ttl,
            refresh_token_ttl: config::get().refresh_token_ttl,
            session_ttl: config::get().session_ttl,
        });
    let access_expiry = data::user::device::issue_session(
        &user_id,
        &device_id,
        &access_token,
        body.initial_device_display_name.clone(),
        Some(req.remote_addr().to_string()),
        refresh,
    )
    .await?
    .map(|expiry| Duration::from_millis(expiry.get().saturating_sub(UnixMillis::now().get())));

    tracing::info!("{} logged in", user_id);

    json_ok(LoginResBody {
        user_id,
        access_token,
        device_id,
        well_known: None,
        refresh_token,
        expires_in: access_expiry,
    })
}

async fn authenticate_appservice_login(
    identifier: &UserIdentifier,
    aa: &AuthArgs,
) -> AppResult<OwnedUserId> {
    let user_id = appservice_login_user_id(identifier)?;
    let token = aa.require_access_token()?;
    // Ensure file-backed appservice registrations are loaded before token lookup.
    crate::appservices().await;
    let appservice = crate::appservice::find_from_token(token)
        .await?
        .ok_or_else(|| MatrixError::forbidden("Invalid application service token.", None))?;

    ensure_appservice_can_login_as(&appservice, &user_id)?;
    Ok(user_id)
}

fn appservice_login_user_id(identifier: &UserIdentifier) -> Result<OwnedUserId, MatrixError> {
    let username = if let UserIdentifier::Matrix(user_id) = identifier {
        user_id.user.to_lowercase()
    } else {
        return Err(MatrixError::forbidden("Bad login type.", None));
    };
    UserId::parse_with_server_name(username, &config::get().server_name)
        .map_err(|_| MatrixError::invalid_username("Username is invalid."))
}

fn ensure_appservice_can_login_as(
    appservice: &crate::appservice::RegistrationInfo,
    user_id: &UserId,
) -> Result<(), MatrixError> {
    if appservice.is_user_match(user_id) {
        Ok(())
    } else {
        Err(MatrixError::forbidden(
            "User is not in appservice's namespace",
            None,
        ))
    }
}

#[derive(Serialize)]
struct DelegatedPasswordLoginRequest<'a> {
    username: &'a str,
    password: &'a str,
    device_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    initial_device_display_name: Option<String>,
    refresh_token: bool,
}

#[derive(Deserialize)]
struct DelegatedPasswordLoginResponse {
    access_token: String,
    user_id: String,
    device_id: String,
    #[serde(default)]
    expires_in_ms: Option<u64>,
}

async fn delegated_password_login(
    da: &config::DelegatedAuthConfig,
    user_id: &UserId,
    password: &str,
    device_id: OwnedDeviceId,
    initial_device_display_name: Option<String>,
) -> JsonResult<LoginResBody> {
    let endpoint = da
        .password_login_endpoint
        .as_deref()
        .filter(|endpoint| !endpoint.trim().is_empty())
        .ok_or_else(|| {
            MatrixError::forbidden(
                "Password login is not configured for delegated authentication.",
                None,
            )
        })?;
    let mas_secret = config::get()
        .admin
        .mas_secret
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("admin.mas_secret not configured"))?;

    let request = DelegatedPasswordLoginRequest {
        username: user_id.as_str(),
        password,
        device_id: device_id.as_str(),
        initial_device_display_name,
        // Palpo's Matrix /refresh endpoint only validates locally stored
        // refresh tokens. Do not request delegated refresh tokens until that
        // endpoint can proxy delegated refreshes as well.
        refresh_token: false,
    };

    let client = crate::sending::default_client();
    let response = client
        .post(endpoint)
        .bearer_auth(mas_secret)
        .json(&request)
        .send()
        .await
        .map_err(|e| MatrixError::unknown(format!("Delegated password login failed: {e}")))?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(MatrixError::forbidden("Wrong username or password.", None).into());
        }
        tracing::warn!(
            %status,
            upstream_body = %body,
            "Delegated password login upstream endpoint returned non-success status"
        );
        return Err(MatrixError::unknown("Delegated password login service error.").into());
    }

    let delegated = response
        .json::<DelegatedPasswordLoginResponse>()
        .await
        .map_err(|e| {
            MatrixError::unknown(format!(
                "Delegated password login returned invalid JSON: {e}"
            ))
        })?;
    let delegated_user_id = UserId::parse(delegated.user_id)
        .map_err(|_| MatrixError::unknown("Delegated password login returned invalid user_id"))?;
    if delegated_user_id != user_id {
        return Err(
            MatrixError::unknown("Delegated password login returned a mismatched user_id").into(),
        );
    }
    let delegated_device_id: OwnedDeviceId = delegated.device_id.into();
    if delegated_device_id.as_str() != device_id.as_str() {
        return Err(MatrixError::unknown(
            "Delegated password login returned a mismatched device_id",
        )
        .into());
    }
    verify_delegated_login_token(&delegated.access_token, &delegated_user_id, &device_id).await?;
    data::user::device::clear_local_session(&delegated_user_id, &device_id).await?;

    tracing::info!(
        "{} logged in with delegated password auth",
        delegated_user_id
    );

    json_ok(LoginResBody {
        user_id: delegated_user_id,
        access_token: delegated.access_token,
        device_id,
        well_known: None,
        refresh_token: None,
        expires_in: delegated.expires_in_ms.map(Duration::from_millis),
    })
}

async fn verify_delegated_login_token(
    access_token: &str,
    expected_user_id: &UserId,
    expected_device_id: &DeviceId,
) -> AppResult<()> {
    let introspection = hoops::introspection::introspect_token(access_token).await?;
    if !introspection.active {
        return Err(
            MatrixError::unknown("Delegated password login returned an inactive token").into(),
        );
    }

    let username = introspection.username.as_deref().ok_or_else(|| {
        MatrixError::unknown("Delegated password login token is missing username")
    })?;
    let token_user_id = UserId::parse_with_server_name(username, &config::get().server_name)
        .map_err(|_| MatrixError::unknown("Delegated password login token has invalid username"))?;
    if token_user_id != expected_user_id {
        return Err(MatrixError::unknown(
            "Delegated password login token resolved to a mismatched user_id",
        )
        .into());
    }

    let token_device_id = introspection
        .device_id
        .or_else(|| {
            introspection
                .scope
                .as_deref()
                .and_then(hoops::introspection::device_id_from_scope)
        })
        .ok_or_else(|| {
            MatrixError::unknown("Delegated password login token is missing device_id")
        })?;
    if token_device_id.as_str() != expected_device_id.as_str() {
        return Err(MatrixError::unknown(
            "Delegated password login token resolved to a mismatched device_id",
        )
        .into());
    }

    let mut conn = crate::data::db();
    let mut user = users::table
        .find(expected_user_id)
        .first::<DbUser>(&mut conn)
        .await
        .map_err(|_| MatrixError::unknown("Delegated password login user is not provisioned"))?;
    if user.is_guest {
        crate::data::user::set_guest(expected_user_id, false).await?;
        user.is_guest = false;
    }
    crate::user::ensure_account_usable(&user)?;

    user_devices::table
        .filter(user_devices::user_id.eq(expected_user_id))
        .filter(user_devices::device_id.eq(expected_device_id))
        .first::<DbUserDevice>(&mut conn)
        .await
        .map_err(|_| MatrixError::unknown("Delegated password login device is not provisioned"))?;

    Ok(())
}

/// # `POST /_matrix/client/v1/login/get_token`
///
/// Allows a logged-in user to get a short-lived token which can be used
/// to log in with the m.login.token flow.
///
/// <https://spec.matrix.org/v1.13/client-server-api/#post_matrixclientv1loginget_token>
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn get_access_token(
    _aa: AuthArgs,
    req: &mut Request,
    depot: &mut Depot,
) -> JsonResult<TokenResBody> {
    let conf = crate::config::get();
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();
    let device_id = authed.require_device_id()?;

    if !conf.login_via_existing_session {
        return Err(
            MatrixError::forbidden("login via an existing session is not enabled", None).into(),
        );
    }
    if conf.enabled_delegated_auth().is_some() {
        return Err(MatrixError::forbidden(
            "Login token issuance via password UIAA is disabled while delegated authentication is enabled.",
            None,
        )
        .into());
    }

    // This route SHOULD have UIA
    // TODO: How do we make only UIA sessions that have not been used before valid?
    let mut uiaa_info = UiaaInfo {
        flows: vec![AuthFlow {
            stages: vec![AuthType::Password],
        }],
        completed: Vec::new(),
        params: None,
        session: None,
        auth_error: None,
    };

    let payload = req.payload().await?;
    let body = serde_json::from_slice::<TokenReqBody>(payload);
    if let Ok(Some(auth)) = body.as_ref().map(|b| &b.auth) {
        let (worked, uiaa_info) =
            crate::uiaa::try_auth(sender_id, device_id, auth, &uiaa_info).await?;

        if !worked {
            return Err(AppError::Uiaa(uiaa_info));
        }
    } else if let Ok(json) = serde_json::from_slice::<CanonicalJsonValue>(payload) {
        uiaa_info.session = Some(utils::random_string(SESSION_ID_LENGTH));
        crate::uiaa::create_session(sender_id, device_id, &uiaa_info, json).await?;
        return Err(AppError::Uiaa(uiaa_info));
    } else {
        return Err(MatrixError::not_json("No JSON body was sent when required.").into());
    }

    hoops::check_login_token_rate(sender_id.as_str())?;
    let login_token = utils::random_string(TOKEN_LENGTH);
    let expires_in = crate::user::create_login_token(sender_id, &login_token).await?;

    json_ok(TokenResBody {
        expires_in: Duration::from_millis(expires_in),
        login_token,
    })
}

/// #POST /_matrix/client/r0/logout
/// Log out the current device.
///
/// - Invalidates access token
/// - Deletes device metadata (device id, device display name, last seen ip, last seen ts)
/// - Forgets to-device events
/// - Triggers device list updates
/// - With delegated auth: revokes the OAuth2 token at the auth provider
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn logout(aa: AuthArgs, depot: &mut Depot) -> EmptyResult {
    let Ok(authed) = depot.authed_info() else {
        return empty_ok();
    };

    // Delegated tokens are owned by the OIDC provider; local password/appservice
    // sessions are revoked only from Palpo's local device tables below.
    if authed.is_delegated_auth()
        && let Some(da) = config::get().enabled_delegated_auth()
        && let Ok(token) = aa.require_access_token()
        && let Err(e) = revoke_delegated_token(da, token).await
    {
        tracing::warn!("Failed to revoke delegated auth token: {e}");
    }

    user::remove_device(authed.user_id(), authed.require_device_id()?).await?;
    empty_ok()
}

/// Call the OIDC provider's revocation endpoint to end the OAuth2 session.
async fn revoke_delegated_token(
    da: &config::DelegatedAuthConfig,
    access_token: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let issuer = da
        .issuer
        .as_deref()
        .ok_or("delegated auth issuer not configured")?;
    let mas_secret = config::get()
        .admin
        .mas_secret
        .as_deref()
        .ok_or("admin.mas_secret not configured")?;

    let revocation_url = format!("{}/oauth2/revoke", issuer.trim_end_matches('/'));

    let client = crate::sending::default_client();
    let response = client
        .post(&revocation_url)
        .bearer_auth(mas_secret)
        .form(&[("token", access_token), ("token_type_hint", "access_token")])
        .send()
        .await?;

    if !response.status().is_success() {
        tracing::warn!("Token revocation returned status: {}", response.status());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_login_commits_one_complete_device_session_or_rolls_back() {
        use data::user::device::{
            LoginRefresh, clear_local_session, create_device, get_device, is_device_exists,
            issue_session,
        };
        use data::user::{DbAccessToken, DbRefreshToken, authenticate_token};

        crate::test_database::init();
        let user = UserId::parse("@session-issuance:login.example").unwrap();
        data::user::create_user(&NewDbUser {
            id: user.clone(),
            localpart: user.localpart().into(),
            server_name: user.server_name().to_owned(),
            is_local: true,
            ty: None,
            is_admin: false,
            is_guest: false,
            appservice_id: None,
            created_at: UnixMillis::now(),
        })
        .await
        .unwrap();

        let device = OwnedDeviceId::from("EXISTING");
        let new_device = OwnedDeviceId::from("NEW");
        let refresh = |token| {
            Some(LoginRefresh {
                token,
                access_token_ttl: 120_000,
                refresh_token_ttl: 180_000,
                session_ttl: 60_000,
            })
        };
        let deadline = issue_session(
            &user,
            &device,
            "session-original",
            Some("original name".into()),
            Some("192.0.2.1".into()),
            refresh("session-refresh"),
        )
        .await
        .unwrap()
        .unwrap();
        let read_access = async || {
            user_access_tokens::table
                .filter(user_access_tokens::user_id.eq(&user))
                .filter(user_access_tokens::device_id.eq(&device))
                .first::<DbAccessToken>(&mut data::db())
                .await
                .unwrap()
        };
        let read_refresh = async || {
            user_refresh_tokens::table
                .filter(user_refresh_tokens::user_id.eq(&user))
                .load::<DbRefreshToken>(&mut data::db())
                .await
                .unwrap()
        };
        let original = read_access().await;
        let rows = read_refresh().await;
        assert_eq!(rows.len(), 1);
        assert_eq!(original.refresh_token_id, Some(rows[0].id));
        assert_eq!(original.expires_at, Some(deadline));
        assert_eq!(rows[0].expires_at, deadline.get() as i64);
        assert_eq!(rows[0].ultimate_session_expires_at, deadline.get() as i64);

        // Force a unique violation in the last write, after device and refresh changes.
        issue_session(
            &user,
            &OwnedDeviceId::from("OTHER"),
            "session-taken",
            None,
            None,
            None,
        )
        .await
        .unwrap();
        for target in [&device, &new_device] {
            assert!(
                issue_session(
                    &user,
                    target,
                    "session-taken",
                    None,
                    None,
                    refresh("session-aborted"),
                )
                .await
                .is_err()
            );
        }
        assert!(
            create_device(&user, &new_device, "session-taken", None, None)
                .await
                .is_err()
        );
        assert!(!is_device_exists(&user, &new_device).await.unwrap());
        let remaining = read_refresh().await;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, rows[0].id);
        assert_eq!(remaining[0].token, rows[0].token);
        let unchanged = read_access().await;
        assert_eq!(unchanged.token, original.token);
        assert_eq!(unchanged.refresh_token_id, original.refresh_token_id);
        assert_eq!(unchanged.expires_at, original.expires_at);

        let cache_ttl = Duration::from_secs(30);
        assert!(
            authenticate_token("session-original", cache_ttl)
                .await
                .unwrap()
                .is_some()
        );
        let plain = issue_session(
            &user,
            &device,
            "session-plain",
            Some("replacement".into()),
            Some("192.0.2.2".into()),
            None,
        )
        .await
        .unwrap();
        assert!(plain.is_none());
        assert!(
            authenticate_token("session-original", cache_ttl)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            authenticate_token("session-plain", cache_ttl)
                .await
                .unwrap()
                .is_some()
        );
        let metadata = get_device(&user, &device).await.unwrap();
        assert_eq!(metadata.display_name.as_deref(), Some("original name"));
        assert_eq!(metadata.last_seen_ip.as_deref(), Some("192.0.2.1"));
        let current = read_access().await;
        assert_eq!(current.refresh_token_id, None);
        assert_eq!(current.expires_at, None);
        assert!(read_refresh().await.is_empty());

        issue_session(
            &user,
            &device,
            "session-local",
            None,
            None,
            refresh("local-refresh"),
        )
        .await
        .unwrap();
        clear_local_session(&user, &device).await.unwrap();
        assert!(read_refresh().await.is_empty());
        assert!(
            authenticate_token("session-local", cache_ttl)
                .await
                .unwrap()
                .is_none()
        );
        assert!(is_device_exists(&user, &device).await.unwrap());
    }

    fn test_appservice_info() -> crate::appservice::RegistrationInfo {
        use crate::core::appservice::{Namespace, Namespaces, Registration};

        Registration {
            id: "test".to_owned(),
            url: None,
            as_token: "as-token".to_owned(),
            hs_token: "hs-token".to_owned(),
            sender_localpart: "bridgebot".to_owned(),
            namespaces: Namespaces {
                users: vec![Namespace::new(
                    true,
                    r"^@bridge_.+:example\.com$".to_owned(),
                )],
                aliases: Vec::new(),
                rooms: Vec::new(),
                preview_urls: Vec::new(),
            },
            rate_limited: None,
            protocols: None,
            receive_ephemeral: false,
            device_management: false,
        }
        .try_into()
        .unwrap()
    }

    fn test_oidc_config() -> config::OidcConfig {
        let mut oidc = config::OidcConfig {
            enable: true,
            ..config::OidcConfig::default()
        };
        for (key, display_name) in [
            ("github", Some("Sign in with GitHub".to_owned())),
            ("google", None),
        ] {
            oidc.providers.insert(
                key.to_owned(),
                config::OidcProviderConfig {
                    issuer: format!("https://example.com/{key}"),
                    client_id: "client-id".to_owned(),
                    client_secret: "client-secret".to_owned(),
                    redirect_uri: "https://example.com/_matrix/client/oidc/callback".to_owned(),
                    scopes: vec!["openid".to_owned()],
                    additional_params: Default::default(),
                    skip_tls_verify: false,
                    display_name,
                    attribute_mapping: Default::default(),
                },
            );
        }
        oidc
    }

    #[test]
    fn delegated_auth_advertises_delegated_login_flows_without_password_exchange() {
        let flows = supported_login_flows(true, true, false, Vec::new(), false);
        let flow_types = flows.iter().map(LoginType::login_type).collect::<Vec<_>>();

        assert_eq!(
            flow_types,
            vec![
                "m.login.application_service",
                "m.login.sso",
                "m.login.token"
            ]
        );
        assert_eq!(
            serde_json::to_value(&flows[1]).unwrap()["oauth_aware_preferred"],
            true
        );
    }

    #[test]
    fn delegated_auth_without_sso_callback_does_not_advertise_sso() {
        let flows = supported_login_flows(true, false, false, Vec::new(), false);
        let flow_types = flows.iter().map(LoginType::login_type).collect::<Vec<_>>();
        assert_eq!(
            flow_types,
            vec!["m.login.application_service", "m.login.token"]
        );
    }

    #[test]
    fn delegated_auth_advertises_password_when_exchange_is_configured() {
        let flows = supported_login_flows(true, true, true, Vec::new(), false);
        let flow_types = flows.iter().map(LoginType::login_type).collect::<Vec<_>>();

        assert_eq!(
            flow_types,
            vec![
                "m.login.password",
                "m.login.application_service",
                "m.login.sso",
                "m.login.token"
            ]
        );
    }

    #[test]
    fn legacy_auth_keeps_existing_login_flows() {
        let flows = supported_login_flows(false, false, false, Vec::new(), false);
        let flow_types = flows.iter().map(LoginType::login_type).collect::<Vec<_>>();

        assert_eq!(
            flow_types,
            vec![
                "m.login.password",
                "m.login.application_service",
                "m.login.token"
            ]
        );
    }

    #[test]
    fn oidc_login_advertises_sso_with_identity_providers() {
        let flows = supported_login_flows(
            false,
            false,
            false,
            oidc_identity_providers(&test_oidc_config()),
            true,
        );
        let flow_types = flows.iter().map(LoginType::login_type).collect::<Vec<_>>();

        assert_eq!(
            flow_types,
            vec![
                "m.login.password",
                "m.login.application_service",
                "m.login.sso",
                "m.login.token"
            ]
        );

        let Some(LoginType::Sso(sso)) = flows
            .into_iter()
            .find(|flow| flow.login_type() == "m.login.sso")
        else {
            panic!("SSO flow missing");
        };
        assert_eq!(sso.identity_providers.len(), 2);
        assert_eq!(sso.identity_providers[0].id, "github");
        assert_eq!(sso.identity_providers[0].name, "Sign in with GitHub");
        assert_eq!(sso.identity_providers[1].id, "google");
        assert_eq!(sso.identity_providers[1].name, "google");
    }

    #[test]
    fn delegated_auth_does_not_advertise_local_oidc_identity_providers() {
        let flows = supported_login_flows(
            true,
            true,
            false,
            oidc_identity_providers(&test_oidc_config()),
            false,
        );
        let flow_types = flows.iter().map(LoginType::login_type).collect::<Vec<_>>();

        assert_eq!(
            flow_types,
            vec![
                "m.login.application_service",
                "m.login.sso",
                "m.login.token"
            ]
        );

        let Some(LoginType::Sso(sso)) = flows
            .into_iter()
            .find(|flow| flow.login_type() == "m.login.sso")
        else {
            panic!("SSO flow missing");
        };
        assert!(sso.identity_providers.is_empty());
    }

    #[test]
    fn oidc_without_providers_does_not_advertise_sso() {
        let oidc = config::OidcConfig {
            enable: true,
            ..Default::default()
        };
        assert!(oidc_identity_providers(&oidc).is_empty());

        let flows =
            supported_login_flows(false, false, false, oidc_identity_providers(&oidc), false);
        let flow_types = flows.iter().map(LoginType::login_type).collect::<Vec<_>>();

        assert_eq!(
            flow_types,
            vec![
                "m.login.password",
                "m.login.application_service",
                "m.login.token"
            ]
        );
    }

    #[test]
    fn token_login_is_advertised_without_oidc() {
        let flows = supported_login_flows(false, false, false, Vec::new(), false);

        let Some(LoginType::Token(token)) = flows
            .into_iter()
            .find(|flow| flow.login_type() == "m.login.token")
        else {
            panic!("token flow missing");
        };
        assert!(!token.get_login_token);
    }

    #[test]
    fn token_login_reports_get_login_token_from_config() {
        let flows = supported_login_flows(false, false, false, Vec::new(), true);

        let Some(LoginType::Token(token)) = flows
            .into_iter()
            .find(|flow| flow.login_type() == "m.login.token")
        else {
            panic!("token flow missing");
        };
        assert!(token.get_login_token);
    }

    #[test]
    fn delegated_auth_does_not_advertise_get_login_token() {
        assert!(!get_login_token_enabled(true, true));
        assert!(!get_login_token_enabled(false, false));
        assert!(get_login_token_enabled(true, false));
    }

    #[test]
    fn sso_login_type_serialization_stays_backward_compatible() {
        let plain = serde_json::to_value(LoginType::Sso(SsoLoginType::new())).unwrap();
        assert_eq!(plain, serde_json::json!({"type": "m.login.sso"}));

        let with_providers = serde_json::to_value(LoginType::Sso(SsoLoginType {
            identity_providers: vec![IdentityProvider::new(
                "github".to_owned(),
                "GitHub".to_owned(),
            )],
            oauth_aware_preferred: false,
        }))
        .unwrap();
        assert_eq!(
            with_providers,
            serde_json::json!({
                "type": "m.login.sso",
                "identity_providers": [
                    {"id": "github", "name": "GitHub"}
                ]
            })
        );
    }

    #[test]
    fn oidc_sso_redirect_url_targets_the_custom_oidc_flow() {
        assert_eq!(
            build_oidc_sso_redirect_url("github&work", "element://login?state=abc"),
            "/_matrix/client/oidc/auth?provider=github%26work&redirectUrl=element%3A%2F%2Flogin%3Fstate%3Dabc"
        );
    }

    #[test]
    fn default_oidc_provider_picks_the_first_configured_provider() {
        let provider = default_oidc_provider(&test_oidc_config()).unwrap();
        assert_eq!(provider, "github");
    }

    #[test]
    fn default_oidc_provider_honors_the_configured_default() {
        let oidc = config::OidcConfig {
            default_provider: Some("google".to_owned()),
            ..test_oidc_config()
        };
        assert_eq!(default_oidc_provider(&oidc).unwrap(), "google");
    }

    #[test]
    fn delegated_authorization_url_uses_discovered_endpoint() {
        let url = build_delegated_authorization_url(
            "https://idm.example.com/ui/oauth2?prompt=login",
            "matrix-client",
            "https://matrix.example/_matrix/client/v3/login/sso/callback",
            "server-state",
            "pkce-challenge",
            SsoAction::Login,
        )
        .unwrap();
        let url = url::Url::parse(&url).unwrap();
        let params = url
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();

        assert_eq!(url.path(), "/ui/oauth2");
        assert_eq!(params.get("prompt").unwrap(), "login");
        assert_eq!(params.get("client_id").unwrap(), "matrix-client");
        assert_eq!(
            params.get("redirect_uri").unwrap(),
            "https://matrix.example/_matrix/client/v3/login/sso/callback"
        );
        assert_eq!(params.get("state").unwrap(), "server-state");
        assert_eq!(params.get("code_challenge").unwrap(), "pkce-challenge");
        assert_eq!(params.get("code_challenge_method").unwrap(), "S256");
    }

    #[test]
    fn delegated_sso_registration_requests_account_creation() {
        let url = build_delegated_authorization_url(
            "https://idm.example.com/authorize",
            "matrix-client",
            "https://matrix.example/_matrix/client/v3/login/sso/callback",
            "server-state",
            "pkce-challenge",
            SsoAction::Register,
        )
        .unwrap();
        let url = url::Url::parse(&url).unwrap();
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "prompt" && value == "create")
        );
    }

    #[test]
    fn delegated_sso_redirect_allowlist_accepts_ephemeral_loopback_ports() {
        let allowed = vec![
            "http://127.0.0.1".to_owned(),
            "http://[::1]".to_owned(),
            "https://client.example".to_owned(),
        ];
        assert!(sso_redirect_allowed(
            &url::Url::parse("http://127.0.0.1:3568/").unwrap(),
            &allowed
        ));
        assert!(sso_redirect_allowed(
            &url::Url::parse("http://[::1]:3568/").unwrap(),
            &allowed
        ));
        assert!(sso_redirect_allowed(
            &url::Url::parse("https://client.example/callback?state=123").unwrap(),
            &allowed
        ));
        assert!(!sso_redirect_allowed(
            &url::Url::parse("http://127.0.0.2:3568/").unwrap(),
            &allowed
        ));
        assert!(!sso_redirect_allowed(
            &url::Url::parse("https://evil.example/callback").unwrap(),
            &allowed
        ));
    }

    #[test]
    fn default_oidc_provider_errors_without_providers() {
        let oidc = config::OidcConfig::default();
        assert!(default_oidc_provider(&oidc).is_err());
    }

    #[test]
    fn appservice_login_allows_namespaced_users() {
        let appservice = test_appservice_info();
        let user_id = UserId::parse("@bridge_alice:example.com").unwrap();

        assert!(ensure_appservice_can_login_as(&appservice, &user_id).is_ok());
    }

    #[test]
    fn appservice_login_allows_sender_localpart() {
        let appservice = test_appservice_info();
        let user_id = UserId::parse("@bridgebot:example.com").unwrap();

        assert!(ensure_appservice_can_login_as(&appservice, &user_id).is_ok());
    }

    #[test]
    fn appservice_login_rejects_users_outside_namespace() {
        let appservice = test_appservice_info();
        let user_id = UserId::parse("@alice:example.com").unwrap();

        assert!(ensure_appservice_can_login_as(&appservice, &user_id).is_err());
    }
}

/// #POST /_matrix/client/r0/logout/all
/// Log out all devices of this user.
///
/// - Invalidates all access tokens
/// - Deletes all device metadata (device id, device display name, last seen ip, last seen ts)
/// - Forgets all to-device events
/// - Triggers device list updates
///
/// Note: This is equivalent to calling [`GET /_matrix/client/r0/logout`](fn.logout_route.html)
/// from each device of this user.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn logout_all(_aa: AuthArgs, depot: &mut Depot) -> EmptyResult {
    let Ok(authed) = depot.authed_info() else {
        return empty_ok();
    };

    crate::user::remove_all_devices(authed.user_id()).await?;

    empty_ok()
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn refresh_access_token(
    body: JsonBody<RefreshTokenReqBody>,
    req: &mut Request,
) -> JsonResult<RefreshTokenResBody> {
    let now = UnixMillis::now().get();
    let access_token = utils::random_string(TOKEN_LENGTH);
    let refresh_token = utils::random_string(TOKEN_LENGTH);
    let (user_id, expires_at) =
        match rotate_refresh_token(&body.refresh_token, &access_token, &refresh_token, now).await {
            Ok(result) => result,
            Err(error) => {
                hoops::check_invalid_refresh_rate(req)?;
                return Err(error);
            }
        };
    data::user::invalidate_user(&user_id);
    json_ok(RefreshTokenResBody {
        access_token,
        refresh_token: Some(refresh_token),
        expires_in_ms: Some(Duration::from_millis(
            expires_at.saturating_sub(UnixMillis::now().get()),
        )),
    })
}

// Lock user, device, then credential, matching device revocation order.
// Competing refreshes consume the old token once; no access token is required.
pub(crate) async fn rotate_refresh_token(
    old: &str,
    access: &str,
    refresh: &str,
    now: u64,
) -> AppResult<(OwnedUserId, u64)> {
    use horme::OptionalExtension as _;
    let old_candidates = data::user::secret_token_lookup_candidates(old);
    let hashed_access = data::user::hash_secret_token(access);
    let hashed_refresh = data::user::hash_secret_token(refresh);
    data::connect()
        .transaction::<_, AppError, _>(async |conn| {
            // Discover the owner without locking a credential ahead of its device.
            let candidate = user_refresh_tokens::table
                .filter(user_refresh_tokens::token.eq_any(&old_candidates))
                .first::<data::user::DbRefreshToken>(conn)
                .await
                .optional()?
                .ok_or_else(|| MatrixError::unknown_token("Invalid refresh token", false))?;
            let user = users::table
                .find(&candidate.user_id)
                .for_update()
                .first::<DbUser>(conn)
                .await
                .optional()?
                .ok_or_else(|| MatrixError::unknown_token("Session has been revoked", false))?;
            user::ensure_account_usable(&user)?;
            user_devices::table
                .filter(user_devices::user_id.eq(&candidate.user_id))
                .filter(user_devices::device_id.eq(&candidate.device_id))
                .for_update()
                .first::<DbUserDevice>(conn)
                .await
                .optional()?
                .ok_or_else(|| MatrixError::unknown_token("Session has been revoked", false))?;
            // A competing rotation/revocation may have changed the token while
            // we waited for the device. Re-read and validate under the locks.
            let row = user_refresh_tokens::table
                .find(candidate.id)
                .filter(user_refresh_tokens::token.eq_any(&old_candidates))
                .filter(user_refresh_tokens::user_id.eq(&candidate.user_id))
                .filter(user_refresh_tokens::device_id.eq(&candidate.device_id))
                .for_update()
                .first::<data::user::DbRefreshToken>(conn)
                .await
                .optional()?
                .ok_or_else(|| MatrixError::unknown_token("Invalid refresh token", false))?;
            let now = now.max(UnixMillis::now().get());
            if row.expires_at <= now as i64 || row.ultimate_session_expires_at <= now as i64 {
                return Err(MatrixError::unknown_token("Refresh session expired", false).into());
            }
            // Only a validated session can spend this device's refresh budget.
            // Token rotation preserves the key, while other devices/IP peers
            // and password login have independent allowances.
            hoops::check_refresh_rate(row.user_id.as_str(), row.device_id.as_str())?;
            let expires = now
                .saturating_add(config::get().access_token_ttl)
                .min(row.ultimate_session_expires_at as u64);
            let refresh_expires = now
                .saturating_add(config::get().refresh_token_ttl)
                .min(row.ultimate_session_expires_at as u64);
            // Invalidate before commit as well, preventing stale cache repopulation.
            data::user::invalidate_user(&row.user_id);
            diesel::update(user_refresh_tokens::table.find(row.id))
                .set((
                    user_refresh_tokens::token.eq(&hashed_refresh),
                    user_refresh_tokens::expires_at.eq(refresh_expires as i64),
                ))
                .execute(conn)
                .await?;
            let changed = diesel::update(
                user_access_tokens::table
                    .filter(user_access_tokens::user_id.eq(&row.user_id))
                    .filter(user_access_tokens::device_id.eq(&row.device_id)),
            )
            .set((
                user_access_tokens::token.eq(&hashed_access),
                user_access_tokens::refresh_token_id.eq(Some(row.id)),
                user_access_tokens::expires_at.eq(Some(UnixMillis(expires))),
            ))
            .execute(conn)
            .await?;
            if changed != 1 {
                return Err(MatrixError::unknown_token("Session has been revoked", false).into());
            }
            Ok((row.user_id, expires))
        })
        .await
}

/// Extract redirectUrl from query string (Element sends camelCase `redirectUrl`).
fn get_redirect_url(req: &Request) -> Result<String, MatrixError> {
    req.query::<String>("redirectUrl")
        .or_else(|| req.query::<String>("redirect_url"))
        .ok_or_else(|| MatrixError::bad_json("Missing redirectUrl parameter"))
}

/// Build the authorization URL for the delegated auth issuer from its OIDC
/// discovery metadata.
const DELEGATED_SSO_SESSION_TTL: Duration = Duration::from_secs(600);
const DELEGATED_SSO_MAX_SESSIONS: usize = 10_000;
const SSO_LOGIN_TOKEN_TTL_MS: u64 = 5_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SsoAction {
    Login,
    Register,
}

fn sso_action(req: &Request) -> Result<SsoAction, MatrixError> {
    match req.query::<String>("action").as_deref() {
        None | Some("login") => Ok(SsoAction::Login),
        Some("register") => Ok(SsoAction::Register),
        Some(_) => Err(MatrixError::invalid_param("Invalid SSO action")),
    }
}

const DELEGATED_SSO_SESSION_TYPE: &str = "delegated_sso";
const DELEGATED_SSO_SESSION_USER_ID: &str = "@_delegated_sso";
const DELEGATED_SSO_LOCK_KEY: i64 = 0x5041_4c50_4f53_534f;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DelegatedSsoSessionPayload {
    pub(crate) client_redirect_url: String,
    pub(crate) code_verifier: String,
}

struct InMemoryDelegatedSsoSession {
    payload: DelegatedSsoSessionPayload,
    expires_at_ms: i64,
}

// Fallback used only when `DIESEL_POOL` is uninitialized in pure unit tests.
static DELEGATED_SSO_SESSIONS: LazyLock<Mutex<HashMap<String, InMemoryDelegatedSsoSession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) async fn store_delegated_sso_session(
    state: &str,
    client_redirect_url: &str,
    code_verifier: &str,
    now_ms: i64,
    ttl: Duration,
) -> AppResult<()> {
    let expires_at = now_ms.saturating_add(ttl.as_millis() as i64);
    let payload = DelegatedSsoSessionPayload {
        client_redirect_url: client_redirect_url.to_owned(),
        code_verifier: code_verifier.to_owned(),
    };

    if crate::data::DIESEL_POOL.get().is_none() {
        let mut sessions = DELEGATED_SSO_SESSIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.retain(|_, session| session.expires_at_ms > now_ms);
        if sessions.len() >= DELEGATED_SSO_MAX_SESSIONS {
            return Err(MatrixError::unknown("Too many pending SSO logins").into());
        }
        sessions.insert(
            state.to_owned(),
            InMemoryDelegatedSsoSession {
                payload,
                expires_at_ms: expires_at,
            },
        );
        return Ok(());
    }

    let value = serde_json::to_value(&payload)
        .map_err(|_| MatrixError::unknown("Failed to serialize SSO session"))?;
    data::connect()
        .transaction::<_, AppError, _>(async |conn| {
            diesel::sql_query("SELECT pg_advisory_xact_lock($1)")
                .bind::<diesel::sql_types::BigInt, _>(DELEGATED_SSO_LOCK_KEY)
                .execute(conn)
                .await?;
            diesel::delete(
                user_sessions::table
                    .filter(user_sessions::session_type.eq(DELEGATED_SSO_SESSION_TYPE))
                    .filter(user_sessions::expires_at.le(now_ms)),
            )
            .execute(conn)
            .await?;
            let active_count: i64 = user_sessions::table
                .filter(user_sessions::session_type.eq(DELEGATED_SSO_SESSION_TYPE))
                .count()
                .get_result(conn)
                .await?;
            if active_count >= DELEGATED_SSO_MAX_SESSIONS as i64 {
                return Err(MatrixError::unknown("Too many pending SSO logins").into());
            }
            diesel::insert_into(user_sessions::table)
                .values((
                    user_sessions::user_id.eq(DELEGATED_SSO_SESSION_USER_ID),
                    user_sessions::session_id.eq(state),
                    user_sessions::session_type.eq(DELEGATED_SSO_SESSION_TYPE),
                    user_sessions::value.eq(value),
                    user_sessions::expires_at.eq(expires_at),
                    user_sessions::created_at.eq(now_ms),
                ))
                .execute(conn)
                .await?;
            Ok(())
        })
        .await
}

pub(crate) async fn take_delegated_sso_session(
    state: &str,
    now_ms: i64,
) -> AppResult<DelegatedSsoSessionPayload> {
    if crate::data::DIESEL_POOL.get().is_none() {
        let mut sessions = DELEGATED_SSO_SESSIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = sessions
            .remove(state)
            .ok_or_else(|| MatrixError::forbidden("Unknown or used SSO state", None))?;
        if entry.expires_at_ms <= now_ms {
            return Err(MatrixError::forbidden("SSO session expired", None).into());
        }
        return Ok(entry.payload);
    }

    use horme::OptionalExtension as _;
    let value = diesel::delete(
        user_sessions::table
            .filter(user_sessions::session_type.eq(DELEGATED_SSO_SESSION_TYPE))
            .filter(user_sessions::session_id.eq(state))
            .filter(user_sessions::expires_at.gt(now_ms)),
    )
    .returning(user_sessions::value)
    .get_result::<serde_json::Value>(&mut data::db())
    .await
    .optional()?;

    let Some(value) = value else {
        let expired_removed = diesel::delete(
            user_sessions::table
                .filter(user_sessions::session_type.eq(DELEGATED_SSO_SESSION_TYPE))
                .filter(user_sessions::session_id.eq(state))
                .filter(user_sessions::expires_at.le(now_ms)),
        )
        .execute(&mut data::db())
        .await?;
        if expired_removed > 0 {
            return Err(MatrixError::forbidden("SSO session expired", None).into());
        }
        return Err(MatrixError::forbidden("Unknown or used SSO state", None).into());
    };

    serde_json::from_value(value)
        .map_err(|_| MatrixError::unknown("Corrupt delegated SSO session").into())
}

async fn build_sso_redirect_url(
    redirect_url: &str,
    action: SsoAction,
) -> AppResult<(String, String)> {
    let conf = config::get();
    let da = conf
        .enabled_delegated_auth()
        .ok_or_else(|| MatrixError::not_found("SSO is not enabled on this server"))?;
    let issuer = da
        .issuer
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Delegated auth issuer not configured"))?;
    let client_id = da
        .client_id
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Delegated auth client_id not configured"))?;
    let callback_url = da
        .sso_callback_url
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Delegated auth sso_callback_url not configured"))?;
    let client_redirect = url::Url::parse(redirect_url)
        .map_err(|e| MatrixError::invalid_param(format!("Invalid redirectUrl: {e}")))?;
    if !sso_redirect_allowed(&client_redirect, &da.sso_allowed_redirect_origins) {
        return Err(MatrixError::forbidden("SSO redirectUrl is not allowed", None).into());
    }
    url::Url::parse(callback_url)
        .map_err(|e| MatrixError::unknown(format!("Invalid sso_callback_url: {e}")))?;
    let provider_info = super::oidc::discover_oidc_metadata(issuer).await?;

    let state = utils::random_string(TOKEN_LENGTH);
    let code_verifier = utils::random_string(64);
    let code_challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(code_verifier.as_bytes()));
    let authorization_url = build_delegated_authorization_url(
        &provider_info.authorization_endpoint,
        client_id,
        callback_url,
        &state,
        &code_challenge,
        action,
    )?;

    store_delegated_sso_session(
        &state,
        redirect_url,
        &code_verifier,
        UnixMillis::now().get() as i64,
        DELEGATED_SSO_SESSION_TTL,
    )
    .await?;
    Ok((authorization_url, state))
}

fn sso_redirect_allowed(client_url: &url::Url, allowed_origins: &[String]) -> bool {
    config::sso_redirect_allowed(client_url, allowed_origins)
}

fn build_delegated_authorization_url(
    authorization_endpoint: &str,
    client_id: &str,
    callback_url: &str,
    state: &str,
    code_challenge: &str,
    action: SsoAction,
) -> Result<String, MatrixError> {
    let mut authorize_url = url::Url::parse(authorization_endpoint)
        .map_err(|e| MatrixError::unknown(format!("Invalid authorization endpoint: {e}")))?;
    authorize_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", callback_url)
        .append_pair("scope", "openid")
        .append_pair("state", state)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256");

    if action == SsoAction::Register {
        authorize_url
            .query_pairs_mut()
            .append_pair("prompt", "create");
    }

    Ok(authorize_url.into())
}

#[derive(Deserialize)]
struct DelegatedSsoTokenResponse {
    access_token: String,
}

/// Complete legacy Matrix SSO via Palpo, then return a short-lived login token
/// to the Matrix client. The client's redirectUrl is never sent to Pasion.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn delegated_sso_callback(req: &mut Request, res: &mut Response) -> AppResult<()> {
    let state = req
        .query::<String>("state")
        .ok_or_else(|| MatrixError::invalid_param("Missing SSO state"))?;
    if req
        .cookie("delegated_sso_state")
        .map(|cookie| cookie.value())
        != Some(state.as_str())
    {
        return Err(MatrixError::forbidden("SSO session cookie mismatch", None).into());
    }
    res.add_cookie(
        cookie::Cookie::build(("delegated_sso_state", ""))
            .path("/")
            .http_only(true)
            .max_age(CookieDuration::ZERO)
            .build(),
    );
    let session = take_delegated_sso_session(&state, UnixMillis::now().get() as i64).await?;
    if let Some(error) = req.query::<String>("error") {
        return Err(
            MatrixError::forbidden(format!("SSO authorization failed: {error}"), None).into(),
        );
    }
    let code = req
        .query::<String>("code")
        .ok_or_else(|| MatrixError::invalid_param("Missing SSO authorization code"))?;

    let da = config::get()
        .enabled_delegated_auth()
        .ok_or_else(|| MatrixError::not_found("SSO is not enabled on this server"))?;
    let issuer = da
        .issuer
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Delegated auth issuer not configured"))?;
    let client_id = da
        .client_id
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Delegated auth client_id not configured"))?;
    let callback_url = da
        .sso_callback_url
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Delegated auth sso_callback_url not configured"))?;
    let provider_info = super::oidc::discover_oidc_metadata(issuer).await?;
    let token_response = crate::sending::default_client()
        .post(&provider_info.token_endpoint)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("client_id", client_id),
            ("redirect_uri", callback_url),
            ("code_verifier", session.code_verifier.as_str()),
        ])
        .send()
        .await
        .map_err(|e| MatrixError::unknown(format!("SSO token exchange failed: {e}")))?;
    if !token_response.status().is_success() {
        return Err(MatrixError::forbidden("SSO token exchange rejected", None).into());
    }
    let token: DelegatedSsoTokenResponse = token_response
        .json()
        .await
        .map_err(|e| MatrixError::unknown(format!("Invalid SSO token response: {e}")))?;
    let identity = hoops::introspection::introspect_token(&token.access_token).await?;
    if !identity.active {
        return Err(MatrixError::forbidden("SSO token is inactive", None).into());
    }
    let username = identity
        .username
        .as_deref()
        .ok_or_else(|| MatrixError::forbidden("SSO token has no Matrix user", None))?;
    let user_id = UserId::parse_with_server_name(username, &config::get().server_name)
        .map_err(|_| MatrixError::forbidden("SSO token has invalid Matrix user", None))?;
    let matrix_user = data::user::get_user(&user_id).await?;
    user::ensure_account_usable(&matrix_user)?;

    let login_token = utils::random_string(TOKEN_LENGTH);
    user::create_login_token_with_ttl(&user_id, &login_token, SSO_LOGIN_TOKEN_TTL_MS).await?;
    let client_callback =
        super::oidc::append_login_token(&session.client_redirect_url, &login_token)?;
    res.render(Redirect::found(client_callback));
    Ok(())
}

/// Map the custom OIDC provider configs to MSC2858 identity providers.
///
/// The provider map key becomes the IdP id and `display_name` (falling back to
/// the key, like Synapse's `idp_name`) becomes the IdP name. `OidcConfig`
/// carries no icon or brand data, so those fields stay unset.
fn oidc_identity_providers(oidc: &config::OidcConfig) -> Vec<IdentityProvider> {
    oidc.providers
        .iter()
        .map(|(key, provider)| IdentityProvider {
            id: key.clone(),
            name: provider.display_name.clone().unwrap_or_else(|| key.clone()),
            icon: None,
            brand: None,
        })
        .collect()
}

/// Build the redirect target for the custom OIDC login flow.
///
/// A relative URL is enough because `/oidc/auth` is served by the same host
/// this endpoint was reached on.
fn build_oidc_sso_redirect_url(provider: &str, redirect_url: &str) -> String {
    let params = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("provider", provider)
        .append_pair("redirectUrl", redirect_url)
        .finish();
    format!("/_matrix/client/oidc/auth?{params}")
}

/// Resolve the provider for `/login/sso/redirect` without an `idpId`.
///
/// With multiple providers this honors `default_provider`, then falls back to
/// the first configured one (alphabetical map order). Clients should use the
/// `/login/sso/redirect/{idpId}` variant to select a specific provider.
fn default_oidc_provider(oidc: &config::OidcConfig) -> Result<String, MatrixError> {
    if let Some(provider) = &oidc.default_provider {
        if oidc.providers.contains_key(provider) {
            return Ok(provider.clone());
        }
        return Err(MatrixError::not_found(format!(
            "Unknown default OIDC provider: {provider}"
        )));
    }

    oidc.providers
        .keys()
        .next()
        .cloned()
        .ok_or_else(|| MatrixError::not_found("SSO is not enabled on this server"))
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn redirect(_aa: AuthArgs, req: &mut Request, res: &mut Response) -> AppResult<()> {
    let conf = config::get();
    let redirect_url = get_redirect_url(req)?;
    if conf.enabled_delegated_auth().is_some_and(|da| {
        da.sso_callback_url.is_some() && !da.sso_allowed_redirect_origins.is_empty()
    }) {
        let (auth_url, state) = build_sso_redirect_url(&redirect_url, sso_action(req)?).await?;
        let secure = conf
            .enabled_delegated_auth()
            .and_then(|da| da.sso_callback_url.as_deref())
            .is_some_and(|url| url.starts_with("https://"));
        res.add_cookie(
            cookie::Cookie::build(("delegated_sso_state", state))
                .path("/")
                .http_only(true)
                .secure(secure)
                .same_site(cookie::SameSite::Lax)
                .max_age(CookieDuration::seconds(
                    DELEGATED_SSO_SESSION_TTL.as_secs() as i64
                ))
                .build(),
        );
        res.render(salvo::prelude::Redirect::found(auth_url));
        return Ok(());
    }

    let Some(oidc) = conf.enabled_oidc() else {
        return Err(MatrixError::not_found("SSO is not enabled on this server").into());
    };
    let provider = default_oidc_provider(oidc)?;
    res.render(salvo::prelude::Redirect::found(
        build_oidc_sso_redirect_url(&provider, &redirect_url),
    ));
    Ok(())
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn provider_url(
    _aa: AuthArgs,
    idp_id: PathParam<String>,
    req: &mut Request,
    res: &mut Response,
) -> AppResult<()> {
    let conf = config::get();
    let redirect_url = get_redirect_url(req)?;
    let idp_id = idp_id.into_inner();
    if conf.enabled_delegated_auth().is_some() {
        return Err(MatrixError::not_found(format!("Unknown identity provider: {idp_id}")).into());
    }
    let Some(oidc) = conf.enabled_oidc() else {
        return Err(MatrixError::not_found(format!("Unknown identity provider: {idp_id}")).into());
    };
    if !oidc.providers.contains_key(&idp_id) {
        return Err(MatrixError::not_found(format!("Unknown identity provider: {idp_id}")).into());
    }
    res.render(salvo::prelude::Redirect::found(
        build_oidc_sso_redirect_url(&idp_id, &redirect_url),
    ));
    Ok(())
}

#[cfg(test)]
mod auth_ratelimit_security_review_tests;
