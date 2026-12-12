//! Admin Event Reports API
//!
//! - GET /_synapse/admin/v1/event_reports
//! - GET /_synapse/admin/v1/event_reports/{report_id}
//! - PUT /_synapse/admin/v1/event_reports/{report_id}
//! - DELETE /_synapse/admin/v1/event_reports/{report_id}

use salvo::extract::*;
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

use crate::core::identifiers::*;
use crate::{EmptyResult, JsonResult, MatrixError, data, empty_ok, json_ok};

pub fn router() -> Router {
    Router::new()
        .push(Router::with_path("v1/event_reports").get(list_event_reports))
        .push(
            Router::with_path("v1/event_reports/{report_id}")
                .get(get_event_report)
                .put(update_event_report_status)
                .delete(delete_event_report),
        )
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct EventReport {
    pub id: i64,
    pub received_ts: i64,
    pub status: String,
    pub room_id: String,
    pub event_id: String,
    pub user_id: String,
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<i64>,
}

impl From<data::room::EventReportInfo> for EventReport {
    fn from(info: data::room::EventReportInfo) -> Self {
        Self {
            id: info.id,
            received_ts: info.received_ts,
            status: info.status,
            room_id: info.room_id.to_string(),
            event_id: info.event_id.to_string(),
            user_id: info.user_id.to_string(),
            reason: info.reason,
            score: info.score,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct EventReportsResponse {
    pub event_reports: Vec<EventReport>,
    pub total: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_token: Option<i64>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct EventReportDetailResponse {
    pub id: i64,
    pub received_ts: i64,
    pub status: String,
    pub room_id: String,
    pub event_id: String,
    pub user_id: String,
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_json: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
}

impl From<data::room::DbEventReport> for EventReportDetailResponse {
    fn from(db: data::room::DbEventReport) -> Self {
        Self {
            id: db.id,
            received_ts: db.received_ts,
            status: db.status,
            room_id: db.room_id.to_string(),
            event_id: db.event_id.to_string(),
            user_id: db.user_id.to_string(),
            reason: db.reason,
            score: db.score,
            event_json: None,
            sender: None,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Debug, Deserialize)]
pub struct ListEventReportsQuery {
    #[serde(default)]
    pub from: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub room_id: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct UpdateEventReportReqBody {
    pub status: String,
}

fn normalize_event_report_status(status: &str) -> Option<&'static str> {
    match status.trim() {
        "new" | "New" => Some("new"),
        "in_review" | "In Review" | "in review" => Some("in_review"),
        "resolved" | "Resolved" => Some("resolved"),
        _ => None,
    }
}

/// GET /_synapse/admin/v1/event_reports
///
/// List all reported events with pagination and filtering
#[cfg_attr(feature = "openapi", endpoint(operation_id = "list_event_reports"))]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn list_event_reports(query: ListEventReportsQuery) -> JsonResult<EventReportsResponse> {
    let from = query.from.unwrap_or(0);
    if from < 0 {
        return Err(MatrixError::invalid_param("from must be a non-negative integer").into());
    }
    let limit = query.limit.unwrap_or(100);
    if limit <= 0 || limit > 1000 {
        return Err(MatrixError::invalid_param("limit must be between 1 and 1000").into());
    }

    let user_id = if let Some(ref uid) = query.user_id {
        Some(
            UserId::parse(uid)
                .map_err(|_| MatrixError::invalid_param("Invalid user_id"))?
                .to_owned(),
        )
    } else {
        None
    };

    let room_id = if let Some(ref rid) = query.room_id {
        Some(
            RoomId::parse(rid)
                .map_err(|_| MatrixError::invalid_param("Invalid room_id"))?
                .to_owned(),
        )
    } else {
        None
    };

    let filter = data::room::EventReportFilter {
        from: Some(from),
        limit: Some(limit),
        direction: query.dir,
        user_id,
        room_id,
    };

    let (reports, total) = data::room::list_event_reports(&filter).await?;

    let event_reports: Vec<EventReport> = reports.into_iter().map(Into::into).collect();
    let next_token = if (from + limit) < total {
        Some(from + event_reports.len() as i64)
    } else {
        None
    };

    json_ok(EventReportsResponse {
        event_reports,
        total,
        next_token,
    })
}

/// GET /_synapse/admin/v1/event_reports/{report_id}
///
/// Get details of a specific event report including the event JSON
#[cfg_attr(feature = "openapi", endpoint(operation_id = "get_event_report"))]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_event_report(report_id: PathParam<i64>) -> JsonResult<EventReportDetailResponse> {
    let report_id = report_id.into_inner();

    let report = data::room::get_event_report(report_id)
        .await?
        .ok_or_else(|| MatrixError::not_found(format!("Event report {} not found", report_id)))?;

    json_ok(report_details(report).await?)
}

/// Report content is the reporter's reason/score, never the reported event.
async fn report_details(
    report: data::room::DbEventReport,
) -> crate::AppResult<EventReportDetailResponse> {
    let event = match crate::room::timeline::get_pdu(&report.event_id).await {
        Ok(event) => Some(event.pdu),
        Err(error) if error.is_not_found() => None,
        Err(error) => return Err(error),
    };
    let mut response = EventReportDetailResponse::from(report);
    if let Some(event) = event {
        if event.room_id.as_str() != response.room_id {
            return Err(crate::AppError::internal("Reported event room mismatch"));
        }
        response.sender = Some(event.sender.to_string());
        response.event_json = Some(serde_json::to_value(
            event.to_room_event_without_transaction_id(),
        )?);
    }
    Ok(response)
}

/// PUT /_synapse/admin/v1/event_reports/{report_id}
///
/// Update the moderation status of an event report
#[cfg_attr(
    feature = "openapi",
    endpoint(operation_id = "update_event_report_status")
)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn update_event_report_status(
    report_id: PathParam<i64>,
    body: JsonBody<UpdateEventReportReqBody>,
) -> JsonResult<EventReportDetailResponse> {
    let report_id = report_id.into_inner();
    let body = body.into_inner();
    let status = normalize_event_report_status(&body.status).ok_or_else(|| {
        MatrixError::invalid_param("status must be one of: new, in_review, resolved")
    })?;

    let report = data::room::update_event_report_status(report_id, status)
        .await?
        .ok_or_else(|| MatrixError::not_found(format!("Event report {} not found", report_id)))?;

    json_ok(report_details(report).await?)
}

/// DELETE /_synapse/admin/v1/event_reports/{report_id}
///
/// Delete an event report
#[cfg_attr(feature = "openapi", endpoint(operation_id = "delete_event_report"))]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn delete_event_report(report_id: PathParam<i64>) -> EmptyResult {
    let report_id = report_id.into_inner();

    let deleted = data::room::delete_event_report(report_id).await?;
    if !deleted {
        return Err(MatrixError::not_found(format!("Event report {} not found", report_id)).into());
    }

    empty_ok()
}
