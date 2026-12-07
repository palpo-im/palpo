//! End-to-end PostgreSQL HTTP regression tests for PR 16 (`SEC-02`):
//! 1. Rate-limit enforcement (`429 M_LIMIT_EXCEEDED` with `retry_after_ms`) and bucket isolation
//!    (per authenticated user, per signed federation origin, and per IPv6 `/64` prefix) across:
//!    - `GET` and `POST /_matrix/client/{r0,v1,v3}/publicRooms`,
//!    - `POST /_matrix/client/{r0,v1,v3}/createRoom`,
//!    - `POST /_matrix/client/{r0,v1,v3}/search`,
//!    - `POST /_matrix/client/{r0,v1,v3}/keys/{claim,query}`,
//!    - `POST /_matrix/media/{r0,v1,v3}/create`,
//!    - `POST /_matrix/media/{r0,v1,v3}/upload` and `PUT
//!      /_matrix/media/{r0,v1,v3}/upload/{server}/{id}`,
//!    - `GET /_matrix/media/{r0,v1,v3}/{download,thumbnail}/{server}/{id}`,
//!    - `PUT /_matrix/federation/v1/send/{txn_id}`.
//! 2. Defense-in-depth on unauthenticated legacy remote media & thumbnail fetches:
//!    - Blocks unauthenticated remote pulls from arbitrary unjoined servers when
//!      `require_known_server_for_legacy_remote` is enabled without making outbound federation
//!      calls or writing to storage / database tables,
//!    - Enforces `max_unauthenticated_remote_fetch_size` and `rc_legacy_remote_media` per-IP / IPv6
//!      `/64` rate limits on uncached legacy remote fetches from shared-room peers while never
//!      persisting unauthenticated remote fetches or non-image responses to disk/DB,
//!    - Preserves authenticated `/_matrix/client/v1/media/{download,thumbnail}/...`, already-cached
//!      remote thumbnails, and local media downloads/thumbnails seamlessly.

use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use diesel::prelude::*;
use horme::RunQueryDsl;
use image::{ImageFormat, Rgba, RgbaImage};
use salvo::conn::Acceptor;
use salvo::conn::rustls::{Keycert, RustlsConfig};
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use crate::core::federation::discovery::{ServerSigningKeys, VerifyKey};
use crate::core::serde::CanonicalJsonObject;
use crate::core::signatures::{Ed25519KeyPair, sign_json};
use crate::core::{OwnedDeviceId, OwnedRoomId, OwnedServerName, ServerName, UnixMillis, UserId};
use crate::data::schema::{media_metadatas, media_thumbnails, room_joined_servers, rooms};
use crate::exts::{DestType, DestinationResponse, FedDest};
use crate::server_key::test_fixture as tls_fixture;
use crate::{config, data, storage};

const LOCAL_SERVER: &str = "pr16-review.example";

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn small_png_bytes() -> Vec<u8> {
    let mut img = RgbaImage::new(8, 8);
    for pixel in img.pixels_mut() {
        *pixel = Rgba([20, 120, 220, 255]);
    }
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .unwrap();
    assert!(
        out.len() < 512,
        "small PNG fixture must fit comfortably within 1 KiB unauthenticated cap"
    );
    out
}

fn large_png_bytes() -> Vec<u8> {
    let mut out = small_png_bytes();
    // Append ancillary bytes past the 1024-byte unauthenticated remote cap while
    // keeping valid PNG magic headers and staying well below the 64 KiB authed cap.
    out.resize(4096, 0x42);
    out
}

#[derive(Clone)]
struct RemoteMediaPeer {
    hits: Arc<AtomicUsize>,
    small_png: Arc<Vec<u8>>,
    large_png: Arc<Vec<u8>>,
}

#[async_trait::async_trait]
impl Handler for RemoteMediaPeer {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        let auth = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            auth.starts_with("X-Matrix "),
            "expected signed outbound federation request, got {auth:?}"
        );
        self.hits.fetch_add(1, Ordering::SeqCst);

        let path = req.uri().path();
        let media_id = path.rsplit('/').next().unwrap_or_default();
        match media_id {
            "small-png" | "small-png-1" | "small-png-2" | "small-png-3" | "small-png-other" => {
                res.add_header("Content-Type", "image/png", true).unwrap();
                res.write_body(self.small_png.as_slice().to_vec()).unwrap();
            }
            "large-png" => {
                res.add_header("Content-Type", "image/png", true).unwrap();
                res.add_header("Content-Length", self.large_png.len().to_string(), true)
                    .unwrap();
                res.write_body(self.large_png.as_slice().to_vec()).unwrap();
            }
            "html-poison" => {
                res.add_header("Content-Type", "text/html", true).unwrap();
                res.write_body(b"<script>window.pwned = true;</script>".to_vec())
                    .unwrap();
            }
            _ => {
                res.status_code(StatusCode::NOT_FOUND);
                res.add_header("Content-Type", "application/json", true)
                    .unwrap();
                res.write_body(
                    json!({ "errcode": "M_NOT_FOUND", "error": "not found" }).to_string(),
                )
                .unwrap();
            }
        }
    }
}

