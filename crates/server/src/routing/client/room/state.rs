use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use salvo::extract::*;
use salvo::prelude::*;
use serde_json::json;

use crate::core::client::room::ReportContentReqBody;
use crate::core::client::state::{
    SendStateEventReqArgs, SendStateEventReqBody, SendStateEventResBody, StateEventFormat,
    StateEventsForEmptyKeyReqArgs, StateEventsForKeyReqArgs, StateEventsForKeyResBody,
    StateEventsResBody,
};
use crate::core::client::typing::{CreateTypingEventReqBody, Typing};
use crate::core::events::StateEventType;
use crate::core::events::room::history_visibility::HistoryVisibility;
use crate::core::events::room::member::{MembershipState, RoomMemberEventContent};
use crate::core::events::room::message::RoomMessageEventContent;
use crate::core::identifiers::*;
use crate::core::room::{RoomEventReqArgs, RoomTypingReqArgs};
use crate::core::{Seqnum, UnixMillis};
use crate::data::schema::room_users;
use crate::room::{state, timeline};
use crate::utils::HtmlEscape;
use crate::{AuthArgs, DepotExt, EmptyResult, JsonResult, MatrixError, empty_ok, json_ok, room};

/// Choose the same state snapshot for all state GET variants. Membership is
/// read once with errors preserved: a failed lookup must not become permission
/// to read current state. A departure remains a cap even in a world-readable
/// room, until the user actually rejoins.
pub(super) async fn visible_state_until_sn(
    user_id: &UserId,
    room_id: &RoomId,
) -> crate::AppResult<Option<Seqnum>> {
    let membership = room_users::table
        .filter(room_users::room_id.eq(room_id))
        .filter(room_users::user_id.eq(user_id))
        .order_by(room_users::id.desc())
        .select((
            room_users::membership,
            room_users::event_id,
            room_users::event_sn,
            room_users::forgotten,
        ))
        .first::<(String, OwnedEventId, Seqnum, bool)>(&mut crate::data::db())
        .await
        .optional()?;
    match membership
        .as_ref()
        .map(|(membership, event_id, sn, forgotten)| {
            (membership.as_str(), event_id, *sn, *forgotten)
        }) {
        Some(("join", ..)) => Ok(None),
        Some(("leave" | "ban", event_id, sn, forgotten)) => {
            if !forgotten
                && let Some(departure) =
                    joined_departure_snapshot(user_id, event_id.clone(), sn).await?
            {
                return Ok(Some(departure));
            }
            if room::get_history_visibility(room_id).await? == HistoryVisibility::WorldReadable {
                return Ok(None);
            }
            Err(MatrixError::forbidden("you don't have permission to view this room", None).into())
        }
        other => {
            let visibility = room::get_history_visibility(room_id).await?;
            if visibility == HistoryVisibility::WorldReadable
                || (visibility == HistoryVisibility::Invited
                    && matches!(other, Some(("invite", _, _))))
            {
                Ok(None)
            } else {
                Err(
                    MatrixError::forbidden("you don't have permission to view this room", None)
                        .into(),
                )
            }
        }
    }
}

/// Only immutable before-state can prove a joined period. A preemptive ban,
/// unban or declined invite is not proof, and a later ban must not move the
/// snapshot past the departure that actually ended membership.
async fn joined_departure_snapshot(
    user_id: &UserId,
    mut event_id: OwnedEventId,
    mut departure_sn: Seqnum,
) -> crate::AppResult<Option<Seqnum>> {
    let mut visited = std::collections::HashSet::new();
    loop {
        if !visited.insert(event_id.clone()) {
            return Err(crate::AppError::internal(
                "cycle in membership before-state",
            ));
        }
        let Some(frame) = crate::data::room::get_pdu_before_frame_id(&event_id).await? else {
            return Ok(None);
        };
        let previous =
            match state::get_state(frame, &StateEventType::RoomMember, user_id.as_str()).await {
                Ok(previous) => previous,
                Err(error) if error.is_not_found() => return Ok(None),
                Err(error) => return Err(error),
            };
        if previous.get_content::<RoomMemberEventContent>()?.membership == MembershipState::Join {
            return Ok(Some(departure_sn));
        }
        departure_sn = previous.event_sn;
        event_id = previous.event_id.clone();
    }
}

/// #GET /_matrix/client/r0/rooms/{room_id}/state
/// Get all state events for a room.
///
/// Former members see their departure snapshot; other non-members need visibility.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn get_state(
    _aa: AuthArgs,
    room_id: PathParam<OwnedRoomId>,
    depot: &mut Depot,
) -> JsonResult<StateEventsResBody> {
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();
    let room_id = room_id.into_inner();

    let until_sn = visible_state_until_sn(sender_id, &room_id).await?;
    let frame_id = room::get_frame_id(&room_id, until_sn).await?;

    let room_state = state::get_full_state(frame_id)
        .await?
        .values()
        .map(|pdu| pdu.to_state_event_for(sender_id, authed.device_id()))
        .collect();
    json_ok(StateEventsResBody::new(room_state))
}

