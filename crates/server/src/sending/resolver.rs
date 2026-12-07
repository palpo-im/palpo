use std::error::Error as StdError;
use std::future::{self, Future};
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, RwLock};

use futures_util::FutureExt;
use hyper_util::client::legacy::connect::dns::{GaiResolver, Name as HyperName};
use ipaddress::IPAddress;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tower_service::Service as TowerService;

use crate::TlsNameMap;

pub const MXC_LENGTH: usize = 32;
pub const DEVICE_ID_LENGTH: usize = 10;
pub const TOKEN_LENGTH: usize = 32;
pub const SESSION_ID_LENGTH: usize = 32;
pub const AUTO_GEN_PASSWORD_LENGTH: usize = 15;
pub const RANDOM_USER_ID_LENGTH: usize = 10;

enum CidrDenylistPolicy {
    Disabled,
    GlobalConfig,
    Explicit(Arc<[IPAddress]>),
}

enum OverrideSource {
    Map(Arc<RwLock<TlsNameMap>>),
    ScopedTaskLocal,
}

#[derive(Clone, Debug)]
struct ScopedSrvOverride {
    host: String,
    port: u16,
    ips: Arc<[IpAddr]>,
}

tokio::task_local! {
    static SCOPED_SRV_OVERRIDE: ScopedSrvOverride;
}

pub(crate) async fn with_scoped_srv_override<F: Future>(
    host: String,
    port: u16,
    ips: Arc<[IpAddr]>,
    fut: F,
) -> F::Output {
    let state = ScopedSrvOverride { host, port, ips };
    SCOPED_SRV_OVERRIDE.scope(state, fut).await
}

pub struct Resolver {
    inner: GaiResolver,
    overrides: OverrideSource,
    cidr_policy: CidrDenylistPolicy,
}

impl Resolver {
    pub fn new(overrides: Arc<RwLock<TlsNameMap>>) -> Self {
        Resolver {
            inner: GaiResolver::new(),
            overrides: OverrideSource::Map(overrides),
            cidr_policy: CidrDenylistPolicy::Disabled,
        }
    }

    /// Build a resolver that filters out any addresses that fall inside the
    /// configured `ip_range_denylist`. This protects outbound HTTP from SSRF
    /// to internal/loopback/link-local addresses, including DNS-rebinding
    /// attempts where a public hostname resolves to a private IP.
    ///
    /// Note: IP-literal hosts skip DNS resolution entirely, so callers must
    /// pre-validate IP-literal URLs (see `crate::utils::url_guard`).
    pub fn new_with_cidr_denylist(overrides: Arc<RwLock<TlsNameMap>>) -> Self {
        Resolver {
            inner: GaiResolver::new(),
            overrides: OverrideSource::Map(overrides),
            cidr_policy: CidrDenylistPolicy::GlobalConfig,
        }
    }

    pub(crate) fn new_with_denied_cidrs(
        overrides: Arc<RwLock<TlsNameMap>>,
        denied: Arc<[IPAddress]>,
    ) -> Self {
        Resolver {
            inner: GaiResolver::new(),
            overrides: OverrideSource::Map(overrides),
            cidr_policy: CidrDenylistPolicy::Explicit(denied),
        }
    }

    pub(crate) fn new_scoped_srv_with_denied_cidrs(denied: Arc<[IPAddress]>) -> Self {
        Resolver {
            inner: GaiResolver::new(),
            overrides: OverrideSource::ScopedTaskLocal,
            cidr_policy: CidrDenylistPolicy::Explicit(denied),
        }
    }
}

fn filter_denied_addrs(addrs: Addrs) -> Addrs {
    filter_denied_addrs_with(addrs, crate::config::cidr_range_denylist())
}

pub(crate) fn filter_denied_addrs_with(addrs: Addrs, denied: &[IPAddress]) -> Addrs {
    if denied.is_empty() {
        return addrs;
    }
    let allowed: Vec<SocketAddr> = addrs
        .filter(|addr| crate::config::ip_is_allowed_by_cidrs(addr.ip(), denied))
        .collect();
    Box::new(allowed.into_iter())
}

