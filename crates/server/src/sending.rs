use std::fmt::Debug;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose;
use diesel::prelude::*;
use horme::RunQueryDsl;
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_retry::RetryTransientMiddleware;
use reqwest_retry::policies::ExponentialBackoff;
use serde::Deserialize;
use serde_json::value::to_raw_value;
use tokio::sync::{Semaphore, mpsc};

use crate::core::UnixMillis;
use crate::core::appservice::Registration;
use crate::core::appservice::event::{PushEventsReqBody, push_events_request};
use crate::core::federation::transaction::{
    Edu, SendMessageReqBody, SendMessageResBody, send_message_request,
};
use crate::core::identifiers::*;
pub use crate::core::sending::*;
use crate::core::serde::{CanonicalJsonObject, RawJsonValue};
use crate::data::schema::*;
use crate::data::sending::{DbOutgoingRequest, NewDbOutgoingRequest};
use crate::data::{connect, diesel_exists};
use crate::room::timeline;
use crate::{AppError, AppResult, GetUrlOrigin, ServerConfig, TlsNameMap, config, data, utils};

mod dest;
pub use dest::*;
#[cfg(test)]
mod delivery_tests;
pub mod guard;
mod pdu_batch;
#[cfg(test)]
mod pdu_batch_tests;
#[cfg(test)]
mod push_authorization_tests;
pub mod resolver;

const SELECT_PRESENCE_LIMIT: usize = 256;
const SELECT_RECEIPT_LIMIT: usize = 256;
const SELECT_EDU_LIMIT: usize = EDU_LIMIT - 2;
const DEQUEUE_LIMIT: usize = 48;

/// Maximum number of queued requests pulled into one transaction per
/// destination. Bounds the per-destination memory the sending guard can use
/// when draining a backlog.
const QUEUED_REQUEST_LIMIT: usize = 30;

const EDU_BUF_CAP: usize = 128;
const EDU_VEC_CAP: usize = 1;

pub type EduBuf = Vec<u8>;
pub type EduVec = Vec<EduBuf>;

pub const PDU_LIMIT: usize = 50;
pub const EDU_LIMIT: usize = 100;

// pub(super) type OutgoingItem = (Key, SendingEvent, Destination);
// pub(super) type SendingItem = (Key, SendingEvent);
// pub(super) type QueueItem = (Key, SendingEvent);
// pub(super) type Key = Vec<u8>;

/// Capacity of the in-memory wakeup queue between the enqueue paths and the
/// sending guard. Requests are persisted in `outgoing_requests` before a
/// wakeup is queued, so when this queue is full the wakeup is dropped and the
/// guard's periodic sweep picks the request up from the database instead.
pub(crate) const WAKEUP_QUEUE_CAPACITY: usize = 4096;

type WakeupMessage = OutgoingKind;

pub static MPSC_SENDER: OnceLock<mpsc::Sender<WakeupMessage>> = OnceLock::new();

fn notify_sender(sender: &mpsc::Sender<WakeupMessage>, message: WakeupMessage) -> AppResult<()> {
    use tokio::sync::mpsc::error::TrySendError;

    match sender.try_send(message) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(_)) => {
            warn_wakeup_queue_full();
            Ok(())
        }
        Err(TrySendError::Closed(_)) => Err(AppError::internal("sending wakeup queue is closed")),
    }
}

/// Wake the sending guard for a request that was just persisted.
///
/// Dropping a wakeup because the queue is full is safe: the request row
/// already exists in the database, and the guard's periodic sweep starts
/// transactions for destinations whose wakeups were lost. A missing or closed
/// queue means there is no guard to perform that recovery, so it is returned
/// to the caller as an error.
pub(crate) fn notify(outgoing_kind: OutgoingKind) -> AppResult<()> {
    let sender = MPSC_SENDER
        .get()
        .ok_or_else(|| AppError::internal("sending wakeup queue is not initialized"))?;
    notify_sender(sender, outgoing_kind)
}

/// Warn about a full wakeup queue at most once per second, since the queue
/// only fills up during bursts of thousands of events.
fn warn_wakeup_queue_full() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static LAST_WARN_SECS: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // fetch_max returns the previous value, so exactly the caller that moves
    // the timestamp forward emits the warning for this second.
    if LAST_WARN_SECS.fetch_max(now, Ordering::Relaxed) < now {
        warn!(
            "sending wakeup queue is full; queued requests will be recovered by the periodic sweep"
        );
    }
}

fn should_send_federation_target(
    server: &ServerName,
    own_server_name: &ServerName,
    federation: &crate::config::FederationConfig,
) -> bool {
    server != own_server_name && federation.is_server_allowed(server)
}

fn should_send_to_remote_server(server: &ServerName, conf: &ServerConfig) -> bool {
    should_send_federation_target(server, &conf.server_name, &conf.federation)
        && !conf.is_forbidden_remote_server(server)
}

pub async fn filter_room_acl_servers(
    room_id: &RoomId,
    servers: impl IntoIterator<Item = OwnedServerName>,
) -> Vec<OwnedServerName> {
    let current_acl = load_current_room_acl(room_id).await;
    servers
        .into_iter()
        .filter(|server| {
            let allowed = server_allowed_for_pdu_delivery(server, false, None, current_acl.as_ref());
            if !allowed {
                debug!(%room_id, %server, "skipping outbound delivery to server denied by room ACL");
            }
            allowed
        })
        .collect()
}

pub async fn filter_room_acl_servers_for_pdu(
    room_id: &RoomId,
    pdu_id: &EventId,
    servers: impl IntoIterator<Item = OwnedServerName>,
) -> Vec<OwnedServerName> {
    let is_acl_state_event = crate::room::timeline::get_pdu(pdu_id)
        .await
        .is_ok_and(|pdu| {
            pdu.event_ty == crate::core::events::TimelineEventType::RoomServerAcl
                && pdu.state_key.as_deref() == Some("")
        });
    let before_acl = if is_acl_state_event {
        load_before_pdu_room_acl(pdu_id).await
    } else {
        None
    };
    let current_acl = load_current_room_acl(room_id).await;

    servers
        .into_iter()
        .filter(|server| {
            let allowed = server_allowed_for_pdu_delivery(
                server,
                is_acl_state_event,
                before_acl.as_ref(),
                current_acl.as_ref(),
            );
            if !allowed {
                debug!(
                    %room_id,
                    %pdu_id,
                    %server,
                    "skipping outbound PDU delivery to server denied by room ACL"
                );
            }
            allowed
        })
        .collect()
}

async fn load_current_room_acl(
    room_id: &RoomId,
) -> Option<crate::core::events::room::server_acl::RoomServerAclEventContent> {
    let acl_event = crate::room::get_state(
        room_id,
        &crate::core::events::StateEventType::RoomServerAcl,
        "",
        None,
    )
    .await
    .ok()?;
    acl_event.get_content().ok()
}

async fn load_before_pdu_room_acl(
    pdu_id: &EventId,
) -> Option<crate::core::events::room::server_acl::RoomServerAclEventContent> {
    let before_frame_id = crate::room::state::get_pdu_before_frame_id(pdu_id)
        .await
        .ok()?;
    let acl_event = crate::room::state::get_state(
        before_frame_id,
        &crate::core::events::StateEventType::RoomServerAcl,
        "",
    )
    .await
    .ok()?;
    acl_event.get_content().ok()
}

