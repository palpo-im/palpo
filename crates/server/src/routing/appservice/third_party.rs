use salvo::extract::*;
use salvo::prelude::*;

use crate::core::appservice::third_party::*;
use crate::core::third_party::Protocol;
use crate::{AuthArgs, JsonResult, MatrixError, appservice, json_ok};

pub fn router() -> Router {
    Router::with_path("thirdparty")
        .push(Router::with_path("protocol/{protocol}").get(get_protocol))
        .push(
            Router::with_path("location")
                .get(locations)
                .push(Router::with_path("{protocol}").get(protocol_locations)),
        )
        .push(
            Router::with_path("user")
                .get(users)
                .push(Router::with_path("{protocol}").get(protocol_users)),
        )
}

/// # `GET /_matrix/app/v1/thirdparty/protocol/{protocol}`
///
/// Retrieve metadata about a specific third party protocol.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn get_protocol(aa: AuthArgs, protocol: PathParam<String>) -> JsonResult<ProtocolResBody> {
    super::verify_hs_token(&aa).await?;

    let protocol_name = protocol.into_inner();

    // Look through enabled registered appservices to find one that handles this protocol.
    let registrations = appservice::all().await?;
    for info in registrations.values() {
        if let Some(protocols) = &info.registration.protocols
            && protocols.iter().any(|p| p == &protocol_name)
        {
            return json_ok(ProtocolResBody {
                protocol: Protocol {
                    user_fields: vec![],
                    location_fields: vec![],
                    icon: String::new(),
                    field_types: Default::default(),
                    instances: vec![],
                },
            });
        }
    }

    Err(MatrixError::not_found("Protocol not found").into())
}

/// # `GET /_matrix/app/v1/thirdparty/location`
///
/// Retrieve third party locations from a Matrix room alias.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn locations(aa: AuthArgs) -> JsonResult<LocationsResBody> {
    super::verify_hs_token(&aa).await?;
    json_ok(LocationsResBody::new(vec![]))
}

/// # `GET /_matrix/app/v1/thirdparty/location/{protocol}`
///
/// Retrieve Matrix portal rooms that lead to the matched third party location.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn protocol_locations(
    aa: AuthArgs,
    _args: ForProtocolReqArgs,
) -> JsonResult<LocationsResBody> {
    super::verify_hs_token(&aa).await?;
    json_ok(LocationsResBody::new(vec![]))
}

/// # `GET /_matrix/app/v1/thirdparty/user`
///
/// Retrieve third party users from a Matrix User ID.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn users(aa: AuthArgs) -> JsonResult<UsersResBody> {
    super::verify_hs_token(&aa).await?;
    json_ok(UsersResBody::new(vec![]))
}

/// # `GET /_matrix/app/v1/thirdparty/user/{protocol}`
///
/// Retrieve Matrix users bridged to the matched third party users.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn protocol_users(aa: AuthArgs, _args: ForProtocolReqArgs) -> JsonResult<UsersResBody> {
    super::verify_hs_token(&aa).await?;
    json_ok(UsersResBody::new(vec![]))
}