impl Resolve for Resolver {
    fn resolve(&self, name: Name) -> Resolving {
        let overridden = match &self.overrides {
            OverrideSource::Map(overrides) => overrides
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(name.as_str())
                .and_then(|(override_ips, port)| {
                    if override_ips.is_empty() {
                        None
                    } else {
                        let addrs: Vec<SocketAddr> = override_ips
                            .iter()
                            .map(|ip| SocketAddr::new(*ip, *port))
                            .collect();
                        let addrs: Addrs = Box::new(addrs.into_iter());
                        Some(Box::pin(future::ready(Ok(addrs))) as Resolving)
                    }
                }),
            OverrideSource::ScopedTaskLocal => SCOPED_SRV_OVERRIDE
                .try_with(|scoped| {
                    if name.as_str() == scoped.host {
                        let addrs: Vec<SocketAddr> = scoped
                            .ips
                            .iter()
                            .map(|ip| SocketAddr::new(*ip, scoped.port))
                            .collect();
                        let addrs: Addrs = Box::new(addrs.into_iter());
                        Some(Box::pin(future::ready(Ok(addrs))) as Resolving)
                    } else {
                        None
                    }
                })
                .ok()
                .flatten(),
        };

        let resolving: Resolving = overridden.unwrap_or_else(|| {
            let this = &mut self.inner.clone();
            Box::pin(
                TowerService::<HyperName>::call(
                    this,
                    // Beautiful hack, please remove this in the future.
                    HyperName::from_str(name.as_str())
                        .expect("reqwest Name is just wrapper for hyper-util Name"),
                )
                .map(|result| {
                    result
                        .map(|addrs| -> Addrs { Box::new(addrs) })
                        .map_err(|err| -> Box<dyn StdError + Send + Sync> { Box::new(err) })
                }),
            )
        });

        match &self.cidr_policy {
            CidrDenylistPolicy::Disabled => resolving,
            CidrDenylistPolicy::GlobalConfig => Box::pin(async move {
                let addrs = resolving.await?;
                Ok(filter_denied_addrs(addrs))
            }),
            CidrDenylistPolicy::Explicit(denied) => {
                let denied = denied.clone();
                Box::pin(async move {
                    let addrs = resolving.await?;
                    Ok(filter_denied_addrs_with(addrs, &denied))
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, RwLock};
    use std::time::{Duration, Instant};

    use ipaddress::IPAddress;
    use reqwest::dns::{Name, Resolve};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use url::Url;

    use super::{Resolver, filter_denied_addrs_with};
    use crate::config::{
        ServerConfig, default_ip_range_denylist, ip_is_allowed_by_cidrs, parse_cidr_range_denylist,
    };
    use crate::core::identifiers::OwnedServerName;
    use crate::utils::url_guard::ensure_ip_literal_host_allowed_with;
    use crate::{
        DEFAULT_DISCOVERY_CACHE_CAPACITY, DestType, DestinationResponse, FedDest,
        TLS_NAME_OVERRIDE, TlsNameMap, WellKnownMap, apply_srv_override_with,
    };

    fn ensure_default_test_config() {
        let conf: ServerConfig = serde_json::from_value(json!({
            "server_name": "outbound-review.example",
            "db": { "url": "postgres://unused" },
            "http_client": { "federation_retries": 0 }
        }))
        .expect("default test ServerConfig must deserialize");
        let _ = crate::config::CONFIG.set(conf);
    }

    fn config_with_denylist(denylist: Vec<String>) -> ServerConfig {
        serde_json::from_value(json!({
            "server_name": "outbound-review.example",
            "db": { "url": "postgres://unused" },
            "ip_range_denylist": denylist,
            "http_client": { "federation_retries": 0 },
            "request_conn_timeout": 1500,
            "request_timeout": 1500,
            "request_total_timeout": 2000
        }))
        .expect("test ServerConfig must deserialize")
    }

    struct OverrideCleanup<'a> {
        hosts: &'a [&'a str],
        servers: Vec<OwnedServerName>,
    }

    impl Drop for OverrideCleanup<'_> {
        fn drop(&mut self) {
            if let Ok(mut guard) = TLS_NAME_OVERRIDE.write() {
                for host in self.hosts {
                    guard.remove(*host);
                }
            }
            if let Ok(mut cache) = crate::ACTUAL_DESTINATION_CACHE.write() {
                for server in &self.servers {
                    cache.remove(server);
                }
            }
        }
    }

    #[tokio::test]
    async fn review_outbound_cidr_ipv4_mapped_fail_closed_and_srv_override() {
        ensure_default_test_config();

        // 1. Default denylist rejects loopback, unspecified, link-local, IPv4-mapped IPv6, NAT64,
        //    6to4, discard-only, and broadcast while allowing public IPv4 and public IPv6.
        let default_cidrs =
            parse_cidr_range_denylist(&default_ip_range_denylist()).expect("default CIDRs parse");

        let rejected_by_default = [
            "127.0.0.1",
            "0.0.0.0",
            "169.254.169.254",
            "::1",
            "::",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::7f00:1",
            "64:ff9b:1::1",
            "2002:7f00:0001::1",
            "100::1",
            "255.255.255.255",
        ];
        for raw_ip in rejected_by_default {
            let ip: IpAddr = raw_ip.parse().expect("fixture IP parses");
            assert!(
                !ip_is_allowed_by_cidrs(ip, &default_cidrs),
                "default denylist must reject {raw_ip}"
            );
            let url_host = match ip {
                IpAddr::V4(v4) => format!("http://{v4}:8448/"),
                IpAddr::V6(v6) => format!("http://[{v6}]:8448/"),
            };
            let url = Url::parse(&url_host).expect("IP literal URL parses");
            assert!(
                ensure_ip_literal_host_allowed_with(&url, &default_cidrs).is_err(),
                "url_guard must reject {url_host} under default denylist"
            );
            let mut filtered = filter_denied_addrs_with(
                Box::new(std::iter::once(SocketAddr::new(ip, 8448))),
                &default_cidrs,
            );
            assert!(
                filtered.next().is_none(),
                "Resolver filter must reject {raw_ip} under default denylist"
            );
        }

        for public_ip in ["1.1.1.1", "2606:4700:4700::1111"] {
            let ip: IpAddr = public_ip.parse().expect("public IP parses");
            assert!(
                ip_is_allowed_by_cidrs(ip, &default_cidrs),
                "default denylist must allow {public_ip}"
            );
            let url_host = match ip {
                IpAddr::V4(v4) => format!("https://{v4}:8448/"),
                IpAddr::V6(v6) => format!("https://[{v6}]:8448/"),
            };
            let url = Url::parse(&url_host).expect("public IP URL parses");
            assert!(
                ensure_ip_literal_host_allowed_with(&url, &default_cidrs).is_ok(),
                "url_guard must allow {url_host}"
            );
            let mut filtered = filter_denied_addrs_with(
                Box::new(std::iter::once(SocketAddr::new(ip, 8448))),
                &default_cidrs,
            );
            assert_eq!(filtered.next(), Some(SocketAddr::new(ip, 8448)));
        }

        // 2. Custom IPv4-only denylist (["10.0.0.0/8"]) still blocks IPv4-mapped IPv6 (and NAT64 /
        //    6to4 embedding 10.0.0.1) in both url_guard and Resolver.
        let custom_v4_only: Arc<[IPAddress]> =
            parse_cidr_range_denylist(&["10.0.0.0/8".to_owned()])
                .expect("custom CIDR parses")
                .into();
        let mapped_private_url = Url::parse("http://[::ffff:10.0.0.1]:8448/").unwrap();
        assert!(
            ensure_ip_literal_host_allowed_with(&mapped_private_url, &custom_v4_only).is_err(),
            "IPv4-only denylist must block IPv4-mapped IPv6 URL literal"
        );
        for embedded_ten in ["::ffff:10.0.0.1", "64:ff9b::a00:1", "2002:0a00:0001::1"] {
            let ip: IpAddr = embedded_ten.parse().unwrap();
            assert!(
                !ip_is_allowed_by_cidrs(ip, &custom_v4_only),
                "IPv4-only denylist must block {embedded_ten}"
            );
            let local_overrides = Arc::new(RwLock::new(TlsNameMap::new()));
            local_overrides
                .write()
                .unwrap()
                .insert("mapped-ten.example".to_owned(), (vec![ip], 8448));
            let resolver = Resolver::new_with_denied_cidrs(local_overrides, custom_v4_only.clone());
            let mut resolved = resolver
                .resolve("mapped-ten.example".parse::<Name>().unwrap())
                .await
                .unwrap();
            assert!(
                resolved.next().is_none(),
                "Resolver with IPv4-only denylist must reject {embedded_ten}"
            );
        }

        // 3. Empty denylist ([]) still permits loopback (127.0.0.1, [::1]) for Complement.
        let empty_cidrs: Arc<[IPAddress]> = Vec::<IPAddress>::new().into();
        for loopback in ["http://127.0.0.1:8448/", "http://[::1]:8448/"] {
            let url = Url::parse(loopback).unwrap();
            assert!(
                ensure_ip_literal_host_allowed_with(&url, &empty_cidrs).is_ok(),
                "empty denylist must allow {loopback}"
            );
        }
        for loopback_ip in ["127.0.0.1", "::1"] {
            let ip: IpAddr = loopback_ip.parse().unwrap();
            assert!(ip_is_allowed_by_cidrs(ip, &empty_cidrs));
            let local_overrides = Arc::new(RwLock::new(TlsNameMap::new()));
            local_overrides
                .write()
                .unwrap()
                .insert("complement.local".to_owned(), (vec![ip], 8448));
            let resolver = Resolver::new_with_denied_cidrs(local_overrides, empty_cidrs.clone());
            let mut resolved = resolver
                .resolve("complement.local".parse::<Name>().unwrap())
                .await
                .unwrap();
            assert_eq!(resolved.next(), Some(SocketAddr::new(ip, 8448)));
        }

        // 4. SRV resolution admission + TLS_NAME_OVERRIDE honored by federation_client() and
        //    Resolver::new_with_cidr_denylist(TLS_NAME_OVERRIDE.clone()), while enforcing
        //    filter_denied_addrs against malicious SRV targets.
        {
            let mut srv_map = TlsNameMap::new();
            assert!(!apply_srv_override_with(
                &mut srv_map,
                "malicious-srv.example",
                [
                    "127.0.0.1".parse().unwrap(),
                    "::ffff:127.0.0.1".parse().unwrap()
                ],
                8448,
                &default_cidrs,
            ));
            assert!(srv_map.get("malicious-srv.example").is_none());

            assert!(apply_srv_override_with(
                &mut srv_map,
                "mixed-srv.example",
                [
                    "127.0.0.1".parse().unwrap(),
                    "::ffff:127.0.0.1".parse().unwrap(),
                    "1.1.1.1".parse().unwrap(),
                ],
                9448,
                &default_cidrs,
            ));
            assert_eq!(
                srv_map.get("mixed-srv.example"),
                Some(&(vec![IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))], 9448))
            );
        }