fn server_allowed_for_pdu_delivery(
    server: &ServerName,
    is_acl_state_event: bool,
    before_acl: Option<&crate::core::events::room::server_acl::RoomServerAclEventContent>,
    current_acl: Option<&crate::core::events::room::server_acl::RoomServerAclEventContent>,
) -> bool {
    let current_allows = current_acl.is_none_or(|acl| acl.is_allowed(server));
    if is_acl_state_event {
        let before_allows = before_acl.is_none_or(|acl| acl.is_allowed(server));
        before_allows || current_allows
    } else {
        current_allows
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OutgoingKind {
    Appservice(String),
    Push(OwnedUserId, String), // user and pushkey
    Normal(OwnedServerName),
}

impl OutgoingKind {
    pub fn name(&self) -> &'static str {
        match self {
            OutgoingKind::Appservice(_) => "appservice",
            OutgoingKind::Push(..) => "push",
            OutgoingKind::Normal(_) => "normal",
        }
    }

    pub fn as_destination(&self) -> data::sending::OutgoingDestination<'_> {
        match self {
            OutgoingKind::Normal(server) => data::sending::OutgoingDestination::Normal(server),
            OutgoingKind::Appservice(id) => data::sending::OutgoingDestination::Appservice(id),
            OutgoingKind::Push(user_id, pushkey) => {
                data::sending::OutgoingDestination::Push { user_id, pushkey }
            }
        }
    }

    pub fn destination_key(&self) -> String {
        self.as_destination().destination_key()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SendingEventType {
    Pdu(OwnedEventId), // pduid
    Edu(EduBuf),       // pdu json
    Flush,             // none
}

/// The state for a given state hash.
pub fn max_request() -> Arc<Semaphore> {
    static MAX_REQUESTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    MAX_REQUESTS
        .get_or_init(|| {
            Arc::new(Semaphore::new(
                crate::config::get().max_concurrent_requests as usize,
            ))
        })
        .clone()
}

enum TransactionStatus {
    Running,
    Waiting(u32, Instant), // retry count and deadline for backoff or lease expiry
    Retrying(u32),         // number of times failed
}

/// Returns a reqwest client which can be used to send requests
pub fn default_client() -> reqwest::Client {
    // Client is cheap to clone (Arc wrapper) and avoids lifetime issues
    static DEFAULT_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    DEFAULT_CLIENT
        .get_or_init(|| {
            reqwest_client_builder(crate::config::get())
                .expect("failed to build request clinet")
                .build()
                .expect("failed to build request clinet")
        })
        .clone()
}

fn parse_denied_cidrs(config: &ServerConfig) -> AppResult<Arc<[ipaddress::IPAddress]>> {
    crate::config::parse_cidr_range_denylist(&config.ip_range_denylist)
        .map(Into::into)
        .map_err(|e| AppError::internal(format!("invalid CIDR range in config: {e}")))
}

/// A transport for destinations influenced by untrusted remote servers.
/// Proxies cannot enforce this resolver's destination policy, so these requests
/// connect directly and validate both DNS answers and redirect IP literals.
fn restricted_client_builder_with_denied(
    config: &ServerConfig,
    max_redirects: usize,
    use_scoped_srv: bool,
    denied: Arc<[ipaddress::IPAddress]>,
) -> AppResult<reqwest::ClientBuilder> {
    crate::config::validate_restricted_outbound_proxy(config.proxy.as_ref())?;
    let (dns_resolver, redirect_policy) = if use_scoped_srv {
        // Redirects on `federation_srv_client` are stepped explicitly in
        // `execute_federation_request_with` so same-authority method/body/header mutations are
        // preserved accurately and authority-changing hops are handed off to `federation_client`
        // without touching `federation_srv_client`'s socket pool.
        (
            Arc::new(resolver::Resolver::new_scoped_srv_with_denied_cidrs(denied)),
            reqwest::redirect::Policy::none(),
        )
    } else {
        (
            Arc::new(resolver::Resolver::new_with_denied_cidrs(
                Arc::new(RwLock::new(TlsNameMap::new())),
                denied.clone(),
            )),
            crate::utils::url_guard::safe_redirect_policy_with(max_redirects, denied),
        )
    };
    Ok(reqwest_client_builder(config)?
        .no_proxy()
        .redirect(redirect_policy)
        .dns_resolver(dns_resolver))
}

fn restricted_client_builder(
    config: &ServerConfig,
    max_redirects: usize,
    use_scoped_srv: bool,
) -> AppResult<reqwest::ClientBuilder> {
    let denied = parse_denied_cidrs(config)?;
    restricted_client_builder_with_denied(config, max_redirects, use_scoped_srv, denied)
}

#[derive(Clone)]
pub(crate) struct FederationSrvClient {
    client: ClientWithMiddleware,
    denied_cidrs: Arc<[ipaddress::IPAddress]>,
}

fn build_federation_client_inner(
    conf: &ServerConfig,
    use_scoped_srv: bool,
    denied: Arc<[ipaddress::IPAddress]>,
) -> ClientWithMiddleware {
    let retry_policy = ExponentialBackoff::builder()
        .retry_bounds(
            Duration::from_secs(5),
            Duration::from_millis(conf.http_client.federation_timeout),
        )
        .build_with_max_retries(conf.http_client.federation_retries);

    let client = restricted_client_builder_with_denied(conf, 10, use_scoped_srv, denied)
        .expect("build reqwest client failed")
        .timeout(Duration::from_secs(2 * 60))
        .build()
        .expect("build reqwest client failed");
    ClientBuilder::new(client)
        .with(RetryTransientMiddleware::new_with_policy(retry_policy))
        .build()
}

pub(crate) fn build_federation_client(conf: &ServerConfig) -> ClientWithMiddleware {
    let denied = parse_denied_cidrs(conf).expect("invalid CIDR range in config");
    build_federation_client_inner(conf, false, denied)
}

pub(crate) fn build_federation_srv_client(conf: &ServerConfig) -> FederationSrvClient {
    let denied = parse_denied_cidrs(conf).expect("invalid CIDR range in config");
    FederationSrvClient {
        client: build_federation_client_inner(conf, true, denied.clone()),
        denied_cidrs: denied,
    }
}

/// Fetch delegated thumbnail bytes without forwarding federation credentials
/// or sending a signed storage URL as a Referer on a redirect.
pub(crate) fn thumbnail_location_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            restricted_client_builder(crate::config::get(), 2, false)
                .expect("failed to configure delegated thumbnail client")
                .https_only(true)
                .referer(false)
                .build()
                .expect("failed to build delegated thumbnail client")
        })
        .clone()
}

pub(crate) fn build_well_known_client(conf: &ServerConfig) -> reqwest::Client {
    restricted_client_builder(conf, 3, false)
        .expect("failed to configure discovery client")
        .connect_timeout(Duration::from_millis(
            conf.http_client.well_known_conn_timeout,
        ))
        .timeout(Duration::from_millis(conf.http_client.well_known_timeout))
        .build()
        .expect("failed to build discovery client")
}

/// Federation discovery must have the same destination boundaries as federation traffic.
pub fn well_known_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| build_well_known_client(crate::config::get()))
        .clone()
}

/// Returns a client used for non-SRV federation requests.
pub fn federation_client() -> ClientWithMiddleware {
    static FEDERATION_CLIENT: OnceLock<ClientWithMiddleware> = OnceLock::new();
    FEDERATION_CLIENT
        .get_or_init(|| build_federation_client(crate::config::get()))
        .clone()
}

pub(crate) fn federation_srv_client() -> FederationSrvClient {
    static FEDERATION_SRV_CLIENT: OnceLock<FederationSrvClient> = OnceLock::new();
    FEDERATION_SRV_CLIENT
        .get_or_init(|| build_federation_srv_client(crate::config::get()))
        .clone()
}

const MAX_FEDERATION_REDIRECTS: usize = 10;

enum FederationRedirectAdvance {
    NotRedirect,
    SameAuthority(reqwest::Request),
    CrossAuthority(reqwest::Request),
}

fn advance_federation_redirect_request(
    mut next_req: reqwest::Request,
    response: &reqwest::Response,
    hops_used: usize,
    denied_cidrs: &[ipaddress::IPAddress],
) -> FederationRedirectAdvance {
    let status = response.status();
    if !matches!(
        status,
        reqwest::StatusCode::MOVED_PERMANENTLY
            | reqwest::StatusCode::FOUND
            | reqwest::StatusCode::SEE_OTHER
            | reqwest::StatusCode::TEMPORARY_REDIRECT
            | reqwest::StatusCode::PERMANENT_REDIRECT
    ) {
        return FederationRedirectAdvance::NotRedirect;
    }
    let Some(loc_str) = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|h| h.to_str().ok())
    else {
        return FederationRedirectAdvance::NotRedirect;
    };
    let Ok(next_url) = response.url().join(loc_str) else {
        return FederationRedirectAdvance::NotRedirect;
    };
    if !crate::utils::url_guard::redirect_destination_allowed(
        &next_url,
        hops_used + 1,
        MAX_FEDERATION_REDIRECTS,
        denied_cidrs,
    ) {
        return FederationRedirectAdvance::NotRedirect;
    }

    let same_authority = crate::utils::url_guard::same_url_authority(response.url(), &next_url);
    let switch_to_get = (status == reqwest::StatusCode::SEE_OTHER
        && next_req.method() != reqwest::Method::HEAD)
        || (matches!(
            status,
            reqwest::StatusCode::MOVED_PERMANENTLY | reqwest::StatusCode::FOUND
        ) && next_req.method() == reqwest::Method::POST);
    if switch_to_get {
        *next_req.method_mut() = reqwest::Method::GET;
        *next_req.body_mut() = None;
        for header in [
            reqwest::header::CONTENT_TYPE,
            reqwest::header::CONTENT_LENGTH,
            reqwest::header::CONTENT_ENCODING,
            reqwest::header::TRANSFER_ENCODING,
        ] {
            next_req.headers_mut().remove(header);
        }
    }

    next_req.headers_mut().remove(reqwest::header::HOST);
    if !same_authority {
        for sensitive in [
            reqwest::header::AUTHORIZATION,
            reqwest::header::COOKIE,
            reqwest::header::PROXY_AUTHORIZATION,
        ] {
            next_req.headers_mut().remove(sensitive);
        }
    }
    *next_req.url_mut() = next_url;
    if same_authority {
        FederationRedirectAdvance::SameAuthority(next_req)
    } else {
        FederationRedirectAdvance::CrossAuthority(next_req)
    }
}

