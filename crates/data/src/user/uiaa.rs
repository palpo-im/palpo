use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};

use crate::DataResult;
use crate::core::UnixMillis;
use crate::core::client::uiaa::UiaaInfo;
use crate::core::identifiers::*;
use crate::core::serde::{CanonicalJsonValue, JsonValue};
use crate::schema::*;

/// Default lifetime (30 minutes) for non-registration UIAA sessions.
pub const UIAA_SESSION_TTL_MS: i64 = 30 * 60 * 1_000;
const UIAA_META_KEY: &str = "palpo.uiaa_meta";
const UIAA_PAYLOAD_KEY: &str = "palpo.uiaa_payload";
const REGISTRATION_META_KEY: &str = "palpo.registration";

fn now_ms() -> i64 {
    UnixMillis::now().get() as i64
}

/// Prune expired non-registration UIAA sessions (`palpo.uiaa_meta.expires_at <= now`).
/// Registration challenges (`palpo.registration`) manage their own fingerprint-scoped
/// expiry and are never modified here.
pub async fn prune_expired_sessions_at(now: i64) -> DataResult<usize> {
    super::registration_token::release_expired_token_reservations_at(now).await?;
    use diesel::sql_types::BigInt;
    let deleted = diesel::sql_query(
        "DELETE FROM user_uiaa_datas
         WHERE (request_body IS NULL OR request_body->'palpo.registration' IS NULL)
           AND jsonb_typeof(request_body->'palpo.uiaa_meta'->'expires_at') = 'number'
           AND request_body->'palpo.uiaa_meta'->'expires_at' <= to_jsonb($1::bigint)",
    )
    .bind::<BigInt, _>(now)
    .execute(&mut crate::db())
    .await?;
    Ok(deleted)
}

/// Upsert (when `uiaa_info` is `Some`) or delete (when `None`) the UIAA session
/// row for a `(user, device, session)` triple.
pub async fn update_session(
    user_id: &UserId,
    device_id: &DeviceId,
    session: &str,
    uiaa_info: Option<&UiaaInfo>,
) -> DataResult<()> {
    update_session_at(user_id, device_id, session, uiaa_info, now_ms()).await
}

pub async fn update_session_at(
    user_id: &UserId,
    device_id: &DeviceId,
    session: &str,
    uiaa_info: Option<&UiaaInfo>,
    now: i64,
) -> DataResult<()> {
    prune_expired_sessions_at(now).await?;
    if let Some(uiaa_info) = uiaa_info {
        let uiaa_info = serde_json::to_value(uiaa_info)?;
        let default_meta = serde_json::json!({
            UIAA_META_KEY: { "expires_at": now.saturating_add(UIAA_SESSION_TTL_MS) }
        });
        use diesel::sql_types::{Json, Jsonb, Text};
        diesel::sql_query(
            "INSERT INTO user_uiaa_datas (user_id, device_id, session, uiaa_info, request_body)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (user_id, device_id, session)
             DO UPDATE SET
                 uiaa_info = EXCLUDED.uiaa_info,
                 request_body = COALESCE(user_uiaa_datas.request_body, EXCLUDED.request_body)",
        )
        .bind::<Text, _>(user_id.as_str())
        .bind::<Text, _>(device_id.as_str())
        .bind::<Text, _>(session)
        .bind::<Json, _>(&uiaa_info)
        .bind::<Jsonb, _>(&default_meta)
        .execute(&mut crate::db())
        .await?;
    } else {
        use diesel::sql_types::Text;
        diesel::sql_query(
            "WITH deleted AS (
                 DELETE FROM user_uiaa_datas
                 WHERE user_id = $1 AND device_id = $2 AND session = $3
                 RETURNING request_body->'palpo.registration'->>'reserved_db_token' AS reserved_token
             )
             UPDATE user_registration_tokens AS t
             SET pending = GREATEST(t.pending - 1, 0)
             FROM deleted AS d
             WHERE d.reserved_token IS NOT NULL AND t.token = d.reserved_token",
        )
        .bind::<Text, _>(user_id.as_str())
        .bind::<Text, _>(device_id.as_str())
        .bind::<Text, _>(session)
        .execute(&mut crate::db())
        .await?;
    };
    Ok(())
}

