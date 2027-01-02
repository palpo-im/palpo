use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use salvo::extract::{PathParam, QueryParam};
use salvo::prelude::*;
use subtle::ConstantTimeEq;

use crate::core::client::uiaa::AuthType;
use crate::core::identifiers::{DeviceId, OwnedDeviceId, OwnedUserId, UserId};
use crate::core::serde::JsonValue;
use crate::data::schema::user_uiaa_datas;
use crate::{MatrixError, config, hoops, utils};

pub fn public_router() -> Router {
    Router::with_path("auth/{auth_type}/fallback/web")
        .hoop(hoops::limit_rate)
        .get(uiaa_fallback)
        .post(submit_uiaa_fallback)
}

fn apply_fallback_security_headers(res: &mut Response) -> Result<(), crate::AppError> {
    res.add_header("Content-Type", "text/html; charset=utf-8", true)?;
    res.add_header("Cache-Control", "no-store", true)?;
    res.add_header("Referrer-Policy", "no-referrer", true)?;
    res.add_header("X-Frame-Options", "DENY", true)?;
    res.add_header(
        "Content-Security-Policy",
        "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'",
        true,
    )?;
    Ok(())
}

fn fallback_csrf_token(
    user_id: &UserId,
    device_id: &DeviceId,
    auth_type: &AuthType,
    session: &str,
) -> String {
    utils::hash_secret_token(&format!(
        "uiaa-fallback:{}:{}:{}:{}",
        user_id.as_str(),
        device_id.as_str(),
        auth_type.as_str(),
        session
    ))
}

fn ensure_supported_fallback_stage(auth_type: &AuthType) -> Result<(), MatrixError> {
    match auth_type {
        AuthType::Dummy | AuthType::Terms => Ok(()),
        _ => Err(MatrixError::unrecognized(format!(
            "Fallback not available for auth type: {}",
            auth_type.as_str()
        ))),
    }
}

/// Get UIAA fallback web page.
///
/// This endpoint provides a fallback authentication page for clients that
/// don't support a particular authentication type. State mutation is never
/// performed on GET; the user must submit the rendered POST form.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn uiaa_fallback(
    auth_type: PathParam<AuthType>,
    session: QueryParam<String, true>,
    res: &mut Response,
) -> Result<(), crate::AppError> {
    let auth_type = auth_type.into_inner();
    let session_id = session.into_inner();
    ensure_supported_fallback_stage(&auth_type)?;

    let (user_id, device_id, uiaa_info) = load_uiaa_info_by_session(&session_id).await?;
    if !uiaa_info
        .flows
        .iter()
        .any(|flow| flow.stages.contains(&auth_type))
    {
        return Err(MatrixError::invalid_param(
            "Requested auth stage is not part of this UIAA session",
        )
        .into());
    }
    let csrf_token = fallback_csrf_token(&user_id, &device_id, &auth_type, &session_id);
    let server_name = config::get().server_name.as_str();

    let html = match auth_type {
        AuthType::Dummy => render_dummy_fallback_html(server_name, &session_id, &csrf_token),
        AuthType::Terms => render_terms_fallback_html(server_name, &session_id, &csrf_token),
        _ => unreachable!("auth type checked above"),
    };

    apply_fallback_security_headers(res)?;
    res.write_body(html)?;
    Ok(())
}

/// Complete a UIAA fallback stage via explicit POST form submission.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn submit_uiaa_fallback(
    auth_type: PathParam<AuthType>,
    req: &mut Request,
    res: &mut Response,
) -> Result<(), crate::AppError> {
    let auth_type = auth_type.into_inner();
    ensure_supported_fallback_stage(&auth_type)?;

    if let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok())
        && let Some(host) = req.headers().get("host").and_then(|v| v.to_str().ok())
        && origin != "null"
        && let Ok(parsed_origin) = url::Url::parse(origin)
        && let Some(origin_host) = parsed_origin.host_str()
    {
        let expected_host = host.split(':').next().unwrap_or(host);
        if !origin_host.eq_ignore_ascii_case(expected_host) {
            return Err(MatrixError::forbidden(
                "Cross-origin UIAA fallback submission denied",
                None,
            )
            .into());
        }
    }

    let payload = req.payload().await?;
    let mut session_id = None;
    let mut csrf_token = None;
    for (k, v) in url::form_urlencoded::parse(payload) {
        match k.as_ref() {
            "session" => session_id = Some(v.into_owned()),
            "csrf_token" => csrf_token = Some(v.into_owned()),
            _ => {}
        }
    }
    let session_id =
        session_id.ok_or_else(|| MatrixError::missing_param("Missing UIAA fallback session"))?;
    let csrf_token = csrf_token
        .ok_or_else(|| MatrixError::forbidden("Missing UIAA fallback CSRF token", None))?;

    complete_uiaa_stage(&session_id, auth_type, &csrf_token).await?;
    let html = render_completion_html(config::get().server_name.as_str());
    apply_fallback_security_headers(res)?;
    res.write_body(html)?;
    Ok(())
}