pub(crate) async fn execute_federation_request_with(
    destination: &ServerName,
    mut request: reqwest::Request,
    standard_client: &ClientWithMiddleware,
    srv_client: &FederationSrvClient,
) -> reqwest_middleware::Result<reqwest::Response> {
    if let Some(srv) = crate::srv_override_for_federation_request(destination, request.url()) {
        let mut hops_used = 0_usize;
        loop {
            let effective_seed = request.try_clone();
            let response = resolver::with_scoped_srv_override(
                srv.host.clone(),
                srv.port,
                srv.ips.clone(),
                srv_client.client.execute(request),
            )
            .await?;
            let Some(seed) = effective_seed else {
                return Ok(response);
            };
            match advance_federation_redirect_request(
                seed,
                &response,
                hops_used,
                &srv_client.denied_cidrs,
            ) {
                FederationRedirectAdvance::NotRedirect => return Ok(response),
                FederationRedirectAdvance::SameAuthority(next_req) => {
                    hops_used += 1;
                    request = next_req;
                }
                FederationRedirectAdvance::CrossAuthority(handoff_req) => {
                    return standard_client.execute(handoff_req).await;
                }
            }
        }
    } else {
        standard_client.execute(request).await
    }
}

pub(crate) async fn execute_federation_request(
    destination: &ServerName,
    request: reqwest::Request,
) -> reqwest_middleware::Result<reqwest::Response> {
    let standard = federation_client();
    let srv = federation_srv_client();
    execute_federation_request_with(destination, request, &standard, &srv).await
}

pub(crate) fn build_push_gateway_client(conf: &ServerConfig) -> reqwest::Client {
    restricted_client_builder(conf, 2, false)
        .expect("failed to configure push gateway client")
        .timeout(Duration::from_secs(60))
        .build()
        .expect("failed to build push gateway client")
}

/// Returns a client for outbound HTTP requests targeted by user-supplied
/// URLs (push gateways). The client refuses to connect to addresses inside
/// `config::cidr_range_denylist`, defending against SSRF where an
/// authenticated user configures an internal URL as a push target.
///
/// Redirects are limited to two hops. Every redirect validates IP literals,
/// and DNS results are filtered at connect time. Proxy resolution is disabled.
pub fn push_gateway_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| build_push_gateway_client(crate::config::get()))
        .clone()
}

#[tracing::instrument(skip(pdu_id, user, pushkey))]
pub async fn send_push_pdu(pdu_id: &EventId, user: &UserId, pushkey: String) -> AppResult<()> {
    let outgoing_kind = OutgoingKind::Push(user.to_owned(), pushkey);
    let event = SendingEventType::Pdu(pdu_id.to_owned());
    let keys = queue_requests(&[(&outgoing_kind, event.clone())]).await?;
    if keys.into_iter().next().is_some() {
        notify(outgoing_kind)?;
    }

    Ok(())
}

#[tracing::instrument(level = "debug")]
pub async fn send_pdu_room(
    room_id: &RoomId,
    pdu_id: &EventId,
    extra_servers: &[OwnedServerName],
    ignore_servers: &[OwnedServerName],
) -> AppResult<()> {
    let servers = room_joined_servers::table
        .filter(room_joined_servers::room_id.eq(room_id))
        .filter(room_joined_servers::server_id.ne(&config::get().server_name))
        // .filter(room_joined_servers::server_id.ne_all(skip_servers))
        .select(room_joined_servers::server_id)
        .load::<OwnedServerName>(&mut crate::data::db())
        .await?;
    let mut servers = servers
        .into_iter()
        .chain(extra_servers.iter().cloned())
        .collect::<Vec<_>>();
    servers.sort_unstable();
    servers.dedup();
    let servers = filter_room_acl_servers_for_pdu(
        room_id,
        pdu_id,
        servers.into_iter().filter(|s| !ignore_servers.contains(s)),
    )
    .await;
    send_pdu_servers(servers.into_iter(), pdu_id).await
}

#[tracing::instrument(skip(servers, pdu_id), level = "debug")]
pub async fn send_pdu_servers<S: Iterator<Item = OwnedServerName>>(
    servers: S,
    pdu_id: &EventId,
) -> AppResult<()> {
    let conf = config::get();
    let requests = servers
        .into_iter()
        .filter_map(|server| {
            if server == conf.server_name {
                warn!("not sending pdu to ourself: {server}");
                None
            } else if !should_send_to_remote_server(&server, conf) {
                debug!("not sending pdu to denied server: {server}");
                None
            } else {
                Some((
                    OutgoingKind::Normal(server),
                    SendingEventType::Pdu(pdu_id.to_owned()),
                ))
            }
        })
        .collect::<Vec<_>>();

    let keys = queue_requests(
        &requests
            .iter()
            .map(|(o, e)| (o, e.clone()))
            .collect::<Vec<_>>(),
    )
    .await?;
    for ((outgoing_kind, _), _) in requests.into_iter().zip(keys) {
        notify(outgoing_kind)?;
    }

    Ok(())
}

#[tracing::instrument(skip(room_id, edu), level = "debug")]
pub async fn send_edu_room(room_id: &RoomId, edu: &Edu) -> AppResult<()> {
    let servers = room_joined_servers::table
        .filter(room_joined_servers::room_id.eq(room_id))
        .filter(room_joined_servers::server_id.ne(&config::get().server_name))
        .select(room_joined_servers::server_id)
        .load::<OwnedServerName>(&mut crate::data::db())
        .await?;
    let servers = filter_room_acl_servers(room_id, servers).await;
    send_edu_servers(servers.into_iter(), edu).await
}

#[tracing::instrument(skip(servers, edu), level = "debug")]
pub async fn send_edu_servers<S: Iterator<Item = OwnedServerName>>(
    servers: S,
    edu: &Edu,
) -> AppResult<()> {
    let mut serialized = EduBuf::new();
    serde_json::to_writer(&mut serialized, &edu)
        .map_err(|e| AppError::internal(format!("failed to serialize edu: {e}")))?;

    let conf = config::get();
    let requests = servers
        .into_iter()
        .filter(|server| {
            if !should_send_to_remote_server(server, conf) {
                debug!("not sending edu to denied server: {server}");
                return false;
            }
            true
        })
        .map(|server| {
            (
                OutgoingKind::Normal(server),
                SendingEventType::Edu(serialized.to_owned()),
            )
        })
        .collect::<Vec<_>>();
    let keys = queue_requests(
        &requests
            .iter()
            .map(|(o, e)| (o, e.clone()))
            .collect::<Vec<_>>(),
    )
    .await?;
    for ((outgoing_kind, _), _) in requests.into_iter().zip(keys) {
        notify(outgoing_kind)?;
    }

    Ok(())
}
/// Wakes destinations so the sending guard builds and sends whatever EDUs are due.
///
/// Used where the EDU cannot simply be queued because its contents depend on the
/// destination -- MSC4495 presence, where each server gets a different recipient delta.
/// Without a wakeup those updates would sit until unrelated traffic happened to that
/// destination.
pub async fn wake_servers<S: Iterator<Item = OwnedServerName>>(
    servers: S,
    initial_edu_cursor: Option<i64>,
) -> AppResult<()> {
    let conf = config::get();
    for server in servers {
        if !should_send_to_remote_server(&server, conf) {
            debug!("not waking denied server: {server}");
            continue;
        }
        let outgoing_kind = OutgoingKind::Normal(server);
        // Unlike ordinary sends, the EDU is built per destination at selection time.
        // Persist a content-free row first so queue saturation or a process restart cannot
        // lose the only signal that a recipient removal still needs delivery.
        let OutgoingKind::Normal(server_id) = &outgoing_kind else {
            unreachable!("wake_servers only constructs normal destinations");
        };
        if let Some(cursor) = initial_edu_cursor {
            data::sending::initialize_edu_cursor(server_id, cursor).await?;
        }
        let flush_exists = outgoing_requests::table
            .filter(outgoing_requests::kind.eq(outgoing_kind.name()))
            .filter(outgoing_requests::server_id.eq(server_id))
            .filter(outgoing_requests::pdu_id.is_null())
            .filter(outgoing_requests::edu_json.is_null())
            // An in-flight Flush covers only the snapshot already selected. A change
            // arriving meanwhile needs its own queued row for the next transaction.
            .filter(outgoing_requests::state.ne("pending"));
        if !diesel_exists!(flush_exists, &mut crate::data::db())? {
            queue_request(&outgoing_kind, &SendingEventType::Flush).await?;
        }
        notify(outgoing_kind)?;
    }
    Ok(())
}