/// #POST /_matrix/client/r0/rooms/{room_id}/report/{event_id}
/// Reports an inappropriate event to homeserver admins
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn report(
    _aa: AuthArgs,
    args: RoomEventReqArgs,
    body: JsonBody<ReportContentReqBody>,
    depot: &mut Depot,
) -> EmptyResult {
    let authed = depot.authed_info()?;
    let body = body.into_inner();

    let pdu = match timeline::get_pdu(&args.event_id).await {
        Ok(pdu) => pdu,
        Err(e) if e.is_not_found() => {
            return Err(MatrixError::not_found("Event not found.").into());
        }
        Err(e) => return Err(e),
    };
    if pdu.room_id != args.room_id
        || !state::user_can_see_event(authed.user_id(), &args.event_id).await?
    {
        return Err(MatrixError::not_found("Event not found.").into());
    }

    if let Some(true) = body.score.map(|s| !(-100..=0).contains(&s)) {
        return Err(MatrixError::invalid_param("Invalid score, must be within 0 to -100").into());
    };

    if let Some(true) = body.reason.clone().map(|s| s.chars().count() > 250) {
        return Err(MatrixError::invalid_param(
            "Reason too long, should be 250 characters or fewer",
        )
        .into());
    };

    let report_reason = body.reason.clone();
    let report_score = body.score;
    crate::data::room::create_event_report(crate::data::room::NewDbEventReport::new(
        pdu.room_id.clone(),
        pdu.event_id.clone(),
        authed.user_id().to_owned(),
        report_reason.clone(),
        Some(json!({
            "reason": report_reason,
            "score": report_score,
        })),
        report_score,
    ))
    .await?;

    let _ = crate::admin::send_message(RoomMessageEventContent::text_html(
        format!(
            "Report received from: {}\n\n\
                Event ID: {:?}\n\
                Room ID: {:?}\n\
                Sent By: {:?}\n\n\
                Report Score: {:?}\n\
                Report Reason: {:?}",
            authed.user_id(),
            pdu.event_id,
            pdu.room_id,
            pdu.sender,
            body.score,
            body.reason
        ),
        format!(
            "<details><summary>Report received from: <a href=\"https://matrix.to/#/{0:?}\">{0:?}\
                </a></summary><ul><li>Event Info<ul><li>Event ID: <code>{1:?}</code>\
                <a href=\"https://matrix.to/#/{2:?}/{1:?}\">🔗</a></li><li>Room ID: <code>{2:?}</code>\
                </li><li>Sent By: <a href=\"https://matrix.to/#/{3:?}\">{3:?}</a></li></ul></li><li>\
                Report Info<ul><li>Report Score: {4:?}</li><li>Report Reason: {5}</li></ul></li>\
                </ul></details>",
            authed.user_id(),
            pdu.event_id,
            pdu.room_id,
            pdu.sender,
            body.score,
            HtmlEscape(body.reason.as_deref().unwrap_or(""))
        ),
    )).await;
    empty_ok()
}

/// #GET /_matrix/client/r0/rooms/{room_id}/state/{event_type}/{state_key}
/// Get single state event of a room.
///
/// Former members see their departure snapshot; other non-members need visibility.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn state_for_key(
    _aa: AuthArgs,
    args: StateEventsForKeyReqArgs,
    depot: &mut Depot,
) -> JsonResult<StateEventsForKeyResBody> {
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();

    let until_sn = visible_state_until_sn(sender_id, &args.room_id).await?;

    let event = room::get_state(&args.room_id, &args.event_type, &args.state_key, until_sn).await?;
    let event_format = args
        .format
        .as_ref()
        .is_some_and(|f| *f == StateEventFormat::Event);
    json_ok(StateEventsForKeyResBody {
        content: Some(event.get_content()?),
        event: if event_format {
            Some(event.to_state_event_value_for(sender_id, authed.device_id()))
        } else {
            None
        },
    })
}

/// #GET /_matrix/client/r0/rooms/{room_id}/state/{event_type}
/// Get single state event of a room.
///
/// Former members see their departure snapshot; other non-members need visibility.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn state_for_empty_key(
    _aa: AuthArgs,
    args: StateEventsForEmptyKeyReqArgs,
    depot: &mut Depot,
) -> JsonResult<StateEventsForKeyResBody> {
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();
    let until_sn = visible_state_until_sn(sender_id, &args.room_id).await?;

    let event = room::get_state(&args.room_id, &args.event_type, "", until_sn).await?;
    let event_format = args
        .format
        .as_ref()
        .is_some_and(|f| f.to_lowercase().eq("event"));
    json_ok(StateEventsForKeyResBody {
        content: Some(event.get_content()?),
        event: if event_format {
            Some(event.to_state_event_value_for(sender_id, authed.device_id()))
        } else {
            None
        },
    })
}