async fn spawn_tls_media_peer(
    domain_name: &str,
    small_png: Arc<Vec<u8>>,
    large_png: Arc<Vec<u8>>,
) -> (OwnedServerName, Arc<AtomicUsize>, AbortOnDrop) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let acceptor = TcpListener::new("127.0.0.1:0")
        .rustls(RustlsConfig::new(
            Keycert::new().cert(tls_fixture::CERT).key(tls_fixture::KEY),
        ))
        .bind()
        .await;
    let addr = acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let peer = RemoteMediaPeer {
        hits: hits.clone(),
        small_png,
        large_png,
    };
    let handle = tokio::spawn(Server::new(acceptor).serve(Router::with_path("{*path}").get(peer)));
    let server_name: OwnedServerName = domain_name.try_into().unwrap();
    crate::ACTUAL_DESTINATION_CACHE.write().unwrap().insert(
        server_name.clone(),
        DestinationResponse {
            actual_destination: FedDest::Literal(addr),
            dest_type: DestType::WellKnown {
                expires: Instant::now() + Duration::from_secs(3600),
            },
        },
    );
    (server_name, hits, AbortOnDrop(handle))
}

async fn create_user_with_token(localpart: &str, token: &str) {
    let user_id = UserId::parse(format!("@{localpart}:{LOCAL_SERVER}")).unwrap();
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
    data::user::ensure_profile_exists(&user_id).await.unwrap();
    data::user::device::create_device(&user_id, &OwnedDeviceId::from("D1"), token, None, None)
        .await
        .unwrap();
}

async fn seed_federation_origin(origin: &str, key_tag: &str) -> Ed25519KeyPair {
    let pair =
        Ed25519KeyPair::from_der(&Ed25519KeyPair::generate().unwrap(), key_tag.into()).unwrap();
    let mut keys = ServerSigningKeys::new(
        origin.try_into().unwrap(),
        UnixMillis(UnixMillis::now().0 + 86_400_000),
    );
    keys.verify_keys.insert(
        format!("ed25519:{key_tag}").try_into().unwrap(),
        VerifyKey::from_bytes(pair.public_key().to_vec()),
    );
    crate::server_key::seed_verified_keys(keys, &pair).await;
    pair
}

async fn send_in_mem(request: RequestBuilder, service: &Service) -> Response {
    let router = service.router();
    tokio::spawn(async move { request.send(router).await })
        .await
        .unwrap()
}

async fn assert_rate_limited(mut res: Response) {
    assert_eq!(res.status_code, Some(StatusCode::TOO_MANY_REQUESTS));
    let body: Value = res.take_json().await.unwrap();
    assert_eq!(body["errcode"], "M_LIMIT_EXCEEDED", "{body}");
    assert!(
        body["retry_after_ms"].as_u64().is_some_and(|ms| ms > 0),
        "expected positive retry_after_ms in 429 response: {body}"
    );
}

async fn assert_reqwest_rate_limited(res: reqwest::Response) {
    assert_eq!(res.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["errcode"], "M_LIMIT_EXCEEDED", "{body}");
    assert!(
        body["retry_after_ms"].as_u64().is_some_and(|ms| ms > 0),
        "expected positive retry_after_ms in 429 response: {body}"
    );
}

async fn send_federation_txn(
    service: &Service,
    origin: &str,
    key_tag: &str,
    pair: &Ed25519KeyPair,
    txn_id: &str,
) -> Response {
    let uri = format!("/_matrix/federation/v1/send/{txn_id}");
    let body = json!({
        "origin": origin,
        "origin_server_ts": 1,
        "pdus": [],
        "edus": [],
    });
    let mut signed: CanonicalJsonObject = serde_json::from_value(json!({
        "method": "PUT",
        "uri": uri,
        "origin": origin,
        "destination": LOCAL_SERVER,
        "content": body,
    }))
    .unwrap();
    sign_json(origin, pair, &mut signed).unwrap();
    let signed_val = serde_json::to_value(signed).unwrap();
    let key_id = format!("ed25519:{key_tag}");
    let sig = signed_val["signatures"][origin][&key_id].as_str().unwrap();
    let auth_header = format!(
        "X-Matrix origin=\"{origin}\",destination=\"{LOCAL_SERVER}\",key=\"{key_id}\",sig=\"{sig}\""
    );
    send_in_mem(
        TestClient::put(format!("http://localhost{uri}"))
            .add_header("authorization", auth_header, true)
            .json(&body),
        service,
    )
    .await
}