#[tracing::instrument(skip(server, edu), level = "debug")]
pub async fn send_edu_server(server: &ServerName, edu: &Edu) -> AppResult<()> {
    let mut serialized = EduBuf::new();
    serde_json::to_writer(&mut serialized, &edu)
        .map_err(|e| AppError::internal(format!("failed to serialize edu: {e}")))?;

    let conf = config::get();
    if !should_send_to_remote_server(server, conf) {
        debug!("not sending edu to denied server: {server}");
        return Ok(());
    }

    let outgoing_kind = OutgoingKind::Normal(server.to_owned());
    let event = SendingEventType::Edu(serialized.to_owned());
    queue_request(&outgoing_kind, &event).await?;
    notify(outgoing_kind)?;

    Ok(())
}

#[tracing::instrument(skip(server, edu))]
pub async fn send_reliable_edu(server: &ServerName, edu: &Edu, id: &str) -> AppResult<()> {
    let mut serialized = EduBuf::new();
    serde_json::to_writer(&mut serialized, &edu)
        .map_err(|e| AppError::internal(format!("failed to serialize edu: {e}")))?;

    let conf = config::get();
    if !should_send_to_remote_server(server, conf) {
        debug!("not sending reliable edu to denied server: {server}");
        return Ok(());
    }

    let outgoing_kind = OutgoingKind::Normal(server.to_owned());
    let event = SendingEventType::Edu(serialized);
    let keys = queue_requests(&[(&outgoing_kind, event.clone())]).await?;
    if keys.into_iter().next().is_some() {
        notify(outgoing_kind)?;
    }

    Ok(())
}

#[tracing::instrument]
pub async fn send_pdu_appservice(appservice_id: String, pdu_id: &EventId) -> AppResult<()> {
    let outgoing_kind = OutgoingKind::Appservice(appservice_id);
    let event = SendingEventType::Pdu(pdu_id.to_owned());
    let keys = queue_requests(&[(&outgoing_kind, event.clone())]).await?;
    if keys.into_iter().next().is_some() {
        notify(outgoing_kind)?;
    }

    Ok(())
}

#[cfg(feature = "unstable-msc4532")]
pub async fn send_presence_appservices(user: &UserId) -> AppResult<()> {
    let event = data::user::last_presence(user).await?;
    let mut event = serde_json::to_value(event)?;
    crate::user::presence::revised::project(user, &mut event["content"], true).await?;
    let bytes = serde_json::to_vec(&event)?;
    for (registration, disabled) in crate::appservice::list_all_registrations().await? {
        if disabled {
            continue;
        }
        let info: crate::appservice::RegistrationInfo = registration.try_into()?;
        if !info.registration.receive_ephemeral {
            continue;
        }
        if !appservice_may_receive_presence(&info, user).await? {
            continue;
        }
        let kind = OutgoingKind::Appservice(info.registration.id.clone());
        queue_requests(&[(&kind, SendingEventType::Edu(bytes.clone()))]).await?;
        notify(kind)?;
    }
    Ok(())
}

