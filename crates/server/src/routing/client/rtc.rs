#[cfg(feature = "openapi")]
use salvo::prelude::endpoint;

use crate::core::client::rtc::transports::{RtcTransportsResBody, StableRtcTransportsResBody};
use crate::{AuthArgs, JsonResult, MatrixError, config, json_ok};

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) fn stable_transports(_aa: AuthArgs) -> JsonResult<StableRtcTransportsResBody> {
    ensure_enabled()?;
    json_ok(StableRtcTransportsResBody {
        transports: config::get().rtc.transports.clone(),
    })
}

#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) fn unstable_transports(_aa: AuthArgs) -> JsonResult<RtcTransportsResBody> {
    ensure_enabled()?;
    json_ok(RtcTransportsResBody::new(
        config::get().rtc.transports.clone(),
    ))
}

fn ensure_enabled() -> Result<(), MatrixError> {
    if config::get().rtc.enabled {
        Ok(())
    } else {
        Err(MatrixError::not_found(
            "MatrixRTC transport discovery is disabled",
        ))
    }
}

#[cfg(test)]
#[path = "rtc_tests.rs"]
mod tests;