        const BLOCKED_V4_HOST: &str = "srv-blocked-v4.review-outbound.invalid";
        const BLOCKED_V6_HOST: &str = "srv-blocked-v6.review-outbound.invalid";
        const LIVE_HTTP_HOST: &str = "srv-live-http.review-outbound.invalid";
        const LIVE_SNI_HOST: &str = "srv-live-sni.review-outbound.invalid";
        const REDIRECT_HOST: &str = "srv-redirect.review-outbound.invalid";
        const PEER_REDIRECT_HOST: &str = "srv-peer-redirect.review-outbound.invalid";
        const HANDOFF_SRV_HOST: &str = "srv-handoff.review-outbound.invalid";
        const DENIED_REDIRECT_SRV_HOST: &str = "srv-denied-redirect.review-outbound.invalid";
        const DELEGATOR_PORT_SERVER: &str = "delegator-port.review-outbound.invalid";
        let mut cleanup = OverrideCleanup {
            hosts: &[
                BLOCKED_V4_HOST,
                BLOCKED_V6_HOST,
                LIVE_HTTP_HOST,
                LIVE_SNI_HOST,
                REDIRECT_HOST,
                PEER_REDIRECT_HOST,
                HANDOFF_SRV_HOST,
                DENIED_REDIRECT_SRV_HOST,
            ],
            servers: vec![
                BLOCKED_V4_HOST.try_into().unwrap(),
                BLOCKED_V6_HOST.try_into().unwrap(),
                LIVE_HTTP_HOST.try_into().unwrap(),
                LIVE_SNI_HOST.try_into().unwrap(),
                REDIRECT_HOST.try_into().unwrap(),
                PEER_REDIRECT_HOST.try_into().unwrap(),
                HANDOFF_SRV_HOST.try_into().unwrap(),
                DENIED_REDIRECT_SRV_HOST.try_into().unwrap(),
                DELEGATOR_PORT_SERVER.try_into().unwrap(),
                format!("{LIVE_HTTP_HOST}:443").try_into().unwrap(),
            ],
        };

        // Blocked SRV override entries must never connect.
        let blocked_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let blocked_port = blocked_listener.local_addr().unwrap().port();
        let blocked_hits = Arc::new(AtomicUsize::new(0));
        let blocked_hits_clone = blocked_hits.clone();
        let blocked_accept_task = tokio::spawn(async move {
            if blocked_listener.accept().await.is_ok() {
                blocked_hits_clone.fetch_add(1, Ordering::SeqCst);
            }
        });

