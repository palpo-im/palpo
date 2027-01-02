#[cfg(test)]
mod capability_contract_tests;
#[cfg(test)]
mod thirdparty_peer_tests;

mod admin;
mod appservice;
mod client;
mod federation;
mod media;
mod policy;

use std::net::IpAddr;
use std::time::Duration;

use bytes::Bytes;
use salvo::http::StatusCode;
use salvo::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HeaderValue};
use salvo::prelude::*;
use salvo::serve_static::StaticDir;
use subtle::ConstantTimeEq;

use crate::core::MatrixError;
use crate::core::client::discovery::client::{AuthenticationInfo, ClientResBody, HomeServerInfo};
use crate::core::client::discovery::policy_server::PolicyServerResBody;
use crate::core::client::discovery::support::{Contact, SupportResBody};
use crate::core::federation::directory::ServerResBody;
use crate::core::serde::Base64;
use crate::{AppResult, JsonResult, config, hoops, json_ok, sending};

const DEFAULT_HOME_PAGE_CONTENT_TYPE: &str = "text/html; charset=utf-8";
const DEFAULT_HOME_PAGE_BODY: &str = "Palpo works";
const HEALTH_CHECK_CONTENT_TYPE: &str = "text/plain; charset=utf-8";
const HEALTH_CHECK_BODY: &str = "ok";
const PROMETHEUS_METRICS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

// Cache-Control for the federation/client discovery documents. Peers cache the
// well-known per this header; with no header they default to 24h (per the
// Matrix server-resolution spec), which means a delegation fix can take a full
// day to propagate. 1 hour bounds that window while keeping well-known traffic
// negligible (peers only refetch on expiry).
const WELL_KNOWN_CACHE_CONTROL: &str = "public, max-age=3600";

pub mod prelude {
    pub use salvo::prelude::*;

    pub use crate::core::MatrixError;
    pub use crate::core::identifiers::*;
    pub use crate::core::serde::{JsonValue, RawJson};
    pub use crate::exts::*;
    pub use crate::{
        AppError, AppResult, AuthArgs, DepotExt, EmptyResult, JsonResult, OptionalExtension,
        config, empty_ok, hoops, json_ok,
    };
}

pub fn matrix() -> Router {
    Router::new()
        .hoop(hoops::ensure_accept)
        .hoop(hoops::ensure_content_type)
        .hoop(hoops::limit_size)
        .hoop(salvo::http::request::SecureMaxSize(8 * 1024 * 1024))
        .push(
            Router::with_path("_matrix")
                .push(client::router())
                .push(media::router())
                .push(federation::router())
                .push(federation::key::router())
                .push(policy::router())
                .push(appservice::router()),
        )
        .push(admin::router())
        .push(
            Router::with_path(".well-known/matrix")
                .push(Router::with_path("client").get(well_known_client))
                .push(Router::with_path("policy_server").get(well_known_policy_server))
                .push(Router::with_path("support").get(well_known_support))
                .push(Router::with_path("server").get(well_known_server)),
        )
}

/// Standalone Palpo routes including its default homepage and static files.
pub fn root() -> Router {
    Router::new()
        .get(home)
        .push(matrix())
        .push(Router::with_path("health").get(health))
        .push(Router::with_path("healthz").get(health))
        .push(Router::with_path("ready").get(ready))
        .push(Router::with_path("diagnostics").get(diagnostics))
        .push(Router::with_path("metrics").get(metrics))
        .push(Router::with_path("{*path}").get(StaticDir::new("./static")))
}

#[handler]
async fn home(req: &mut Request, res: &mut Response) {
    if let Some(home_page) = &config::get().home_page {
        match HomePageSource::from_config(home_page) {
            HomePageSource::Remote(url) => {
                if let Some((body, content_type)) = fetch_remote_home_page(url).await {
                    res.status_code(StatusCode::OK);
                    res.headers_mut().insert(
                        CONTENT_TYPE,
                        HeaderValue::from_str(&content_type).unwrap_or_else(|_| {
                            HeaderValue::from_static("text/html; charset=utf-8")
                        }),
                    );
                    let _ = res.write_body(body);
                    return;
                }
            }
            HomePageSource::Local(path) => {
                res.send_file(path, req.headers()).await;
                return;
            }
        }
    }

    render_default_home_page(res);
}

