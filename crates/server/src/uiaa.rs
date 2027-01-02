use subtle::ConstantTimeEq;

use crate::core::client::uiaa::{
    AuthData, AuthError, AuthType, Password, UiaaInfo, UserIdentifier,
};
use crate::core::identifiers::*;
use crate::core::serde::CanonicalJsonValue;
use crate::{AppResult, MatrixError, SESSION_ID_LENGTH, data, utils};

/// Creates a new Uiaa session. Make sure the session token is unique.
pub async fn create_session(
    user_id: &UserId,
    device_id: &DeviceId,
    uiaa_info: &UiaaInfo,
    json_body: CanonicalJsonValue,
) -> AppResult<()> {
    let session = uiaa_info.session.as_ref().expect("session should be set");
    // First create/update the DB row with uiaa_info
    update_session(user_id, device_id, session, Some(uiaa_info)).await?;
    // Then store the request body (now the row exists)
    set_uiaa_request(user_id, device_id, session, json_body).await?;
    Ok(())
}

pub async fn create_challenge_session(
    user_id: &UserId,
    device_id: &DeviceId,
    uiaa_info: &mut UiaaInfo,
) -> AppResult<()> {
    uiaa_info.session = Some(utils::random_string(SESSION_ID_LENGTH));
    update_session(
        user_id,
        device_id,
        uiaa_info.session.as_ref().expect("session should be set"),
        Some(uiaa_info),
    )
    .await
}

pub async fn update_session(
    user_id: &UserId,
    device_id: &DeviceId,
    session: &str,
    uiaa_info: Option<&UiaaInfo>,
) -> AppResult<()> {
    data::user::uiaa::update_session(user_id, device_id, session, uiaa_info).await?;
    Ok(())
}
pub async fn get_session(
    user_id: &UserId,
    device_id: &DeviceId,
    session: &str,
) -> AppResult<UiaaInfo> {
    match data::user::uiaa::get_session(user_id, device_id, session).await {
        Ok(info) => Ok(info),
        Err(error) if error.is_not_found() => {
            Err(MatrixError::unauthorized("Unknown or expired UIAA session.").into())
        }
        Err(error) => Err(error.into()),
    }
}

