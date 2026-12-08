use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};

use crate::DataResult;
use crate::core::UnixMillis;
use crate::core::identifiers::*;
use crate::schema::*;

/// Look up the user and expiry recorded for an OpenID token.
pub async fn get_openid_token(token: &str) -> DataResult<Option<(OwnedUserId, UnixMillis)>> {
    let candidates = super::access_token::secret_token_lookup_candidates(token);
    user_openid_tokens::table
        .filter(user_openid_tokens::token.eq_any(&candidates))
        .select((user_openid_tokens::user_id, user_openid_tokens::expires_at))
        .first::<(OwnedUserId, UnixMillis)>(&mut crate::db())
        .await
        .optional()
        .map_err(Into::into)
}

/// Remove an OpenID token.
pub async fn delete_openid_token(token: &str) -> DataResult<()> {
    let candidates = super::access_token::secret_token_lookup_candidates(token);
    diesel::delete(user_openid_tokens::table.filter(user_openid_tokens::token.eq_any(&candidates)))
        .execute(&mut crate::db())
        .await?;
    Ok(())
}
