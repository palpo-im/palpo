use std::time::{Duration, Instant};

use diesel::prelude::*;
use horme::RunQueryDsl;
use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};

use crate::core::UnixMillis;
use crate::core::appservice::Registration;
use crate::core::client::uiaa::{AuthData, AuthFlow, AuthType, UiaaInfo};
use crate::core::error::ErrorKind;
use crate::core::identifiers::{OwnedDeviceId, UserId};
use crate::core::serde::CanonicalJsonValue;
use crate::data::schema::*;
use crate::{AppError, MatrixError, config, data, hoops, utils};

#[test]
#[ignore = "requires an empty dedicated PostgreSQL database"]
fn review_rate_limiter_token_hashing_argon2_uiaa_and_delegated_sso() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_review_rate_limiter_token_hashing_argon2_uiaa_and_delegated_sso())
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn run_review_rate_limiter_token_hashing_argon2_uiaa_and_delegated_sso() {
    crate::test_database::init();
    config::CONFIG.get_or_init(|| {
        serde_json::from_value(json!({
            "server_name": "auth-review.example",
            "db": { "url": "unused-test-config" },
            "access_token_ttl": 60_000,
            "refresh_token_ttl": 120_000,
            "session_ttl": 300_000,
            "rc_login": { "per_second": 1000.0, "burst": 1000 }
        }))
        .unwrap()
    });

    // -------------------------------------------------------------------------
    // 1. RateLimiter 65,536-Bucket Exhaustion DoS Protection
    // -------------------------------------------------------------------------
    {
        let limiter = hoops::RateLimiter::new();
        let login_cfg = config::RateLimitConfig {
            per_second: 0.003,
            burst: 3,
        };
        let t0 = Instant::now();

        // 100 genuinely throttled attackers exhaust their entire burst (`tokens = 0.0 < 1.0`).
        for attacker in 0..100 {
            let key = format!("attacker-{attacker}");
            for _ in 0..login_cfg.burst {
                assert!(limiter.check_at(&key, &login_cfg, true, t0).is_ok());
            }
            assert!(limiter.check_at(&key, &login_cfg, true, t0).is_err());
        }

        // Distributed 1-hit spray fills the remaining slots up to 65,536 (`tokens = 2.0 >= 1.0`).
        let spray_slots = hoops::MAX_RATE_LIMIT_BUCKETS - 100;
        for idx in 0..spray_slots {
            let key = format!("spray-{idx}");
            assert!(limiter.check_at(&key, &login_cfg, true, t0).is_ok());
        }
        assert_eq!(limiter.stored_bucket_count(), hoops::MAX_RATE_LIMIT_BUCKETS);

        // Probes (`consume == false`) succeed at capacity while evictable entries exist,
        // without evicting or growing beyond capacity.
        assert!(
            limiter
                .check_at("legit-probe", &login_cfg, false, t0)
                .is_ok()
        );
        assert_eq!(limiter.stored_bucket_count(), hoops::MAX_RATE_LIMIT_BUCKETS);

        // 1,000 legitimate new logins succeed by evicting the oldest non-depleted spray keys.
        for legit in 0..1_000 {
            let key = format!("legit-{legit}");
            assert!(limiter.check_at(&key, &login_cfg, true, t0).is_ok());
        }
        assert_eq!(limiter.stored_bucket_count(), hoops::MAX_RATE_LIMIT_BUCKETS);

        // All 100 depleted attackers remain throttled and were NEVER evicted.
        for attacker in 0..100 {
            let key = format!("attacker-{attacker}");
            assert!(limiter.check_at(&key, &login_cfg, true, t0).is_err());
        }

        // When ALL capacity buckets are genuinely depleted (`tokens < 1.0`), both new
        // consuming requests and unknown probes are rejected.
        let saturated = hoops::RateLimiter::with_capacity(4);
        for slot in 0..4 {
            let key = format!("exhausted-{slot}");
            for _ in 0..login_cfg.burst {
                assert!(saturated.check_at(&key, &login_cfg, true, t0).is_ok());
            }
        }
        assert!(
            saturated
                .check_at("overflow-user", &login_cfg, true, t0)
                .is_err()
        );
        assert!(
            saturated
                .check_at("overflow-probe", &login_cfg, false, t0)
                .is_err()
        );
    }

    // -------------------------------------------------------------------------
    // 2. Argon2id 19 MiB OWASP Parameters & Nonexistent-User Dummy Verification
    // -------------------------------------------------------------------------
    {
        let encoded = utils::hash_password_async("s3cure-review-pass!")
            .await
            .unwrap();
        assert!(
            encoded.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
            "unexpected PHC string: {encoded}"
        );
        assert!(argon2::verify_encoded(&encoded, b"s3cure-review-pass!").unwrap());
        assert!(!argon2::verify_encoded(&encoded, b"wrong-review-pass!").unwrap());

        // Pre-upgrade 4 MiB hashes verify seamlessly from their encoded PHC string.
        let legacy_4mib = argon2::hash_encoded(
            b"legacy-4mib-password",
            b"0123456789abcdef0123456789abcdef",
            &argon2::Config {
                variant: argon2::Variant::Argon2id,
                mem_cost: 4096,
                time_cost: 3,
                lanes: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(argon2::verify_encoded(&legacy_4mib, b"legacy-4mib-password").unwrap());

        utils::hash::verify_dummy_password("timing-oracle-probe").await;

        let login_service = Service::new(super::public_router());
        let mut missing_login = TestClient::post("http://localhost/login")
            .json(&json!({
                "type": "m.login.password",
                "identifier": { "type": "m.id.user", "user": "nonexistent_ghost" },
                "password": "any-password"
            }))
            .send(&login_service)
            .await;
        assert_eq!(missing_login.status_code, Some(StatusCode::FORBIDDEN));
        let err_json: Value = missing_login.take_json().await.unwrap();
        assert_eq!(err_json["errcode"], "M_FORBIDDEN");
    }

    // -------------------------------------------------------------------------
    // 3. SHA-256 Digest Storage at Rest, Pass-the-Hash Rejection & Legacy Fallback
    // -------------------------------------------------------------------------
    let alice_id = UserId::parse("@alice:auth-review.example").unwrap();
    crate::user::create_user(alice_id.clone(), Some("s3cure-review-pass!"))
        .await
        .unwrap();

    let login_service = Service::new(super::public_router());
    let mut login_res = TestClient::post("http://localhost/login")
        .json(&json!({
            "type": "m.login.password",
            "identifier": { "type": "m.id.user", "user": "alice" },
            "password": "s3cure-review-pass!",
            "device_id": "ALICE_DEV",
            "refresh_token": true
        }))
        .send(&login_service)
        .await;
    assert_eq!(login_res.status_code, Some(StatusCode::OK));
    let login_body: Value = login_res.take_json().await.unwrap();
    let raw_access = login_body["access_token"].as_str().unwrap().to_owned();
    let raw_refresh = login_body["refresh_token"].as_str().unwrap().to_owned();
    let alice_device = OwnedDeviceId::from("ALICE_DEV");

    // Verify `user_access_tokens` and `user_refresh_tokens` store SHA-256 digests, not plaintext.
    let stored_access_token: String = user_access_tokens::table
        .filter(user_access_tokens::user_id.eq(&alice_id))
        .filter(user_access_tokens::device_id.eq(&alice_device))
        .select(user_access_tokens::token)
        .first(&mut data::db())
        .await
        .unwrap();
    assert!(stored_access_token.starts_with("sha256:"));
    assert_eq!(stored_access_token.len(), "sha256:".len() + 64);
    assert_eq!(stored_access_token, utils::hash_secret_token(&raw_access));

    let stored_refresh_token: String = user_refresh_tokens::table
        .filter(user_refresh_tokens::user_id.eq(&alice_id))
        .filter(user_refresh_tokens::device_id.eq(&alice_device))
        .select(user_refresh_tokens::token)
        .first(&mut data::db())
        .await
        .unwrap();
    assert!(stored_refresh_token.starts_with("sha256:"));
    assert_eq!(stored_refresh_token, utils::hash_secret_token(&raw_refresh));

    // Raw access token authenticates; Pass-the-Hash with stolen `sha256:...` digest MUST fail!
    assert!(
        data::user::authenticate_token(&raw_access, Duration::ZERO)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        data::user::authenticate_token(&stored_access_token, Duration::ZERO)
            .await
            .unwrap()
            .is_none()
    );

    // Pass-the-Hash on refresh token rotation MUST fail; raw refresh token rotates cleanly.
    let now_u64 = UnixMillis::now().get();
    assert!(
        super::rotate_refresh_token(&stored_refresh_token, "pth-a", "pth-r", now_u64)
            .await
            .is_err()
    );
    super::rotate_refresh_token(
        &raw_refresh,
        "rotated-raw-access",
        "rotated-raw-refresh",
        now_u64,
    )
    .await
    .unwrap();
    data::user::invalidate_user(&alice_id);
    assert!(
        data::user::authenticate_token("rotated-raw-access", Duration::ZERO)
            .await
            .unwrap()
            .is_some()
    );

    // Legacy pre-upgrade plaintext tokens in `user_access_tokens` and `user_refresh_tokens`
    // continue authenticating and rotating seamlessly.
    let legacy_device = OwnedDeviceId::from("LEGACY_DEV");
    data::user::device::create_device(&alice_id, &legacy_device, "temp-init", None, None)
        .await
        .unwrap();
    data::user::device::set_refresh_token(
        &alice_id,
        &legacy_device,
        "temp-ref",
        now_u64 + 120_000,
        now_u64 + 300_000,
    )
    .await
    .unwrap();
    diesel::update(
        user_access_tokens::table
            .filter(user_access_tokens::user_id.eq(&alice_id))
            .filter(user_access_tokens::device_id.eq(&legacy_device)),
    )
    .set(user_access_tokens::token.eq("legacy-plaintext-access"))
    .execute(&mut data::db())
    .await
    .unwrap();
    diesel::update(
        user_refresh_tokens::table
            .filter(user_refresh_tokens::user_id.eq(&alice_id))
            .filter(user_refresh_tokens::device_id.eq(&legacy_device)),
    )
    .set(user_refresh_tokens::token.eq("legacy-plaintext-refresh"))
    .execute(&mut data::db())
    .await
    .unwrap();
    data::user::invalidate_user(&alice_id);
    assert!(
        data::user::authenticate_token("legacy-plaintext-access", Duration::ZERO)
            .await
            .unwrap()
            .is_some()
    );
    super::rotate_refresh_token(
        "legacy-plaintext-refresh",
        "upgraded-access",
        "upgraded-refresh",
        now_u64,
    )
    .await
    .unwrap();
    let upgraded_stored: String = user_refresh_tokens::table
        .filter(user_refresh_tokens::user_id.eq(&alice_id))
        .filter(user_refresh_tokens::device_id.eq(&legacy_device))
        .select(user_refresh_tokens::token)
        .first(&mut data::db())
        .await
        .unwrap();
    assert_eq!(
        upgraded_stored,
        utils::hash_secret_token("upgraded-refresh")
    );

    // `user_login_tokens`: hashed at rest + Pass-the-Hash rejection + single-use raw consumption.
    crate::user::create_login_token(&alice_id, "raw-login-secret-tok")
        .await
        .unwrap();
    let stored_login_tok: String = user_login_tokens::table
        .filter(user_login_tokens::user_id.eq(&alice_id))
        .select(user_login_tokens::token)
        .first(&mut data::db())
        .await
        .unwrap();
    assert_eq!(
        stored_login_tok,
        utils::hash_secret_token("raw-login-secret-tok")
    );
    assert!(
        crate::user::take_login_token(&stored_login_tok)
            .await
            .is_err()
    );
    assert_eq!(
        crate::user::take_login_token("raw-login-secret-tok")
            .await
            .unwrap(),
        alice_id
    );

    // `user_openid_tokens`: hashed at rest + Pass-the-Hash rejection + raw verification.
    let root_service = Service::new(crate::routing::root());
    let mut openid_res = TestClient::post(format!(
        "http://localhost/_matrix/client/v3/user/{alice_id}/openid/request_token"
    ))
    .json(&json!({}))
    .add_header("Authorization", "Bearer rotated-raw-access", true)
    .send(&root_service)
    .await;
    assert_eq!(openid_res.status_code, Some(StatusCode::OK));
    let openid_body: Value = openid_res.take_json().await.unwrap();
    let raw_openid = openid_body["access_token"].as_str().unwrap();
    let stored_openid: String = user_openid_tokens::table
        .filter(user_openid_tokens::user_id.eq(&alice_id))
        .select(user_openid_tokens::token)
        .first(&mut data::db())
        .await
        .unwrap();
    assert_eq!(stored_openid, utils::hash_secret_token(raw_openid));
    assert!(
        crate::user::find_from_openid_token(&stored_openid)
            .await
            .is_err()
    );
    assert_eq!(
        crate::user::find_from_openid_token(raw_openid)
            .await
            .unwrap(),
        alice_id
    );

    // `appservice_registrations.as_token`: hashed at rest, `hs_token` preserved, Pass-the-Hash
    // blocked, and legacy plaintext `as_token` supported.
    let bridge_reg: Registration = serde_json::from_value(json!({
        "id": "review-bridge",
        "url": null,
        "as_token": "raw-appservice-as-secret",
        "hs_token": "outbound-appservice-hs-secret",
        "sender_localpart": "review_bridge_bot",
        "namespaces": {
            "users": [{ "exclusive": true, "regex": "^@review_bridge_.*:auth-review\\.example$" }],
            "aliases": [],
            "rooms": []
        }
    }))
    .unwrap();
    crate::appservice::register_appservice(bridge_reg)
        .await
        .unwrap();
    let stored_reg = crate::appservice::get_registration("review-bridge")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored_reg.as_token,
        utils::hash_secret_token("raw-appservice-as-secret")
    );
    assert_eq!(stored_reg.hs_token, "outbound-appservice-hs-secret");
    assert!(
        crate::appservice::find_from_token(&stored_reg.as_token)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        crate::appservice::find_from_token("raw-appservice-as-secret")
            .await
            .unwrap()
            .is_some()
    );
    diesel::update(appservice_registrations::table.find("review-bridge"))
        .set(appservice_registrations::as_token.eq("legacy-yaml-as-token"))
        .execute(&mut data::db())
        .await
        .unwrap();
    assert!(
        crate::appservice::find_from_token("legacy-yaml-as-token")
            .await
            .unwrap()
            .is_some()
    );

    // -------------------------------------------------------------------------
    // 4. UIAA Session Flow/Stage Binding & Stale Non-Registration Pruning
    // -------------------------------------------------------------------------
    {
        let weak_uiaa = UiaaInfo {
            flows: vec![AuthFlow {
                stages: vec![AuthType::Dummy],
            }],
            completed: Vec::new(),
            params: None,
            session: Some("weak-dummy-session".to_owned()),
            auth_error: None,
        };
        let original_request: CanonicalJsonValue =
            serde_json::from_value(json!({"master_key": {"user_id": alice_id.as_str()}})).unwrap();
        crate::uiaa::create_session(
            &alice_id,
            &alice_device,
            &weak_uiaa,
            original_request.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            crate::uiaa::get_uiaa_request(&alice_id, &alice_device, "weak-dummy-session").await,
            Some(original_request)
        );

        let password_uiaa = UiaaInfo {
            flows: vec![AuthFlow {
                stages: vec![AuthType::Password],
            }],
            completed: Vec::new(),
            params: None,
            session: None,
            auth_error: None,
        };
        let cross_flow_dummy: AuthData = serde_json::from_value(json!({
            "type": "m.login.dummy",
            "session": "weak-dummy-session"
        }))
        .unwrap();
        let mismatch_err =
            crate::uiaa::try_auth(&alice_id, &alice_device, &cross_flow_dummy, &password_uiaa)
                .await
                .unwrap_err();
        assert!(matches!(
            mismatch_err,
            AppError::Matrix(MatrixError {
                kind: ErrorKind::Unauthorized,
                ..
            })
        ));

        let cross_flow_password: AuthData = serde_json::from_value(json!({
            "type": "m.login.password",
            "identifier": { "type": "m.id.user", "user": "alice" },
            "password": "s3cure-review-pass!",
            "session": "weak-dummy-session"
        }))
        .unwrap();
        assert!(matches!(
            crate::uiaa::try_auth(
                &alice_id,
                &alice_device,
                &cross_flow_password,
                &password_uiaa,
            )
            .await,
            Err(AppError::Matrix(MatrixError {
                kind: ErrorKind::Unauthorized,
                ..
            }))
        ));

        // Matching password UIAA session succeeds.
        let mut valid_pw_challenge = password_uiaa.clone();
        crate::uiaa::create_challenge_session(&alice_id, &alice_device, &mut valid_pw_challenge)
            .await
            .unwrap();
        let valid_session = valid_pw_challenge.session.clone().unwrap();
        let valid_pw_auth: AuthData = serde_json::from_value(json!({
            "type": "m.login.password",
            "identifier": { "type": "m.id.user", "user": "alice" },
            "password": "s3cure-review-pass!",
            "session": valid_session
        }))
        .unwrap();
        let (completed, _) =
            crate::uiaa::try_auth(&alice_id, &alice_device, &valid_pw_auth, &password_uiaa)
                .await
                .unwrap();
        assert!(completed);

        // Non-registration UIAA sessions expire after 30 minutes without pruning
        // active `palpo.registration` challenges.
        let created_at_ms = 10_000_i64;
        data::user::uiaa::update_session_at(
            &alice_id,
            &alice_device,
            "stale-non-reg-uiaa",
            Some(&password_uiaa),
            created_at_ms,
        )
        .await
        .unwrap();
        let mut reg_challenge = weak_uiaa.clone();
        reg_challenge.session = Some("preserved-reg-uiaa".to_owned());
        let reg_fingerprint = "f".repeat(64);
        data::user::uiaa::create_registration_session(
            &alice_id,
            &alice_device,
            &reg_challenge,
            &reg_fingerprint,
            created_at_ms + data::user::uiaa::UIAA_SESSION_TTL_MS * 10,
        )
        .await
        .unwrap();

        assert!(
            data::user::uiaa::get_session_at(
                &alice_id,
                &alice_device,
                "stale-non-reg-uiaa",
                created_at_ms + data::user::uiaa::UIAA_SESSION_TTL_MS - 1,
            )
            .await
            .is_ok()
        );
        assert!(
            data::user::uiaa::get_session_at(
                &alice_id,
                &alice_device,
                "stale-non-reg-uiaa",
                created_at_ms + data::user::uiaa::UIAA_SESSION_TTL_MS,
            )
            .await
            .is_err()
        );
        assert!(matches!(
            crate::uiaa::get_session(&alice_id, &alice_device, "stale-non-reg-uiaa").await,
            Err(AppError::Matrix(MatrixError {
                kind: ErrorKind::Unauthorized,
                ..
            }))
        ));
        assert!(
            data::user::uiaa::registration_session(
                &alice_id,
                &alice_device,
                &reg_fingerprint,
                created_at_ms + data::user::uiaa::UIAA_SESSION_TTL_MS + 1_000,
            )
            .await
            .unwrap()
            .is_some()
        );
    }

    // -------------------------------------------------------------------------
    // 5. Multi-Instance `DELEGATED_SSO_SESSIONS` PostgreSQL Persistence
    // -------------------------------------------------------------------------
    {
        let base_now = UnixMillis::now().get() as i64;
        super::store_delegated_sso_session(
            "sso-expired-state",
            "https://client.example/expired",
            "verifier-expired",
            base_now - 700_000,
            super::DELEGATED_SSO_SESSION_TTL,
        )
        .await
        .unwrap();

        // Next creation prunes expired `delegated_sso` rows and persists the active row in DB.
        super::store_delegated_sso_session(
            "sso-active-state",
            "https://client.example/callback?client=1",
            "pkce-verifier-multi-instance",
            base_now,
            super::DELEGATED_SSO_SESSION_TTL,
        )
        .await
        .unwrap();

        let expired_left: i64 = user_sessions::table
            .filter(user_sessions::session_type.eq("delegated_sso"))
            .filter(user_sessions::session_id.eq("sso-expired-state"))
            .count()
            .get_result(&mut data::db())
            .await
            .unwrap();
        assert_eq!(expired_left, 0);

        let active_stored: i64 = user_sessions::table
            .filter(user_sessions::session_type.eq("delegated_sso"))
            .filter(user_sessions::session_id.eq("sso-active-state"))
            .count()
            .get_result(&mut data::db())
            .await
            .unwrap();
        assert_eq!(active_stored, 1);

        // Concurrent callback consumption across simulated active-active instances is single-use.
        let (first, second) = tokio::join!(
            super::take_delegated_sso_session("sso-active-state", base_now + 50),
            super::take_delegated_sso_session("sso-active-state", base_now + 50),
        );
        assert_ne!(first.is_ok(), second.is_ok());
        let winner = first.or(second).unwrap();
        assert_eq!(
            winner.client_redirect_url,
            "https://client.example/callback?client=1"
        );
        assert_eq!(winner.code_verifier, "pkce-verifier-multi-instance");

        // Replay after consumption fails with Forbidden.
        assert!(matches!(
            super::take_delegated_sso_session("sso-active-state", base_now + 100).await,
            Err(AppError::Matrix(MatrixError {
                kind: ErrorKind::Forbidden,
                ..
            }))
        ));
    }
}