/// Fetch the stored `UiaaInfo` for a `(user, device, session)` triple.
pub async fn get_session(
    user_id: &UserId,
    device_id: &DeviceId,
    session: &str,
) -> DataResult<UiaaInfo> {
    get_session_at(user_id, device_id, session, now_ms()).await
}

pub async fn get_session_at(
    user_id: &UserId,
    device_id: &DeviceId,
    session: &str,
    now: i64,
) -> DataResult<UiaaInfo> {
    prune_expired_sessions_at(now).await?;
    let uiaa_info = user_uiaa_datas::table
        .filter(user_uiaa_datas::user_id.eq(user_id))
        .filter(user_uiaa_datas::device_id.eq(device_id))
        .filter(user_uiaa_datas::session.eq(session))
        .select(user_uiaa_datas::uiaa_info)
        .first::<JsonValue>(&mut crate::db())
        .await?;
    Ok(serde_json::from_value(uiaa_info)?)
}

/// Store the UIAA request body in the database for cross-instance access.
pub async fn set_uiaa_request(
    user_id: &UserId,
    device_id: &DeviceId,
    session: &str,
    request: &CanonicalJsonValue,
) -> DataResult<()> {
    let now = now_ms();
    let payload = serde_json::to_value(request)?;
    let wrapped = if payload
        .as_object()
        .is_some_and(|obj| obj.contains_key(REGISTRATION_META_KEY))
    {
        payload
    } else {
        let existing_expires_at = user_uiaa_datas::table
            .filter(user_uiaa_datas::user_id.eq(user_id))
            .filter(user_uiaa_datas::device_id.eq(device_id))
            .filter(user_uiaa_datas::session.eq(session))
            .select(user_uiaa_datas::request_body)
            .first::<Option<JsonValue>>(&mut crate::db())
            .await
            .optional()?
            .flatten()
            .and_then(|body| {
                body.get(UIAA_META_KEY)
                    .and_then(|meta| meta.get("expires_at"))
                    .and_then(JsonValue::as_i64)
            })
            .unwrap_or_else(|| now.saturating_add(UIAA_SESSION_TTL_MS));
        serde_json::json!({
            UIAA_META_KEY: { "expires_at": existing_expires_at },
            UIAA_PAYLOAD_KEY: payload,
        })
    };
    diesel::update(
        user_uiaa_datas::table
            .filter(user_uiaa_datas::user_id.eq(user_id))
            .filter(user_uiaa_datas::device_id.eq(device_id))
            .filter(user_uiaa_datas::session.eq(session)),
    )
    .set(user_uiaa_datas::request_body.eq(Some(&wrapped)))
    .execute(&mut crate::db())
    .await?;
    Ok(())
}

/// Get the UIAA request body from the database.
pub async fn get_uiaa_request(
    user_id: &UserId,
    device_id: &DeviceId,
    session: &str,
) -> DataResult<Option<CanonicalJsonValue>> {
    prune_expired_sessions_at(now_ms()).await?;
    let request_body = user_uiaa_datas::table
        .filter(user_uiaa_datas::user_id.eq(user_id))
        .filter(user_uiaa_datas::device_id.eq(device_id))
        .filter(user_uiaa_datas::session.eq(session))
        .select(user_uiaa_datas::request_body)
        .first::<Option<JsonValue>>(&mut crate::db())
        .await
        .optional()?
        .flatten();

    match request_body {
        Some(mut body) => {
            if body
                .as_object()
                .is_some_and(|obj| obj.contains_key(UIAA_META_KEY))
            {
                match body
                    .as_object_mut()
                    .and_then(|obj| obj.remove(UIAA_PAYLOAD_KEY))
                {
                    Some(payload) => Ok(Some(serde_json::from_value(payload)?)),
                    None => Ok(None),
                }
            } else {
                Ok(Some(serde_json::from_value(body)?))
            }
        }
        None => Ok(None),
    }
}

