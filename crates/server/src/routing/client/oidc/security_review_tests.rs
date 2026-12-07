use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use diesel::prelude::*;
use horme::RunQueryDsl;
use ipaddress::IPAddress;
use jsonwebtoken::jwk::{Jwk, JwkSet, PublicKeyUse};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

use super::{
    GitHubEmailEntry, OIDC_HTTP_CONNECT_TIMEOUT, OIDC_HTTP_READ_TIMEOUT, OIDC_HTTP_TOTAL_TIMEOUT,
    OIDC_JSON_RESPONSE_MAX_BYTES, OidcProviderInfo, discover_oidc_metadata_with,
    exchange_code_for_tokens_with, get_user_info_from_provider_with, github_emails_endpoint,
    select_github_email, verify_oidc_id_token_with,
};
use crate::config::{self, OidcProviderConfig};

const TEST_RSA_KEY_1_PEM: &[u8] = b"-----BEGIN PRIVATE KEY-----
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDL1kLh/lvdzsBW
icOV1Jh4l7k1EESYipyXv2wvcfmM82aPqem8q0RdRfyehVz1k0Wr3wfqsR5Zad6+
eBCUFwHhelc3A8l+Y6cCLDkRqWd7gwp2Sgyz1y9tGsp+0j3RnT2c6x09SXbQNHL9
rD6odT6IUBGCKTbFuzqG0SDK/C6OdYI46w5PXps/aEqcEpnU323zz1lGyUxNHqM8
UKREHUDnUCQe2iQWoPU9QMxEW9d+N+mU6ak/aCbqNcTHsCbwlERPdc+I0LYui1CG
RDqhvQ3GtpvcXRVKwjNCEZ5WsclP/5SLBY2ZEeOWI+Pq4QjYOHbLa6e6lP1YRKOJ
mslRBk6PAgMBAAECggEAC60IQ724MWpoZgyaIXj+CtpWB44Y/8vg0GhsoAMdUk+W
7l/DPcVpsxYRNFtbSc3XzdKGt5DRtjl0QuDJwlHXD71cRZB3+D9pD5zM4BAeF1sY
PFJdi+elldBVDRKp69nf758gG6Sbo619cL5vEGM248QCXLxToNvqrFJKWJY9bHeA
frI5pbdm7jFzG8nC4cZOchKznOZXz6W8iJsCuHilkGzMMfGwyY3utKwaYzuB6to4
9D0Q9DsXo+JVmT6awWu7VHYu57/zhtSY7RZVX6Uj1HRlxT4Hup/b372EfTnjOuak
Vwxn5H/SSP8/hqka9nCY3DxUtjPxJXXzZD41tkhRQQKBgQDuLCWlh8BENrjyYNb+
PWA0eoW12mJ5QtCZScKbDN1aOfBmqD4q5E2I50cd8D4vOy+78bm4+OsS1jGreU5T
RlN4tXUZxqPNipOftMuX2kn/xs98a9z/go43hdYwuFRyHiuQxuMCJMJapqLjrLR6
b++ueMqMKOthoplLFXeCDklnfwKBgQDbGC24+tQrR/FnbCMDJE35NY+gczlb1oIg
bZuVmCDNX1XgvLhtuSoUdfinawlBz12R/MruJB2doH9K1/vPBrDa3SOINaM00/e1
EVnqyxjNPjdwnWKyCbKEbFmwzp7Gkdqc82khJX99bFSjpEkWR9qg/HzDj/s2agkf
Sz+mbQQg8QKBgQDa2mw5f9VXmSU3a28DLejCMDe/lA3auV+vC40sJpUb/JN/8Wc2
yJTKkSLTStgJVIyXWha79tcjdvkrRQuJD91R1QPmjJYmIAlovpw6TFalFs2/2em4
TAJc2LmqCSdnuXt0zJz6cka5P9f7983bmBIZM1uDkXJBREUyLmajdndTBwKBgQDL
MCo/MkgQd6EXBD+YS1QQ+a5g5Fteo5p8zooK+1H4hSDU0tDL2XyAC0R2p5qnMNQb
bvEYV+Arbkx/Mb0zK4ZbA9lPGkdo1+gTQas9R+uRdNDfnOaKLNolW4L2qTiw+VVg
V5G5DtikjhIUzWiGxE6rHF3s1BvrQ/1/yz6Vbub0UQKBgFeT9fkadtv3ngF541jU
hNx/Q8gfkNBlUvZmknHlIdhpn3fbsS62ZtvQ+O2TBzVmm130jo3OolNIbhv2tjVz
rXlJmaAJEhmekIFDh13qpUXOtXcOqtGXnrkgi2yP7NT9OWsUeJNYRInlE3L74bax
H/3n1EbmxLTv+dlBO1t2SH8d
-----END PRIVATE KEY-----";

const TEST_RSA_KEY_2_PEM: &[u8] = b"-----BEGIN PRIVATE KEY-----
MIIEuwIBADANBgkqhkiG9w0BAQEFAASCBKUwggShAgEAAoIBAQCtM9vX5StZ+Tun
qFp1SyGE1qHm4Sunz6laX2cFkZiqLO0HMouj0U05rTS9CfXFVtemHzEBaHLgkzQW
3QUjDhe7LMXwiCbKvN+KVI8+N1+U4SIwiSdffz5VBHf+6Vl5O6jUU83Tnr3mnkWp
rQlscy4lPqFVADGo1b3h0YTGORqnQ2J37TwQrTYKIJ3A2gGfEXmPw7JcJn0//6ca
O4KlEKgUNqR6wxMfD9dMLixunJ1C7DZhIIlbT4iyqpWgCLFcE2ZlgtEfbSj8r0Zl
8QbWsTHbUCJVqNZIK1oYA25f+y2b4HoJAkgNRlsxecvPC5oDed2wZDuBrPIVZACJ
yVi65uY7AgMBAAECgf9Pfv3omcbMBRjcWukp7NH1po2o6rCe1TFlyWP/qlPnx7cD
FrABAI/xaQ5LtcaYTMOt+6MCgm43pVjDJa616EH8JxCy1cr4QrhXRXh5lfDI5IxM
uqbXrg9t9h8dYP0wJ7HVwqE2ACYpM3vF5SXuIO+NKLHj0bL5SyFcBE5srMkO+5yt
0cvAQ6Up9uO0+uNbhyqVG4t4+wnnpqyciqZ6QzgeigT7UDcNl+Hu3jPywQjwXW5i
zyncs85ziI87KZR+oIV5ltvWtKA8i64CrL5TQErE0lV0FdeHC9p9rf/toPoxuis1
i/Jrujxp2y+pDCxanKjEvXUNAzds41dWL983gjUCgYEA5cYx4kz5AYLwDWm58wWK
79ctAfF+FcHz2cmuoLsgxx+BBGVuXLhYZ1F/qP16NX2ePNJ5oXLANYvyS7cboyUz
15XnQpaum4oIXehIhtEbKDiR0ay9hCeG+LJ46/Ir+Af/+KpBgFYo9QubHHEVsl+e
VmKAwRCchtaJEeJL+kUodN8CgYEAwPiwgwGqoIgKUd+UaV7h/grIhcHAWH2h9iNq
irkbBkBm45QPp3DwOXQk9SLLSwbiaTb6rcyHVP7DKKcUrxkCYezHflnC/LBfMVsd
mRPCcivBXAsjUviUTJ4dl/sleYDphMbcw22/X035s7A+Kk5EFBejzbBQG9t+2GCe
r0hAPiUCgYAFWMBOaMYej+JwHXazPfzGqfYlJm5tqS64caX7nX8cwxHofUe9JpkA
Bnh3ATb3ya2F8svbwuTQGiqQMnmVKUd0i8tu1DzJ58NcFAyj/neoTvCttVxPl+/f
F6AStXbqdZ0yNxwBFYAse5GnbsY3eVwg3HfshituQ826uc5Uy4kudwKBgBZ127Wj
4ARHUUwuRcvt60fyYVyQLJ8gIFXR0XjMCsUzgcZDWX8Xuh410odlwVu+NWQhrhPE
loviCz0UFWg79PcI5D9kmzlmHe5UuKE0l5FKXnskILxrindQgAlMhhQaWRPHQbLN
d1TUcpfjj5jE+0+LYNl0CB718VGmDVJBipixAoGBAJbpFNwf+qC4rvEhNymtiVlZ
USUDmdvIq+hovLgAt/PTjeVtzOs/9D40fpH7g1NtZUX5hRqzXMisbH0vQdkZQTRg
gIOxjtek2nAYKWdUqB5I7LzEc/ezLJAvCqRNVaKEXVRm2F/bh2k0jRJoZ4SC8wVX
/EHAIf4dEcsEVm8xYe1p
-----END PRIVATE KEY-----";

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn build_test_client(denied: &[IPAddress]) -> reqwest::Client {
    let denied_arc: Arc<[IPAddress]> = Arc::from(denied.to_vec());
    let overrides = Arc::new(std::sync::RwLock::new(crate::TlsNameMap::new()));
    reqwest::Client::builder()
        .no_proxy()
        .user_agent("Palpo-Matrix-Server")
        .connect_timeout(OIDC_HTTP_CONNECT_TIMEOUT)
        .read_timeout(OIDC_HTTP_READ_TIMEOUT)
        .timeout(OIDC_HTTP_TOTAL_TIMEOUT)
        .redirect(super::oidc_redirect_policy(denied_arc.clone()))
        .dns_resolver(Arc::new(
            crate::sending::resolver::Resolver::new_with_denied_cidrs(overrides, denied_arc),
        ))
        .build()
        .unwrap()
}