#[cfg(feature = "unstable-msc4532")]
async fn appservice_may_receive_presence(
    info: &crate::appservice::RegistrationInfo,
    user: &UserId,
) -> AppResult<bool> {
    if user.server_name() == config::server_name() && info.is_exclusive_user_match(user) {
        return Ok(true);
    }
    if user.server_name() != config::server_name() {
        if let Some((_, recipients)) = crate::user::presence::recipients::remote_set(user).await? {
            return Ok(recipients.iter().any(|recipient| {
                recipient.server_name() == config::server_name()
                    && info.is_exclusive_user_match(recipient)
            }));
        }
        for room in crate::user::presence::sharing::shared_rooms(user).await? {
            if room.members.iter().any(|member| {
                member.server_name() == config::server_name()
                    && info.is_exclusive_user_match(member)
            }) {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    Ok(crate::user::presence::sharing::recipients_of(user)
        .await?
        .iter()
        .any(|recipient| {
            recipient.server_name() == config::server_name()
                && info.is_exclusive_user_match(recipient)
        }))
}

/// Queued integrations must discard expired events, including on retries.
async fn integration_pdu(event_id: &EventId) -> AppResult<Option<crate::SnPduEvent>> {
    #[cfg(feature = "unstable-msc1763")]
    if crate::retention::was_expired(event_id).await? {
        return Ok(None);
    }
    let pdu = timeline::get_pdu(event_id).await?;
    #[cfg(feature = "unstable-msc1763")]
    if crate::retention::is_expired(
        &pdu.event_id,
        &pdu.room_id,
        pdu.state_key.as_deref(),
        pdu.origin_server_ts,
    )
    .await?
    {
        return Ok(None);
    }
    Ok(Some(pdu))
}

#[cfg(test)]
pub(crate) async fn send_events(
    kind: OutgoingKind,
    events: Vec<SendingEventType>,
    batch_id: i64,
) -> Result<Vec<OwnedEventId>, (OutgoingKind, AppError)> {
    send_events_at(kind, events, batch_id, UnixMillis::now()).await
}

#[tracing::instrument(skip(events, kind))]
async fn send_events_at(
    kind: OutgoingKind,
    events: Vec<SendingEventType>,
    batch_id: i64,
    origin_server_ts: UnixMillis,
) -> Result<Vec<OwnedEventId>, (OutgoingKind, AppError)> {
    let attempt = crate::observability::SendAttempt::start(&kind);
    let result = send_events_inner(kind, events, batch_id, origin_server_ts).await;
    attempt.finish(result.as_ref().err().map(|(_, error)| error));
    result
}

async fn send_events_inner(
    kind: OutgoingKind,
    events: Vec<SendingEventType>,
    batch_id: i64,
    origin_server_ts: UnixMillis,
) -> Result<Vec<OwnedEventId>, (OutgoingKind, AppError)> {
    match &kind {
        OutgoingKind::Appservice(id) => {
            let mut pdu_jsons = Vec::new();
            #[allow(unused_mut)]
            let mut ephemeral = Vec::new();
            for event in &events {
                match event {
                    SendingEventType::Pdu(event_id) => {
                        if let Some(pdu) = integration_pdu(event_id)
                            .await
                            .map_err(|e| (kind.clone(), e))?
                        {
                            pdu_jsons.push(pdu.to_room_event_without_transaction_id());
                        }
                    }
                    SendingEventType::Edu(bytes) => {
                        #[cfg(feature = "unstable-msc4532")]
                        if let Ok(event) = serde_json::from_slice::<
                            crate::core::events::presence::PresenceEvent,
                        >(bytes)
                        {
                            let registration = data::appservice::find_registration(id)
                                .await
                                .map_err(|e| (kind.clone(), e.into()))?;
                            if let Some(registration) = registration {
                                if registration.disabled {
                                    continue;
                                }
                                let info =
                                    crate::appservice::RegistrationInfo::try_from(registration)
                                        .map_err(|e| (kind.clone(), e))?;
                                if info.registration.receive_ephemeral
                                    && appservice_may_receive_presence(&info, &event.sender)
                                        .await
                                        .map_err(|e| (kind.clone(), e))?
                                {
                                    ephemeral.push(
                                        crate::core::appservice::event::EphemeralData::Presence(
                                            event,
                                        ),
                                    );
                                }
                            }
                        }
                        #[cfg(not(feature = "unstable-msc4532"))]
                        let _ = bytes;
                    }
                    SendingEventType::Flush => {}
                }
            }

            if pdu_jsons.is_empty() && ephemeral.is_empty() {
                return Ok(Vec::new());
            }
            let max_request = crate::sending::max_request();
            let permit = crate::observability::acquire_outbound_permit(&max_request).await;

            let registration = crate::appservice::get_registration(id)
                .await
                .map_err(|e| (kind.clone(), e))?
                .ok_or_else(|| {
                    (
                        kind.clone(),
                        AppError::internal(
                            "[Appservice] Could not load registration from database",
                        ),
                    )
                })?;
            let req_body = PushEventsReqBody {
                events: pdu_jsons.clone(),
                ephemeral,
                to_device: vec![],
            };

            let txn_id = &*general_purpose::URL_SAFE_NO_PAD.encode(utils::hash_keys(
                events.iter().filter_map(|e| match e {
                    SendingEventType::Edu(b) => Some(&**b),
                    SendingEventType::Pdu(b) => Some(b.as_bytes()),
                    SendingEventType::Flush => None,
                }),
            ));
            let request = push_events_request(
                registration.url.as_deref().unwrap_or_default(),
                txn_id,
                req_body,
            )
            .map_err(|e| (kind.clone(), e.into()))?
            .into_inner();
            let response = crate::appservice::send_request(registration, request)
                .await
                .map_err(|e| (kind.clone(), e))
                .and_then(|response| {
                    if response.status() == reqwest::StatusCode::OK {
                        Ok(Vec::new())
                    } else {
                        // Keep the durable transaction queued on a refused or
                        // unavailable appservice; receiving HTTP is not an ACK.
                        Err((
                            kind.clone(),
                            AppError::public(format!(
                                "Appservice transaction refused with HTTP {}",
                                response.status()
                            )),
                        ))
                    }
                });

            drop(permit);
            #[cfg(feature = "unstable-msc4532")]
            if response.is_ok()
                && let Err(error) = crate::user::presence::revised::delivery(&kind, true).await
            {
                warn!(?error, "appservice presence delivery recovery failed");
            }
            response
        }
        OutgoingKind::Push(user_id, pushkey) => {
            let mut pdus = Vec::new();

            for event in &events {
                match event {
                    SendingEventType::Pdu(event_id) => {
                        if let Some(pdu) = integration_pdu(event_id)
                            .await
                            .map_err(|e| (kind.clone(), e))?
                        {
                            pdus.push(pdu);
                        }
                    }
                    SendingEventType::Edu(_) => {
                        // Push gateways don't need EDUs (?)
                    }
                    SendingEventType::Flush => {}
                }
            }

            for pdu in pdus {
                // Redacted events are not notification targets (we don't send push for them)
                if pdu.unsigned.contains_key("redacted_because") {
                    continue;
                }
                if !crate::user::pusher::may_receive_push(user_id, &pdu)
                    .await
                    .map_err(|error| (kind.clone(), error))?
                {
                    continue;
                }
                let pusher = match data::user::pusher::get_pusher_registration(user_id, pushkey)
                    .await
                    .map_err(|e| {
                        (
                            OutgoingKind::Push(user_id.clone(), pushkey.clone()),
                            e.into(),
                        )
                    })? {
                    Some(pusher) => pusher,
                    None => continue,
                };

                let rules_for_user = crate::user::get_push_rules(user_id)
                    .await
                    .map_err(|e| (kind.clone(), e))?
                    .global;

                let notify_summary = crate::room::user::notify_summary(user_id, &pdu.room_id)
                    .await
                    .map_err(|e| (kind.clone(), e))?;

                let max_request = crate::sending::max_request();
                let permit = crate::observability::acquire_outbound_permit(&max_request).await;

                crate::user::pusher::send_push_notice(
                    user_id,
                    notify_summary.all_notification_count(),
                    &pusher,
                    rules_for_user,
                    &pdu,
                )
                .await
                .map_err(|e| (kind.clone(), e))?;

                drop(permit);
            }
            Ok(Vec::new())
        }
        OutgoingKind::Normal(server) => {
            let mut edu_jsons = Vec::new();
            let pdu_ids = events
                .iter()
                .filter_map(|event| match event {
                    SendingEventType::Pdu(id) => Some(id.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let pdu_jsons = pdu_batch::prepare(server, &pdu_ids)
                .await
                .map_err(|error| (kind.clone(), error))?;

            for event in &events {
                match event {
                    SendingEventType::Pdu(_) => {}
                    SendingEventType::Edu(edu) => {
                        if let Ok(raw) = serde_json::from_slice(edu) {
                            edu_jsons.push(raw);
                        }
                    }
                    SendingEventType::Flush => {} // flush only; no new content
                }
            }

            let txn_id = federation_batch_id(batch_id, &events);
            let request = send_message_request(
                &server.origin().await,
                &txn_id,
                SendMessageReqBody {
                    origin: config::get().server_name.to_owned(),
                    pdus: pdu_jsons,
                    edus: edu_jsons,
                    origin_server_ts,
                },
            )
            .map_err(|e| (kind.clone(), e.into()))?
            .into_inner();
            crate::sending::send_federation_request(server, request, None)
                .await
                .map_err(|e| (kind.clone(), e))?
                .json::<SendMessageResBody>()
                .await
                .map(|response| rejected_pdus(server, pdu_ids, response))
                .map_err(|e| (kind, e.into()))
        }
    }
}

fn federation_batch_id(batch_id: i64, events: &[SendingEventType]) -> String {
    let payload_hash =
        general_purpose::URL_SAFE_NO_PAD.encode(utils::hash_keys(events.iter().filter_map(|e| {
            match e {
                SendingEventType::Edu(b) => Some(&**b),
                SendingEventType::Pdu(b) => Some(b.as_bytes()),
                SendingEventType::Flush => None,
            }
        })));
    // A per-event retry has a new queue row; replaying an unacknowledged
    // transport attempt keeps its transaction identity.
    format!("{batch_id}-{payload_hash}")
}

/// A successful HTTP response may still explicitly reject individual room events.
fn rejected_pdus(
    server: &ServerName,
    sent: Vec<OwnedEventId>,
    response: SendMessageResBody,
) -> Vec<OwnedEventId> {
    sent.into_iter()
        .filter(|id| {
            if let Some(Err(reason)) = response.pdus.get(id) {
                warn!(%server, event_id = %id, %reason, "peer rejected outgoing PDU");
                true
            } else {
                false
            }
        })
        .collect()
}

#[tracing::instrument(skip(request))]
pub async fn send_federation_request(
    destination: &ServerName,
    request: reqwest::Request,
    timeout_secs: Option<u64>,
) -> AppResult<reqwest::Response> {
    let conf = crate::config::get();
    if !conf.federation.is_server_allowed(destination)
        || conf.is_forbidden_remote_server(destination)
    {
        return Err(AppError::public(format!(
            "Federation with server {destination} is not allowed by policy"
        )));
    }
    debug!("waiting for permit");
    let max_request = max_request();
    let permit = crate::observability::acquire_outbound_permit(&max_request).await;
    debug!("Got permit");
    let url = request.url().clone();
    let response = tokio::time::timeout(
        Duration::from_secs(timeout_secs.unwrap_or(2 * 60)),
        crate::federation::send_request(destination, request),
    )
    .await
    .map_err(|_| {
        crate::observability::federation_deadline();
        warn!("timeout waiting for server response of {}", url);
        AppError::public("timeout waiting for server response")
    })?;
    drop(permit);

    response
}

#[tracing::instrument(skip_all)]
pub async fn send_appservice_request<T>(
    registration: Registration,
    request: reqwest::Request,
) -> AppResult<T>
where
    T: for<'de> Deserialize<'de> + Debug,
{
    // let permit = acquire_request().await;
    let response = crate::appservice::send_request(registration, request).await?;
    // drop(permit);

    Ok(response.json().await?)
}

async fn delete_all_requests_for(outgoing_kind: &OutgoingKind) -> AppResult<()> {
    match outgoing_kind {
        OutgoingKind::Appservice(appservice_id) => {
            diesel::delete(
                outgoing_requests::table
                    .filter(outgoing_requests::kind.eq(outgoing_kind.name()))
                    .filter(outgoing_requests::appservice_id.eq(appservice_id)),
            )
            .execute(&mut crate::data::db())
            .await?;
        }
        OutgoingKind::Normal(server_id) => {
            diesel::delete(
                outgoing_requests::table
                    .filter(outgoing_requests::kind.eq(outgoing_kind.name()))
                    .filter(outgoing_requests::server_id.eq(server_id.as_str())),
            )
            .execute(&mut crate::data::db())
            .await?;
        }
        OutgoingKind::Push(user_id, pushkey) => {
            diesel::delete(
                outgoing_requests::table
                    .filter(outgoing_requests::kind.eq(outgoing_kind.name()))
                    .filter(outgoing_requests::user_id.eq(user_id.as_str()))
                    .filter(outgoing_requests::pushkey.eq(pushkey)),
            )
            .execute(&mut crate::data::db())
            .await?;
        }
    }

    Ok(())
}

async fn queue_requests(requests: &[(&OutgoingKind, SendingEventType)]) -> AppResult<Vec<i64>> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    // One call is one durable fanout: no destination becomes visible until all
    // chunks commit. Bound each statement well below PostgreSQL's bind limit.
    connect()
        .transaction::<_, AppError, _>(async |conn| {
            let mut ids: Vec<i64> = Vec::with_capacity(requests.len());
            for chunk in requests.chunks(512) {
                let rows = chunk
                    .iter()
                    .map(|(kind, event)| outgoing_request(kind, event))
                    .collect::<Vec<_>>();
                ids.extend(
                    diesel::insert_into(outgoing_requests::table)
                        .values(&rows)
                        .returning(outgoing_requests::id)
                        .get_results::<i64>(conn)
                        .await?,
                );
            }
            Ok(ids)
        })
        .await
}
async fn queue_request(outgoing_kind: &OutgoingKind, event: &SendingEventType) -> AppResult<i64> {
    queue_requests(&[(outgoing_kind, event.clone())])
        .await?
        .pop()
        .ok_or_else(|| AppError::internal("outgoing request insert returned no id"))
}

fn outgoing_request(
    outgoing_kind: &OutgoingKind,
    event: &SendingEventType,
) -> NewDbOutgoingRequest {
    let appservice_id = if let OutgoingKind::Appservice(service_id) = outgoing_kind {
        Some(service_id.clone())
    } else {
        None
    };
    let (user_id, pushkey) = if let OutgoingKind::Push(user_id, pushkey) = outgoing_kind {
        (Some(user_id.clone()), Some(pushkey.clone()))
    } else {
        (None, None)
    };
    let server_id = if let OutgoingKind::Normal(server_id) = outgoing_kind {
        Some(server_id.clone())
    } else {
        None
    };
    let (pdu_id, edu_json) = match event {
        SendingEventType::Pdu(pdu_id) => (Some(pdu_id.to_owned()), None),
        SendingEventType::Edu(edu_json) => (None, Some(edu_json.clone())),
        SendingEventType::Flush => (None, None),
    };
    NewDbOutgoingRequest {
        kind: outgoing_kind.name().to_owned(),
        appservice_id,
        user_id,
        pushkey,
        server_id,
        pdu_id,
        edu_json,
    }
}

#[cfg(test)]
async fn active_requests_for(
    outgoing_kind: &OutgoingKind,
) -> AppResult<Vec<(i64, SendingEventType)>> {
    Ok(active_batch(outgoing_kind).await?.0)
}

type PendingBatch = (Vec<(i64, SendingEventType)>, Option<guard::EduWindow>);

async fn active_batch(outgoing_kind: &OutgoingKind) -> AppResult<PendingBatch> {
    let mut query = outgoing_requests::table
        .filter(outgoing_requests::kind.eq(outgoing_kind.name()))
        .filter(outgoing_requests::state.eq("pending"))
        .into_boxed();

    // Add specific filters based on OutgoingKind
    match outgoing_kind {
        OutgoingKind::Appservice(appservice_id) => {
            query = query.filter(outgoing_requests::appservice_id.eq(appservice_id));
        }
        OutgoingKind::Normal(server_id) => {
            query = query.filter(outgoing_requests::server_id.eq(server_id.as_str()));
        }
        OutgoingKind::Push(user_id, pushkey) => {
            query = query
                .filter(outgoing_requests::user_id.eq(user_id.as_str()))
                .filter(outgoing_requests::pushkey.eq(pushkey));
        }
    }

    let rows = query
        .order_by(outgoing_requests::id.asc())
        .load::<DbOutgoingRequest>(&mut crate::data::db())
        .await?;
    let snapshot = rows
        .last()
        .and_then(|row| row.data.as_deref())
        .map(guard::EduWindow::decode)
        .transpose()?
        .flatten();
    let list = rows
        .into_iter()
        .map(|r| {
            if let Some(value) = r.edu_json {
                (r.id, SendingEventType::Edu(value))
            } else if let Some(pdu_id) = r.pdu_id {
                (r.id, SendingEventType::Pdu(pdu_id))
            } else {
                (r.id, SendingEventType::Flush)
            }
        })
        .collect();

    Ok((list, snapshot))
}

/// Distinct destinations with queued or unacknowledged requests whose
/// persisted exponential backoff window has elapsed.
///
/// The periodic sweep in the sending guard uses this to recover requests
/// whose wakeup was dropped because the wakeup queue was full, as well as
/// requests left queued by a previous process, without waking destinations
/// that are still backing off across instances.
async fn queued_kinds() -> AppResult<Vec<OutgoingKind>> {
    queued_kinds_with_leases(false).await
}

async fn queued_kinds_with_leases(include_leased: bool) -> AppResult<Vec<OutgoingKind>> {
    #[derive(QueryableByName)]
    struct QueuedKindRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        kind: String,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        appservice_id: Option<String>,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        user_id: Option<OwnedUserId>,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        pushkey: Option<String>,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        server_id: Option<OwnedServerName>,
    }

    let rows = diesel::sql_query(
        "WITH clock AS ( \
             SELECT (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint AS now_ms \
         ) \
         SELECT DISTINCT \
             r.kind, \
             r.appservice_id, \
             r.user_id, \
             r.pushkey, \
             r.server_id \
         FROM outgoing_requests r \
         CROSS JOIN clock c \
         LEFT JOIN outgoing_destination_leases l \
           ON l.destination_key = CASE r.kind \
               WHEN 'normal' THEN 'normal:' || r.server_id \
               WHEN 'appservice' THEN 'appservice:' || r.appservice_id \
               WHEN 'push' THEN 'push:' || octet_length(r.user_id)::text || ':' || r.user_id || ':' || r.pushkey \
           END \
         WHERE ( \
             r.last_failed_at IS NULL \
             OR r.last_failed_at + LEAST( \
                    86400000::bigint, \
                    30000::bigint \
                        * LEAST(GREATEST(r.retry_count, 0), 54)::bigint \
                        * LEAST(GREATEST(r.retry_count, 0), 54)::bigint \
                ) <= c.now_ms \
         ) \
           AND ( \
               $1 OR l.lease_until IS NULL \
               OR l.lease_until <= c.now_ms \
           ) \
           AND ( \
               l.last_failed_at IS NULL \
               OR l.last_failed_at + LEAST( \
                      86400000::bigint, \
                      30000::bigint \
                          * LEAST(GREATEST(l.retry_count, 0), 54)::bigint \
                          * LEAST(GREATEST(l.retry_count, 0), 54)::bigint \
                  ) <= c.now_ms \
           ) \
           AND NOT EXISTS ( \
               SELECT 1 \
               FROM outgoing_requests p \
               WHERE p.state = 'pending' \
                 AND p.kind = r.kind \
                 AND p.server_id IS NOT DISTINCT FROM r.server_id \
                 AND p.appservice_id IS NOT DISTINCT FROM r.appservice_id \
                 AND p.user_id IS NOT DISTINCT FROM r.user_id \
                 AND p.pushkey IS NOT DISTINCT FROM r.pushkey \
                 AND p.last_failed_at IS NOT NULL \
                 AND p.last_failed_at + LEAST( \
                         86400000::bigint, \
                         30000::bigint \
                             * LEAST(GREATEST(p.retry_count, 0), 54)::bigint \
                             * LEAST(GREATEST(p.retry_count, 0), 54)::bigint \
                     ) > c.now_ms \
           )",
    )
    .bind::<diesel::sql_types::Bool, _>(include_leased)
    .load::<QueuedKindRow>(&mut crate::data::db())
    .await?;

    Ok(rows
        .into_iter()
        .filter_map(|row| match row.kind.as_str() {
            "appservice" => row.appservice_id.map(OutgoingKind::Appservice),
            "push" => row
                .user_id
                .zip(row.pushkey)
                .map(|(user_id, pushkey)| OutgoingKind::Push(user_id, pushkey)),
            "normal" => row.server_id.map(OutgoingKind::Normal),
            _ => None,
        })
        .collect())
}

/// Load up to `limit` queued (not yet active) requests for a destination,
/// oldest first. The limit is applied in SQL so a large backlog for one
/// destination is never fully materialized into memory.
async fn queued_requests(
    outgoing_kind: &OutgoingKind,
    limit: usize,
) -> AppResult<Vec<(i64, SendingEventType)>> {
    let mut query = outgoing_requests::table
        .filter(outgoing_requests::kind.eq(outgoing_kind.name()))
        // Exclude already active requests (state="pending" means being processed)
        .filter(outgoing_requests::state.ne("pending"))
        .filter(diesel::dsl::sql::<diesel::sql_types::Bool>(
            "(state <> 'pdu_retry' OR last_failed_at IS NULL OR last_failed_at + \
             LEAST(86400000::bigint, 30000::bigint * LEAST(retry_count, 54) * LEAST(retry_count, 54)) \
             <= (extract(epoch from clock_timestamp()) * 1000)::bigint)",
        ))
        .order_by(outgoing_requests::id.asc())
        .limit(limit as i64)
        .into_boxed();

    // Add specific filters based on OutgoingKind
    match outgoing_kind {
        OutgoingKind::Appservice(appservice_id) => {
            query = query.filter(outgoing_requests::appservice_id.eq(appservice_id));
        }
        OutgoingKind::Normal(server_id) => {
            query = query.filter(outgoing_requests::server_id.eq(server_id.as_str()));
        }
        OutgoingKind::Push(user_id, pushkey) => {
            query = query
                .filter(outgoing_requests::user_id.eq(user_id.as_str()))
                .filter(outgoing_requests::pushkey.eq(pushkey));
        }
    }

    Ok(query
        .load::<DbOutgoingRequest>(&mut crate::data::db())
        .await?
        .into_iter()
        .map(|r| {
            if let Some(value) = r.edu_json {
                (r.id, SendingEventType::Edu(value))
            } else if let Some(pdu_id) = r.pdu_id {
                (r.id, SendingEventType::Pdu(pdu_id))
            } else {
                (r.id, SendingEventType::Flush)
            }
        })
        .collect())
}
/// Atomically claim queued requests for one sending transaction while verifying
/// that `lease` is still actively owned by this worker.
///
/// Returns `Ok(None)` if the destination lease expired or was preempted before
/// rows could be claimed.
async fn claim_queued_requests_for_lease(
    lease: &data::sending::DestinationLease,
    events: &[(i64, SendingEventType)],
) -> AppResult<Option<Vec<(i64, SendingEventType)>>> {
    if events.is_empty() {
        return Ok(Some(Vec::new()));
    }
    connect()
        .transaction::<_, AppError, _>(async |conn| {
            if !data::sending::verify_destination_lease_in_tx(conn, lease).await? {
                return Ok(None);
            }
            let mut claimed = Vec::with_capacity(events.len());
            for (id, event) in events {
                let value = if let SendingEventType::Edu(value) = event {
                    &**value
                } else {
                    &[]
                };
                let updated = diesel::update(
                    outgoing_requests::table
                        .find(id)
                        .filter(outgoing_requests::state.ne("pending")),
                )
                .set((
                    outgoing_requests::data.eq(value),
                    outgoing_requests::state.eq("pending"),
                ))
                .execute(conn)
                .await?;
                if updated == 1 {
                    claimed.push((*id, event.clone()));
                }
            }

            Ok(Some(claimed))
        })
        .await
}

/// Atomically claim queued requests for one sending transaction.
///
/// A request may be claimed or deleted after it is selected. Only return
/// events whose queued row still existed and transitioned to `pending`, so
/// concurrent recovery cannot send an already-completed request.
#[cfg(test)]
async fn claim_queued_requests(
    events: &[(i64, SendingEventType)],
) -> AppResult<Vec<(i64, SendingEventType)>> {
    connect()
        .transaction::<_, AppError, _>(async |conn| {
            let mut claimed = Vec::with_capacity(events.len());
            for (id, event) in events {
                let value = if let SendingEventType::Edu(value) = event {
                    &**value
                } else {
                    &[]
                };
                let updated = diesel::update(
                    outgoing_requests::table
                        .find(id)
                        .filter(outgoing_requests::state.ne("pending")),
                )
                .set((
                    outgoing_requests::data.eq(value),
                    outgoing_requests::state.eq("pending"),
                ))
                .execute(conn)
                .await?;
                if updated == 1 {
                    claimed.push((*id, event.clone()));
                }
            }

            Ok(claimed)
        })
        .await
}

/// This does not return a full `Pdu` it is only to satisfy palpo's types.
///
/// Strips internal and sender-only fields (`event_sn`, `transaction_id`, MSC4140's
/// `delay_id`) and conditionally removes `event_id` based on the room version. Room
/// versions V1/V2 require `event_id` in the federation format; V3+ derive it from the
/// event hash.
#[tracing::instrument]
pub async fn convert_to_outgoing_federation_event(
    pdu_json: CanonicalJsonObject,
) -> Box<RawJsonValue> {
    // Determine room version to decide whether to strip event_id.
    // V1/V2 require event_id in federation format; V3+ derive it from content hash.
    // For v12 events the JSON may not contain room_id (the create event in v12
    // intentionally has no room_id and other events are looked up via the
    // event_id stored elsewhere), so fall back to looking up room_id from the
    // events table by event_id when the JSON doesn't have one.
    let mut room_version = None;
    if let Some(r) = pdu_json
        .get("room_id")
        .and_then(|v| v.as_str())
        .and_then(|r| <&RoomId>::try_from(r).ok())
    {
        room_version = crate::room::get_version(r).await.ok();
    }
    if room_version.is_none() {
        // Fall back: look up room_id by the event's id from the DB.
        room_version = async {
            let event_id_str = pdu_json.get("event_id").and_then(|v| v.as_str())?;
            let event_id = <&crate::core::identifiers::EventId>::try_from(event_id_str).ok()?;
            let db_event = crate::data::room::DbEvent::get_by_id(event_id).await.ok()?;
            crate::room::get_version(&db_event.room_id).await.ok()
        }
        .await;
    }

    federation_event_with_version(pdu_json, room_version.as_ref())
}

fn federation_event_with_version(
    mut pdu_json: CanonicalJsonObject,
    room_version: Option<&crate::core::RoomVersionId>,
) -> Box<RawJsonValue> {
    crate::event::sanitize_federation_unsigned(&mut pdu_json);
    match room_version {
        Some(room_version) => {
            crate::federation::maybe_strip_event_id(&mut pdu_json, room_version);
        }
        None => {
            warn!(
                room_id = ?pdu_json.get("room_id"),
                event_id = ?pdu_json.get("event_id"),
                event_type = ?pdu_json.get("type"),
                "room version lookup failed, keeping event_id to avoid V1/V2 breakage"
            );
        }
    }

    pdu_json.remove("event_sn");

    to_raw_value(&pdu_json).expect("CanonicalJson is valid serde_json::Value")
}

pub(crate) fn reqwest_client_builder(config: &ServerConfig) -> AppResult<reqwest::ClientBuilder> {
    let mut reqwest_client_builder = reqwest::Client::builder()
        .pool_idle_timeout(Some(Duration::from_millis(config.request_idle_timeout)))
        .pool_max_idle_per_host(config.request_idle_per_host.into())
        .connect_timeout(Duration::from_millis(config.request_conn_timeout))
        .read_timeout(Duration::from_millis(config.request_timeout))
        .timeout(Duration::from_millis(config.request_total_timeout));

    if config.allow_invalid_tls_certificates {
        tracing::warn!(
            "building HTTP client with TLS validation disabled \
             (allow_invalid_tls_certificates=true); outbound requests are MITM-able"
        );
        reqwest_client_builder = reqwest_client_builder.danger_accept_invalid_certs(true);
    }

    if let Some(ref proxy_config) = config.proxy
        && let Some(proxy) = proxy_config.to_proxy()?
    {
        reqwest_client_builder = reqwest_client_builder.proxy(proxy);
    }

    Ok(reqwest_client_builder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FederationConfig;

    #[tokio::test]
    #[ignore = "requires an empty dedicated PostgreSQL database"]
    async fn review_queue_batch_is_atomic_and_preserves_payloads() {
        crate::test_database::init();
        assert!(queue_requests(&[]).await.unwrap().is_empty());
        let user = UserId::parse("@push:batch.example").unwrap();
        let requests = (0..600)
            .map(|index| match index % 3 {
                0 => (
                    OutgoingKind::Normal(format!("peer{index}.example").try_into().unwrap()),
                    SendingEventType::Pdu(format!("$event{index}").try_into().unwrap()),
                ),
                1 => (
                    OutgoingKind::Appservice(format!("app{index}")),
                    SendingEventType::Edu(format!("{{\"index\":{index}}}").into_bytes()),
                ),
                _ => (
                    OutgoingKind::Push(user.clone(), format!("key{index}")),
                    SendingEventType::Flush,
                ),
            })
            .collect::<Vec<_>>();
        let mut references = requests
            .iter()
            .map(|(kind, event)| (kind, event.clone()))
            .collect::<Vec<_>>();
        // This row is in the second INSERT. The first chunk must roll back
        // too, and a retry must not create duplicate fanout destinations.
        let failure = OutgoingKind::Normal("fail.example".try_into().unwrap());
        references.push((&failure, SendingEventType::Flush));
        let mut connection = crate::data::connect();
        diesel::sql_query(
            "CREATE FUNCTION reject_review_fanout() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN IF NEW.server_id = 'fail.example' THEN RAISE EXCEPTION 'injected fanout failure'; END IF;
             RETURN NEW; END $$",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        diesel::sql_query("CREATE TRIGGER reject_review_fanout BEFORE INSERT ON outgoing_requests FOR EACH ROW EXECUTE FUNCTION reject_review_fanout()")
            .execute(&mut connection).await.unwrap();
        assert!(queue_requests(&references).await.is_err());
        assert_eq!(
            outgoing_requests::table
                .count()
                .get_result::<i64>(&mut connection)
                .await
                .unwrap(),
            0,
        );
        references.pop();
        let ids = queue_requests(&references).await.unwrap();
        assert_eq!(ids.len(), requests.len());
        assert_eq!(
            ids.iter().collect::<std::collections::HashSet<_>>().len(),
            ids.len()
        );
        let rows = outgoing_requests::table
            .filter(outgoing_requests::id.eq_any(&ids))
            .load::<DbOutgoingRequest>(&mut connection)
            .await
            .unwrap();
        assert_eq!(rows.len(), requests.len());
        for index in 0..600 {
            // Expectations come from the fixture, independently of the row
            // builder used by production inserts.
            let (kind, appservice, user_id, pushkey, server, pdu, edu) = match index % 3 {
                0 => (
                    "normal",
                    None,
                    None,
                    None,
                    Some(format!("peer{index}.example")),
                    Some(format!("$event{index}")),
                    None,
                ),
                1 => (
                    "appservice",
                    Some(format!("app{index}")),
                    None,
                    None,
                    None,
                    None,
                    Some(format!("{{\"index\":{index}}}").into_bytes()),
                ),
                _ => (
                    "push",
                    None,
                    Some(user.to_string()),
                    Some(format!("key{index}")),
                    None,
                    None,
                    None,
                ),
            };
            assert_eq!(
                rows.iter()
                    .filter(|row| {
                        row.kind == kind
                            && row.appservice_id == appservice
                            && row.user_id.as_ref().map(ToString::to_string) == user_id
                            && row.pushkey == pushkey
                            && row.server_id.as_ref().map(ToString::to_string) == server
                            && row.pdu_id.as_ref().map(ToString::to_string) == pdu
                            && row.edu_json == edu
                            && row.state == "created"
                    })
                    .count(),
                1
            );
        }
        let single = queue_request(&failure, &SendingEventType::Flush).await;
        assert!(single.is_err());
        assert_eq!(
            outgoing_requests::table
                .count()
                .get_result::<i64>(&mut connection)
                .await
                .unwrap(),
            600
        );
        diesel::sql_query("DROP TRIGGER reject_review_fanout ON outgoing_requests")
            .execute(&mut connection)
            .await
            .unwrap();
        let single = queue_request(&failure, &SendingEventType::Flush)
            .await
            .unwrap();
        assert!(!ids.contains(&single));
        assert_eq!(
            outgoing_requests::table
                .count()
                .get_result::<i64>(&mut connection)
                .await
                .unwrap(),
            601
        );
    }

    #[tokio::test]
    #[ignore = "run alone: installs process-global configuration"]
    async fn federation_send_with_one_permit_makes_progress_and_returns_permits() {
        let conf = serde_json::from_value(serde_json::json!({
            "server_name":"permit-test.example", "db":{"url":"unused"},
            "max_concurrent_requests":1, "federation":{"enable":true},
            "ip_range_denylist":["127.0.0.0/8"]
        }))
        .unwrap();
        config::CONFIG.set(conf).expect("run alone");
        // An explicit IP/port avoids discovery I/O. Federation policy permits
        // this destination, then the URL guard rejects loopback *after* the
        // transport acquires its permit. With the old outer permit, even the
        // first request deadlocks instead of reaching that error.
        let remote: OwnedServerName = "127.0.0.1:25499".try_into().unwrap();
        let sends = (0..8).map(|_| {
            send_events(
                OutgoingKind::Normal(remote.clone()),
                vec![SendingEventType::Flush],
                1,
            )
        });
        let results = tokio::time::timeout(
            Duration::from_secs(2),
            futures_util::future::join_all(sends),
        )
        .await
        .expect("a single permit must not deadlock");
        assert!(results.iter().all(Result::is_err));
        assert_eq!(max_request().available_permits(), 1);
    }

    #[tokio::test]
    async fn full_wakeup_queue_drops_wakeups_but_closed_queue_fails() {
        let (sender, mut receiver) = mpsc::channel(1);
        let kind = OutgoingKind::Appservice("test".to_owned());

        notify_sender(&sender, kind.clone()).unwrap();
        notify_sender(&sender, kind.clone()).unwrap();

        assert_eq!(
            receiver.recv().await.expect("first wakeup stays queued"),
            kind
        );
        notify_sender(&sender, kind.clone()).unwrap();

        drop(receiver);
        assert!(notify_sender(&sender, kind).is_err());
    }

    #[test]
    fn outbound_federation_target_respects_self_allow_and_deny_rules() {
        let own_server = OwnedServerName::try_from("palpo.example").unwrap();
        let remote = OwnedServerName::try_from("remote.example").unwrap();
        let denied = OwnedServerName::try_from("blocked.example").unwrap();

        let default_federation = FederationConfig::default();
        assert!(should_send_federation_target(
            &remote,
            &own_server,
            &default_federation
        ));
        assert!(!should_send_federation_target(
            &own_server,
            &own_server,
            &default_federation
        ));

        let denied_federation = FederationConfig {
            denied_servers: vec!["blocked.example".parse().unwrap()],
            ..FederationConfig::default()
        };
        assert!(!should_send_federation_target(
            &denied,
            &own_server,
            &denied_federation
        ));

        let allow_only = FederationConfig {
            allowed_servers: Some(vec!["*.example".parse().unwrap()]),
            ..FederationConfig::default()
        };
        assert!(should_send_federation_target(
            &remote,
            &own_server,
            &allow_only
        ));
        assert!(!should_send_federation_target(
            &OwnedServerName::try_from("elsewhere.test").unwrap(),
            &own_server,
            &allow_only
        ));
    }

    #[test]
    fn outbound_acl_filter_delivers_acl_transition_to_affected_server_then_blocks_subsequent_events()
     {
        use crate::core::events::room::server_acl::RoomServerAclEventContent;

        let hs2 = ServerName::parse("hs2").unwrap();
        let ban_hs2: RoomServerAclEventContent = serde_json::from_value(serde_json::json!({
            "allow": ["*"],
            "deny": ["hs2"],
            "allow_ip_literals": true,
        }))
        .unwrap();
        let allow_all: RoomServerAclEventContent = serde_json::from_value(serde_json::json!({
            "allow": ["*"],
            "deny": [],
            "allow_ip_literals": true,
        }))
        .unwrap();

        // 1. Initial ACL event banning hs2 must still be delivered to hs2 (before_acl = None).
        assert!(server_allowed_for_pdu_delivery(
            &hs2,
            true,
            None,
            Some(&ban_hs2),
        ));

        // 2. Subsequent regular timeline/state events after hs2 is banned must NOT be delivered.
        assert!(!server_allowed_for_pdu_delivery(
            &hs2,
            false,
            None,
            Some(&ban_hs2),
        ));

        // 3. Another ACL update while hs2 remains banned in both before and current state stays
        //    blocked.
        assert!(!server_allowed_for_pdu_delivery(
            &hs2,
            true,
            Some(&ban_hs2),
            Some(&ban_hs2),
        ));

        // 4. An ACL update that unbans hs2 is delivered to hs2.
        assert!(server_allowed_for_pdu_delivery(
            &hs2,
            true,
            Some(&ban_hs2),
            Some(&allow_all),
        ));
    }
}
