//! Wire types for `POST
//! /_matrix/federation/unstable/org.continuwuity.msc4560.stripped_state/{room_id}`.
//!
//! The current proposal permits unsigned anonymous requests as well as signed
//! requests. Authentication and visibility must be enforced by the future
//! server route; parsing this body does not authorize access.

#[cfg(feature = "openapi")]
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

use crate::OwnedRoomId;
use crate::events::AnyStrippedStateEvent;
use crate::serde::RawJson;
pub use crate::stripped_state::StrippedStateMsc4560ReqBody;

#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Debug, Deserialize)]
pub struct StrippedStateMsc4560ReqArgs {
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Path)))]
    #[cfg_attr(not(feature = "openapi"), salvo(extract(source(from = "param"))))]
    pub room_id: OwnedRoomId,
}

/// Federation responses carry no supplying-server field.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct StrippedStateMsc4560ResBody {
    pub state: Vec<RawJson<AnyStrippedStateEvent>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_joined_members: Option<u64>,
}