        let now = Instant::now();
        {
            let mut guard = TLS_NAME_OVERRIDE.write().unwrap();
            guard.insert(
                BLOCKED_V4_HOST.to_owned(),
                (vec![IpAddr::V4(Ipv4Addr::LOCALHOST)], blocked_port),
            );
            guard.insert(
                BLOCKED_V6_HOST.to_owned(),
                (vec!["::ffff:127.0.0.1".parse().unwrap()], blocked_port),
            );
        }
        {
            let mut cache = crate::ACTUAL_DESTINATION_CACHE.write().unwrap();
            for (host, ip) in [
                (BLOCKED_V4_HOST, IpAddr::V4(Ipv4Addr::LOCALHOST)),
                (BLOCKED_V6_HOST, "::ffff:127.0.0.1".parse().unwrap()),
            ] {
                cache.insert(
                    host.try_into().unwrap(),
                    DestinationResponse {
                        actual_destination: FedDest::Named(
                            host.to_owned(),
                            format!(":{blocked_port}"),
                        ),
                        dest_type: DestType::Srv {
                            srv_expires: now + Duration::from_secs(60),
                            well_known_retry: now + Duration::from_secs(60),
                            well_known_backoff_mins: 1,
                            srv_ips: vec![ip].into(),
                        },
                    },
                );
            }
        }

        let global_resolver = Resolver::new_with_cidr_denylist(TLS_NAME_OVERRIDE.clone());
        for host in [BLOCKED_V4_HOST, BLOCKED_V6_HOST] {
            let mut addrs = global_resolver
                .resolve(host.parse::<Name>().unwrap())
                .await
                .expect("override lookup succeeds before filtering");
            assert!(
                addrs.next().is_none(),
                "Resolver::new_with_cidr_denylist must strip denied SRV override for {host}"
            );
        }

        let default_cfg = config_with_denylist(default_ip_range_denylist());
        let default_fed_client = crate::sending::build_federation_client(&default_cfg);
        let default_srv_client = crate::sending::build_federation_srv_client(&default_cfg);
        for host in [BLOCKED_V4_HOST, BLOCKED_V6_HOST] {
            let server_name: OwnedServerName = host.try_into().unwrap();
            let req = reqwest::Request::new(
                reqwest::Method::GET,
                Url::parse(&format!(
                    "http://{host}:{blocked_port}/_matrix/federation/v1/version"
                ))
                .unwrap(),
            );
            let res = crate::sending::execute_federation_request_with(
                &server_name,
                req,
                &default_fed_client,
                &default_srv_client,
            )
            .await;
            assert!(
                res.is_err(),
                "federation SRV transport must block denied SRV override {host}"
            );
        }
        if crate::config::get().http_client.federation_retries == 0
            && !crate::config::get().ip_range_denylist.is_empty()
        {
            let server_name: OwnedServerName = BLOCKED_V4_HOST.try_into().unwrap();
            let req = reqwest::Request::new(
                reqwest::Method::GET,
                Url::parse(&format!(
                    "http://{BLOCKED_V4_HOST}:{blocked_port}/_matrix/federation/v1/version"
                ))
                .unwrap(),
            );
            let res = crate::sending::execute_federation_request(&server_name, req).await;
            assert!(
                res.is_err(),
                "singleton execute_federation_request() must block loopback SRV target"
            );
        }
        assert_eq!(
            blocked_hits.load(Ordering::SeqCst),
            0,
            "denied SRV override must never open a TCP socket"
        );
        blocked_accept_task.abort();

        // Real local TCP roundtrip + destination scoping verification when empty denylist permits
        // local sockets: SRV-discovered `LIVE_HTTP_HOST` connects to the SRV target, while
        // explicit-port `LIVE_HTTP_HOST:443`, `LIVE_HTTP_HOST:{port}`, `.well-known` host:port,
        // `well_known_client`, and `push_gateway_client` NEVER use the SRV target or its pool.
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let explicit_same_port_server: OwnedServerName =
            format!("{LIVE_HTTP_HOST}:{}", http_addr.port())
                .try_into()
                .unwrap();
        cleanup.servers.push(explicit_same_port_server.clone());

        let srv_accept_hits = Arc::new(AtomicUsize::new(0));
        let srv_accept_hits_bg = srv_accept_hits.clone();
        let srv_request_hits = Arc::new(AtomicUsize::new(0));
        let srv_request_hits_bg = srv_request_hits.clone();
        let http_server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = http_listener.accept().await {
                srv_accept_hits_bg.fetch_add(1, Ordering::SeqCst);
                let req_hits = srv_request_hits_bg.clone();
                tokio::spawn(async move {
                    loop {
                        let mut req = Vec::new();
                        let mut byte = [0_u8; 1];
                        let mut closed = false;
                        while !req.ends_with(b"\r\n\r\n") {
                            if socket.read_exact(&mut byte).await.is_err() {
                                closed = true;
                                break;
                            }
                            req.push(byte[0]);
                        }
                        if closed || req.is_empty() {
                            break;
                        }
                        req_hits.fetch_add(1, Ordering::SeqCst);
                        let req_text = String::from_utf8_lossy(&req).to_ascii_lowercase();
                        assert!(
                            req_text
                                .contains(&format!("host: {LIVE_HTTP_HOST}:{}", http_addr.port())),
                            "request Host header must preserve delegated hostname: {req_text}"
                        );
                        if socket
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{\"srv\":\"wired\"}",
                            )
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });

        {
            let mut guard = TLS_NAME_OVERRIDE.write().unwrap();
            assert!(apply_srv_override_with(
                &mut guard,
                LIVE_HTTP_HOST,
                [IpAddr::V4(Ipv4Addr::LOCALHOST)],
                http_addr.port(),
                &empty_cidrs,
            ));
        }
        {
            let mut cache = crate::ACTUAL_DESTINATION_CACHE.write().unwrap();
            cache.insert(
                LIVE_HTTP_HOST.try_into().unwrap(),
                DestinationResponse {
                    actual_destination: FedDest::Named(
                        LIVE_HTTP_HOST.to_owned(),
                        format!(":{}", http_addr.port()),
                    ),
                    dest_type: DestType::Srv {
                        srv_expires: now + Duration::from_secs(60),
                        well_known_retry: now + Duration::from_secs(60),
                        well_known_backoff_mins: 1,
                        srv_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)].into(),
                    },
                },
            );
            cache.insert(
                format!("{LIVE_HTTP_HOST}:443").try_into().unwrap(),
                DestinationResponse {
                    actual_destination: FedDest::Named(
                        LIVE_HTTP_HOST.to_owned(),
                        ":443".to_owned(),
                    ),
                    dest_type: DestType::IsIpOrHasPort,
                },
            );
            cache.insert(
                explicit_same_port_server.clone(),
                DestinationResponse {
                    actual_destination: FedDest::Named(
                        LIVE_HTTP_HOST.to_owned(),
                        format!(":{}", http_addr.port()),
                    ),
                    dest_type: DestType::IsIpOrHasPort,
                },
            );
            cache.insert(
                DELEGATOR_PORT_SERVER.try_into().unwrap(),
                DestinationResponse {
                    actual_destination: FedDest::Named(
                        LIVE_HTTP_HOST.to_owned(),
                        format!(":{}", http_addr.port()),
                    ),
                    dest_type: DestType::WellKnown {
                        expires: now + Duration::from_secs(60),
                    },
                },
            );
        }

