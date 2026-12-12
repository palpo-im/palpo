use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use salvo::prelude::*;

use crate::core::MatrixError;
use crate::core::client::discovery::rendezvous::DiscoverRendezvousResBody;
use crate::{JsonResult, TlsNameMap, config, hoops, json_ok};

const AUTH_METADATA_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const AUTH_METADATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const AUTH_METADATA_MAX_REDIRECTS: usize = 2;
const AUTH_METADATA_MAX_BYTES: usize = 256 * 1024;

fn auth_metadata_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let tls_name_override = Arc::new(RwLock::new(TlsNameMap::new()));
        reqwest::Client::builder()
            .no_proxy()
            .user_agent("Palpo")
            .connect_timeout(AUTH_METADATA_CONNECT_TIMEOUT)
            .timeout(AUTH_METADATA_REQUEST_TIMEOUT)
            .redirect(crate::utils::url_guard::safe_redirect_policy(
                AUTH_METADATA_MAX_REDIRECTS,
            ))
            .danger_accept_invalid_certs(config::get().allow_invalid_tls_certificates)
            .dns_resolver(Arc::new(
                crate::sending::resolver::Resolver::new_with_cidr_denylist(tls_name_override),
            ))
            .build()
            .expect("Failed to create OIDC metadata HTTP client")
    })
}

pub(super) fn router() -> Router {
    let authed = Router::new()
        .hoop(hoops::auth_by_access_token)
        .hoop(hoops::limit_rate)
        .push(super::profile_query::router())
        .push(super::delayed_event::authed_router());
    #[cfg(feature = "unstable-msc4360")]
    let authed =
        authed.push(Router::with_path("io.element.msc4360/thread_updates").get(thread_updates));
    let authed = authed.push(
        Router::with_path("org.matrix.msc4143/rtc/transports").get(super::rtc::unstable_transports),
    );
    #[cfg(feature = "unstable-msc1763")]
    let authed = authed.push(super::retention::router());
    let router = Router::with_path("unstable")
        .push(Router::with_path("org.palpo.registration").get(crate::registration_email::discovery))
        // Public routes (no auth required) — MSC2965 OIDC discovery
        .push(
            Router::with_path("org.matrix.msc2965/auth_issuer").get(auth_issuer),
        )
        .push(
            Router::with_path("org.matrix.msc2965/auth_metadata")
                .hoop(hoops::limit_rate)
                .get(auth_metadata),
        )
        .push(Router::with_path("io.element.msc4388/rendezvous").get(discover_rendezvous))
        .push(super::profile::msc4133_public_router())
        .push(super::user::current_unstable_router())
        .push(super::admin::unstable_authed_router())
        // Authed routes
        .push(
            authed
                .push(
                    Router::with_path(
                        "org.matrix.msc3391/user/{user_id}/account_data/{account_type}",
                    )
                    .delete(super::account::delete_account_data_msc3391),
                )
                .push(
                    Router::with_path(
                        "org.matrix.msc3391/user/{user_id}/rooms/{room_id}/account_data/{account_type}",
                    )
                    .delete(super::account::delete_room_account_data_msc3391),
                )
                .push(
                    Router::with_path("org.matrix.simplified_msc3575/sync")
                        .post(super::sync_msc4186::sync_events_v5),
                )
                .push(
                    Router::with_path("org.matrix.msc3814.v1/dehydrated_device")
                        .get(super::device::dehydrated)
                        .put(super::device::upsert_dehydrated)
                        .delete(super::device::delete_dehydrated)
                        .push(
                            Router::with_path("{device_id}/events")
                                .get(super::to_device::for_dehydrated)
                                .post(super::to_device::for_dehydrated_legacy),
                        ),
                )
                .push(
                    Router::with_path("im.nheko.summary/rooms/{room_id_or_alias}/summary")
                        .get(super::room::summary::get_summary_msc_3266),
                )
                .push(super::profile::msc4133_authed_router()),
        );
    #[cfg(feature = "unstable-msc4560")]
    let router = router.push(crate::stripped_state::client_router());
    router
}

/// `GET /_matrix/client/unstable/io.element.msc4388/rendezvous`
///
/// Discover whether rendezvous sessions can be created on this server.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn discover_rendezvous() -> JsonResult<DiscoverRendezvousResBody> {
    json_ok(DiscoverRendezvousResBody::new(false))
}

