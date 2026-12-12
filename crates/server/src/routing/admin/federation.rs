//! Admin Federation API
//!
//! - GET /_synapse/admin/v1/federation/destinations
//! - GET /_synapse/admin/v1/federation/destinations/{destination}
//! - GET /_synapse/admin/v1/federation/destinations/{destination}/rooms
//! - POST /_synapse/admin/v1/federation/destinations/{destination}/reset_connection

use salvo::extract::*;
use salvo::prelude::*;
use serde::Serialize;

use crate::core::identifiers::*;
use crate::{JsonResult, MatrixError, data, json_ok};

pub fn router() -> Router {
    Router::new().push(
        Router::with_path("v1/federation/destinations")
            .get(list_destinations)
            .push(
                Router::with_path("{destination}")
                    .get(get_destination)
                    .push(Router::with_path("rooms").get(destination_rooms))
                    .push(Router::with_path("reset_connection").post(reset_connection)),
            ),
    )
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct DestinationInfo {
    pub destination: String,
    pub retry_last_ts: i64,
    pub retry_interval: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_ts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_successful_stream_ordering: Option<i64>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct DestinationsListResponse {
    pub destinations: Vec<DestinationInfo>,
    pub total: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_token: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct DestinationRoomsResponse {
    pub rooms: Vec<DestinationRoom>,
    pub total: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_token: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct DestinationRoom {
    pub room_id: String,
    pub stream_ordering: i64,
}

/// GET /_synapse/admin/v1/federation/destinations
///
/// List all federation destinations
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn list_destinations(
    from: QueryParam<i64, false>,
    limit: QueryParam<i64, false>,
    destination: QueryParam<String, false>,
    order_by: QueryParam<String, false>,
    dir: QueryParam<String, false>,
) -> JsonResult<DestinationsListResponse> {
    let offset = from.into_inner().unwrap_or(0);
    let limit = limit.into_inner().unwrap_or(100);

    if offset < 0 || !(1..=1000).contains(&limit) {
        return Err(MatrixError::invalid_param(
            "from must be non-negative and limit must be 1..1000",
        )
        .into());
    }
    let order_by = order_by
        .into_inner()
        .unwrap_or_else(|| "destination".into());
    if !matches!(
        order_by.as_str(),
        "destination"
            | "retry_last_ts"
            | "retry_interval"
            | "failure_ts"
            | "last_successful_stream_ordering"
    ) {
        return Err(MatrixError::invalid_param("unsupported destination order_by").into());
    }
    let descending = match dir.into_inner().as_deref().unwrap_or("f") {
        "f" => false,
        "b" => true,
        _ => return Err(MatrixError::invalid_param("dir must be f or b").into()),
    };
    let needle = destination.into_inner().unwrap_or_default().to_lowercase();
    let mut servers = data::sending::get_all_destinations().await?;
    servers.retain(|server| server.as_str().to_lowercase().contains(&needle));
    // Retry telemetry is currently absent. All its null/zero values tie, so use
    // destination as a deterministic secondary key for every supported ordering.
    servers.sort();
    if descending {
        servers.reverse();
    }
    let total = servers.len() as i64;

    let destinations: Vec<DestinationInfo> = servers
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .map(|server| DestinationInfo {
            destination: server.to_string(),
            retry_last_ts: 0,
            retry_interval: 0,
            failure_ts: None,
            last_successful_stream_ordering: None,
        })
        .collect();

    let next_token = if (offset + destinations.len() as i64) < total {
        Some((offset + destinations.len() as i64).to_string())
    } else {
        None
    };

    json_ok(DestinationsListResponse {
        destinations,
        total,
        next_token,
    })
}

/// GET /_synapse/admin/v1/federation/destinations/{destination}
///
/// Get details of a specific destination
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_destination(
    destination: PathParam<OwnedServerName>,
) -> JsonResult<DestinationInfo> {
    let destination = destination.into_inner();

    // Check if destination is known
    if !data::sending::is_destination_known(&destination).await? {
        return Err(MatrixError::not_found("Unknown destination").into());
    }

    json_ok(DestinationInfo {
        destination: destination.to_string(),
        retry_last_ts: 0,
        retry_interval: 0,
        failure_ts: None,
        last_successful_stream_ordering: None,
    })
}

/// GET /_synapse/admin/v1/federation/destinations/{destination}/rooms
///
/// Get rooms shared with a destination
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn destination_rooms(
    destination: PathParam<OwnedServerName>,
    from: QueryParam<i64, false>,
    limit: QueryParam<i64, false>,
) -> JsonResult<DestinationRoomsResponse> {
    let destination = destination.into_inner();
    let offset = from.into_inner().unwrap_or(0);
    let limit = limit.into_inner().unwrap_or(100);

    // Check if destination is known
    if !data::sending::is_destination_known(&destination).await? {
        return Err(MatrixError::not_found("Unknown destination").into());
    }

    let rooms = data::sending::get_destination_rooms(&destination).await?;
    let total = rooms.len() as i64;

    let rooms: Vec<DestinationRoom> = rooms
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .map(|room_id| DestinationRoom {
            room_id: room_id.to_string(),
            stream_ordering: 0,
        })
        .collect();

    let next_token = if (offset + rooms.len() as i64) < total {
        Some((offset + rooms.len() as i64).to_string())
    } else {
        None
    };

    json_ok(DestinationRoomsResponse {
        rooms,
        total,
        next_token,
    })
}

/// POST /_synapse/admin/v1/federation/destinations/{destination}/reset_connection
///
/// Reset connection to a destination
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn reset_connection(
    destination: PathParam<OwnedServerName>,
) -> JsonResult<serde_json::Value> {
    let destination = destination.into_inner();

    // Check if destination is known
    if !data::sending::is_destination_known(&destination).await? {
        return Err(MatrixError::not_found("Unknown destination").into());
    }

    // Reset retry timings
    data::sending::reset_destination_retry(&destination).await?;

    json_ok(serde_json::json!({}))
}