enum HomePageSource<'a> {
    Local(&'a str),
    Remote(&'a str),
}

impl<'a> HomePageSource<'a> {
    fn from_config(value: &'a str) -> Self {
        if is_remote_home_page_url(value) {
            Self::Remote(value)
        } else {
            Self::Local(value)
        }
    }
}

fn is_remote_home_page_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

fn render_default_home_page(res: &mut Response) {
    res.status_code(StatusCode::OK);
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static(DEFAULT_HOME_PAGE_CONTENT_TYPE),
    );
    let _ = res.write_body(DEFAULT_HOME_PAGE_BODY);
}

#[handler]
async fn health(res: &mut Response) {
    res.status_code(StatusCode::OK);
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static(HEALTH_CHECK_CONTENT_TYPE),
    );
    let _ = res.write_body(HEALTH_CHECK_BODY);
}

#[handler]
async fn ready(res: &mut Response) {
    let readiness = crate::readiness::check().await;
    res.status_code(if readiness.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    });
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res.render(Json(readiness));
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn parse_forwarded_for_token(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim().trim_matches('"');
    if let Some(bracketed) = trimmed.strip_prefix('[') {
        let (host, _) = bracketed.split_once(']')?;
        host.parse::<IpAddr>().ok()
    } else if let Ok(ip) = trimmed.parse::<IpAddr>() {
        Some(ip)
    } else if let Ok(sock) = trimmed.parse::<std::net::SocketAddrV4>() {
        Some(IpAddr::V4(*sock.ip()))
    } else {
        None
    }
}

fn forwarded_ips_are_all_loopback(req: &Request) -> bool {
    for value in req.headers().get_all("x-forwarded-for") {
        let Ok(raw) = value.to_str() else {
            return false;
        };
        for hop in raw.split(',') {
            let trimmed = hop.trim();
            if trimmed.is_empty() {
                return false;
            }
            let Ok(ip) = trimmed.parse::<IpAddr>() else {
                return false;
            };
            if !is_loopback_ip(ip) {
                return false;
            }
        }
    }

    for value in req.headers().get_all("x-real-ip") {
        let Ok(raw) = value.to_str() else {
            return false;
        };
        let Ok(ip) = raw.trim().parse::<IpAddr>() else {
            return false;
        };
        if !is_loopback_ip(ip) {
            return false;
        }
    }

    for value in req.headers().get_all("forwarded") {
        let Ok(raw) = value.to_str() else {
            return false;
        };
        for element in raw.split(',') {
            for param in element.split(';') {
                let Some((key, val)) = param.trim().split_once('=') else {
                    continue;
                };
                if key.trim().eq_ignore_ascii_case("for") {
                    let Some(ip) = parse_forwarded_for_token(val) else {
                        return false;
                    };
                    if !is_loopback_ip(ip) {
                        return false;
                    }
                }
            }
        }
    }

    true
}

#[cfg(unix)]
fn has_explicit_forwarding_headers(req: &Request) -> bool {
    req.headers().contains_key("x-forwarded-for")
        || req.headers().contains_key("x-real-ip")
        || req.headers().contains_key("forwarded")
}

fn extract_bearer_token(req: &Request) -> Option<&str> {
    let header = req.headers().get(AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = header.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    (!token.is_empty()).then_some(token)
}

pub(crate) async fn ensure_ops_endpoint_authorized(req: &Request) -> bool {
    if let Some(token) = extract_bearer_token(req) {
        if let Some(conf) = config::CONFIG.get()
            && let Some(mas_secret) = conf.admin.mas_secret.as_ref().filter(|s| !s.is_empty())
        {
            let token_bytes = token.as_bytes();
            let secret_bytes = mas_secret.as_bytes();
            let matches: bool =
                token_bytes.len() == secret_bytes.len() && token_bytes.ct_eq(secret_bytes).into();
            if matches {
                return true;
            }
        }

        if crate::data::DIESEL_POOL.get().is_some()
            && let Ok(Some(auth)) =
                crate::data::user::authenticate_token(token, Duration::ZERO).await
            && auth.user.is_local
            && auth.user.is_admin
            && !auth.user.is_deactivated()
            && !auth.user.is_locked()
            && !auth.user.is_suspended()
        {
            return true;
        }
    }

    match req.remote_addr() {
        salvo::conn::SocketAddr::IPv4(addr) => {
            is_loopback_ip(IpAddr::V4(*addr.ip())) && forwarded_ips_are_all_loopback(req)
        }
        salvo::conn::SocketAddr::IPv6(addr) => {
            is_loopback_ip(IpAddr::V6(*addr.ip())) && forwarded_ips_are_all_loopback(req)
        }
        salvo::conn::SocketAddr::Unknown => forwarded_ips_are_all_loopback(req),
        #[cfg(unix)]
        salvo::conn::SocketAddr::Unix(_) => {
            has_explicit_forwarding_headers(req) && forwarded_ips_are_all_loopback(req)
        }
        _ => false,
    }
}

fn render_ops_forbidden(res: &mut Response) {
    res.status_code(StatusCode::FORBIDDEN);
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res.render(Json(serde_json::json!({
        "errcode": "M_FORBIDDEN",
        "error": "Operational endpoint requires loopback or administrator authentication"
    })));
}

#[handler]
async fn diagnostics(req: &mut Request, res: &mut Response) {
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if !ensure_ops_endpoint_authorized(req).await {
        render_ops_forbidden(res);
        return;
    }
    res.render(Json(crate::observability::check().await));
}

#[handler]
async fn metrics(req: &mut Request, res: &mut Response) {
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if !ensure_ops_endpoint_authorized(req).await {
        render_ops_forbidden(res);
        return;
    }
    res.status_code(StatusCode::OK);
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static(PROMETHEUS_METRICS_CONTENT_TYPE),
    );
    let _ = res.write_body(crate::observability::prometheus_metrics().await);
}

