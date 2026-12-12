use std::time::Duration;

use diesel::prelude::*;
use horme::RunQueryDsl;
use salvo::extract::PathParam;
use salvo::prelude::*;

use crate::core::UnixMillis;
use crate::core::authentication::TokenType;
use crate::core::client::user::RequstOpenidTokenResBody;
use crate::core::identifiers::*;
use crate::data::schema::*;
use crate::{AuthArgs, DepotExt, JsonResult, MatrixError, config, json_ok, utils};

const OPENID_TOKEN_LENGTH: usize = 64;

/// Request an OpenID 1.0 token to verify identity with a third party.
///
/// The access_token generated is only valid for the OpenID Connect userinfo
/// endpoint at `/_matrix/federation/v1/openid/userinfo`.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn request_token(
    _aa: AuthArgs,
    user_id: PathParam<OwnedUserId>,
    depot: &mut Depot,
) -> JsonResult<RequstOpenidTokenResBody> {
    let authed = depot.authed_info()?;

    // Verify the user is requesting a token for themselves
    let user_id = user_id.into_inner();
    if authed.user_id() != user_id {
        return Err(
            MatrixError::forbidden("Cannot request OpenID token for another user.", None).into(),
        );
    }

    let conf = config::get();
    let expires_in_secs = conf.openid_token_ttl;
    let expires_at = UnixMillis::now().get() as i64 + (expires_in_secs as i64 * 1000);

    let access_token = utils::random_string(OPENID_TOKEN_LENGTH);
    let hashed_token = crate::data::user::hash_secret_token(&access_token);

    // Store the SHA-256 digest in the database while returning the raw token to the client
    diesel::insert_into(user_openid_tokens::table)
        .values((
            user_openid_tokens::user_id.eq(authed.user_id()),
            user_openid_tokens::token.eq(&hashed_token),
            user_openid_tokens::expires_at.eq(expires_at),
        ))
        .execute(&mut crate::data::db())
        .await?;

    json_ok(RequstOpenidTokenResBody::new(
        access_token,
        TokenType::Bearer,
        conf.server_name.clone(),
        Duration::from_secs(expires_in_secs),
    ))
}
