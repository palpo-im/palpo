//! Boundary checks for outbound HTTP destinations supplied by clients.
//!
//! Two layers protect against SSRF:
//!
//! 1. The reqwest clients used for user-influenced outbound traffic (push gateways, URL preview,
//!    federation) install a CIDR-filtering DNS resolver (see
//!    [`crate::sending::resolver::Resolver::new_with_cidr_denylist`]). That resolver filters DNS
//!    results against `config::cidr_range_denylist` at connect time, which prevents both ordinary
//!    hostnames that resolve to internal addresses and DNS-rebinding attempts.
//!
//! 2. This module supplies fast pre-flight checks: scheme allowlist and rejection of IP-literal
//!    hosts that fall inside the denylist (those bypass DNS resolution entirely, so the resolver
//!    never sees them).
//!
//! Both layers are needed: the resolver alone misses IP-literal hosts,
//! and the pre-flight check alone is racy with the actual connect.

use std::sync::Arc;

use ipaddress::IPAddress;
use url::Url;

use crate::AppResult;
use crate::core::MatrixError;

/// Reject schemes outside `http`/`https`. This refuses gopher://, file://,
/// ftp://, ssh://, etc., which can otherwise smuggle requests via reqwest's
/// underlying http client behavior or proxy stack.
pub fn ensure_http_scheme(url: &Url) -> AppResult<()> {
    match url.scheme() {
        "http" | "https" => Ok(()),
        other => Err(MatrixError::forbidden(
            format!("URL scheme '{other}' is not allowed for outbound requests"),
            None,
        )
        .into()),
    }
}

/// Reject URLs whose host is an IP literal that falls inside the configured
/// `ip_range_denylist`. IP-literal hosts skip DNS resolution and therefore
/// bypass the CIDR filter installed on the reqwest resolver, so they must be
/// caught here.
pub fn ensure_ip_literal_host_allowed(url: &Url) -> AppResult<()> {
    ensure_ip_literal_host_allowed_with(url, crate::config::cidr_range_denylist())
}

pub(crate) fn ensure_ip_literal_host_allowed_with(
    url: &Url,
    denied: &[IPAddress],
) -> AppResult<()> {
    let ip = match url.host() {
        Some(url::Host::Ipv4(ip)) => Some(std::net::IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(std::net::IpAddr::V6(ip)),
        Some(url::Host::Domain(_)) => None,
        None => return Err(MatrixError::forbidden("URL has no host", None).into()),
    };
    if let Some(ip) = ip
        && !crate::config::ip_is_allowed_by_cidrs(ip, denied)
    {
        return Err(
            MatrixError::forbidden("Requesting from this address is forbidden.", None).into(),
        );
    }
    Ok(())
}

pub(crate) fn same_url_authority(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host() == b.host()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Validate every redirect, including IP literals which bypass the DNS resolver.
/// Callers must also validate the initial URL and install the filtering resolver.
pub fn safe_redirect_policy(max_hops: usize) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if redirect_destination_allowed(
            attempt.url(),
            attempt.previous().len(),
            max_hops,
            crate::config::cidr_range_denylist(),
        ) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

pub(crate) fn safe_redirect_policy_with(
    max_hops: usize,
    denied: Arc<[IPAddress]>,
) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if redirect_destination_allowed(attempt.url(), attempt.previous().len(), max_hops, &denied)
        {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// Follow redirects on the SRV transport only while `(scheme, host, port)` stays identical to the
/// original SRV-discovered destination. Any authority-changing redirect stops on `srv_client` and
/// is handed off to the standard non-SRV federation client so SRV and non-SRV connection pools
/// never cross-pollinate.
pub(crate) fn safe_same_authority_redirect_policy_with(
    max_hops: usize,
    denied: Arc<[IPAddress]>,
) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        let previous = attempt.previous().len();
        let within_hops = previous <= max_hops;
        let same_authority = attempt
            .previous()
            .first()
            .is_some_and(|origin| same_url_authority(origin, attempt.url()));
        if within_hops
            && same_authority
            && redirect_destination_allowed(attempt.url(), previous, max_hops, &denied)
        {
            crate::sending::resolver::set_scoped_srv_cross_authority_handoff(false);
            attempt.follow()
        } else {
            crate::sending::resolver::set_scoped_srv_cross_authority_handoff(
                within_hops && !same_authority,
            );
            attempt.stop()
        }
    })
}