fn rsa_key_and_jwk(pem: &[u8], kid: &str, alg: Algorithm) -> (EncodingKey, Jwk) {
    let enc = EncodingKey::from_rsa_pem(pem).unwrap();
    let mut jwk = Jwk::from_encoding_key(&enc, alg).unwrap();
    jwk.common.key_id = Some(kid.to_owned());
    jwk.common.public_key_use = Some(PublicKeyUse::Signature);
    (enc, jwk)
}

fn ed25519_key_and_jwk(seed: [u8; 32], kid: &str) -> (EncodingKey, Jwk) {
    // 48-byte PKCS#8 v1 Ed25519 private key DER
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(&seed);
    let enc = EncodingKey::from_ed_der(&der);
    let mut jwk = Jwk::from_encoding_key(&enc, Algorithm::EdDSA).unwrap();
    jwk.common.key_id = Some(kid.to_owned());
    jwk.common.public_key_use = Some(PublicKeyUse::Signature);
    (enc, jwk)
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut request = Vec::new();
    loop {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            return None;
        }
        request.extend_from_slice(&chunk[..count]);
        let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let header = String::from_utf8_lossy(&request[..end]);
        let length = header
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap_or(0))
            })
            .unwrap_or(0);
        if request.len() >= end + 4 + length {
            break;
        }
    }
    Some(String::from_utf8_lossy(&request).into_owned())
}

async fn write_json_response(stream: &mut tokio::net::TcpStream, status: &str, body: &str) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
}

#[test]
fn unit_github_email_selection_never_trusts_unverified_profile_email() {
    assert_eq!(
        github_emails_endpoint("https://api.github.com/user")
            .unwrap()
            .as_str(),
        "https://api.github.com/user/emails"
    );
    assert_eq!(
        github_emails_endpoint("http://127.0.0.1:9000/api/v3/user/")
            .unwrap()
            .as_str(),
        "http://127.0.0.1:9000/api/v3/user/emails"
    );

    // 1. Spoofed public `/user` email with only unverified `/user/emails` entries: MUST set
    //    `email_verified = Some(false)` and MUST NOT keep spoofed victim string.
    let unverified_entries = vec![GitHubEmailEntry {
        email: "attacker@evil.example".to_owned(),
        primary: true,
        verified: false,
    }];
    let (email, verified) = select_github_email(Some("ceo@victim.example"), &unverified_entries);
    assert_eq!(verified, Some(false));
    assert_eq!(email.as_deref(), Some("attacker@evil.example"));

    // 2. Empty `/user/emails` despite public profile email -> `(None, Some(false))`.
    let (email, verified) = select_github_email(Some("ceo@victim.example"), &[]);
    assert_eq!(email, None);
    assert_eq!(verified, Some(false));

    // 3. `primary && verified` wins even when `/user` email is null (private email setting) or
    //    differs from primary.
    let mixed_entries = vec![
        GitHubEmailEntry {
            email: "secondary@github.example".to_owned(),
            primary: false,
            verified: true,
        },
        GitHubEmailEntry {
            email: "primary@github.example".to_owned(),
            primary: true,
            verified: true,
        },
    ];
    assert_eq!(
        select_github_email(None, &mixed_entries),
        (Some("primary@github.example".to_owned()), Some(true))
    );

    // 4. Primary is unverified, fallback prefers verified entry matching `/user` profile, else
    //    first verified entry.
    let fallback_entries = vec![
        GitHubEmailEntry {
            email: "unverified-primary@github.example".to_owned(),
            primary: true,
            verified: false,
        },
        GitHubEmailEntry {
            email: "first-verified@github.example".to_owned(),
            primary: false,
            verified: true,
        },
        GitHubEmailEntry {
            email: "profile-verified@github.example".to_owned(),
            primary: false,
            verified: true,
        },
    ];
    assert_eq!(
        select_github_email(Some("Profile-Verified@github.example"), &fallback_entries),
        (
            Some("profile-verified@github.example".to_owned()),
            Some(true)
        )
    );
    assert_eq!(
        select_github_email(Some("spoofed@victim.example"), &fallback_entries),
        (Some("first-verified@github.example".to_owned()), Some(true))
    );
}

