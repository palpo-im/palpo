use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use image::{ImageFormat, Rgba, RgbaImage};
use salvo::conn::Acceptor;
use salvo::http::ResBody;
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::core::{OwnedDeviceId, UnixMillis, UserId};
use crate::{config, data, storage};

async fn send(request: RequestBuilder, service: &Service) -> Response {
    let router = service.router();
    tokio::spawn(async move { request.send(router).await })
        .await
        .unwrap()
}

async fn create_local_user(localpart: &str, token: &str) {
    let user_id = UserId::parse(format!("@{localpart}:review.example")).unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: user_id.clone(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: true,
        localpart: localpart.into(),
        server_name: user_id.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::user::device::create_device(&user_id, &OwnedDeviceId::from("D"), token, None, None)
        .await
        .unwrap();
}

fn one_pixel_png() -> Vec<u8> {
    let mut img = RgbaImage::new(1, 1);
    img.put_pixel(0, 0, Rgba([12, 34, 56, 255]));
    let mut bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .unwrap();
    bytes
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_get_rate_limits_ipv6_streaming_media_and_preview_single_fetch() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn run() {
    crate::test_database::init();
    let storage_dir = tempfile::tempdir().unwrap();

    // Upstream HTTP server for both URL preview (single-GET verification) and
    // OIDC `auth_metadata` (safe redirect & bounded body verification).
    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let upstream_base = format!("http://{upstream_addr}");

    let html_hits = Arc::new(AtomicUsize::new(0));
    let og_img_hits = Arc::new(AtomicUsize::new(0));
    let direct_img_hits = Arc::new(AtomicUsize::new(0));
    let oidc_mode = Arc::new(AtomicUsize::new(0));
    let png_bytes = Arc::new(one_pixel_png());

    let peer_html_hits = html_hits.clone();
    let peer_og_hits = og_img_hits.clone();
    let peer_direct_hits = direct_img_hits.clone();
    let peer_oidc_mode = oidc_mode.clone();
    let peer_png = png_bytes.clone();
    let peer_base = upstream_base.clone();

    let upstream_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = upstream_listener.accept().await {
            let html_hits = peer_html_hits.clone();
            let og_hits = peer_og_hits.clone();
            let direct_hits = peer_direct_hits.clone();
            let oidc_mode = peer_oidc_mode.clone();
            let png = peer_png.clone();
            let base = peer_base.clone();
            tokio::spawn(async move {
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 1024];
                while !req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                }
                let first_line = String::from_utf8_lossy(&req_buf);
                let path = first_line
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                match path {
                    "/article" => {
                        let count = html_hits.fetch_add(1, Ordering::SeqCst) + 1;
                        if count > 1 {
                            let reply = b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: 11\r\nConnection: close\r\n\r\ndouble-get!";
                            let _ = stream.write_all(reply).await;
                            return;
                        }
                        let body = format!(
                            "<html><head><meta property=\"og:title\" content=\"Single Fetch\"><meta property=\"og:image\" content=\"{base}/og.png\"></head><body>ok</body></html>"
                        );
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(body.as_bytes()).await;
                    }
                    "/og.png" => {
                        let count = og_hits.fetch_add(1, Ordering::SeqCst) + 1;
                        assert_eq!(count, 1, "og:image must be fetched only once");
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            png.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(&png).await;
                    }
                    "/direct.png" => {
                        let count = direct_hits.fetch_add(1, Ordering::SeqCst) + 1;
                        if count > 1 {
                            let body = b"<script>toctou</script>";
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes()).await;
                            let _ = stream.write_all(body).await;
                            return;
                        }
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            png.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(&png).await;
                    }
                    "/.well-known/openid-configuration" => {
                        match oidc_mode.load(Ordering::SeqCst) {
                            0 => {
                                let body = serde_json::to_vec(&json!({
                                    "issuer": base,
                                    "authorization_endpoint": format!("{base}/auth"),
                                    "token_endpoint": format!("{base}/token"),
                                }))
                                .unwrap();
                                let header = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(header.as_bytes()).await;
                                let _ = stream.write_all(&body).await;
                            }
                            1 => {
                                // Redirect to a denylisted benchmark/internal IP literal.
                                let reply = b"HTTP/1.1 302 Found\r\nLocation: http://198.18.0.1/.well-known/openid-configuration\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                let _ = stream.write_all(reply).await;
                            }
                            _ => {
                                // Oversized response (> 256 KiB cap).
                                let oversized = vec![b' '; 256 * 1024 + 4096];
                                let header = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    oversized.len()
                                );
                                let _ = stream.write_all(header.as_bytes()).await;
                                let _ = stream.write_all(&oversized).await;
                            }
                        }
                    }
                    _ => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                            .await;
                    }
                }
            });
        }
    });

    config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": "review.example",
                "db": { "url": "unused" },
                "ip_range_denylist": ["198.18.0.0/15"],
                "trusted_proxies": ["127.0.0.0/8", "172.16.0.0/12"],
                "rc_read": { "per_second": 0.0001, "burst": 2 },
                "media": { "allow_legacy": true, "freeze_legacy": false },
                "url_preview": { "domain_explicit_allowlist": ["127.0.0.1"] },
                "delegated_auth": {
                    "enable": true,
                    "issuer": upstream_base,
                    "client_id": "palpo",
                    "client_secret": "secret"
                },
                "storage": { "backend": "fs", "root": storage_dir.path().to_str().unwrap() }
            }))
            .unwrap(),
        )
        .unwrap();
    storage::init(&config::get().storage).unwrap();

    for (user, token) in [
        ("alice", "tok-alice"),
        ("bob", "tok-bob"),
        ("charlie", "tok-charlie"),
        ("dave", "tok-dave"),
    ] {
        create_local_user(user, token).await;
    }

    let service = Service::new(crate::routing::root());

    // 1. Upload multi-chunk media (> 64 KiB chunk size) and verify streaming ResBody::Stream.
    let large_payload: Vec<u8> = (0..(160 * 1024)).map(|i| (i % 251) as u8).collect();
    let mut upload_res = send(
        TestClient::post("http://localhost/_matrix/media/v3/upload?filename=evil.html")
            .add_header("Authorization", "Bearer tok-charlie", true)
            .add_header("Content-Type", "text/html", true)
            .body(large_payload.clone()),
        &service,
    )
    .await;
    assert_eq!(upload_res.status_code, Some(StatusCode::OK));
    let upload_json: Value = upload_res.take_json().await.unwrap();
    let media_id = upload_json["content_uri"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();

    let mut download_res = send(
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/media/download/review.example/{media_id}/custom.html"
        ))
        .add_header("Authorization", "Bearer tok-charlie", true),
        &service,
    )
    .await;
    assert_eq!(download_res.status_code, Some(StatusCode::OK));
    assert!(
        matches!(download_res.body, ResBody::Stream(_)),
        "expected local media download to stream via ResBody::Stream"
    );
    assert_eq!(
        download_res.headers()["Content-Length"],
        large_payload.len().to_string()
    );
    assert!(
        download_res.headers()["Content-Disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment")
    );
    assert_eq!(download_res.headers()["X-Content-Type-Options"], "nosniff");
    let streamed_bytes = download_res.take_bytes(None).await.unwrap();
    assert_eq!(streamed_bytes.as_ref(), large_payload.as_slice());

    // Missing media still returns the Matrix not-yet-uploaded error.
    let missing_res = send(
        TestClient::get("http://localhost/_matrix/client/v1/media/download/review.example/missing")
            .add_header("Authorization", "Bearer tok-charlie", true),
        &service,
    )
    .await;
    assert_eq!(missing_res.status_code, Some(StatusCode::GATEWAY_TIMEOUT));

    // 2. Authenticated GET rate limit (`rc_read` burst = 2) and per-user isolation.
    for _ in 0..2 {
        let res = send(
            TestClient::get("http://localhost/_matrix/client/v1/media/config").add_header(
                "Authorization",
                "Bearer tok-alice",
                true,
            ),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
    }
    let mut limited_res = send(
        TestClient::get("http://localhost/_matrix/client/v1/media/config").add_header(
            "Authorization",
            "Bearer tok-alice",
            true,
        ),
        &service,
    )
    .await;
    assert_eq!(limited_res.status_code, Some(StatusCode::TOO_MANY_REQUESTS));
    let limited_json: Value = limited_res.take_json().await.unwrap();
    assert_eq!(limited_json["errcode"], "M_LIMIT_EXCEEDED");

    // Another user retains an independent read bucket.
    let bob_res = send(
        TestClient::get("http://localhost/_matrix/client/v1/media/config").add_header(
            "Authorization",
            "Bearer tok-bob",
            true,
        ),
        &service,
    )
    .await;
    assert_eq!(bob_res.status_code, Some(StatusCode::OK));

    // 3. Unauthenticated GET rate limiting over real TCP: IPv4-mapped IPv6 canonicalization,
    // IPv6 /64 prefix bucketing, and IPv4-mapped trusted_proxies hop traversal.
    let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
    let server_addr = acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();
    let server_task = tokio::spawn(Server::new(acceptor).serve(crate::routing::root()));
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let legacy_download_url =
        format!("http://{server_addr}/_matrix/media/v3/download/review.example/{media_id}");

    // `198.51.100.7` and `::ffff:198.51.100.7` share one bucket (burst = 2).
    for xff in ["198.51.100.7", "::ffff:198.51.100.7"] {
        let resp = http
            .get(&legacy_download_url)
            .header("X-Forwarded-For", xff)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.bytes().await.unwrap().as_ref(), large_payload);
    }
    let mapped_exhausted = http
        .get(&legacy_download_url)
        .header("X-Forwarded-For", "198.51.100.7")
        .send()
        .await
        .unwrap();
    assert_eq!(
        mapped_exhausted.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS
    );

    // Distinct hosts inside `2001:db8:cafe:42::/64` share one /64 bucket.
    for xff in [
        "2001:db8:cafe:42::1",
        "2001:db8:cafe:42:aaaa:bbbb:cccc:dddd",
    ] {
        let resp = http
            .get(&legacy_download_url)
            .header("X-Forwarded-For", xff)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }
    let subnet_exhausted = http
        .get(&legacy_download_url)
        .header("X-Forwarded-For", "2001:db8:cafe:42::9999")
        .send()
        .await
        .unwrap();
    assert_eq!(
        subnet_exhausted.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS
    );

    // `::ffff:172.18.0.2` matches `172.16.0.0/12` in `trusted_proxies`, revealing
    // the distinct `/64` client `2001:db8:cafe:43::1`.
    let other_subnet_resp = http
        .get(&legacy_download_url)
        .header("X-Forwarded-For", "2001:db8:cafe:43::1, ::ffff:172.18.0.2")
        .send()
        .await
        .unwrap();
    assert_eq!(other_subnet_resp.status(), reqwest::StatusCode::OK);

    // 4. URL preview performs a single GET per target URL (and single GET for og:image).
    let article_target =
        url::form_urlencoded::byte_serialize(format!("{upstream_base}/article").as_bytes())
            .collect::<String>();
    let mut preview_html_res = send(
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/media/preview_url?url={article_target}"
        ))
        .add_header("Authorization", "Bearer tok-dave", true),
        &service,
    )
    .await;
    assert_eq!(preview_html_res.status_code, Some(StatusCode::OK));
    let preview_html_json: Value = preview_html_res.take_json().await.unwrap();
    assert_eq!(preview_html_json["og:title"], "Single Fetch");
    assert!(
        preview_html_json["og:image"]
            .as_str()
            .unwrap()
            .starts_with("mxc://review.example/")
    );
    assert_eq!(html_hits.load(Ordering::SeqCst), 1);
    assert_eq!(og_img_hits.load(Ordering::SeqCst), 1);

    let direct_target =
        url::form_urlencoded::byte_serialize(format!("{upstream_base}/direct.png").as_bytes())
            .collect::<String>();
    let mut preview_img_res = send(
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/media/preview_url?url={direct_target}"
        ))
        .add_header("Authorization", "Bearer tok-dave", true),
        &service,
    )
    .await;
    assert_eq!(preview_img_res.status_code, Some(StatusCode::OK));
    let preview_img_json: Value = preview_img_res.take_json().await.unwrap();
    assert!(
        preview_img_json["og:image"]
            .as_str()
            .unwrap()
            .starts_with("mxc://review.example/")
    );
    assert_eq!(direct_img_hits.load(Ordering::SeqCst), 1);

    // 5. Hardened `GET /_matrix/client/v1/auth_metadata`: valid JSON, blocked SSRF redirect,
    // and bounded body size.
    let mut meta_ok = send(
        TestClient::get("http://localhost/_matrix/client/v1/auth_metadata"),
        &service,
    )
    .await;
    assert_eq!(meta_ok.status_code, Some(StatusCode::OK));
    let meta_json: Value = meta_ok.take_json().await.unwrap();
    assert_eq!(meta_json["issuer"], upstream_base);

    oidc_mode.store(1, Ordering::SeqCst);
    let meta_redirect = send(
        TestClient::get("http://localhost/_matrix/client/v1/auth_metadata"),
        &service,
    )
    .await;
    assert_ne!(meta_redirect.status_code, Some(StatusCode::OK));

    oidc_mode.store(2, Ordering::SeqCst);
    let mut meta_oversized = send(
        TestClient::get("http://localhost/_matrix/client/v1/auth_metadata"),
        &service,
    )
    .await;
    assert_eq!(
        meta_oversized.status_code,
        Some(StatusCode::PAYLOAD_TOO_LARGE)
    );
    let oversized_json: Value = meta_oversized.take_json().await.unwrap();
    assert_eq!(oversized_json["errcode"], "M_TOO_LARGE");

    server_task.abort();
    upstream_task.abort();
}