async fn load_uiaa_info_by_session(
    session: &str,
) -> Result<
    (
        OwnedUserId,
        OwnedDeviceId,
        crate::core::client::uiaa::UiaaInfo,
    ),
    crate::AppError,
> {
    let record = user_uiaa_datas::table
        .filter(user_uiaa_datas::session.eq(session))
        .select((
            user_uiaa_datas::user_id,
            user_uiaa_datas::device_id,
            user_uiaa_datas::uiaa_info,
        ))
        .first::<(OwnedUserId, OwnedDeviceId, JsonValue)>(&mut crate::data::db())
        .await
        .optional()?;
    let Some((user_id, device_id, uiaa_info)) = record else {
        return Err(MatrixError::invalid_param("Invalid session").into());
    };
    let uiaa_info = serde_json::from_value(uiaa_info)?;
    Ok((user_id, device_id, uiaa_info))
}

async fn complete_uiaa_stage(
    session: &str,
    stage: AuthType,
    csrf_token: &str,
) -> Result<(), crate::AppError> {
    let (user_id, device_id, mut uiaa_info) = load_uiaa_info_by_session(session).await?;
    if !uiaa_info
        .flows
        .iter()
        .any(|flow| flow.stages.contains(&stage))
    {
        return Err(MatrixError::invalid_param(
            "Requested auth stage is not part of this UIAA session",
        )
        .into());
    }

    let expected_csrf = fallback_csrf_token(&user_id, &device_id, &stage, session);
    if !bool::from(expected_csrf.as_bytes().ct_eq(csrf_token.as_bytes())) {
        return Err(MatrixError::forbidden("Invalid UIAA fallback CSRF token", None).into());
    }

    if !uiaa_info.completed.contains(&stage) {
        uiaa_info.completed.push(stage);
    }

    // Keep the completed session row stored so the Matrix client's subsequent
    // retry with `auth: { "session": ... }` can verify completion via `try_auth`.
    crate::uiaa::update_session(&user_id, &device_id, session, Some(&uiaa_info)).await?;

    Ok(())
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

fn render_completion_html(server_name: &str) -> String {
    let server_name = escape_html(server_name);
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
    <title>Authentication - {server_name}</title>
    <meta charset="UTF-8">
    <style>
        body {{ font-family: sans-serif; margin: 40px; text-align: center; }}
        .container {{ max-width: 400px; margin: 0 auto; }}
    </style>
</head>
<body>
    <div class="container">
        <h1>Authentication complete</h1>
        <p>You may close this window.</p>
    </div>
    <script>
        if (window.opener) {{
            window.opener.postMessage('authDone', '*');
            window.close();
        }}
    </script>
</body>
</html>"#
    )
}

fn render_dummy_fallback_html(server_name: &str, session_id: &str, csrf_token: &str) -> String {
    let server_name = escape_html(server_name);
    let session_value = escape_html(session_id);
    let csrf_value = escape_html(csrf_token);
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
    <title>Authentication - {server_name}</title>
    <meta charset="UTF-8">
    <style>
        body {{ font-family: sans-serif; margin: 40px; text-align: center; }}
        .container {{ max-width: 400px; margin: 0 auto; }}
        button {{ padding: 10px 20px; font-size: 16px; cursor: pointer; }}
    </style>
</head>
<body>
    <div class="container">
        <h1>Complete Authentication</h1>
        <p>Click the button below to complete the authentication process.</p>
        <form method="POST" action="/_matrix/client/v3/auth/m.login.dummy/fallback/web">
            <input type="hidden" name="session" value="{session_value}">
            <input type="hidden" name="csrf_token" value="{csrf_value}">
            <button type="submit">Continue</button>
        </form>
    </div>
</body>
</html>"#
    )
}

fn render_terms_fallback_html(server_name: &str, session_id: &str, csrf_token: &str) -> String {
    let server_name = escape_html(server_name);
    let session_value = escape_html(session_id);
    let csrf_value = escape_html(csrf_token);
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
    <title>Terms of Service - {server_name}</title>
    <meta charset="UTF-8">
    <style>
        body {{ font-family: sans-serif; margin: 40px; text-align: center; }}
        .container {{ max-width: 600px; margin: 0 auto; }}
        button {{ padding: 10px 20px; font-size: 16px; cursor: pointer; margin: 5px; }}
        .terms {{ text-align: left; border: 1px solid #ccc; padding: 20px; margin: 20px 0; max-height: 300px; overflow-y: auto; }}
        form {{ display: inline; }}
    </style>
</head>
<body>
    <div class="container">
        <h1>Terms of Service</h1>
        <div class="terms">
            <p>By using this service, you agree to our terms and conditions.</p>
            <p>Please read the terms carefully before proceeding.</p>
        </div>
        <form method="POST" action="/_matrix/client/v3/auth/m.login.terms/fallback/web">
            <input type="hidden" name="session" value="{session_value}">
            <input type="hidden" name="csrf_token" value="{csrf_value}">
            <button type="submit">I Accept</button>
        </form>
        <button type="button" onclick="decline()">Decline</button>
    </div>
    <script>
        function decline() {{
            if (window.opener) {{
                window.close();
            }}
        }}
    </script>
</body>
</html>"#
    )
}