#[tokio::test]
async fn unit_jwks_signature_claims_nonce_rotation_and_refresh_throttling() {
    let (rsa_enc_1, rsa_jwk_1) = rsa_key_and_jwk(TEST_RSA_KEY_1_PEM, "rsa-kid-1", Algorithm::RS256);
    let (rsa_enc_2, rsa_jwk_2) = rsa_key_and_jwk(TEST_RSA_KEY_2_PEM, "rsa-kid-2", Algorithm::RS256);
    let (ed_enc, ed_jwk) = ed25519_key_and_jwk([42_u8; 32], "ed-kid-1");

    let active_jwks = Arc::new(Mutex::new(JwkSet {
        keys: vec![rsa_jwk_1.clone(), ed_jwk.clone()],
    }));
    let jwks_hits = Arc::new(AtomicUsize::new(0));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jwks_uri = format!("http://{}/jwks", listener.local_addr().unwrap());
    let active_jwks_srv = active_jwks.clone();
    let jwks_hits_srv = jwks_hits.clone();
    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if read_http_request(&mut stream).await.is_some() {
                jwks_hits_srv.fetch_add(1, Ordering::SeqCst);
                let body = serde_json::to_string(&*active_jwks_srv.lock().unwrap()).unwrap();
                write_json_response(&mut stream, "200 OK", &body).await;
            }
        }
    });

    let client = build_test_client(&[]);
    let issuer = "https://idp.example";
    let client_id = "palpo-client";
    let now = now_unix_secs();

    // 1. Valid RS256 token & valid EdDSA token (including array `aud` + matching `azp`) succeed.
    let mut rs_header = Header::new(Algorithm::RS256);
    rs_header.kid = Some("rsa-kid-1".to_owned());
    let valid_rs256 = jsonwebtoken::encode(
        &rs_header,
        &json!({
            "iss": issuer,
            "sub": "alice-rsa",
            "aud": client_id,
            "exp": now + 300,
            "iat": now,
            "nonce": "nonce-abc",
            "email": "alice@example.org",
            "email_verified": true,
        }),
        &rsa_enc_1,
    )
    .unwrap();

    let claims = verify_oidc_id_token_with(
        &valid_rs256,
        &jwks_uri,
        issuer,
        client_id,
        Some("nonce-abc"),
        &client,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(claims.sub, "alice-rsa");
    assert_eq!(jwks_hits.load(Ordering::SeqCst), 1);

    let mut ed_header = Header::new(Algorithm::EdDSA);
    ed_header.kid = Some("ed-kid-1".to_owned());
    let valid_eddsa = jsonwebtoken::encode(
        &ed_header,
        &json!({
            "iss": issuer,
            "sub": "alice-ed",
            "aud": [client_id, "secondary-aud"],
            "azp": client_id,
            "exp": now + 300,
            "iat": now,
            "nonce": "nonce-ed",
        }),
        &ed_enc,
    )
    .unwrap();
    let ed_claims = verify_oidc_id_token_with(
        &valid_eddsa,
        &jwks_uri,
        issuer,
        client_id,
        Some("nonce-ed"),
        &client,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(ed_claims.sub, "alice-ed");
    // Served from JWKS cache without an extra HTTP call.
    assert_eq!(jwks_hits.load(Ordering::SeqCst), 1);

    // 2. Rejections: tampered signature, alg=none, alg=HS256 confusion, wrong/missing nonce, wrong
    //    aud, multi-aud without matching azp, wrong iss, expired exp.
    let mut parts: Vec<&str> = valid_rs256.split('.').collect();
    let tampered_payload = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "iss": issuer,
            "sub": "admin-spoof",
            "aud": client_id,
            "exp": now + 300,
            "nonce": "nonce-abc",
        }))
        .unwrap(),
    );
    let tampered_jwt = format!("{}.{}.{}", parts[0], tampered_payload, parts[2]);
    let alg_none_header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let alg_none_dot = format!("{alg_none_header}.{tampered_payload}.");
    let alg_none_fake_sig = format!("{alg_none_header}.{tampered_payload}.fakesig");

    let mut hs_header = Header::new(Algorithm::HS256);
    hs_header.kid = Some("rsa-kid-1".to_owned());
    let hs256_confused = jsonwebtoken::encode(
        &hs_header,
        &json!({
            "iss": issuer,
            "sub": "hs256-attacker",
            "aud": client_id,
            "exp": now + 300,
            "nonce": "nonce-abc",
        }),
        &EncodingKey::from_secret(TEST_RSA_KEY_1_PEM).unwrap(),
    )
    .unwrap();

    let wrong_aud = jsonwebtoken::encode(
        &rs_header,
        &json!({"iss": issuer, "sub": "u", "aud": "other-client", "exp": now + 300, "nonce": "nonce-abc"}),
        &rsa_enc_1,
    )
    .unwrap();
    let multi_aud_bad_azp = jsonwebtoken::encode(
        &rs_header,
        &json!({"iss": issuer, "sub": "u", "aud": [client_id, "other"], "azp": "other", "exp": now + 300, "nonce": "nonce-abc"}),
        &rsa_enc_1,
    )
    .unwrap();
    let wrong_iss = jsonwebtoken::encode(
        &rs_header,
        &json!({"iss": "https://evil.example", "sub": "u", "aud": client_id, "exp": now + 300, "nonce": "nonce-abc"}),
        &rsa_enc_1,
    )
    .unwrap();
    let expired_jwt = jsonwebtoken::encode(
        &rs_header,
        &json!({"iss": issuer, "sub": "u", "aud": client_id, "exp": now - 120, "nonce": "nonce-abc"}),
        &rsa_enc_1,
    )
    .unwrap();
    let missing_nonce_jwt = jsonwebtoken::encode(
        &rs_header,
        &json!({"iss": issuer, "sub": "u", "aud": client_id, "exp": now + 300}),
        &rsa_enc_1,
    )
    .unwrap();

    parts.clear();
    for bad_token in [
        tampered_jwt.as_str(),
        alg_none_dot.as_str(),
        alg_none_fake_sig.as_str(),
        hs256_confused.as_str(),
        wrong_aud.as_str(),
        multi_aud_bad_azp.as_str(),
        wrong_iss.as_str(),
        expired_jwt.as_str(),
        missing_nonce_jwt.as_str(),
    ] {
        assert!(
            verify_oidc_id_token_with(
                bad_token,
                &jwks_uri,
                issuer,
                client_id,
                Some("nonce-abc"),
                &client,
                &[],
            )
            .await
            .is_err(),
            "accepted invalid token: {bad_token}"
        );
    }
    // Wrong expected nonce must also fail.
    assert!(
        verify_oidc_id_token_with(
            &valid_rs256,
            &jwks_uri,
            issuer,
            client_id,
            Some("wrong-nonce"),
            &client,
            &[],
        )
        .await
        .is_err()
    );

    // 3. Key rotation: switch active JWKS to `rsa-kid-2`. First unknown `kid` refreshes JWKS
    //    immediately and verifies; subsequent unknown `kid` spam within cooldown does NOT storm
    //    `/jwks`.
    *active_jwks.lock().unwrap() = JwkSet {
        keys: vec![rsa_jwk_2],
    };
    let mut rotated_header = Header::new(Algorithm::RS256);
    rotated_header.kid = Some("rsa-kid-2".to_owned());
    let rotated_token = jsonwebtoken::encode(
        &rotated_header,
        &json!({
            "iss": issuer,
            "sub": "alice-rotated",
            "aud": client_id,
            "exp": now + 300,
            "nonce": "nonce-rot",
        }),
        &rsa_enc_2,
    )
    .unwrap();
    let rotated_claims = verify_oidc_id_token_with(
        &rotated_token,
        &jwks_uri,
        issuer,
        client_id,
        Some("nonce-rot"),
        &client,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(rotated_claims.sub, "alice-rotated");
    assert_eq!(jwks_hits.load(Ordering::SeqCst), 2);

    for i in 0..4 {
        let mut spam_header = Header::new(Algorithm::RS256);
        spam_header.kid = Some(format!("unknown-spam-kid-{i}"));
        let spam_token = jsonwebtoken::encode(
            &spam_header,
            &json!({"iss": issuer, "sub": "u", "aud": client_id, "exp": now + 300, "nonce": "n"}),
            &rsa_enc_1,
        )
        .unwrap();
        assert!(
            verify_oidc_id_token_with(
                &spam_token,
                &jwks_uri,
                issuer,
                client_id,
                Some("n"),
                &client,
                &[],
            )
            .await
            .is_err()
        );
    }
    assert_eq!(
        jwks_hits.load(Ordering::SeqCst),
        2,
        "unknown-kid spam within cooldown must not trigger refresh storm"
    );

    srv.abort();
}