/// Store a registration challenge and its non-secret attempt binding together.
/// Completion uses the normal UIAA row deletion, including this metadata.
pub async fn create_registration_session(
    user_id: &UserId,
    device_id: &DeviceId,
    uiaa_info: &UiaaInfo,
    fingerprint: &str,
    expires_at: i64,
) -> DataResult<()> {
    let info = serde_json::to_value(uiaa_info)?;
    let binding = serde_json::json!({
        "palpo.registration": {"fingerprint": fingerprint, "expires_at": expires_at}
    });
    diesel::insert_into(user_uiaa_datas::table)
        .values((
            user_uiaa_datas::user_id.eq(user_id),
            user_uiaa_datas::device_id.eq(device_id),
            user_uiaa_datas::session.eq(uiaa_info.session.as_deref().expect("session is set")),
            user_uiaa_datas::uiaa_info.eq(&info),
            user_uiaa_datas::request_body.eq(Some(&binding)),
        ))
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

/// Find only the same registration attempt, pruning its expired challenges.
/// Other UIAA request bodies and unrelated registrations are not affected.
pub async fn registration_session(
    user_id: &UserId,
    device_id: &DeviceId,
    fingerprint: &str,
    now: i64,
) -> DataResult<Option<UiaaInfo>> {
    use diesel::sql_types::{BigInt, Json, Text};
    #[derive(QueryableByName)]
    struct StoredInfo {
        #[diesel(sql_type = Json)]
        uiaa_info: JsonValue,
    }
    let mut conn = crate::db();
    // JSONB numeric comparison avoids casting arbitrary legacy request bodies.
    diesel::sql_query(
        "WITH expired AS (
             DELETE FROM user_uiaa_datas WHERE user_id = $1 AND device_id = $2
             AND octet_length(request_body->'palpo.registration'->>'fingerprint') = 64
             AND request_body->'palpo.registration'->>'fingerprint' = $3
             AND request_body->'palpo.registration'->'expires_at' <= to_jsonb($4::bigint)
             RETURNING request_body->'palpo.registration'->>'reserved_db_token' AS reserved_token
         ),
         released AS (
             SELECT reserved_token, COUNT(*)::bigint AS cnt
             FROM expired
             WHERE reserved_token IS NOT NULL
             GROUP BY reserved_token
         )
         UPDATE user_registration_tokens AS t
         SET pending = GREATEST(t.pending - r.cnt, 0)
         FROM released AS r
         WHERE t.token = r.reserved_token",
    )
    .bind::<Text, _>(user_id.as_str())
    .bind::<Text, _>(device_id.as_str())
    .bind::<Text, _>(fingerprint)
    .bind::<BigInt, _>(now)
    .execute(&mut conn)
    .await?;
    let stored = diesel::sql_query(
        "SELECT uiaa_info FROM user_uiaa_datas WHERE user_id = $1 AND device_id = $2
         AND octet_length(request_body->'palpo.registration'->>'fingerprint') = 64
         AND request_body->'palpo.registration'->>'fingerprint' = $3
         AND jsonb_typeof(request_body->'palpo.registration'->'expires_at') = 'number'
         AND request_body->'palpo.registration'->'expires_at' > to_jsonb($4::bigint)
         ORDER BY id DESC LIMIT 1",
    )
    .bind::<Text, _>(user_id.as_str())
    .bind::<Text, _>(device_id.as_str())
    .bind::<Text, _>(fingerprint)
    .bind::<BigInt, _>(now)
    .get_result::<StoredInfo>(&mut conn)
    .await
    .optional()?;
    stored
        .map(|row| serde_json::from_value(row.uiaa_info).map_err(Into::into))
        .transpose()
}