        let empty_cfg = config_with_denylist(vec![]);
        let complement_fed_client = crate::sending::build_federation_client(&empty_cfg);
        let complement_srv_client = crate::sending::build_federation_srv_client(&empty_cfg);
        let live_srv_server: OwnedServerName = LIVE_HTTP_HOST.try_into().unwrap();
        let srv_req = reqwest::Request::new(
            reqwest::Method::GET,
            Url::parse(&format!(
                "http://{LIVE_HTTP_HOST}:{}/_matrix/federation/v1/version",
                http_addr.port()
            ))
            .unwrap(),
        );
        let response = tokio::time::timeout(
            Duration::from_secs(3),
            crate::sending::execute_federation_request_with(
                &live_srv_server,
                srv_req,
                &complement_fed_client,
                &complement_srv_client,
            ),
        )
        .await
        .expect("SRV override HTTP request must not time out")
        .expect("SRV override HTTP request must succeed when denylist is empty");
        assert_eq!(response.text().await.unwrap(), "{\"srv\":\"wired\"}");
        assert_eq!(srv_accept_hits.load(Ordering::SeqCst), 1);
        assert_eq!(srv_request_hits.load(Ordering::SeqCst), 1);

        // Second SRV request to the same destination reuses the keep-alive SRV socket in
        // `complement_srv_client`'s pool (`srv_accept_hits` stays 1, `srv_request_hits` becomes 2),
        // confirming an idle pooled SRV connection is live before testing cross-authority
        // redirects.
        let srv_req_reuse = reqwest::Request::new(
            reqwest::Method::GET,
            Url::parse(&format!(
                "http://{LIVE_HTTP_HOST}:{}/_matrix/federation/v1/version",
                http_addr.port()
            ))
            .unwrap(),
        );
        let reuse_resp = crate::sending::execute_federation_request_with(
            &live_srv_server,
            srv_req_reuse,
            &complement_fed_client,
            &complement_srv_client,
        )
        .await
        .expect("second SRV request must succeed");
        assert_eq!(reuse_resp.text().await.unwrap(), "{\"srv\":\"wired\"}");
        assert_eq!(srv_accept_hits.load(Ordering::SeqCst), 1);
        assert_eq!(srv_request_hits.load(Ordering::SeqCst), 2);