#[tokio::test]
async fn unit_ssrf_default_denylist_and_oversized_responses_are_rejected() {
    let default_denied =
        config::parse_cidr_range_denylist(&config::default_ip_range_denylist()).unwrap();
    let strict_client = build_test_client(&default_denied);

    // 1. Default denylist blocks loopback, RFC1918, link-local metadata, IPv6 loopback, non-HTTP,
    //    and credentials.
    for blocked_issuer in [
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
        "http://10.0.0.1",
        "http://172.16.0.1",
        "http://192.168.1.1",
        "http://169.254.169.254",
        "file:///etc/passwd",
        "https://user:secret@idp.example",
    ] {
        assert!(
            discover_oidc_metadata_with(blocked_issuer, &strict_client, &default_denied)
                .await
                .is_err(),
            "SSRF guard failed to block issuer {blocked_issuer}"
        );
    }

    let dummy_provider = OidcProviderConfig {
        issuer: "https://idp.example".to_owned(),
        client_id: "c".to_owned(),
        client_secret: "s".to_owned(),
        redirect_uri: "https://matrix.example/_matrix/client/oidc/callback".to_owned(),
        scopes: vec!["openid".to_owned()],
        additional_params: BTreeMap::new(),
        skip_tls_verify: false,
        display_name: None,
        attribute_mapping: BTreeMap::new(),
    };
    for blocked_endpoint in [
        "http://127.0.0.1:9999/token",
        "http://10.0.0.1/token",
        "http://169.254.169.254/latest/meta-data",
        "ftp://idp.example/token",
    ] {
        let bad_token_info = OidcProviderInfo {
            authorization_endpoint: "https://idp.example/auth".to_owned(),
            token_endpoint: blocked_endpoint.to_owned(),
            userinfo_endpoint: "https://idp.example/userinfo".to_owned(),
            jwks_uri: Some("https://idp.example/jwks".to_owned()),
            issuer: "https://idp.example".to_owned(),
        };
        assert!(
            exchange_code_for_tokens_with(
                "code",
                &dummy_provider,
                &bad_token_info,
                None,
                &strict_client,
                &default_denied,
            )
            .await
            .is_err(),
            "SSRF guard failed to block token_endpoint {blocked_endpoint}"
        );

        let bad_userinfo = OidcProviderInfo {
            token_endpoint: "https://idp.example/token".to_owned(),
            userinfo_endpoint: blocked_endpoint.to_owned(),
            ..bad_token_info
        };
        assert!(
            get_user_info_from_provider_with(
                "tok",
                &bad_userinfo,
                &dummy_provider,
                &strict_client,
                &default_denied,
            )
            .await
            .is_err(),
            "SSRF guard failed to block userinfo_endpoint {blocked_endpoint}"
        );
    }

    // 2. Oversized responses (> OIDC_JSON_RESPONSE_MAX_BYTES) are rejected cleanly with
    //    M_TOO_LARGE.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if read_http_request(&mut stream).await.is_some() {
                let padding = "a".repeat(OIDC_JSON_RESPONSE_MAX_BYTES + 4096);
                let body = format!(r#"{{"padding":"{padding}"}}"#);
                write_json_response(&mut stream, "200 OK", &body).await;
            }
        }
    });

    let loopback_client = build_test_client(&[]);
    let err = discover_oidc_metadata_with(&origin, &loopback_client, &[])
        .await
        .unwrap_err();
    assert_eq!(err.kind, crate::core::error::ErrorKind::TooLarge);
    srv.abort();
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
fn review_oidc_jwks_nonce_ssrf_and_github_verified_email() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_review_oidc_jwks_nonce_ssrf_and_github_verified_email());
        })
        .unwrap()
        .join()
        .unwrap();
}

#[derive(Clone)]
enum MockTokenBehavior {
    ValidKey1,
    ValidKey2,
    MissingIdToken,
    TamperedSignature,
    AlgNone,
    AlgHs256,
    WrongNonce,
    MissingNonce,
    WrongAudience,
    WrongIssuer,
    ExpiredExp,
    MismatchedUserInfoSub,
    OversizedTokenResponse,
}

#[derive(Clone)]
enum MockGitHubEmailsBehavior {
    UnverifiedPublicSpoof,
    ForbiddenEmailsEndpoint,
    VerifiedPrimaryPrivateProfile,
}

async fn send_http(request: RequestBuilder, service: &Service) -> Response {
    let router = service.router();
    tokio::spawn(async move { request.send(router).await })
        .await
        .unwrap()
}

async fn binding_count() -> i64 {
    crate::data::schema::oidc_identity_bindings::table
        .count()
        .get_result(&mut crate::data::db())
        .await
        .unwrap()
}