async fn fetch_remote_home_page(url: &str) -> Option<(Bytes, String)> {
    let response = match sending::default_client()
        .get(url)
        .header(
            reqwest::header::USER_AGENT,
            crate::info::version::user_agent(),
        )
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(url, error = %error, "failed to fetch remote home page");
            return None;
        }
    };

    if !response.status().is_success() {
        tracing::warn!(
            url,
            status = %response.status(),
            "remote home page returned non-success status"
        );
        return None;
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "text/html; charset=utf-8".to_owned());

    match response.bytes().await {
        Ok(body) => Some((body, content_type)),
        Err(error) => {
            tracing::warn!(url, error = %error, "failed to read remote home page body");
            None
        }
    }
}

#[handler]
pub async fn limit_rate() -> AppResult<()> {
    Ok(())
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
fn well_known_client(res: &mut Response) -> JsonResult<ClientResBody> {
    res.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static(WELL_KNOWN_CACHE_CONTROL),
    );
    let conf = config::get();
    let client_url = conf.well_known_client();
    let mut body = ClientResBody::new(HomeServerInfo {
        base_url: client_url.clone(),
    });
    body.rtc_foci = conf.well_known.rtc_foci.clone();

    // Advertise OIDC issuer (MSC3861) — prefer delegated_auth, fall back to oidc.mas_issuer
    if let Some(da) = conf.enabled_delegated_auth() {
        if let Some(issuer) = &da.issuer {
            body.authentication = Some(AuthenticationInfo {
                issuer: issuer.clone(),
            });
        }
    } else if let Some(oidc) = conf.oidc.as_ref()
        && let Some(issuer) = &oidc.mas_issuer
    {
        body.authentication = Some(AuthenticationInfo {
            issuer: issuer.clone(),
        });
    }

    json_ok(body)
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
fn well_known_support() -> JsonResult<SupportResBody> {
    let conf = config::get();
    let support_page = conf
        .well_known
        .support_page
        .as_ref()
        .map(ToString::to_string);

    let role = conf.well_known.support_role.clone();

    // support page or role must be either defined for this to be valid
    if support_page.is_none() && role.is_none() {
        return Err(MatrixError::not_found("Not found.").into());
    }

    let email_address = conf.well_known.support_email.clone();

    let matrix_id = conf.well_known.support_mxid.clone();
    let pgp_key = conf.well_known.support_pgp_key.clone();

    // if a role is specified, an email address or matrix id is required
    if role.is_some() && (email_address.is_none() && matrix_id.is_none()) {
        return Err(MatrixError::not_found("Not found.").into());
    }

    // TODO: support defining multiple contacts in the config
    let mut contacts: Vec<Contact> = vec![];

    if let Some(role) = role {
        let contact = Contact {
            role,
            email_address,
            matrix_id,
            pgp_key,
        };

        contacts.push(contact);
    }

    // support page or role+contacts must be either defined for this to be valid
    if contacts.is_empty() && support_page.is_none() {
        return Err(MatrixError::not_found("Not found.").into());
    }

    json_ok(SupportResBody {
        contacts,
        support_page,
    })
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
fn well_known_policy_server() -> JsonResult<PolicyServerResBody> {
    json_ok(PolicyServerResBody::new(Base64::new(
        config::keypair().public_key().to_vec(),
    )))
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_HOME_PAGE_BODY, HomePageSource};

    #[salvo::handler]
    async fn embedded_page() -> &'static str {
        "host application"
    }

    #[salvo::handler]
    async fn body_size(req: &mut salvo::Request, res: &mut salvo::Response) {
        match req.payload().await {
            Ok(body) => res.render(body.len().to_string()),
            Err(_) => {
                res.status_code(salvo::http::StatusCode::BAD_REQUEST);
            }
        }
    }

    #[salvo::handler]
    async fn body_limit(req: &mut salvo::Request) -> String {
        req.secure_max_size().to_string()
    }

    #[tokio::test]
    async fn embedded_body_limit_is_scoped_to_matrix_routes() {
        use salvo::prelude::*;
        use salvo::test::{ResponseExt, TestClient};
        init_test_config();
        let service = Service::new(
            Router::new()
                .push(super::matrix().push(Router::with_path("_matrix/body-test").post(body_size)))
                .push(
                    Router::with_path("api/host")
                        .hoop(salvo::http::request::SecureMaxSize(32 * 1024))
                        .get(body_limit),
                ),
        );
        let mut response = TestClient::post("http://localhost/_matrix/body-test")
            .body(vec![b'a'; 128 * 1024])
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(
            response.take_string().await.unwrap(),
            (128 * 1024).to_string()
        );
        let too_large = TestClient::post("http://localhost/_matrix/body-test")
            .body(vec![b'a'; 8 * 1024 * 1024 + 1])
            .send(&service)
            .await;
        assert_eq!(too_large.status_code, Some(StatusCode::BAD_REQUEST));
        let mut host = TestClient::get("http://localhost/api/host")
            .send(&service)
            .await;
        assert_eq!(host.take_string().await.unwrap(), (32 * 1024).to_string());
    }

    #[tokio::test]
    async fn matrix_router_does_not_shadow_host_routes() {
        use salvo::prelude::*;
        use salvo::test::{ResponseExt, TestClient};
        init_test_config();
        let service = Service::new(
            Router::new()
                .push(super::matrix())
                .push(Router::with_path("api/host").get(embedded_page))
                .get(embedded_page),
        );
        let mut response = TestClient::get("http://localhost/api/host")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "host application");
        let mut home = TestClient::get("http://localhost/").send(&service).await;
        assert_eq!(home.take_string().await.unwrap(), "host application");
        let missing = TestClient::get("http://localhost/healthz")
            .send(&service)
            .await;
        assert_eq!(missing.status_code, Some(StatusCode::NOT_FOUND));
    }

    fn init_test_config() {
        let conf: crate::config::ServerConfig = serde_json::from_value(serde_json::json!({
            "server_name": "embedded.test", "db": {"url": "postgres://unused"}
        }))
        .unwrap();
        let _ = crate::config::CONFIG.set(conf);
    }

    #[test]
    fn home_page_classifies_https_urls_as_remote() {
        assert!(matches!(
            HomePageSource::from_config("https://example.com/index.html"),
            HomePageSource::Remote(_)
        ));
    }

    #[test]
    fn home_page_classifies_http_urls_as_remote() {
        assert!(matches!(
            HomePageSource::from_config("http://example.com/index.html"),
            HomePageSource::Remote(_)
        ));
    }

    #[test]
    fn home_page_classifies_other_values_as_local_paths() {
        assert!(matches!(
            HomePageSource::from_config("./static/index.html"),
            HomePageSource::Local(_)
        ));
        assert!(matches!(
            HomePageSource::from_config("/data/workspace/index.html"),
            HomePageSource::Local(_)
        ));
    }

    #[test]
    fn default_home_page_matches_expected_text() {
        assert_eq!(DEFAULT_HOME_PAGE_BODY, "Palpo works");
    }
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
fn well_known_server(res: &mut Response) -> JsonResult<ServerResBody> {
    res.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static(WELL_KNOWN_CACHE_CONTROL),
    );
    json_ok(ServerResBody {
        server: config::get().well_known_server(),
    })
}

fn tagged(router: Router, _tag: &'static str) -> Router {
    #[cfg(feature = "openapi")]
    let router = router.oapi_tag(_tag);
    router
}