/// #PUT /_matrix/client/r0/rooms/{room_id}/state/{event_type}/{state_key}
/// Sends a state event into the room.
///
/// - The only requirement for the content is that it has to be valid json
/// - Tries to send the event into the room, auth rules will determine if it is allowed
/// - If event is new canonical_alias: Rejects if alias is incorrect
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn send_state_for_key(
    _aa: AuthArgs,
    args: SendStateEventReqArgs,
    body: JsonBody<SendStateEventReqBody>,
    depot: &mut Depot,
) -> JsonResult<SendStateEventResBody> {
    let authed = depot.authed_info()?;
    let body = body.into_inner();
    let state_key = args.state_key.clone().unwrap_or_default();

    let event_id = crate::state::send_state_event_for_key(
        authed.user_id(),
        &args.room_id,
        &crate::room::get_version(&args.room_id).await?,
        &args.event_type,
        body.0,
        state_key,
        args.sticky_duration_ms,
        appservice_timestamp(authed.appservice().is_some(), args.timestamp),
    )
    .await?;

    json_ok(SendStateEventResBody::new((*event_id).to_owned()))
}

/// #PUT /_matrix/client/r0/rooms/{room_id}/state/{event_type}
/// Sends a state event into the room.
///
/// - The only requirement for the content is that it has to be valid json
/// - Tries to send the event into the room, auth rules will determine if it is allowed
/// - If event is new canonical_alias: Rejects if alias is incorrect
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn send_state_for_empty_key(
    _aa: AuthArgs,
    args: SendStateEventReqArgs,
    body: JsonBody<SendStateEventReqBody>,
    depot: &mut Depot,
) -> JsonResult<SendStateEventResBody> {
    let authed = depot.authed_info()?;
    let body = body.into_inner();
    let event_id = crate::state::send_state_event_for_key(
        authed.user_id(),
        &args.room_id,
        &crate::room::get_version(&args.room_id).await?,
        &args.event_type,
        body.0,
        "".into(),
        args.sticky_duration_ms,
        appservice_timestamp(authed.appservice().is_some(), args.timestamp),
    )
    .await?;

    json_ok(SendStateEventResBody::new((*event_id).to_owned()))
}

fn appservice_timestamp(
    is_appservice: bool,
    requested_timestamp: Option<UnixMillis>,
) -> Option<UnixMillis> {
    if is_appservice {
        requested_timestamp
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::appservice_timestamp;
    use crate::core::UnixMillis;

    #[test]
    fn timestamp_massaging_is_limited_to_appservices() {
        let timestamp = UnixMillis(123_456);

        assert_eq!(appservice_timestamp(true, Some(timestamp)), Some(timestamp));
        assert_eq!(appservice_timestamp(false, Some(timestamp)), None);
    }
}

/// #PUT /_matrix/client/r0/rooms/{room_id}/typing/{user_id}
/// Sets the typing state of the sender user.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn send_typing(
    _aa: AuthArgs,
    args: RoomTypingReqArgs,
    body: JsonBody<CreateTypingEventReqBody>,
    depot: &mut Depot,
) -> EmptyResult {
    let authed = depot.authed_info()?;
    if authed.user_id() != args.user_id {
        return Err(MatrixError::forbidden(
            "You cannot update typing state for another user.",
            None,
        )
        .into());
    }

    if !room::user::is_joined(&args.user_id, &args.room_id).await? {
        return Err(MatrixError::forbidden("You are not in this room.", None).into());
    }

    if let Typing::Yes(info) = body.state {
        let duration_ms = u64::try_from(info.timeout.as_millis()).unwrap_or(u64::MAX);
        let timeout_at = UnixMillis::now()
            .get()
            .saturating_add(duration_ms)
            .min(i64::MAX as u64);
        room::typing::add_typing(&args.user_id, &args.room_id, timeout_at, true).await?;
    } else {
        room::typing::remove_typing(&args.user_id, &args.room_id, true).await?;
    }
    empty_ok()
}
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn timestamp(_aa: AuthArgs, depot: &mut Depot) -> EmptyResult {
    // TODO:??
    let _authed = depot.authed_info()?;
    empty_ok()
}

#[cfg(test)]
#[path = "state_snapshot_tests.rs"]
mod state_snapshot_tests;
