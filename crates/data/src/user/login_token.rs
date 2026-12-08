use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};

use crate::DataResult;
use crate::core::UnixMillis;
use crate::core::identifiers::*;
use crate::schema::*;

/// Create or refresh a short-lived `m.login.token` login token.
pub async fn upsert_login_token(user_id: &UserId, token: &str, expires_at: i64) -> DataResult<()> {
    let hashed = super::access_token::hash_secret_token(token);
    diesel::insert_into(user_login_tokens::table)
        .values((
            user_login_tokens::user_id.eq(user_id),
            user_login_tokens::token.eq(&hashed),
            user_login_tokens::expires_at.eq(expires_at),
        ))
        .on_conflict(user_login_tokens::token)
        .do_update()
        .set(user_login_tokens::expires_at.eq(expires_at))
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

/// Atomically consume a login token so concurrent requests cannot both use it.
pub async fn take_login_token(token: &str) -> DataResult<Option<(OwnedUserId, UnixMillis)>> {
    let candidates = super::access_token::secret_token_lookup_candidates(token);
    diesel::delete(user_login_tokens::table.filter(user_login_tokens::token.eq_any(&candidates)))
        .returning((user_login_tokens::user_id, user_login_tokens::expires_at))
        .get_result::<(OwnedUserId, UnixMillis)>(&mut crate::db())
        .await
        .optional()
        .map_err(Into::into)
}