fn flows_match(stored: &UiaaInfo, expected: &UiaaInfo) -> bool {
    !expected.flows.is_empty()
        && stored.flows.len() == expected.flows.len()
        && stored
            .flows
            .iter()
            .zip(expected.flows.iter())
            .all(|(a, b)| a.stages == b.stages)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistrationTokenSource {
    Invalid,
    StaticOrFile,
    Database,
}

fn secret_tokens_match_ct(a: &str, b: &str) -> bool {
    let digest_a = utils::hash_secret_token(a);
    let digest_b = utils::hash_secret_token(b);
    digest_a.as_bytes().ct_eq(digest_b.as_bytes()).into()
}

pub fn matches_static_or_file_registration_token(
    conf: &crate::ServerConfig,
    raw_token: &str,
) -> AppResult<bool> {
    let supplied = raw_token.trim();
    if supplied.is_empty() {
        return Ok(false);
    }

    let mut matched = false;
    if let Some(expected) = conf.registration_token.as_deref() {
        matched |= secret_tokens_match_ct(supplied, expected);
    }
    for file_token in conf.configured_file_registration_tokens()? {
        matched |= secret_tokens_match_ct(supplied, &file_token);
    }
    Ok(matched)
}

pub async fn check_registration_token(
    conf: &crate::ServerConfig,
    raw_token: &str,
) -> AppResult<RegistrationTokenSource> {
    let supplied = raw_token.trim();
    if supplied.is_empty() {
        return Ok(RegistrationTokenSource::Invalid);
    }

    if matches_static_or_file_registration_token(conf, supplied)? {
        return Ok(RegistrationTokenSource::StaticOrFile);
    }

    if data::user::is_token_valid(supplied).await? {
        return Ok(RegistrationTokenSource::Database);
    }

    Ok(RegistrationTokenSource::Invalid)
}

pub async fn try_auth(
    user_id: &UserId,
    device_id: &DeviceId,
    auth: &AuthData,
    expected_uiaa: &UiaaInfo,
) -> AppResult<(bool, UiaaInfo)> {
    try_auth_inner(user_id, device_id, auth, expected_uiaa, true).await
}

pub async fn try_registration_auth(
    user_id: &UserId,
    device_id: &DeviceId,
    auth: &AuthData,
    expected_uiaa: &UiaaInfo,
) -> AppResult<(bool, UiaaInfo)> {
    try_auth_inner(user_id, device_id, auth, expected_uiaa, false).await
}

async fn try_auth_inner(
    user_id: &UserId,
    device_id: &DeviceId,
    auth: &AuthData,
    expected_uiaa: &UiaaInfo,
    delete_on_complete: bool,
) -> AppResult<(bool, UiaaInfo)> {
    let had_existing_session = auth.session().is_some();
    let mut uiaa_info = match auth.session() {
        Some(session) => {
            let stored = get_session(user_id, device_id, session).await?;
            if !flows_match(&stored, expected_uiaa) {
                return Err(
                    MatrixError::unauthorized("Invalid or mismatched UIAA session.").into(),
                );
            }
            stored
        }
        None => expected_uiaa.clone(),
    };

    if uiaa_info.session.is_none() {
        uiaa_info.session = Some(utils::random_string(SESSION_ID_LENGTH));
    }
    let conf = crate::config::get();

    match auth {
        // Find out what the user completed
        AuthData::Password(Password {
            identifier,
            password,
            ..
        }) => {
            let username = match identifier {
                UserIdentifier::Matrix(identifier) => &identifier.user,
                _ => {
                    return Err(MatrixError::unauthorized("identifier type not recognized.").into());
                }
            };

            let auth_user_id = UserId::parse_with_server_name(username.clone(), &conf.server_name)
                .map_err(|_| MatrixError::unauthorized("User ID is invalid."))?;
            if user_id != auth_user_id {
                return Err(MatrixError::forbidden("User ID does not match.", None).into());
            }

            let Ok(user) = data::user::get_user(&auth_user_id).await else {
                utils::hash::verify_dummy_password(password).await;
                return Err(MatrixError::unauthorized("user not found.").into());
            };
            verify_uiaa_password(&user, password).await?;
            if !uiaa_info.completed.contains(&AuthType::Password) {
                uiaa_info.completed.push(AuthType::Password);
            }
        }
        AuthData::RegistrationToken(t) => {
            let session_id = uiaa_info
                .session
                .as_deref()
                .expect("session is always set")
                .to_owned();
            let rate_key = format!("uiaa_reg_token:{session_id}");
            if let Err(err) = crate::hoops::check_password_attempt(&rate_key) {
                crate::uiaa::update_session(user_id, device_id, &session_id, None).await?;
                return Err(err);
            }

            let supplied = t.token.trim();
            let token_valid = if supplied.is_empty() {
                false
            } else if matches_static_or_file_registration_token(conf, supplied)? {
                true
            } else if had_existing_session {
                let now = crate::core::UnixMillis::now().get() as i64;
                data::user::reserve_registration_token_for_session(
                    user_id,
                    device_id,
                    &session_id,
                    supplied,
                    now,
                )
                .await?
            } else if data::user::is_token_valid(supplied).await? {
                crate::uiaa::update_session(user_id, device_id, &session_id, Some(&uiaa_info))
                    .await?;
                let now = crate::core::UnixMillis::now().get() as i64;
                data::user::reserve_registration_token_for_session(
                    user_id,
                    device_id,
                    &session_id,
                    supplied,
                    now,
                )
                .await?
            } else {
                false
            };

            if token_valid {
                if !uiaa_info.completed.contains(&AuthType::RegistrationToken) {
                    uiaa_info.completed.push(AuthType::RegistrationToken);
                }
            } else {
                if let Err(err) = crate::hoops::record_password_failure(&rate_key) {
                    crate::uiaa::update_session(user_id, device_id, &session_id, None).await?;
                    return Err(err);
                }
                uiaa_info.auth_error = Some(AuthError::forbidden("Invalid registration token."));
                crate::uiaa::update_session(user_id, device_id, &session_id, Some(&uiaa_info))
                    .await?;
                return Ok((false, uiaa_info));
            }
        }
        AuthData::EmailIdentity(email) => {
            if !uiaa_info
                .flows
                .iter()
                .any(|f| f.stages.contains(&AuthType::EmailIdentity))
                || !data::user::registration_email::is_claimed(
                    email.thirdparty_id_creds.sid.as_str(),
                    &crate::registration_email::secret_hash(
                        email.thirdparty_id_creds.client_secret.as_str(),
                    )?,
                    uiaa_info.session.as_deref().expect("session is set"),
                    crate::registration_email::now(),
                )
                .await?
            {
                return Err(MatrixError::forbidden("Email verification is required.", None).into());
            }
            if !uiaa_info.completed.contains(&AuthType::EmailIdentity) {
                uiaa_info.completed.push(AuthType::EmailIdentity);
            }
        }
        AuthData::Dummy(_) => {
            if !uiaa_info.completed.contains(&AuthType::Dummy) {
                uiaa_info.completed.push(AuthType::Dummy);
            }
        }
        AuthData::Terms(_) => {
            if !uiaa_info.completed.contains(&AuthType::Terms) {
                uiaa_info.completed.push(AuthType::Terms);
            }
        }
        AuthData::OAuth(_) => {
            let now_ms = crate::core::UnixMillis::now().get() as i64;
            let allowed = data::user::key::get_cross_signing_replacement_allowed(user_id)
                .await?
                .is_some_and(|expires_ts| now_ms < expires_ts);
            if allowed {
                if !uiaa_info.completed.contains(&AuthType::OAuth) {
                    uiaa_info.completed.push(AuthType::OAuth);
                }
            } else {
                uiaa_info.auth_error = Some(AuthError::forbidden(
                    "Cross-signing key replacement has not been approved by the authentication service.",
                ));
                crate::uiaa::update_session(
                    user_id,
                    device_id,
                    uiaa_info.session.as_ref().expect("session is always set"),
                    Some(&uiaa_info),
                )
                .await?;
                return Ok((false, uiaa_info));
            }
        }
        AuthData::FallbackAcknowledgement(_) => {}
        _ => return Err(MatrixError::invalid_param("Unsupported authentication stage.").into()),
    }

    // Check if a flow required by the current endpoint now succeeds
    let completed = expected_uiaa.flows.iter().any(|flow| {
        !flow.stages.is_empty()
            && flow
                .stages
                .iter()
                .all(|stage| uiaa_info.completed.contains(stage))
    });

    if !completed {
        crate::uiaa::update_session(
            user_id,
            device_id,
            uiaa_info.session.as_ref().expect("session is always set"),
            Some(&uiaa_info),
        )
        .await?;
        return Ok((false, uiaa_info));
    }

    // UIAA was successful! Remove this session (unless deferred to atomic user creation) and return
    // true
    crate::uiaa::update_session(
        user_id,
        device_id,
        uiaa_info.session.as_ref().expect("session is always set"),
        if delete_on_complete {
            None
        } else {
            Some(&uiaa_info)
        },
    )
    .await?;
    Ok((true, uiaa_info))
}

/// Every password UIAA consumer shares one per-account failure budget, including
/// device deletion and signing-key changes. Successful verifications are free.
async fn verify_uiaa_password(user: &data::user::DbUser, password: &str) -> AppResult<()> {
    crate::hoops::check_password_attempt(user.id.as_str())?;
    match crate::user::verify_password(user, password).await {
        Ok(()) => Ok(()),
        Err(error) => {
            crate::hoops::record_password_failure(user.id.as_str())?;
            Err(error)
        }
    }
}

/// Store the UIAA request body in the database for cross-instance access.
pub async fn set_uiaa_request(
    user_id: &UserId,
    device_id: &DeviceId,
    session: &str,
    request: CanonicalJsonValue,
) -> AppResult<()> {
    data::user::uiaa::set_uiaa_request(user_id, device_id, session, &request).await?;
    Ok(())
}

/// Get the UIAA request body from the database.
pub async fn get_uiaa_request(
    user_id: &UserId,
    device_id: &DeviceId,
    session: &str,
) -> Option<CanonicalJsonValue> {
    data::user::uiaa::get_uiaa_request(user_id, device_id, session)
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod password_uiaa_rate_tests {
    use super::*;
    use crate::core::UnixMillis;
    use crate::core::error::ErrorKind;

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_password_uiaa_consumers_share_failures_and_do_not_charge_success() {
        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "server_name":"uiaa-rate.example", "db":{"url":"unused"},
                "rc_password":{"per_second":0.000001,"burst":2}
            }))
            .unwrap()
        });
        let id = UserId::parse("@q11:uiaa-rate.example").unwrap();
        let user = data::user::create_user(&data::user::NewDbUser {
            id: id.clone(),
            localpart: id.localpart().into(),
            server_name: id.server_name().to_owned(),
            is_local: true,
            ty: None,
            is_admin: false,
            is_guest: false,
            appservice_id: None,
            created_at: UnixMillis::now(),
        })
        .await
        .unwrap();
        crate::user::set_password(&id, "correct-password")
            .await
            .unwrap();
        let burst = crate::config::get().rc_password.burst;
        for _ in 0..=burst {
            verify_uiaa_password(&user, "correct-password")
                .await
                .unwrap();
        }
        for _ in 0..burst {
            assert!(verify_uiaa_password(&user, "wrong-password").await.is_err());
        }
        let error = verify_uiaa_password(&user, "correct-password")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            crate::AppError::Matrix(MatrixError {
                kind: ErrorKind::LimitExceeded { .. },
                ..
            })
        ));
        // This is the same budget checked by password change and account deactivation.
        assert!(crate::hoops::check_password_attempt(id.as_str()).is_err());
    }
}