#[test]
#[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
fn review_unmounted_route_rate_limits_and_remote_media_guards() {
    std::thread::Builder::new()
        .name("pr16-route-rate-media".into())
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

    // Configure distinct bursts (`rc_read` = 3, `rc_message` = 2,
    // `rc_legacy_remote_media` = 2) with negligible refill so every token-bucket
    // boundary and isolation assertion is deterministic.
    config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name": LOCAL_SERVER,
                "db": { "url": "unused-test-config" },
                "ip_range_denylist": [],
                "allow_invalid_tls_certificates": true,
                "trusted_proxies": ["127.0.0.0/8"],
                "auto_join_rooms": [],
                "federation": { "enable": true },
                "rc_read": { "per_second": 0.0001, "burst": 3 },
                "rc_message": { "per_second": 0.0001, "burst": 2 },
                "media": {
                    "allow_legacy": true,
                    "freeze_legacy": true,
                    "allow_unauthenticated_remote_fetch": true,
                    "require_known_server_for_legacy_remote": true,
                    "max_unauthenticated_remote_fetch_size": 1024,
                    "max_remote_thumbnail_size": 65536,
                    "max_remote_media_size": 65536,
                    "max_concurrent_unauthenticated_remote_downloads": 2,
                    "rc_legacy_remote_media": { "per_second": 0.0001, "burst": 2 },
                },
                "storage": { "backend": "fs", "root": storage_dir.path().to_str().unwrap() }
            }))
            .unwrap(),
        )
        .unwrap();
    storage::init(&config::get().storage).unwrap();

    for (localpart, token) in [
        ("pub_get_a", "tok-pub-get-a"),
        ("pub_get_b", "tok-pub-get-b"),
        ("pub_post_a", "tok-pub-post-a"),
        ("pub_post_b", "tok-pub-post-b"),
        ("room_a", "tok-room-a"),
        ("room_b", "tok-room-b"),
        ("search_a", "tok-search-a"),
        ("search_b", "tok-search-b"),
        ("claim_a", "tok-claim-a"),
        ("claim_b", "tok-claim-b"),
        ("query_a", "tok-query-a"),
        ("media_create_a", "tok-media-create-a"),
        ("media_create_b", "tok-media-create-b"),
        ("media_upload_a", "tok-media-upload-a"),
        ("viewer_a", "tok-viewer-a"),
        ("viewer_b", "tok-viewer-b"),
    ] {
        create_user_with_token(localpart, token).await;
    }

    let service = Service::new(crate::routing::root());
    let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
    let tcp_addr: SocketAddr = acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();
    let _tcp_server = AbortOnDrop(tokio::spawn(
        Server::new(acceptor).serve(crate::routing::root()),
    ));
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // =========================================================================
    // 1. Route Rate Limits (`publicRooms`, `createRoom`, `search`, `keys/*`,
    //    `media/{create,upload,download,thumbnail}`, `federation/v1/send`)
    // =========================================================================

    // 1a. `GET /_matrix/client/v3/publicRooms` — per-user (`rc_read` burst = 3)
    for _ in 0..3 {
        let res = send_in_mem(
            TestClient::get("http://localhost/_matrix/client/v3/publicRooms").add_header(
                "Authorization",
                "Bearer tok-pub-get-a",
                true,
            ),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
    }
    assert_rate_limited(
        send_in_mem(
            TestClient::get("http://localhost/_matrix/client/v3/publicRooms").add_header(
                "Authorization",
                "Bearer tok-pub-get-a",
                true,
            ),
            &service,
        )
        .await,
    )
    .await;
    let peer_pub_get = send_in_mem(
        TestClient::get("http://localhost/_matrix/client/v3/publicRooms").add_header(
            "Authorization",
            "Bearer tok-pub-get-b",
            true,
        ),
        &service,
    )
    .await;
    assert_eq!(peer_pub_get.status_code, Some(StatusCode::OK));

    // Unauthenticated `GET /_matrix/client/v3/publicRooms` — IPv6 /64 isolation
    for host in ["1", "2", "ffff"] {
        let res = http
            .get(format!("http://{tcp_addr}/_matrix/client/v3/publicRooms"))
            .header("X-Forwarded-For", format!("2001:db8:1601:1::{host}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
    }
    assert_reqwest_rate_limited(
        http.get(format!("http://{tcp_addr}/_matrix/client/v3/publicRooms"))
            .header("X-Forwarded-For", "2001:db8:1601:1::abcd")
            .send()
            .await
            .unwrap(),
    )
    .await;
    let other_subnet_pub_get = http
        .get(format!("http://{tcp_addr}/_matrix/client/v3/publicRooms"))
        .header("X-Forwarded-For", "2001:db8:1601:2::1")
        .send()
        .await
        .unwrap();
    assert_eq!(other_subnet_pub_get.status(), reqwest::StatusCode::OK);

    // 1b. `POST /_matrix/client/v3/publicRooms` — per-user & IPv6 /64 (`rc_message` burst = 2)
    for _ in 0..2 {
        let res = send_in_mem(
            TestClient::post("http://localhost/_matrix/client/v3/publicRooms")
                .add_header("Authorization", "Bearer tok-pub-post-a", true)
                .json(&json!({})),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
    }
    assert_rate_limited(
        send_in_mem(
            TestClient::post("http://localhost/_matrix/client/v3/publicRooms")
                .add_header("Authorization", "Bearer tok-pub-post-a", true)
                .json(&json!({})),
            &service,
        )
        .await,
    )
    .await;
    let peer_pub_post = send_in_mem(
        TestClient::post("http://localhost/_matrix/client/v3/publicRooms")
            .add_header("Authorization", "Bearer tok-pub-post-b", true)
            .json(&json!({})),
        &service,
    )
    .await;
    assert_eq!(peer_pub_post.status_code, Some(StatusCode::OK));

    for host in ["10", "20"] {
        let res = http
            .post(format!("http://{tcp_addr}/_matrix/client/v3/publicRooms"))
            .header("X-Forwarded-For", format!("2001:db8:1602:1::{host}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
    }
    assert_reqwest_rate_limited(
        http.post(format!("http://{tcp_addr}/_matrix/client/v3/publicRooms"))
            .header("X-Forwarded-For", "2001:db8:1602:1::30")
            .json(&json!({}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let other_subnet_pub_post = http
        .post(format!("http://{tcp_addr}/_matrix/client/v3/publicRooms"))
        .header("X-Forwarded-For", "2001:db8:1602:2::1")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(other_subnet_pub_post.status(), reqwest::StatusCode::OK);

    // 1c. `POST /_matrix/client/v3/createRoom` (`rc_message` burst = 2)
    for idx in 0..2 {
        let res = send_in_mem(
            TestClient::post("http://localhost/_matrix/client/v3/createRoom")
                .add_header("Authorization", "Bearer tok-room-a", true)
                .json(&json!({ "name": format!("rate-room-{idx}") })),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
    }
    assert_rate_limited(
        send_in_mem(
            TestClient::post("http://localhost/_matrix/client/v3/createRoom")
                .add_header("Authorization", "Bearer tok-room-a", true)
                .json(&json!({ "name": "rate-room-blocked" })),
            &service,
        )
        .await,
    )
    .await;
    let peer_create_room = send_in_mem(
        TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .add_header("Authorization", "Bearer tok-room-b", true)
            .json(&json!({ "name": "peer-room-ok" })),
        &service,
    )
    .await;
    assert_eq!(peer_create_room.status_code, Some(StatusCode::OK));

    // 1d. `POST /_matrix/client/v3/search` (`rc_message` burst = 2)
    let search_body = json!({
        "search_categories": {
            "room_events": { "search_term": "needle" }
        }
    });
    for _ in 0..2 {
        let res = send_in_mem(
            TestClient::post("http://localhost/_matrix/client/v3/search")
                .add_header("Authorization", "Bearer tok-search-a", true)
                .json(&search_body),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
    }
    assert_rate_limited(
        send_in_mem(
            TestClient::post("http://localhost/_matrix/client/v3/search")
                .add_header("Authorization", "Bearer tok-search-a", true)
                .json(&search_body),
            &service,
        )
        .await,
    )
    .await;
    let peer_search = send_in_mem(
        TestClient::post("http://localhost/_matrix/client/v3/search")
            .add_header("Authorization", "Bearer tok-search-b", true)
            .json(&search_body),
        &service,
    )
    .await;
    assert_eq!(peer_search.status_code, Some(StatusCode::OK));

    // 1e. `POST /_matrix/client/v3/keys/claim` and `/keys/query` (`rc_message` burst = 2)
    let claim_body = json!({
        "one_time_keys": {
            format!("@claim_b:{LOCAL_SERVER}"): {
                "D1": "signed_curve25519"
            }
        }
    });
    for _ in 0..2 {
        let res = send_in_mem(
            TestClient::post("http://localhost/_matrix/client/v3/keys/claim")
                .add_header("Authorization", "Bearer tok-claim-a", true)
                .json(&claim_body),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
    }
    assert_rate_limited(
        send_in_mem(
            TestClient::post("http://localhost/_matrix/client/v3/keys/claim")
                .add_header("Authorization", "Bearer tok-claim-a", true)
                .json(&claim_body),
            &service,
        )
        .await,
    )
    .await;
    let peer_claim = send_in_mem(
        TestClient::post("http://localhost/_matrix/client/v3/keys/claim")
            .add_header("Authorization", "Bearer tok-claim-b", true)
            .json(&claim_body),
        &service,
    )
    .await;
    assert_eq!(peer_claim.status_code, Some(StatusCode::OK));

    for _ in 0..2 {
        let res = send_in_mem(
            TestClient::post("http://localhost/_matrix/client/v3/keys/query")
                .add_header("Authorization", "Bearer tok-query-a", true)
                .json(&json!({ "device_keys": {} })),
            &service,
        )
        .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
    }
    assert_rate_limited(
        send_in_mem(
            TestClient::post("http://localhost/_matrix/client/v3/keys/query")
                .add_header("Authorization", "Bearer tok-query-a", true)
                .json(&json!({ "device_keys": {} })),
            &service,
        )
        .await,
    )
    .await;

    // 1f. Media `POST /_matrix/media/v1/create`, `PUT /_matrix/media/v3/upload/{server}/{id}`,
    //     and `POST /_matrix/media/v3/upload` (`rc_message` burst = 2)
    let small_png = Arc::new(small_png_bytes());
    let large_png = Arc::new(large_png_bytes());

    let mut create_res = send_in_mem(
        TestClient::post("http://localhost/_matrix/media/v1/create").add_header(
            "Authorization",
            "Bearer tok-media-create-a",
            true,
        ),
        &service,
    )
    .await;
    assert_eq!(create_res.status_code, Some(StatusCode::OK));
    let created_mxc: Value = create_res.take_json().await.unwrap();
    let reserved_id = created_mxc["content_uri"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();

    let put_upload_res = send_in_mem(
        TestClient::put(format!(
            "http://localhost/_matrix/media/v3/upload/{LOCAL_SERVER}/{reserved_id}"
        ))
        .add_header("Authorization", "Bearer tok-media-create-a", true)
        .add_header("Content-Type", "image/png", true)
        .body(small_png.as_slice().to_vec()),
        &service,
    )
    .await;
    assert_eq!(put_upload_res.status_code, Some(StatusCode::OK));

    // Both `create` and `PUT upload` consumed `media_create_a`'s 2-token `rc_message` burst.
    assert_rate_limited(
        send_in_mem(
            TestClient::post("http://localhost/_matrix/media/v1/create").add_header(
                "Authorization",
                "Bearer tok-media-create-a",
                true,
            ),
            &service,
        )
        .await,
    )
    .await;
    let peer_media_create = send_in_mem(
        TestClient::post("http://localhost/_matrix/media/v1/create").add_header(
            "Authorization",
            "Bearer tok-media-create-b",
            true,
        ),
        &service,
    )
    .await;
    assert_eq!(peer_media_create.status_code, Some(StatusCode::OK));

    let mut post_upload_1 = send_in_mem(
        TestClient::post("http://localhost/_matrix/media/v3/upload?filename=local.png")
            .add_header("Authorization", "Bearer tok-media-upload-a", true)
            .add_header("Content-Type", "image/png", true)
            .body(small_png.as_slice().to_vec()),
        &service,
    )
    .await;
    assert_eq!(post_upload_1.status_code, Some(StatusCode::OK));
    let post_upload_json: Value = post_upload_1.take_json().await.unwrap();
    let local_media_id = post_upload_json["content_uri"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();

    let post_upload_2 = send_in_mem(
        TestClient::post("http://localhost/_matrix/media/v3/upload?filename=local2.png")
            .add_header("Authorization", "Bearer tok-media-upload-a", true)
            .add_header("Content-Type", "image/png", true)
            .body(small_png.as_slice().to_vec()),
        &service,
    )
    .await;
    assert_eq!(post_upload_2.status_code, Some(StatusCode::OK));

    assert_rate_limited(
        send_in_mem(
            TestClient::post("http://localhost/_matrix/media/v3/upload?filename=local3.png")
                .add_header("Authorization", "Bearer tok-media-upload-a", true)
                .add_header("Content-Type", "image/png", true)
                .body(small_png.as_slice().to_vec()),
            &service,
        )
        .await,
    )
    .await;

    // 1g. Legacy local media `download` & `thumbnail` rate limits (`rc_read` burst = 3, IPv6 /64)
    for host in ["1", "2", "3"] {
        let res = http
            .get(format!(
                "http://{tcp_addr}/_matrix/media/v3/download/{LOCAL_SERVER}/{local_media_id}"
            ))
            .header("X-Forwarded-For", format!("2001:db8:1603:1::{host}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        assert_eq!(res.bytes().await.unwrap().as_ref(), small_png.as_slice());
    }
    assert_reqwest_rate_limited(
        http.get(format!(
            "http://{tcp_addr}/_matrix/media/v3/download/{LOCAL_SERVER}/{local_media_id}"
        ))
        .header("X-Forwarded-For", "2001:db8:1603:1::4")
        .send()
        .await
        .unwrap(),
    )
    .await;

    for host in ["1", "2", "3"] {
        let res = http
            .get(format!(
                "http://{tcp_addr}/_matrix/media/v3/thumbnail/{LOCAL_SERVER}/{local_media_id}?width=32&height=32"
            ))
            .header("X-Forwarded-For", format!("2001:db8:1603:2::{host}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
    }
    assert_reqwest_rate_limited(
        http.get(format!(
            "http://{tcp_addr}/_matrix/media/v3/thumbnail/{LOCAL_SERVER}/{local_media_id}?width=32&height=32"
        ))
        .header("X-Forwarded-For", "2001:db8:1603:2::4")
        .send()
        .await
        .unwrap(),
    )
    .await;

    // 1h. Inbound federation `PUT /_matrix/federation/v1/send/{txn_id}` keyed by `s:{origin}`
    let fed_alpha_pair = seed_federation_origin("fed-alpha.example", "alpha").await;
    let fed_beta_pair = seed_federation_origin("fed-beta.example", "beta").await;

    for txn in ["txn-a1", "txn-a2"] {
        let res =
            send_federation_txn(&service, "fed-alpha.example", "alpha", &fed_alpha_pair, txn).await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
    }
    assert_rate_limited(
        send_federation_txn(
            &service,
            "fed-alpha.example",
            "alpha",
            &fed_alpha_pair,
            "txn-a3",
        )
        .await,
    )
    .await;
    // Distinct signed federation origin keeps its own independent rate-limit bucket.
    let beta_res = send_federation_txn(
        &service,
        "fed-beta.example",
        "beta",
        &fed_beta_pair,
        "txn-b1",
    )
    .await;
    assert_eq!(beta_res.status_code, Some(StatusCode::OK));

    // =========================================================================
    // 2. Unauthenticated Legacy Remote Media & Thumbnail Hardening (`SEC-02.2`)
    // =========================================================================
    let (unjoined_server, unjoined_hits, _unjoined_guard) = spawn_tls_media_peer(
        "unjoined-peer.example",
        small_png.clone(),
        large_png.clone(),
    )
    .await;
    let (joined_server, joined_hits, _joined_guard) =
        spawn_tls_media_peer("joined-peer.example", small_png.clone(), large_png.clone()).await;

    // Record a shared joined room between `LOCAL_SERVER` and `joined_server` ONLY.
    let shared_room: OwnedRoomId = format!("!shared-media:{LOCAL_SERVER}").try_into().unwrap();
    diesel::insert_into(rooms::table)
        .values(crate::data::room::NewDbRoom {
            id: shared_room.clone(),
            version: "11".into(),
            is_public: false,
            min_depth: 0,
            has_auth_chain_index: false,
            created_at: UnixMillis::now(),
        })
        .execute(&mut data::db())
        .await
        .unwrap();
    let local_srv = ServerName::parse(LOCAL_SERVER).unwrap();
    for srv in [local_srv.as_str(), joined_server.as_str()] {
        diesel::insert_into(room_joined_servers::table)
            .values((
                room_joined_servers::room_id.eq(&shared_room),
                room_joined_servers::server_id.eq(srv),
                room_joined_servers::occur_sn.eq(1_i64),
            ))
            .execute(&mut data::db())
            .await
            .unwrap();
    }

    // 2a. Unauthenticated legacy download & thumbnail from an unjoined server are rejected
    //     before any outbound federation call or storage/DB write occurs.
    let unjoined_dl = http
        .get(format!(
            "http://{tcp_addr}/_matrix/media/v3/download/{unjoined_server}/small-png"
        ))
        .header("X-Forwarded-For", "2001:db8:1610:1::1")
        .send()
        .await
        .unwrap();
    assert_eq!(unjoined_dl.status(), reqwest::StatusCode::NOT_FOUND);

    let unjoined_thumb = http
        .get(format!(
            "http://{tcp_addr}/_matrix/media/v3/thumbnail/{unjoined_server}/small-png?width=32&height=32"
        ))
        .header("X-Forwarded-For", "2001:db8:1610:2::1")
        .send()
        .await
        .unwrap();
    assert_eq!(unjoined_thumb.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(
        unjoined_hits.load(Ordering::SeqCst),
        0,
        "unauthenticated legacy remote requests to unjoined servers must not trigger federation traffic"
    );

    // 2b. Authenticated `/_matrix/client/v1/media/{thumbnail,download}` works normally even
    //     for `unjoined_server` and payloads > 1024 bytes; non-image (`text/html`) responses
    //     are never persisted to `media_thumbnails`, whereas valid image thumbnails are cached.
    let mut authed_html = send_in_mem(
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/media/thumbnail/{unjoined_server}/html-poison?width=32&height=32"
        ))
        .add_header("Authorization", "Bearer tok-viewer-a", true),
        &service,
    )
    .await;
    assert_eq!(authed_html.status_code, Some(StatusCode::OK));
    assert_eq!(authed_html.headers()["Content-Disposition"], "attachment");
    let _ = authed_html.take_bytes(None).await.unwrap();
    assert!(
        data::media::get_thumbnail_by_dimension(&unjoined_server, "html-poison", 32, 32)
            .await
            .unwrap()
            .is_none(),
        "non-image remote thumbnail response must never be persisted to media_thumbnails"
    );

    let mut authed_small_thumb = send_in_mem(
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/media/thumbnail/{unjoined_server}/small-png?width=32&height=32"
        ))
        .add_header("Authorization", "Bearer tok-viewer-a", true),
        &service,
    )
    .await;
    assert_eq!(authed_small_thumb.status_code, Some(StatusCode::OK));
    assert_eq!(
        authed_small_thumb.take_bytes(None).await.unwrap().as_ref(),
        small_png.as_slice()
    );
    assert!(
        data::media::get_thumbnail_by_dimension(&unjoined_server, "small-png", 32, 32)
            .await
            .unwrap()
            .is_some(),
        "authenticated valid PNG thumbnail should be cached locally"
    );

    let mut authed_large_thumb = send_in_mem(
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/media/thumbnail/{unjoined_server}/large-png?width=32&height=32"
        ))
        .add_header("Authorization", "Bearer tok-viewer-b", true),
        &service,
    )
    .await;
    assert_eq!(authed_large_thumb.status_code, Some(StatusCode::OK));
    assert_eq!(
        authed_large_thumb.take_bytes(None).await.unwrap().as_ref(),
        large_png.as_slice()
    );

    let mut authed_large_dl = send_in_mem(
        TestClient::get(format!(
            "http://localhost/_matrix/client/v1/media/download/{unjoined_server}/large-png"
        ))
        .add_header("Authorization", "Bearer tok-viewer-b", true),
        &service,
    )
    .await;
    assert_eq!(authed_large_dl.status_code, Some(StatusCode::OK));
    assert_eq!(
        authed_large_dl.take_bytes(None).await.unwrap().as_ref(),
        large_png.as_slice()
    );

    // 2c. Already-cached remote thumbnail (`small-png` on `unjoined_server`) continues to be
    //     served on legacy `/_matrix/media/v3/thumbnail/...` directly from local cache with
    //     zero outbound federation hits.
    let hits_before_cached = unjoined_hits.load(Ordering::SeqCst);
    let cached_legacy_thumb = http
        .get(format!(
            "http://{tcp_addr}/_matrix/media/v3/thumbnail/{unjoined_server}/small-png?width=32&height=32"
        ))
        .header("X-Forwarded-For", "2001:db8:1611:1::1")
        .send()
        .await
        .unwrap();
    assert_eq!(cached_legacy_thumb.status(), reqwest::StatusCode::OK);
    assert_eq!(
        cached_legacy_thumb.bytes().await.unwrap().as_ref(),
        small_png.as_slice()
    );
    assert_eq!(
        unjoined_hits.load(Ordering::SeqCst),
        hits_before_cached,
        "cached remote thumbnail must be served locally without contacting the remote homeserver"
    );

    // 2d. Joined server (`joined_server`) on unauthenticated legacy endpoints:
    //     - Oversized remote thumbnail & download (> 1024-byte unauthenticated cap) rejected with
    //       `413 M_TOO_LARGE`
    //     - Small remote fetches succeed within `rc_legacy_remote_media` (`burst = 2`, tighter than
    //       `rc_read` `burst = 3`), isolated per IPv6 `/64`, and NEVER persist rows/objects into
    //       `media_thumbnails` or `media_metadatas`!
    let oversized_legacy_thumb = http
        .get(format!(
            "http://{tcp_addr}/_matrix/media/v3/thumbnail/{joined_server}/large-png?width=32&height=32"
        ))
        .header("X-Forwarded-For", "2001:db8:1612:1::1")
        .send()
        .await
        .unwrap();
    assert_eq!(
        oversized_legacy_thumb.status(),
        reqwest::StatusCode::PAYLOAD_TOO_LARGE
    );
    let oversized_thumb_json: Value = oversized_legacy_thumb.json().await.unwrap();
    assert_eq!(oversized_thumb_json["errcode"], "M_TOO_LARGE");

    let oversized_legacy_dl = http
        .get(format!(
            "http://{tcp_addr}/_matrix/media/v3/download/{joined_server}/large-png"
        ))
        .header("X-Forwarded-For", "2001:db8:1613:1::1")
        .send()
        .await
        .unwrap();
    assert_eq!(
        oversized_legacy_dl.status(),
        reqwest::StatusCode::PAYLOAD_TOO_LARGE
    );
    let oversized_dl_json: Value = oversized_legacy_dl.json().await.unwrap();
    assert_eq!(oversized_dl_json["errcode"], "M_TOO_LARGE");

    for (id, host) in [("small-png-1", "1"), ("small-png-2", "aaaa")] {
        let res = http
            .get(format!(
                "http://{tcp_addr}/_matrix/media/v3/thumbnail/{joined_server}/{id}?width=32&height=32"
            ))
            .header("X-Forwarded-For", format!("2001:db8:1614:1::{host}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        assert_eq!(res.bytes().await.unwrap().as_ref(), small_png.as_slice());
    }
    // 3rd request from `2001:db8:1614:1::/64` hits `rc_legacy_remote_media` (burst = 2)
    // even though `rc_read` has burst = 3!
    assert_reqwest_rate_limited(
        http.get(format!(
            "http://{tcp_addr}/_matrix/media/v3/thumbnail/{joined_server}/small-png-3?width=32&height=32"
        ))
        .header("X-Forwarded-For", "2001:db8:1614:1::bbbb")
        .send()
        .await
        .unwrap(),
    )
    .await;

    // Distinct IPv6 `/64` retains its own `rc_legacy_remote_media` bucket.
    let other_subnet_remote = http
        .get(format!(
            "http://{tcp_addr}/_matrix/media/v3/thumbnail/{joined_server}/small-png-other?width=32&height=32"
        ))
        .header("X-Forwarded-For", "2001:db8:1614:2::1")
        .send()
        .await
        .unwrap();
    assert_eq!(other_subnet_remote.status(), reqwest::StatusCode::OK);
    assert_eq!(
        joined_hits.load(Ordering::SeqCst),
        5,
        "rate-limited 3rd request must be rejected before making an outbound federation request"
    );

    // Confirm ZERO database rows were persisted for any unauthenticated remote fetch from
    // `joined_server`.
    let persisted_joined_thumbs: i64 = media_thumbnails::table
        .filter(media_thumbnails::origin_server.eq(&joined_server))
        .count()
        .get_result(&mut data::db())
        .await
        .unwrap();
    assert_eq!(
        persisted_joined_thumbs, 0,
        "unauthenticated legacy remote thumbnail fetches must never persist to media_thumbnails"
    );
    let persisted_joined_meta: i64 = media_metadatas::table
        .filter(media_metadatas::origin_server.eq(&joined_server))
        .count()
        .get_result(&mut data::db())
        .await
        .unwrap();
    assert_eq!(
        persisted_joined_meta, 0,
        "unauthenticated legacy remote media fetches must never persist to media_metadatas"
    );
}