        // Cross-authority redirect from another SRV peer (`PEER_REDIRECT_HOST`) to
        // `http://{LIVE_HTTP_HOST}:{http_addr.port()}/...` MUST hand off to `standard_client` and
        // MUST NOT reuse `complement_srv_client`'s pooled keep-alive SRV socket for
        // `LIVE_HTTP_HOST`.
        let peer_redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_redirect_port = peer_redirect_listener.local_addr().unwrap().port();
        let live_port = http_addr.port();
        let peer_redirect_task = tokio::spawn(async move {
            let (mut socket, _) = peer_redirect_listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut byte = [0_u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).await.unwrap();
                req.push(byte[0]);
            }
            let resp = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{LIVE_HTTP_HOST}:{live_port}/_matrix/federation/v1/version\r\nContent-Length: 0\r\n\r\n"
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });
        {
            let mut cache = crate::ACTUAL_DESTINATION_CACHE.write().unwrap();
            cache.insert(
                PEER_REDIRECT_HOST.try_into().unwrap(),
                DestinationResponse {
                    actual_destination: FedDest::Named(
                        PEER_REDIRECT_HOST.to_owned(),
                        format!(":{peer_redirect_port}"),
                    ),
                    dest_type: DestType::Srv {
                        srv_expires: now + Duration::from_secs(60),
                        well_known_retry: now + Duration::from_secs(60),
                        well_known_backoff_mins: 1,
                        srv_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)].into(),
                    },
                },
            );
        }
        let peer_redirect_server: OwnedServerName = PEER_REDIRECT_HOST.try_into().unwrap();
        let peer_redirect_req = reqwest::Request::new(
            reqwest::Method::GET,
            Url::parse(&format!(
                "http://{PEER_REDIRECT_HOST}:{peer_redirect_port}/_matrix/federation/v1/media/download/peer"
            ))
            .unwrap(),
        );
        assert!(
            crate::sending::execute_federation_request_with(
                &peer_redirect_server,
                peer_redirect_req,
                &complement_fed_client,
                &complement_srv_client,
            )
            .await
            .is_err(),
            "cross-authority redirect to LIVE_HTTP_HOST must use standard_client DNS, not pooled SRV socket"
        );
        peer_redirect_task.await.unwrap();
        assert_eq!(
            srv_request_hits.load(Ordering::SeqCst),
            2,
            "cross-authority redirect must never reuse pooled SRV socket for LIVE_HTTP_HOST"
        );

        // Explicit-port server names (`host:443` and `host:{srv_port}`) and `.well-known`
        // host-with-port delegations bypass SRV discovery per Matrix S2S spec §1.4 and must NOT
        // route to the SRV target IP or reuse the SRV connection pool.
        let explicit_443_server: OwnedServerName =
            format!("{LIVE_HTTP_HOST}:443").try_into().unwrap();
        let delegator_port_server: OwnedServerName = DELEGATOR_PORT_SERVER.try_into().unwrap();
        for (non_srv_dest, target_url) in [
            (
                &explicit_443_server,
                format!("http://{LIVE_HTTP_HOST}:443/_matrix/federation/v1/version"),
            ),
            (
                &explicit_same_port_server,
                format!(
                    "http://{LIVE_HTTP_HOST}:{}/_matrix/federation/v1/version",
                    http_addr.port()
                ),
            ),
            (
                &delegator_port_server,
                format!(
                    "http://{LIVE_HTTP_HOST}:{}/_matrix/federation/v1/version",
                    http_addr.port()
                ),
            ),
        ] {
            let req = reqwest::Request::new(reqwest::Method::GET, Url::parse(&target_url).unwrap());
            assert!(
                crate::sending::execute_federation_request_with(
                    non_srv_dest,
                    req,
                    &complement_fed_client,
                    &complement_srv_client,
                )
                .await
                .is_err(),
                "non-SRV destination {non_srv_dest} must not connect to SRV target"
            );
        }

        // Non-federation restricted clients (.well-known discovery and push gateways) and the
        // unscoped federation_client must NOT inherit SRV overrides either.
        let wk_client = crate::sending::build_well_known_client(&empty_cfg);
        let push_client = crate::sending::build_push_gateway_client(&empty_cfg);
        assert!(
            wk_client
                .get(format!(
                    "http://{LIVE_HTTP_HOST}:{}/.well-known/matrix/server",
                    http_addr.port()
                ))
                .send()
                .await
                .is_err(),
            "well_known_client must not route discovery lookups through federation SRV overrides"
        );
        assert!(
            push_client
                .post(format!(
                    "http://{LIVE_HTTP_HOST}:{}/_matrix/push/v1/notify",
                    http_addr.port()
                ))
                .send()
                .await
                .is_err(),
            "push_gateway_client must not route push deliveries through federation SRV overrides"
        );
        assert_eq!(
            srv_accept_hits.load(Ordering::SeqCst),
            1,
            "only the SRV-discovered destination may open or reuse SRV target sockets"
        );
        assert_eq!(
            srv_request_hits.load(Ordering::SeqCst),
            2,
            "non-SRV requests must never reuse pooled SRV target sockets"
        );
        http_server.abort();

        // Cross-port redirect from an SRV destination must deactivate the scoped SRV override so
        // the redirected port resolves normally instead of connecting back to the SRV target IP.
        let redirect_srv_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_srv_port = redirect_srv_listener.local_addr().unwrap().port();
        let wrong_port_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let wrong_port = wrong_port_listener.local_addr().unwrap().port();
        let wrong_port_hits = Arc::new(AtomicUsize::new(0));
        let wrong_port_hits_bg = wrong_port_hits.clone();
        let wrong_port_task = tokio::spawn(async move {
            if wrong_port_listener.accept().await.is_ok() {
                wrong_port_hits_bg.fetch_add(1, Ordering::SeqCst);
            }
        });
        let redirect_srv_task = tokio::spawn(async move {
            let (mut socket, _) = redirect_srv_listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut byte = [0_u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).await.unwrap();
                req.push(byte[0]);
            }
            let resp = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{REDIRECT_HOST}:{wrong_port}/media\r\nContent-Length: 0\r\n\r\n"
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });
        {
            let mut cache = crate::ACTUAL_DESTINATION_CACHE.write().unwrap();
            cache.insert(
                REDIRECT_HOST.try_into().unwrap(),
                DestinationResponse {
                    actual_destination: FedDest::Named(
                        REDIRECT_HOST.to_owned(),
                        format!(":{redirect_srv_port}"),
                    ),
                    dest_type: DestType::Srv {
                        srv_expires: now + Duration::from_secs(60),
                        well_known_retry: now + Duration::from_secs(60),
                        well_known_backoff_mins: 1,
                        srv_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)].into(),
                    },
                },
            );
        }
        let redirect_server_name: OwnedServerName = REDIRECT_HOST.try_into().unwrap();
        let redirect_req = reqwest::Request::new(
            reqwest::Method::GET,
            Url::parse(&format!(
                "http://{REDIRECT_HOST}:{redirect_srv_port}/_matrix/federation/v1/media/download/abc"
            ))
            .unwrap(),
        );
        assert!(
            crate::sending::execute_federation_request_with(
                &redirect_server_name,
                redirect_req,
                &complement_fed_client,
                &complement_srv_client,
            )
            .await
            .is_err(),
            "cross-port redirect to unresolvable host must not reuse SRV target IP"
        );
        redirect_srv_task.await.unwrap();
        assert_eq!(
            wrong_port_hits.load(Ordering::SeqCst),
            0,
            "redirected port must not connect to SRV target IP"
        );
        wrong_port_task.abort();

        // Valid cross-authority redirect from SRV hands off cleanly to `standard_client`, strips
        // cross-origin `Authorization`, and never pools the destination on `srv_client`; meanwhile
        // cross-authority redirects to denied IP literals (including IPv4-mapped IPv6) stop before
        // `standard_client` opens any socket.
        let handoff_srv_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let handoff_srv_port = handoff_srv_listener.local_addr().unwrap().port();
        let handoff_dest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let handoff_dest_port = handoff_dest_listener.local_addr().unwrap().port();
        let handoff_srv_task = tokio::spawn(async move {
            // Hop 1 on SRV authority: receives `PUT` with JSON body + `Authorization`, returns
            // same-authority `303 See Other` to `/_matrix/federation/v1/media/download/step2`.
            let (mut socket1, _) = handoff_srv_listener.accept().await.unwrap();
            let mut req1 = Vec::new();
            let mut byte = [0_u8; 1];
            while !req1.ends_with(b"\r\n\r\n") {
                socket1.read_exact(&mut byte).await.unwrap();
                req1.push(byte[0]);
            }
            let req1_text = String::from_utf8_lossy(&req1).to_ascii_lowercase();
            assert!(
                req1_text.starts_with("put /_matrix/federation/v1/media/download/ok "),
                "initial SRV hop must be PUT: {req1_text}"
            );
            assert!(
                req1_text.contains("authorization:"),
                "initial SRV hop must carry federation Authorization: {req1_text}"
            );
            let mut body_buf = [0_u8; 17];
            socket1.read_exact(&mut body_buf).await.unwrap();
            assert_eq!(&body_buf, b"{\"hello\":\"world\"}");
            socket1
                .write_all(
                    b"HTTP/1.1 303 See Other\r\nConnection: close\r\nLocation: /_matrix/federation/v1/media/download/step2\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .unwrap();
            drop(socket1);

            // Hop 2 on SRV authority: receives bodyless `GET` (after 303 rewrite) with same-origin
            // `Authorization`, then returns cross-authority `307 Temporary Redirect`.
            let (mut socket2, _) = handoff_srv_listener.accept().await.unwrap();
            let mut req2 = Vec::new();
            while !req2.ends_with(b"\r\n\r\n") {
                socket2.read_exact(&mut byte).await.unwrap();
                req2.push(byte[0]);
            }
            let req2_text = String::from_utf8_lossy(&req2).to_ascii_lowercase();
            assert!(
                req2_text.starts_with("get /_matrix/federation/v1/media/download/step2 "),
                "same-authority 303 must rewrite PUT to GET: {req2_text}"
            );
            assert!(
                req2_text.contains("authorization:"),
                "same-authority redirect must retain Authorization: {req2_text}"
            );
            let resp2 = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:{handoff_dest_port}/cdn/media\r\nContent-Length: 0\r\n\r\n"
            );
            socket2.write_all(resp2.as_bytes()).await.unwrap();
        });
        let handoff_dest_task = tokio::spawn(async move {
            let (mut socket, _) = handoff_dest_listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut byte = [0_u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).await.unwrap();
                req.push(byte[0]);
            }
            let req_text = String::from_utf8_lossy(&req).to_ascii_lowercase();
            assert!(
                req_text.starts_with("get /cdn/media "),
                "cross-authority 307 after same-authority 303 must preserve rewritten GET: {req_text}"
            );
            assert!(
                !req_text.contains("content-length:") && !req_text.contains("content-type:"),
                "bodyless GET after 303 must strip Content-Length and Content-Type: {req_text}"
            );
            assert!(
                !req_text.contains("authorization:"),
                "cross-authority redirect handoff must strip Authorization header: {req_text}"
            );
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 22\r\n\r\n{\"handoff\":\"isolated\"}",
                )
                .await
                .unwrap();
        });
        {
            let mut cache = crate::ACTUAL_DESTINATION_CACHE.write().unwrap();
            cache.insert(
                HANDOFF_SRV_HOST.try_into().unwrap(),
                DestinationResponse {
                    actual_destination: FedDest::Named(
                        HANDOFF_SRV_HOST.to_owned(),
                        format!(":{handoff_srv_port}"),
                    ),
                    dest_type: DestType::Srv {
                        srv_expires: now + Duration::from_secs(60),
                        well_known_retry: now + Duration::from_secs(60),
                        well_known_backoff_mins: 1,
                        srv_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)].into(),
                    },
                },
            );
        }
        let handoff_server: OwnedServerName = HANDOFF_SRV_HOST.try_into().unwrap();
        let mut handoff_req = reqwest::Request::new(
            reqwest::Method::PUT,
            Url::parse(&format!(
                "http://{HANDOFF_SRV_HOST}:{handoff_srv_port}/_matrix/federation/v1/media/download/ok"
            ))
            .unwrap(),
        );
        handoff_req.headers_mut().insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("X-Matrix origin=\"a.example\",sig=\"s\""),
        );
        handoff_req.headers_mut().insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        *handoff_req.body_mut() = Some(reqwest::Body::from("{\"hello\":\"world\"}"));
        let handoff_resp = crate::sending::execute_federation_request_with(
            &handoff_server,
            handoff_req,
            &complement_fed_client,
            &complement_srv_client,
        )
        .await
        .expect("allowed cross-authority redirect handoff must succeed on standard_client");
        assert_eq!(
            handoff_resp.text().await.unwrap(),
            "{\"handoff\":\"isolated\"}"
        );
        handoff_srv_task.await.unwrap();
        handoff_dest_task.await.unwrap();

        let ten_deny_cfg = config_with_denylist(vec!["10.0.0.0/8".to_owned()]);
        let ten_fed_client = crate::sending::build_federation_client(&ten_deny_cfg);
        let ten_srv_client = crate::sending::build_federation_srv_client(&ten_deny_cfg);
        let denied_redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let denied_redir_port = denied_redir_listener.local_addr().unwrap().port();
        let denied_redir_task = tokio::spawn(async move {
            let (mut socket, _) = denied_redir_listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut byte = [0_u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).await.unwrap();
                req.push(byte[0]);
            }
            socket
                .write_all(
                    b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://[::ffff:10.0.0.1]:8448/internal\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .unwrap();
        });
        {
            let mut cache = crate::ACTUAL_DESTINATION_CACHE.write().unwrap();
            cache.insert(
                DENIED_REDIRECT_SRV_HOST.try_into().unwrap(),
                DestinationResponse {
                    actual_destination: FedDest::Named(
                        DENIED_REDIRECT_SRV_HOST.to_owned(),
                        format!(":{denied_redir_port}"),
                    ),
                    dest_type: DestType::Srv {
                        srv_expires: now + Duration::from_secs(60),
                        well_known_retry: now + Duration::from_secs(60),
                        well_known_backoff_mins: 1,
                        srv_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)].into(),
                    },
                },
            );
        }
        let denied_redir_server: OwnedServerName = DENIED_REDIRECT_SRV_HOST.try_into().unwrap();
        let denied_redir_req = reqwest::Request::new(
            reqwest::Method::GET,
            Url::parse(&format!(
                "http://{DENIED_REDIRECT_SRV_HOST}:{denied_redir_port}/_matrix/federation/v1/media/download/deny"
            ))
            .unwrap(),
        );
        let stopped_resp = crate::sending::execute_federation_request_with(
            &denied_redir_server,
            denied_redir_req,
            &ten_fed_client,
            &ten_srv_client,
        )
        .await
        .expect("denied redirect handoff must return stopped 3xx response without connecting");
        assert_eq!(
            stopped_resp.status(),
            reqwest::StatusCode::TEMPORARY_REDIRECT
        );
        denied_redir_task.await.unwrap();

        // Verify TLS ClientHello carries SNI == LIVE_SNI_HOST when connecting to overridden IP.
        let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_addr = tls_listener.local_addr().unwrap();
        let sni_server = tokio::spawn(async move {
            let (mut socket, _) = tls_listener.accept().await.unwrap();
            // ClientHello can span TCP reads and TLS records, especially with
            // post-quantum key shares. Parse it instead of scanning one read.
            tokio::time::timeout(Duration::from_secs(3), async {
                let mut acceptor = rustls::server::Acceptor::default();
                let mut buf = [0_u8; 4096];
                loop {
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0, "connection closed before TLS ClientHello");
                    acceptor
                        .read_tls(&mut std::io::Cursor::new(&buf[..n]))
                        .unwrap();
                    if let Some(accepted) = acceptor.accept().unwrap() {
                        assert_eq!(accepted.client_hello().server_name(), Some(LIVE_SNI_HOST));
                        break;
                    }
                }
            })
            .await
            .expect("TLS ClientHello must arrive before the deadline");
        });

        {
            let mut cache = crate::ACTUAL_DESTINATION_CACHE.write().unwrap();
            cache.insert(
                LIVE_SNI_HOST.try_into().unwrap(),
                DestinationResponse {
                    actual_destination: FedDest::Named(
                        LIVE_SNI_HOST.to_owned(),
                        format!(":{}", tls_addr.port()),
                    ),
                    dest_type: DestType::Srv {
                        srv_expires: now + Duration::from_secs(60),
                        well_known_retry: now + Duration::from_secs(60),
                        well_known_backoff_mins: 1,
                        srv_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)].into(),
                    },
                },
            );
        }
        let sni_server_name: OwnedServerName = LIVE_SNI_HOST.try_into().unwrap();
        let sni_req = reqwest::Request::new(
            reqwest::Method::GET,
            Url::parse(&format!(
                "https://{LIVE_SNI_HOST}:{}/_matrix/federation/v1/version",
                tls_addr.port()
            ))
            .unwrap(),
        );
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            crate::sending::execute_federation_request_with(
                &sni_server_name,
                sni_req,
                &complement_fed_client,
                &complement_srv_client,
            ),
        )
        .await;
        sni_server.await.unwrap();

        // 5. Bounded eviction on TLS_NAME_OVERRIDE and ACTUAL_DESTINATION_CACHE.
        assert_eq!(
            TLS_NAME_OVERRIDE.read().unwrap().capacity(),
            DEFAULT_DISCOVERY_CACHE_CAPACITY
        );
        assert_eq!(
            crate::ACTUAL_DESTINATION_CACHE.read().unwrap().capacity(),
            DEFAULT_DISCOVERY_CACHE_CAPACITY
        );

        let overflow = 64;
        let total = DEFAULT_DISCOVERY_CACHE_CAPACITY + overflow;

        let mut tls_cache = TlsNameMap::new();
        for i in 0..total {
            if i == DEFAULT_DISCOVERY_CACHE_CAPACITY {
                // Refresh key 0 right before overflow so key 0 survives while 1..=overflow evict.
                tls_cache.insert(
                    "srv-0.example".to_owned(),
                    (vec![IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))], 8448),
                );
            }
            tls_cache.insert(
                format!("srv-{i}.example"),
                (vec![IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))], 8448),
            );
        }
        assert_eq!(tls_cache.len(), DEFAULT_DISCOVERY_CACHE_CAPACITY);
        assert!(tls_cache.contains_key("srv-0.example"));
        assert!(!tls_cache.contains_key("srv-1.example"));
        assert!(!tls_cache.contains_key(&format!("srv-{overflow}.example")));
        assert!(tls_cache.contains_key(&format!("srv-{}.example", total - 1)));

        let mut dest_cache = WellKnownMap::new();
        let now = Instant::now();
        for i in 0..total {
            let server: OwnedServerName = format!("peer-{i}.example").try_into().unwrap();
            dest_cache.insert(
                server,
                DestinationResponse {
                    actual_destination: FedDest::Named(
                        format!("peer-{i}.example"),
                        ":8448".to_owned(),
                    ),
                    dest_type: DestType::WellKnown {
                        expires: now + Duration::from_secs(60),
                    },
                },
            );
        }
        assert_eq!(dest_cache.len(), DEFAULT_DISCOVERY_CACHE_CAPACITY);
        let evicted_peer: OwnedServerName = "peer-0.example".try_into().unwrap();
        let retained_peer: OwnedServerName =
            format!("peer-{}.example", total - 1).try_into().unwrap();
        assert!(!dest_cache.contains_key(&evicted_peer));
        assert!(dest_cache.contains_key(&retained_peer));
    }
}