/// `GET /_matrix/client/unstable/org.matrix.msc2965/auth_issuer`
///
/// Returns the OIDC issuer that clients should use for authentication (MSC2965).
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn auth_issuer(res: &mut Response) -> JsonResult<serde_json::Value> {
    res.headers_mut().insert(
        "Cache-Control",
        "public, max-age=600, s-maxage=3600, stale-while-revalidate=600"
            .parse()
            .unwrap(),
    );

    let conf = config::get();

    let issuer = if let Some(da) = conf.enabled_delegated_auth() {
        da.issuer.clone()
    } else if let Some(oidc) = conf.enabled_oidc() {
        oidc.mas_issuer.clone()
    } else {
        None
    };

    match issuer {
        Some(issuer) => json_ok(serde_json::json!({ "issuer": issuer })),
        None => Err(MatrixError::not_found(
            "OIDC discovery has not been configured on this homeserver.",
        )
        .into()),
    }
}

/// `GET /_matrix/client/unstable/org.matrix.msc2965/auth_metadata`
/// `GET /_matrix/client/v1/auth_metadata`
///
/// Returns the OAuth 2.0 authorization server metadata (MSC2965/MSC3861).
/// Fetches the metadata from the issuer's `/.well-known/openid-configuration` endpoint.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn auth_metadata(res: &mut Response) -> JsonResult<serde_json::Value> {
    res.headers_mut().insert(
        "Cache-Control",
        "public, max-age=600, s-maxage=3600, stale-while-revalidate=600"
            .parse()
            .unwrap(),
    );

    let conf = config::get();

    let issuer = if let Some(da) = conf.enabled_delegated_auth() {
        da.issuer.clone()
    } else if let Some(oidc) = conf.enabled_oidc() {
        oidc.mas_issuer.clone()
    } else {
        None
    };

    let issuer = match issuer {
        Some(issuer) => issuer,
        None => {
            return Err(MatrixError::unrecognized(
                "OAuth 2.0 authentication is not supported on this homeserver.",
            )
            .into());
        }
    };

    let issuer_url = reqwest::Url::parse(&issuer).map_err(|e| {
        tracing::error!("Invalid OIDC issuer URL {}: {}", issuer, e);
        MatrixError::unknown("Invalid OIDC issuer URL configuration.")
    })?;
    if issuer_url.query().is_some() || issuer_url.fragment().is_some() {
        return Err(MatrixError::unknown("Invalid OIDC issuer URL configuration.").into());
    }
    let metadata_url = reqwest::Url::parse(&format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    ))
    .map_err(|e| {
        tracing::error!("Invalid OIDC metadata URL for issuer {}: {}", issuer, e);
        MatrixError::unknown("Invalid OIDC issuer URL configuration.")
    })?;
    crate::utils::url_guard::ensure_safe_outbound_url(&metadata_url)?;

    let response = auth_metadata_client()
        .get(metadata_url.clone())
        .send()
        .await
        .map_err(|e| {
            tracing::error!("Failed to fetch OIDC metadata from {}: {}", metadata_url, e);
            MatrixError::unknown("Failed to fetch OIDC metadata from issuer.")
        })?;

    if !response.status().is_success() {
        tracing::error!(
            "OIDC metadata endpoint {} returned status {}",
            metadata_url,
            response.status()
        );
        return Err(MatrixError::unknown("Failed to fetch OIDC metadata from issuer.").into());
    }

    let body = crate::utils::read_response_limited(response, AUTH_METADATA_MAX_BYTES).await?;
    let metadata: serde_json::Value = serde_json::from_slice(&body).map_err(|e| {
        tracing::error!("Failed to parse OIDC metadata from {}: {}", metadata_url, e);
        MatrixError::unknown("Failed to parse OIDC metadata from issuer.")
    })?;

    json_ok(metadata)
}

#[cfg(feature = "unstable-msc4360")]
#[handler]
async fn thread_updates(
    req: &mut Request,
    depot: &mut Depot,
) -> crate::JsonResult<crate::core::client::thread_updates::ThreadUpdatesResBody> {
    use crate::DepotExt as _;
    let authed = depot.authed_info()?;
    let args = req
        .parse_queries()
        .map_err(|_| MatrixError::invalid_param("Invalid thread update query"))?;
    json_ok(
        crate::room::thread::updates::page(authed.user_id(), authed.require_device_id()?, args)
            .await?,
    )
}