fn redirect_destination_allowed(
    url: &Url,
    previous: usize,
    max_hops: usize,
    denied: &[IPAddress],
) -> bool {
    previous <= max_hops
        && ensure_http_scheme(url).is_ok()
        && ensure_ip_literal_host_allowed_with(url, denied).is_ok()
}

pub(crate) fn ensure_safe_outbound_url_with(url: &Url, denied: &[IPAddress]) -> AppResult<()> {
    ensure_http_scheme(url)?;
    ensure_ip_literal_host_allowed_with(url, denied)?;
    Ok(())
}

/// Pre-flight boundary check for an outbound URL supplied by a client:
/// scheme allowlist + IP-literal denylist. Hostnames that need DNS
/// resolution are validated at connect time by the safe resolver.
pub fn ensure_safe_outbound_url(url: &Url) -> AppResult<()> {
    ensure_safe_outbound_url_with(url, crate::config::cidr_range_denylist())
}

#[cfg(test)]
mod outbound_transport_policy_tests {
    use super::*;

    #[test]
    fn push_redirect_chain_keeps_two_public_hops_but_never_follows_internal_targets() {
        let denied = [IPAddress::parse("127.0.0.0/8").unwrap()];
        let public = Url::parse("https://gateway.example/notify").unwrap();
        let internal = Url::parse("http://127.0.0.1/notify").unwrap();
        for previous in 1..=2 {
            assert!(redirect_destination_allowed(&public, previous, 2, &denied));
            assert!(!redirect_destination_allowed(
                &internal, previous, 2, &denied
            ));
        }
        assert!(!redirect_destination_allowed(&public, 3, 2, &denied));
    }

    #[test]
    fn redirect_policy_rejects_private_ipv4_ipv6_schemes_and_excess_hops() {
        let denied: Vec<_> = [
            "127.0.0.0/8",
            "10.0.0.0/8",
            "169.254.0.0/16",
            "::1/128",
            "fc00::/7",
        ]
        .into_iter()
        .map(|cidr| IPAddress::parse(cidr).unwrap())
        .collect();
        for target in [
            "http://127.0.0.1/a",
            "http://10.0.0.1/a",
            "http://169.254.169.254/a",
            "http://[::1]/a",
            "https://[fd00::1]/a",
            "file:///a",
        ] {
            assert!(
                !redirect_destination_allowed(&Url::parse(target).unwrap(), 1, 2, &denied),
                "{target}"
            );
        }
        let public = Url::parse("https://public.example/delegation").unwrap();
        assert!(redirect_destination_allowed(&public, 1, 2, &denied));
        assert!(redirect_destination_allowed(&public, 2, 2, &denied));
        assert!(!redirect_destination_allowed(&public, 3, 2, &denied));
        assert!(redirect_destination_allowed(
            &Url::parse("http://127.0.0.1/a").unwrap(),
            1,
            2,
            &[]
        ));
    }

    #[test]
    fn ip_literal_guard_canonicalizes_ipv4_mapped_nat64_and_6to4_against_ipv4_denylist() {
        let v4_only = [IPAddress::parse("10.0.0.0/8").unwrap()];
        for denied_target in [
            "http://10.0.0.1:8448/",
            "http://[::ffff:10.0.0.1]:8448/",
            "http://[64:ff9b::a00:1]:8448/",
            "http://[2002:0a00:0001::1]:8448/",
        ] {
            let url = Url::parse(denied_target).unwrap();
            assert!(
                ensure_ip_literal_host_allowed_with(&url, &v4_only).is_err(),
                "{denied_target} must be rejected by IPv4-only denylist"
            );
            assert!(
                !redirect_destination_allowed(&url, 1, 2, &v4_only),
                "redirect to {denied_target} must be rejected by IPv4-only denylist"
            );
        }
        assert!(
            ensure_ip_literal_host_allowed_with(
                &Url::parse("https://1.1.1.1:8448/").unwrap(),
                &v4_only
            )
            .is_ok()
        );
    }
}
