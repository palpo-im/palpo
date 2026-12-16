mod appservice;
mod debug;
mod event;
mod event_report;
mod federation;
mod known_user;
mod mas;
mod media;
mod register;
mod registration_token;
mod room;
mod room_creation_policy;
mod scheduled_task;
mod server_notice;
mod statistic;
mod user;
mod user_admin;
mod user_lookup;

use salvo::prelude::*;
use subtle::ConstantTimeEq;

use crate::routing::prelude::*;

/// Middleware to require admin privileges
#[handler]
pub async fn require_admin(depot: &mut Depot) -> AppResult<()> {
    let authed = depot.authed_info()?;
    if !authed.is_admin() {
        return Err(MatrixError::forbidden("Requires admin privileges", None).into());
    }
    Ok(())
}

/// Middleware to authenticate MAS requests via shared secret
#[handler]
pub async fn auth_by_mas_secret(aa: crate::AuthArgs) -> AppResult<()> {
    let token = aa.require_access_token().map_err(crate::AppError::from)?;
    let conf = crate::config::get();
    // An empty secret would match an empty `?access_token=`.
    let Some(mas_secret) = conf.admin.mas_secret.as_ref().filter(|s| !s.is_empty()) else {
        return Err(MatrixError::forbidden(
            "MAS endpoints are not configured on this server",
            None,
        )
        .into());
    };
    // Use a constant-time comparison so the response time does not leak
    // information about how many leading bytes of the secret matched.
    let token_bytes = token.as_bytes();
    let secret_bytes = mas_secret.as_bytes();
    let matches: bool =
        token_bytes.len() == secret_bytes.len() && token_bytes.ct_eq(secret_bytes).into();
    if !matches {
        return Err(MatrixError::forbidden("Invalid MAS secret", None).into());
    }
    Ok(())
}

pub fn router() -> Router {
    let mut admin = crate::routing::tagged(Router::new(), "admin");
    for v in ["_palpo/admin", "_synapse/admin"] {
        admin = admin.push(
            Router::with_path(v)
                .hoop(crate::hoops::auth_by_admin_access_token)
                .hoop(require_admin)
                .get(home)
                .push(Router::with_path("v1/capabilities").get(capabilities))
                .push(Router::with_path("v1/readiness").get(admin_readiness))
                .push(Router::with_path("v1/registration-policy").get(registration_policy))
                .push(
                    Router::with_path("v1/room-creation-policy")
                        .get(room_creation_policy::get)
                        .put(room_creation_policy::put),
                )
                .push(appservice::router())
                .push(debug::router())
                .push(event::router())
                .push(event_report::router())
                .push(federation::router())
                .push(known_user::router())
                .push(media::router())
                .push(register::router())
                .push(registration_token::router())
                .push(room::router())
                .push(scheduled_task::router())
                .push(server_notice::router())
                .push(statistic::router())
                .push(user::router())
                .push(user_admin::router())
                .push(user_lookup::router()),
        )
    }
    for v in ["_palpo/mas", "_synapse/mas"] {
        // MAS modern endpoints - separate auth via shared secret
        admin = admin.push(
            Router::with_path(v)
                .hoop(auth_by_mas_secret)
                .push(mas::router()),
        );
    }
    admin
}

#[handler]
async fn home() -> &'static str {
    "Palpo Admin API"
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn registration_policy() -> JsonResult<serde_json::Value> {
    let conf = crate::config::get();
    let policy = conf.registration_policy();
    json_ok(serde_json::json!({
        "authority": if policy.delegated { "delegated" } else { "palpo" },
        "registration_mode": policy.mode,
        "local_registration_enabled": policy.local_enabled(),
        "guest_registration_enabled": policy.guest_enabled(),
        "token_required": policy.local_enabled() && policy.token,
        "jwt_registration_enabled": policy.jwt_enabled(),
        "oidc_registration_enabled": policy.oidc_enabled()
    }))
}

/// A successful request returns a snapshot even when a worker is not ready.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn admin_readiness() -> JsonResult<serde_json::Value> {
    let config = crate::config::get();
    let (readiness, policy) = crate::readiness::check_with_policy().await;
    json_ok(serde_json::json!({
        "readiness": readiness,
        "federation_enabled": config.enabled_federation().is_some(),
        "private_room_creation": policy.map(|p| p.effective(config.private_room_creation))
    }))
}

/// Vendor admin capabilities are independent of the standard Client-Server versions.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn capabilities() -> JsonResult<serde_json::Value> {
    json_ok(serde_json::json!({"capabilities": {
        "room_aliases": true, "alias_delete_preserves_state": true, "room_members_pagination": true, "make_room_admin": true, "report_event_details": true,
        "user_suspended": true, "destination_search": true, "media_keep_profiles": true,
        "readiness": true, "registration_policy": true, "room_creation_policy": true, "bulk_device_deletion": true, "appservice_url_cas": true
    }}))
}

#[cfg(test)]
#[path = "admin_contract_tests.rs"]
mod contract_tests;