async fn run_review_oidc_jwks_nonce_ssrf_and_github_verified_email() {
    crate::test_database::init();

    let (rsa_enc_1, rsa_jwk_1) = rsa_key_and_jwk(TEST_RSA_KEY_1_PEM, "rsa-key-1", Algorithm::RS256);
    let (rsa_enc_2, rsa_jwk_2) = rsa_key_and_jwk(TEST_RSA_KEY_2_PEM, "rsa-key-2", Algorithm::RS256);

    let active_jwks = Arc::new(Mutex::new(JwkSet {
        keys: vec![rsa_jwk_1],
    }));
    let token_behavior = Arc::new(Mutex::new(MockTokenBehavior::ValidKey1));
    let jwks_fetch_count = Arc::new(AtomicUsize::new(0));

    // 1. Programmable OIDC IdP + rogue SSRF/oversized mock endpoints.
    let oidc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let oidc_base = format!("http://{}", oidc_listener.local_addr().unwrap());
    let oidc_issuer = format!("{oidc_base}/oidc");
    let no_jwks_issuer = format!("{oidc_base}/no-jwks");
    let ssrf_token_issuer = format!("{oidc_base}/ssrf-token");
    let ssrf_jwks_issuer = format!("{oidc_base}/ssrf-jwks");
    let ssrf_redirect_issuer = format!("{oidc_base}/ssrf-redirect");
    let oversized_issuer = format!("{oidc_base}/oversized");

    let active_jwks_bg = active_jwks.clone();
    let token_behavior_bg = token_behavior.clone();
    let jwks_fetch_bg = jwks_fetch_count.clone();
    let oidc_base_bg = oidc_base.clone();
    let oidc_issuer_bg = oidc_issuer.clone();
    let no_jwks_issuer_bg = no_jwks_issuer.clone();
    let ssrf_token_issuer_bg = ssrf_token_issuer.clone();
    let ssrf_jwks_issuer_bg = ssrf_jwks_issuer.clone();
    let oidc_server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = oidc_listener.accept().await {
            let Some(req) = read_http_request(&mut stream).await else {
                continue;
            };
            let first_line = req.lines().next().unwrap_or("");
            if first_line.starts_with("GET /oidc/.well-known/openid-configuration ") {
                let doc = json!({
                    "issuer": oidc_issuer_bg,
                    "authorization_endpoint": format!("{oidc_base_bg}/oidc/authorize"),
                    "token_endpoint": format!("{oidc_base_bg}/oidc/token"),
                    "userinfo_endpoint": format!("{oidc_base_bg}/oidc/userinfo"),
                    "jwks_uri": format!("{oidc_base_bg}/oidc/jwks"),
                });
                write_json_response(&mut stream, "200 OK", &doc.to_string()).await;
            } else if first_line.starts_with("GET /no-jwks/.well-known/openid-configuration ") {
                let doc = json!({
                    "issuer": no_jwks_issuer_bg,
                    "authorization_endpoint": format!("{oidc_base_bg}/oidc/authorize"),
                    "token_endpoint": format!("{oidc_base_bg}/oidc/token"),
                    "userinfo_endpoint": format!("{oidc_base_bg}/oidc/userinfo"),
                });
                write_json_response(&mut stream, "200 OK", &doc.to_string()).await;
            } else if first_line.starts_with("GET /ssrf-token/.well-known/openid-configuration ") {
                let doc = json!({
                    "issuer": ssrf_token_issuer_bg,
                    "authorization_endpoint": format!("{oidc_base_bg}/oidc/authorize"),
                    "token_endpoint": "http://169.254.169.254/latest/meta-data/token",
                    "userinfo_endpoint": format!("{oidc_base_bg}/oidc/userinfo"),
                    "jwks_uri": format!("{oidc_base_bg}/oidc/jwks"),
                });
                write_json_response(&mut stream, "200 OK", &doc.to_string()).await;
            } else if first_line.starts_with("GET /ssrf-jwks/.well-known/openid-configuration ") {
                let doc = json!({
                    "issuer": ssrf_jwks_issuer_bg,
                    "authorization_endpoint": format!("{oidc_base_bg}/oidc/authorize"),
                    "token_endpoint": format!("{oidc_base_bg}/oidc/token"),
                    "userinfo_endpoint": format!("{oidc_base_bg}/oidc/userinfo"),
                    "jwks_uri": "http://192.168.1.1/internal-jwks",
                });
                write_json_response(&mut stream, "200 OK", &doc.to_string()).await;
            } else if first_line.starts_with("GET /ssrf-redirect/.well-known/openid-configuration ")
            {
                let redirect = b"HTTP/1.1 302 Found\r\nLocation: http://10.0.0.1/.well-known/openid-configuration\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(redirect).await;
            } else if first_line.starts_with("GET /oversized/.well-known/openid-configuration ") {
                let padding = "x".repeat(OIDC_JSON_RESPONSE_MAX_BYTES + 2048);
                let body = format!(r#"{{"padding":"{padding}"}}"#);
                write_json_response(&mut stream, "200 OK", &body).await;
            } else if first_line.starts_with("GET /oidc/jwks ") {
                jwks_fetch_bg.fetch_add(1, Ordering::SeqCst);
                let body = serde_json::to_string(&*active_jwks_bg.lock().unwrap()).unwrap();
                write_json_response(&mut stream, "200 OK", &body).await;
            } else if first_line.starts_with("POST /oidc/token ") {
                let (_, body) = req.split_once("\r\n\r\n").unwrap_or(("", ""));
                let code = url::form_urlencoded::parse(body.as_bytes())
                    .find(|(k, _)| k == "code")
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default();
                let nonce = code.strip_prefix("code:").unwrap_or("");
                let now = now_unix_secs();
                let behavior = token_behavior_bg.lock().unwrap().clone();

                let mut h1 = Header::new(Algorithm::RS256);
                h1.kid = Some("rsa-key-1".to_owned());
                let mut h2 = Header::new(Algorithm::RS256);
                h2.kid = Some("rsa-key-2".to_owned());

                match behavior {
                    MockTokenBehavior::OversizedTokenResponse => {
                        let padding = "y".repeat(OIDC_JSON_RESPONSE_MAX_BYTES + 2048);
                        let huge =
                            format!(r#"{{"access_token":"{padding}","token_type":"Bearer"}}"#);
                        write_json_response(&mut stream, "200 OK", &huge).await;
                        continue;
                    }
                    MockTokenBehavior::MissingIdToken => {
                        let tok = json!({
                            "access_token": "tok-valid",
                            "token_type": "Bearer",
                            "expires_in": 300,
                        });
                        write_json_response(&mut stream, "200 OK", &tok.to_string()).await;
                        continue;
                    }
                    _ => {}
                }

                let (id_token, access_token) = match behavior {
                    MockTokenBehavior::ValidKey1 => (
                        jsonwebtoken::encode(
                            &h1,
                            &json!({
                                "iss": oidc_issuer_bg,
                                "sub": "oidc-alice-1",
                                "aud": "palpo-oidc-client",
                                "exp": now + 300,
                                "iat": now,
                                "nonce": nonce,
                            }),
                            &rsa_enc_1,
                        )
                        .unwrap(),
                        "tok-alice-1",
                    ),
                    MockTokenBehavior::ValidKey2 => (
                        jsonwebtoken::encode(
                            &h2,
                            &json!({
                                "iss": oidc_issuer_bg,
                                "sub": "oidc-bob-2",
                                "aud": "palpo-oidc-client",
                                "exp": now + 300,
                                "iat": now,
                                "nonce": nonce,
                            }),
                            &rsa_enc_2,
                        )
                        .unwrap(),
                        "tok-bob-2",
                    ),
                    MockTokenBehavior::TamperedSignature => {
                        let valid = jsonwebtoken::encode(
                            &h1,
                            &json!({
                                "iss": oidc_issuer_bg,
                                "sub": "oidc-alice-1",
                                "aud": "palpo-oidc-client",
                                "exp": now + 300,
                                "nonce": nonce,
                            }),
                            &rsa_enc_2, // signed with key 2 while claiming kid=rsa-key-1!
                        )
                        .unwrap();
                        (valid, "tok-alice-1")
                    }
                    MockTokenBehavior::AlgNone => {
                        let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
                        let pld = URL_SAFE_NO_PAD.encode(
                            serde_json::to_vec(&json!({
                                "iss": oidc_issuer_bg,
                                "sub": "oidc-alice-1",
                                "aud": "palpo-oidc-client",
                                "exp": now + 300,
                                "nonce": nonce,
                            }))
                            .unwrap(),
                        );
                        (format!("{hdr}.{pld}.unsigned"), "tok-alice-1")
                    }
                    MockTokenBehavior::AlgHs256 => {
                        let mut hs_hdr = Header::new(Algorithm::HS256);
                        hs_hdr.kid = Some("rsa-key-1".to_owned());
                        let confused = jsonwebtoken::encode(
                            &hs_hdr,
                            &json!({
                                "iss": oidc_issuer_bg,
                                "sub": "oidc-alice-1",
                                "aud": "palpo-oidc-client",
                                "exp": now + 300,
                                "nonce": nonce,
                            }),
                            &EncodingKey::from_secret(b"confused-hmac-secret").unwrap(),
                        )
                        .unwrap();
                        (confused, "tok-alice-1")
                    }
                    MockTokenBehavior::WrongNonce => (
                        jsonwebtoken::encode(
                            &h1,
                            &json!({
                                "iss": oidc_issuer_bg,
                                "sub": "oidc-alice-1",
                                "aud": "palpo-oidc-client",
                                "exp": now + 300,
                                "nonce": "replayed-other-session-nonce",
                            }),
                            &rsa_enc_1,
                        )
                        .unwrap(),
                        "tok-alice-1",
                    ),
                    MockTokenBehavior::MissingNonce => (
                        jsonwebtoken::encode(
                            &h1,
                            &json!({
                                "iss": oidc_issuer_bg,
                                "sub": "oidc-alice-1",
                                "aud": "palpo-oidc-client",
                                "exp": now + 300,
                            }),
                            &rsa_enc_1,
                        )
                        .unwrap(),
                        "tok-alice-1",
                    ),
                    MockTokenBehavior::WrongAudience => (
                        jsonwebtoken::encode(
                            &h1,
                            &json!({
                                "iss": oidc_issuer_bg,
                                "sub": "oidc-alice-1",
                                "aud": "wrong-client-id",
                                "exp": now + 300,
                                "nonce": nonce,
                            }),
                            &rsa_enc_1,
                        )
                        .unwrap(),
                        "tok-alice-1",
                    ),
                    MockTokenBehavior::WrongIssuer => (
                        jsonwebtoken::encode(
                            &h1,
                            &json!({
                                "iss": "https://other-issuer.example",
                                "sub": "oidc-alice-1",
                                "aud": "palpo-oidc-client",
                                "exp": now + 300,
                                "nonce": nonce,
                            }),
                            &rsa_enc_1,
                        )
                        .unwrap(),
                        "tok-alice-1",
                    ),
                    MockTokenBehavior::ExpiredExp => (
                        jsonwebtoken::encode(
                            &h1,
                            &json!({
                                "iss": oidc_issuer_bg,
                                "sub": "oidc-alice-1",
                                "aud": "palpo-oidc-client",
                                "exp": now - 180,
                                "nonce": nonce,
                            }),
                            &rsa_enc_1,
                        )
                        .unwrap(),
                        "tok-alice-1",
                    ),
                    MockTokenBehavior::MismatchedUserInfoSub => (
                        jsonwebtoken::encode(
                            &h1,
                            &json!({
                                "iss": oidc_issuer_bg,
                                "sub": "oidc-alice-1",
                                "aud": "palpo-oidc-client",
                                "exp": now + 300,
                                "nonce": nonce,
                            }),
                            &rsa_enc_1,
                        )
                        .unwrap(),
                        "tok-substituted-victim",
                    ),
                    MockTokenBehavior::MissingIdToken
                    | MockTokenBehavior::OversizedTokenResponse => unreachable!(),
                };

                let tok = json!({
                    "access_token": access_token,
                    "token_type": "Bearer",
                    "expires_in": 300,
                    "id_token": id_token,
                });
                write_json_response(&mut stream, "200 OK", &tok.to_string()).await;
            } else if first_line.starts_with("GET /oidc/userinfo ") {
                let req_lower = req.to_ascii_lowercase();
                let user_json = if req_lower.contains("authorization: bearer tok-bob-2") {
                    json!({
                        "sub": "oidc-bob-2",
                        "preferred_username": "bob",
                        "email": "bob@example.org",
                        "email_verified": true,
                    })
                } else if req_lower.contains("authorization: bearer tok-substituted-victim") {
                    json!({
                        "sub": "victim-different-sub",
                        "preferred_username": "victim",
                        "email": "victim@example.org",
                        "email_verified": true,
                    })
                } else {
                    json!({
                        "sub": "oidc-alice-1",
                        "preferred_username": "alice",
                        "email": "alice@example.org",
                        "email_verified": true,
                    })
                };
                write_json_response(&mut stream, "200 OK", &user_json.to_string()).await;
            } else {
                write_json_response(&mut stream, "404 Not Found", r#"{"error":"not_found"}"#).await;
            }
        }
    });

    // 2. Programmable GitHub OAuth mock server (404 on /.well-known/openid-configuration, POST
    //    /login/oauth/access_token, GET /user, GET /user/emails).
    let gh_behavior = Arc::new(Mutex::new(MockGitHubEmailsBehavior::UnverifiedPublicSpoof));
    let gh_emails_hits = Arc::new(AtomicUsize::new(0));
    let gh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gh_origin = format!("http://{}", gh_listener.local_addr().unwrap());
    let gh_behavior_bg = gh_behavior.clone();
    let gh_emails_hits_bg = gh_emails_hits.clone();
    let gh_server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = gh_listener.accept().await {
            let Some(req) = read_http_request(&mut stream).await else {
                continue;
            };
            let first_line = req.lines().next().unwrap_or("");
            if first_line.starts_with("POST /login/oauth/access_token ") {
                assert!(
                    req.to_ascii_lowercase()
                        .contains("accept: application/json")
                );
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({"access_token": "gho_test_token", "token_type": "bearer"}).to_string(),
                )
                .await;
            } else if first_line.starts_with("GET /user ") {
                let mode = gh_behavior_bg.lock().unwrap().clone();
                let profile = match mode {
                    MockGitHubEmailsBehavior::UnverifiedPublicSpoof
                    | MockGitHubEmailsBehavior::ForbiddenEmailsEndpoint => json!({
                        "id": 778899,
                        "login": "spoofactor",
                        "name": "Spoof Actor",
                        "email": "ceo@victim.example",
                    }),
                    MockGitHubEmailsBehavior::VerifiedPrimaryPrivateProfile => json!({
                        "id": 424242,
                        "login": "octocat",
                        "name": "The Octocat",
                        "email": null,
                    }),
                };
                write_json_response(&mut stream, "200 OK", &profile.to_string()).await;
            } else if first_line.starts_with("GET /user/emails ") {
                gh_emails_hits_bg.fetch_add(1, Ordering::SeqCst);
                let mode = gh_behavior_bg.lock().unwrap().clone();
                match mode {
                    MockGitHubEmailsBehavior::UnverifiedPublicSpoof => {
                        let emails = json!([
                            {"email": "ceo@victim.example", "primary": true, "verified": false}
                        ]);
                        write_json_response(&mut stream, "200 OK", &emails.to_string()).await;
                    }
                    MockGitHubEmailsBehavior::ForbiddenEmailsEndpoint => {
                        write_json_response(
                            &mut stream,
                            "403 Forbidden",
                            r#"{"message":"Resource not accessible by integration"}"#,
                        )
                        .await;
                    }
                    MockGitHubEmailsBehavior::VerifiedPrimaryPrivateProfile => {
                        let emails = json!([
                            {"email": "unverified@github.example", "primary": false, "verified": false},
                            {"email": "octocat@github.example", "primary": true, "verified": true}
                        ]);
                        write_json_response(&mut stream, "200 OK", &emails.to_string()).await;
                    }
                }
            } else {
                write_json_response(&mut stream, "404 Not Found", r#"{"message":"Not Found"}"#)
                    .await;
            }
        }
    });

    config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": "oidc-security.example",
                "db": { "url": "unused" },
                "ip_range_denylist": [
                    "10.0.0.0/8",
                    "172.16.0.0/12",
                    "192.168.0.0/16",
                    "169.254.0.0/16",
                    "198.18.0.0/15",
                    "fc00::/7"
                ],
                "oidc": {
                    "enable": true,
                    "allow_registration": true,
                    "require_email_verified": true,
                    "sso_allowed_redirect_origins": ["https://client.example"],
                    "providers": {
                        "oidc_rsa": {
                            "issuer": oidc_issuer,
                            "client_id": "palpo-oidc-client",
                            "client_secret": "oidc-secret",
                            "redirect_uri": "https://oidc-security.example/_matrix/client/oidc/callback",
                            "scopes": ["openid", "profile", "email"]
                        },
                        "oidc_no_jwks": {
                            "issuer": no_jwks_issuer,
                            "client_id": "palpo-oidc-client",
                            "client_secret": "oidc-secret",
                            "redirect_uri": "https://oidc-security.example/_matrix/client/oidc/callback",
                            "scopes": ["openid", "profile", "email"]
                        },
                        "ssrf_issuer": {
                            "issuer": "http://10.0.0.1:8080",
                            "client_id": "palpo-oidc-client",
                            "client_secret": "oidc-secret",
                            "redirect_uri": "https://oidc-security.example/_matrix/client/oidc/callback"
                        },
                        "ssrf_token": {
                            "issuer": ssrf_token_issuer,
                            "client_id": "palpo-oidc-client",
                            "client_secret": "oidc-secret",
                            "redirect_uri": "https://oidc-security.example/_matrix/client/oidc/callback"
                        },
                        "ssrf_jwks": {
                            "issuer": ssrf_jwks_issuer,
                            "client_id": "palpo-oidc-client",
                            "client_secret": "oidc-secret",
                            "redirect_uri": "https://oidc-security.example/_matrix/client/oidc/callback"
                        },
                        "ssrf_redirect": {
                            "issuer": ssrf_redirect_issuer,
                            "client_id": "palpo-oidc-client",
                            "client_secret": "oidc-secret",
                            "redirect_uri": "https://oidc-security.example/_matrix/client/oidc/callback"
                        },
                        "oversized": {
                            "issuer": oversized_issuer,
                            "client_id": "palpo-oidc-client",
                            "client_secret": "oidc-secret",
                            "redirect_uri": "https://oidc-security.example/_matrix/client/oidc/callback"
                        },
                        "github": {
                            "issuer": gh_origin,
                            "client_id": "gh-client-id",
                            "client_secret": "gh-client-secret",
                            "redirect_uri": "https://oidc-security.example/_matrix/client/oidc/callback",
                            "scopes": ["read:user", "user:email"]
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

    let service = Service::new(crate::routing::root());

    // === Part A: SSRF, missing-jwks downgrade, and oversized discovery checks ===
    for forbidden_provider in ["ssrf_issuer", "ssrf_token", "ssrf_jwks"] {
        let mut res = send_http(
            TestClient::get(format!(
                "http://localhost/_matrix/client/oidc/auth?provider={forbidden_provider}"
            )),
            &service,
        )
        .await;
        assert_eq!(
            res.status_code,
            Some(StatusCode::FORBIDDEN),
            "provider {forbidden_provider} must fail with 403"
        );
        assert_eq!(
            res.take_json::<Value>().await.unwrap()["errcode"],
            "M_FORBIDDEN"
        );
    }

    for rejected_provider in ["ssrf_redirect", "oidc_no_jwks"] {
        let res = send_http(
            TestClient::get(format!(
                "http://localhost/_matrix/client/oidc/auth?provider={rejected_provider}"
            )),
            &service,
        )
        .await;
        assert_ne!(
            res.status_code,
            Some(StatusCode::FOUND),
            "provider {rejected_provider} must not initiate login"
        );
    }

    let mut oversized_res = send_http(
        TestClient::get("http://localhost/_matrix/client/oidc/auth?provider=oversized"),
        &service,
    )
    .await;
    assert_eq!(
        oversized_res.status_code,
        Some(StatusCode::PAYLOAD_TOO_LARGE)
    );
    assert_eq!(
        oversized_res.take_json::<Value>().await.unwrap()["errcode"],
        "M_TOO_LARGE"
    );

    // === Helper to initiate `/oidc/auth` and extract `(state, Option<nonce>, cookie)` ===
    let start_flow = |provider: &'static str| {
        let svc = &service;
        async move {
            let res = send_http(
                TestClient::get(format!(
                    "http://localhost/_matrix/client/oidc/auth?provider={provider}"
                )),
                svc,
            )
            .await;
            assert_eq!(res.status_code, Some(StatusCode::FOUND));
            let loc = Url::parse(res.headers()["location"].to_str().unwrap()).unwrap();
            let state = loc
                .query_pairs()
                .find(|(k, _)| k == "state")
                .map(|(_, v)| v.into_owned())
                .unwrap();
            let nonce = loc
                .query_pairs()
                .find(|(k, _)| k == "nonce")
                .map(|(_, v)| v.into_owned());
            let cookie = res.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned();
            (state, nonce, cookie)
        }
    };

    // === Part B: Negative OIDC `id_token`, `nonce`, `sub`, and oversized token checks ===
    for bad_behavior in [
        MockTokenBehavior::MissingIdToken,
        MockTokenBehavior::TamperedSignature,
        MockTokenBehavior::AlgNone,
        MockTokenBehavior::AlgHs256,
        MockTokenBehavior::WrongNonce,
        MockTokenBehavior::MissingNonce,
        MockTokenBehavior::WrongAudience,
        MockTokenBehavior::WrongIssuer,
        MockTokenBehavior::ExpiredExp,
        MockTokenBehavior::MismatchedUserInfoSub,
    ] {
        *token_behavior.lock().unwrap() = bad_behavior.clone();
        let (state, nonce, cookie) = start_flow("oidc_rsa").await;
        let nonce = nonce.expect("OIDC flow must include nonce in authorization redirect");
        let mut cb = Url::parse("http://localhost/_matrix/client/oidc/callback").unwrap();
        cb.query_pairs_mut()
            .append_pair("code", &format!("code:{nonce}"))
            .append_pair("state", &state);
        let mut res = send_http(
            TestClient::get(cb).add_header("Cookie", cookie, true),
            &service,
        )
        .await;
        assert_eq!(
            res.status_code,
            Some(StatusCode::UNAUTHORIZED),
            "invalid OIDC callback behavior {:?} must be rejected with 401",
            std::mem::discriminant(&bad_behavior)
        );
        assert_eq!(
            res.take_json::<Value>().await.unwrap()["errcode"],
            "M_UNAUTHORIZED"
        );
        assert_eq!(binding_count().await, 0);
    }

    *token_behavior.lock().unwrap() = MockTokenBehavior::OversizedTokenResponse;
    {
        let (state, nonce, cookie) = start_flow("oidc_rsa").await;
        let nonce = nonce.unwrap();
        let mut cb = Url::parse("http://localhost/_matrix/client/oidc/callback").unwrap();
        cb.query_pairs_mut()
            .append_pair("code", &format!("code:{nonce}"))
            .append_pair("state", &state);
        let mut res = send_http(
            TestClient::get(cb).add_header("Cookie", cookie, true),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::PAYLOAD_TOO_LARGE));
        assert_eq!(
            res.take_json::<Value>().await.unwrap()["errcode"],
            "M_TOO_LARGE"
        );
        assert_eq!(binding_count().await, 0);
    }

    // === Part C: Valid RS256 OIDC login + Key Rotation (`rsa-key-1` -> `rsa-key-2`) ===
    *token_behavior.lock().unwrap() = MockTokenBehavior::ValidKey1;
    {
        let (state, nonce, cookie) = start_flow("oidc_rsa").await;
        let nonce = nonce.unwrap();
        let mut cb = Url::parse("http://localhost/_matrix/client/oidc/callback").unwrap();
        cb.query_pairs_mut()
            .append_pair("code", &format!("code:{nonce}"))
            .append_pair("state", &state);
        let mut res = send_http(
            TestClient::get(cb).add_header("Cookie", cookie, true),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        let login: Value = res.take_json().await.unwrap();
        assert_eq!(
            login["user_id"],
            "@alice_oidc-alice-1:oidc-security.example"
        );
        let access_token = login["access_token"].as_str().unwrap();
        let mut whoami = send_http(
            TestClient::get("http://localhost/_matrix/client/v3/account/whoami").add_header(
                "Authorization",
                format!("Bearer {access_token}"),
                true,
            ),
            &service,
        )
        .await;
        assert_eq!(whoami.status_code, Some(StatusCode::OK));
        assert_eq!(
            whoami.take_json::<Value>().await.unwrap()["user_id"],
            "@alice_oidc-alice-1:oidc-security.example"
        );
        assert_eq!(binding_count().await, 1);
    }
    let fetches_before_rotation = jwks_fetch_count.load(Ordering::SeqCst);
    assert!(fetches_before_rotation >= 1);

    // Rotate IdP signing key to `rsa-key-2` and verify automatic unknown-`kid` JWKS refresh.
    *active_jwks.lock().unwrap() = JwkSet {
        keys: vec![rsa_jwk_2],
    };
    *token_behavior.lock().unwrap() = MockTokenBehavior::ValidKey2;
    {
        let (state, nonce, cookie) = start_flow("oidc_rsa").await;
        let nonce = nonce.unwrap();
        let mut cb = Url::parse("http://localhost/_matrix/client/oidc/callback").unwrap();
        cb.query_pairs_mut()
            .append_pair("code", &format!("code:{nonce}"))
            .append_pair("state", &state);
        let mut res = send_http(
            TestClient::get(cb).add_header("Cookie", cookie, true),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        let login: Value = res.take_json().await.unwrap();
        assert_eq!(login["user_id"], "@bob_oidc-bob-2:oidc-security.example");
        assert_eq!(binding_count().await, 2);
    }
    assert_eq!(
        jwks_fetch_count.load(Ordering::SeqCst),
        fetches_before_rotation + 1,
        "unknown kid after rotation must refresh JWKS exactly once"
    );

    // === Part D: GitHub OAuth verified-email enforcement ===
    for unverified_gh_mode in [
        MockGitHubEmailsBehavior::UnverifiedPublicSpoof,
        MockGitHubEmailsBehavior::ForbiddenEmailsEndpoint,
    ] {
        *gh_behavior.lock().unwrap() = unverified_gh_mode;
        let (state, nonce, cookie) = start_flow("github").await;
        assert!(
            nonce.is_none(),
            "pure OAuth2 GitHub flow without openid scope must not attach OIDC nonce"
        );
        let mut cb = Url::parse("http://localhost/_matrix/client/oidc/callback").unwrap();
        cb.query_pairs_mut()
            .append_pair("code", "gh-auth-code")
            .append_pair("state", &state);
        let mut res = send_http(
            TestClient::get(cb).add_header("Cookie", cookie, true),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::FORBIDDEN));
        assert_eq!(
            res.take_json::<Value>().await.unwrap()["errcode"],
            "M_FORBIDDEN"
        );
        assert_eq!(
            binding_count().await,
            2,
            "unverified GitHub public profile email must not create an account"
        );
    }
    assert!(gh_emails_hits.load(Ordering::SeqCst) >= 2);

    *gh_behavior.lock().unwrap() = MockGitHubEmailsBehavior::VerifiedPrimaryPrivateProfile;
    {
        let (state, _, cookie) = start_flow("github").await;
        let mut cb = Url::parse("http://localhost/_matrix/client/oidc/callback").unwrap();
        cb.query_pairs_mut()
            .append_pair("code", "gh-auth-code")
            .append_pair("state", &state);
        let mut res = send_http(
            TestClient::get(cb).add_header("Cookie", cookie, true),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        let login: Value = res.take_json().await.unwrap();
        assert_eq!(login["user_id"], "@octocat_424242:oidc-security.example");
        assert_eq!(binding_count().await, 3);
    }

    oidc_server.abort();
    gh_server.abort();
}

#[test]
fn fallback_email_verified_requires_matching_email_address() {
    use super::{
        OidcAudience, OidcUserInfo, VerifiedIdTokenClaims, merge_verified_id_token_claims,
    };

    let id_claims = VerifiedIdTokenClaims {
        iss: "https://idp.example".to_owned(),
        sub: "sub-1".to_owned(),
        aud: OidcAudience::Single("client-1".to_owned()),
        exp: 9_999_999_999,
        nonce: Some("nonce-1".to_owned()),
        azp: None,
        email: Some("old-verified@example.test".to_owned()),
        email_verified: Some(true),
        name: Some("Alice".to_owned()),
        picture: None,
        preferred_username: Some("alice".to_owned()),
    };

    // 1. UserInfo supplies a DIFFERENT email without `email_verified`: must NOT inherit
    //    `Some(true)`.
    let mut mismatched = OidcUserInfo {
        sub: "sub-1".to_owned(),
        email: Some("new-unverified@example.test".to_owned()),
        name: None,
        picture: None,
        email_verified: None,
        preferred_username: None,
        claims: serde_json::Map::new(),
    };
    merge_verified_id_token_claims(&mut mismatched, &id_claims).unwrap();
    assert_eq!(
        mismatched.email.as_deref(),
        Some("new-unverified@example.test")
    );
    assert_eq!(
        mismatched.email_verified, None,
        "must not copy id_token email_verified onto a different UserInfo email"
    );

    // 2. UserInfo supplies the SAME email (case-insensitively) without `email_verified`: inherits
    //    `Some(true)`.
    let mut matching = OidcUserInfo {
        sub: "sub-1".to_owned(),
        email: Some("Old-Verified@example.test".to_owned()),
        name: None,
        picture: None,
        email_verified: None,
        preferred_username: None,
        claims: serde_json::Map::new(),
    };
    merge_verified_id_token_claims(&mut matching, &id_claims).unwrap();
    assert_eq!(matching.email_verified, Some(true));

    // 3. UserInfo omits `email` completely: inherits BOTH `email` and `email_verified` together.
    let mut missing = OidcUserInfo {
        sub: "sub-1".to_owned(),
        email: None,
        name: None,
        picture: None,
        email_verified: None,
        preferred_username: None,
        claims: serde_json::Map::new(),
    };
    merge_verified_id_token_claims(&mut missing, &id_claims).unwrap();
    assert_eq!(missing.email.as_deref(), Some("old-verified@example.test"));
    assert_eq!(missing.email_verified, Some(true));

    // An address supplied only by the token takes its verification flag from the token.
    for verified in [None, Some(false)] {
        missing.email = None;
        missing.email_verified = Some(true);
        let claims = VerifiedIdTokenClaims {
            email_verified: verified,
            ..id_claims.clone()
        };
        merge_verified_id_token_claims(&mut missing, &claims).unwrap();
        assert_eq!(missing.email, claims.email);
        assert_eq!(missing.email_verified, verified);
    }
}
