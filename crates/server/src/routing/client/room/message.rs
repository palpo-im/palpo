use std::collections::{BTreeMap, HashSet};

use diesel::prelude::*;
use horme::RunQueryDsl;
use serde_json::value::to_raw_value;

use crate::core::client::message::{
    CreateMessageReqArgs, CreateMessageWithTxnReqArgs, MessagesReqArgs, MessagesResBody,
    SendMessageResBody,
};
use crate::core::events::room::history_visibility::HistoryVisibility;
use crate::core::events::room::member::{MembershipState, RoomMemberEventContent};
use crate::core::events::{StateEventType, TimelineEventType};
use crate::core::serde::to_canonical_value;
use crate::core::{Direction, Seqnum, UnixMillis};
use crate::data::schema::*;
use crate::event::BatchToken;
use crate::room::timeline::{self, topolo};
use crate::routing::prelude::*;
use crate::{PduBuilder, room};

fn parse_event_content(payload: &[u8]) -> AppResult<JsonValue> {
    let content: JsonValue =
        serde_json::from_slice(payload).map_err(|_| MatrixError::bad_json("invalid json body"))?;
    if !content.is_object() {
        return Err(MatrixError::bad_json("json body is not object").into());
    }
    to_canonical_value(&content).map_err(|e| {
        MatrixError::bad_json(format!("event content is not valid canonical JSON: {e}"))
    })?;
    Ok(content)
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

async fn joined_departure_snapshot(
    user_id: &UserId,
    mut event_id: OwnedEventId,
    mut departure_sn: Seqnum,
) -> AppResult<Option<Seqnum>> {
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(event_id.clone()) {
            return Err(crate::AppError::internal(
                "cycle in membership before-state",
            ));
        }
        let Some(frame) = crate::data::room::get_pdu_before_frame_id(&event_id).await? else {
            return Ok(None);
        };
        let previous = match room::state::get_state(
            frame,
            &StateEventType::RoomMember,
            user_id.as_str(),
        )
        .await
        {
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

/// Verify room-level `/messages` readability and return any former-member departure cap
/// so lazily-loaded `state` never leaks post-leave profile updates.
async fn messages_state_until_sn(user_id: &UserId, room_id: &RoomId) -> AppResult<Option<Seqnum>> {
    if !room::room_exists(room_id).await? {
        return Err(MatrixError::forbidden("you aren't a member of the room", None).into());
    }
    let membership_row = room_users::table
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
        .await;
    let membership = horme::OptionalExtension::optional(membership_row)?;
    match membership
        .as_ref()
        .map(|(m, eid, sn, forgotten)| (m.as_str(), eid, *sn, *forgotten))
    {
        Some(("join", ..)) => Ok(None),
        Some(("invite", ..)) => {
            let visibility = room::get_history_visibility(room_id).await?;
            if matches!(
                visibility,
                HistoryVisibility::WorldReadable | HistoryVisibility::Invited
            ) {
                Ok(None)
            } else {
                Err(MatrixError::forbidden("you aren't a member of the room", None).into())
            }
        }
        Some(("leave" | "ban", event_id, sn, forgotten)) => {
            let visibility = room::get_history_visibility(room_id).await?;
            if !forgotten
                && let Some(departure) =
                    joined_departure_snapshot(user_id, event_id.clone(), sn).await?
            {
                if visibility == HistoryVisibility::WorldReadable {
                    return Ok(None);
                }
                return Ok(Some(departure));
            }
            if visibility == HistoryVisibility::WorldReadable {
                Ok(None)
            } else {
                Err(MatrixError::forbidden("you aren't a member of the room", None).into())
            }
        }
        _ => {
            if room::get_history_visibility(room_id).await? == HistoryVisibility::WorldReadable {
                Ok(None)
            } else {
                Err(MatrixError::forbidden("you aren't a member of the room", None).into())
            }
        }
    }
}

/// #GET /_matrix/client/r0/rooms/{room_id}/messages
/// Allows paginating through room history.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn get_messages(
    _aa: AuthArgs,
    args: MessagesReqArgs,
    depot: &mut Depot,
) -> JsonResult<MessagesResBody> {
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();

    let departure_cap_sn = messages_state_until_sn(sender_id, &args.room_id).await?;
    let until_tk = args.to.as_ref().map(|to| to.parse()).transpose()?;

    let from_tk: BatchToken = args
        .from
        .as_ref()
        .map(|from| from.parse())
        .transpose()?
        .unwrap_or(match args.dir {
            Direction::Forward => BatchToken::LIVE_MIN,
            Direction::Backward => BatchToken::LIVE_MAX,
        });
    // if from_tk.event_depth.is_none() {
    //     from_tk = events::table
    //         .filter(events::sn.le(from_tk.event_sn()))
    //         .order_by(events::sn.desc())
    //         .select((events::sn, events::depth))
    //         .first::<(Seqnum, i64)>(&mut connect()?)
    //         .map(|(sn, depth)| BatchToken::new(sn, Some(depth)))?
    // }

    if let Some(device_id) = authed.device_id() {
        crate::room::lazy_loading::lazy_load_confirm_delivery(
            authed.user_id(),
            device_id,
            &args.room_id,
            from_tk.event_sn(),
        )?;
    }

    // Match Synapse's `MAX_LIMIT` for `/messages?limit=`.
    let limit = args.limit.min(1000);
    let next_token;
    let mut resp = MessagesResBody::default();
    let mut lazy_loaded = HashSet::new();
    let mut page_anchor: Option<(OwnedEventId, Seqnum)> = None;
    let mut observe_anchor = |pdu: &crate::SnPduEvent| {
        if page_anchor
            .as_ref()
            .is_none_or(|(_, best_sn)| pdu.event_sn > *best_sn)
        {
            page_anchor = Some((pdu.event_id.clone(), pdu.event_sn));
        }
    };
    if timeline::publication::uses_publication(from_tk)
        || until_tk.is_some_and(timeline::publication::uses_publication)
    {
        let mut page = timeline::publication::page(
            sender_id,
            &args.room_id,
            from_tk,
            until_tk,
            &args.filter,
            limit,
            args.dir,
        )
        .await?;
        if args.dir == Direction::Backward {
            let filled =
                timeline::backfill_if_required(&args.room_id, &from_tk, &page.events, limit)
                    .await?;
            if !filled.is_empty() {
                page = timeline::publication::page(
                    sender_id,
                    &args.room_id,
                    from_tk,
                    until_tk,
                    &args.filter,
                    limit,
                    args.dir,
                )
                .await?;
                let events = timeline::trim_pdus_until_backfill_gap(page.events.clone()).await?;
                page.replace_events(events, args.dir);
            }
        }
        for event in page.events.values() {
            observe_anchor(event);
            lazy_loaded.insert(event.sender.clone());
        }
        next_token = page.end;
        resp.start = from_tk.to_string();
        resp.end = next_token.map(|token| token.to_string());
        resp.chunk = page
            .events
            .values()
            .map(|pdu| pdu.to_room_event_for(sender_id, authed.device_id()))
            .collect();
    } else {
        match args.dir {
            Direction::Forward => {
                let events = topolo::load_pdus_forward(
                    Some(sender_id),
                    &args.room_id,
                    Some(from_tk),
                    until_tk,
                    Some(&args.filter),
                    limit,
                )
                .await?;

                for (_, event) in &events {
                    observe_anchor(event);
                    lazy_loaded.insert(event.sender.clone());
                }

                next_token = events.last().map(|(_, pdu)| pdu.historic_token());

                let events: Vec<_> = events
                    .into_iter()
                    .map(|(_, pdu)| pdu.to_room_event_for(sender_id, authed.device_id()))
                    .collect();

                resp.start = from_tk.to_string();
                resp.end = next_token.map(|tk| tk.to_string());
                resp.chunk = events;
            }
            Direction::Backward => {
                let mut events: indexmap::IndexMap<i64, crate::SnPduEvent> =
                    topolo::load_pdus_backward(
                        Some(sender_id),
                        &args.room_id,
                        Some(from_tk),
                        until_tk,
                        Some(&args.filter),
                        limit,
                    )
                    .await?;
                // Backfill if the local page is short on history. Backfilled events
                // may have higher depth than what we already loaded (e.g. on a fresh
                // join, locally we only have low-depth state events while the
                // backfilled timeline messages live above them), so re-run the page
                // load whenever we filled anything.
                let filled_events =
                    timeline::backfill_if_required(&args.room_id, &from_tk, &events, limit).await?;
                if !filled_events.is_empty() {
                    events = topolo::load_pdus_backward(
                        Some(sender_id),
                        &args.room_id,
                        Some(from_tk),
                        until_tk,
                        Some(&args.filter),
                        limit,
                    )
                    .await?;
                    events = timeline::trim_pdus_until_backfill_gap(events).await?;
                }

                for (_, event) in &events {
                    observe_anchor(event);
                    lazy_loaded.insert(event.sender.clone());
                }
                next_token = events.last().map(|(_, pdu)| pdu.prev_historic_token());
                resp.start = from_tk.to_string();
                resp.end = next_token.map(|tk| tk.to_string());
                resp.chunk = events
                    .values()
                    .map(|pdu| pdu.to_room_event_for(sender_id, authed.device_id()))
                    .collect();
            }
        }
    }
    resp.state = Vec::new();
    if !lazy_loaded.is_empty() {
        let token_cap_sn = if args.dir == Direction::Backward
            && matches!(
                from_tk,
                BatchToken::Live { .. } | BatchToken::Historic { .. }
            )
            && from_tk.event_sn() < Seqnum::MAX
        {
            Some(from_tk.event_sn())
        } else {
            None
        };
        let effective_cap_sn = match (departure_cap_sn, token_cap_sn) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let historical_frame_id = if let Some((anchor_id, anchor_sn)) = &page_anchor
            && effective_cap_sn.is_none_or(|cap| *anchor_sn <= cap)
            && let Ok(frame_id) = room::state::get_pdu_frame_id(anchor_id).await
        {
            Some(frame_id)
        } else {
            room::get_frame_id(&args.room_id, effective_cap_sn)
                .await
                .ok()
        };

        if let Some(frame_id) = historical_frame_id {
            for ll_id in &lazy_loaded {
                if let Ok(member_event) =
                    room::state::get_state(frame_id, &StateEventType::RoomMember, ll_id.as_str())
                        .await
                    && departure_cap_sn.is_none_or(|cap| member_event.event_sn <= cap)
                {
                    resp.state
                        .push(member_event.to_state_event_for(sender_id, authed.device_id()));
                }
            }
        }
    }

    // TODO: enable again when we are sure clients can handle it
    // if let Some(next_token) = next_token {
    // crate::room::lazy_loading.lazy_load_mark_sent(
    // authed.user_id(),
    // authed.require_device_id()?,
    // &body.room_id,
    // lazy_loaded,
    // next_token,
    // );
    // }

    json_ok(resp)
}

/// #PUT /_matrix/client/r0/rooms/{room_id}/send/{event_type}/{txn_id}
/// Send a message event into the room.
///
/// - Is a NOOP if the txn id was already used before and returns the same event id again
/// - The only requirement for the content is that it has to be valid json
/// - Tries to send the event into the room, auth rules will determine if it is allowed
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn send_message(
    _aa: AuthArgs,
    args: CreateMessageWithTxnReqArgs,
    req: &mut Request,
    depot: &mut Depot,
) -> JsonResult<SendMessageResBody> {
    let authed = depot.authed_info()?;

    let conf = config::get();
    // Forbid m.room.encrypted if encryption is disabled
    if TimelineEventType::RoomEncrypted == args.event_type.to_string().into()
        && !conf.allow_encryption
    {
        return Err(MatrixError::forbidden("Encryption has been disabled", None).into());
    }

    let payload = req.payload().await?;
    let content = parse_event_content(payload)?;

    let state_lock = room::lock_state(&args.room_id).await;
    // Check if this is a new transaction id
    let endpoint = format!("room/send/{}", args.event_type);
    if let Some(event_id) = crate::data::room::transaction_id::get_scoped_event_id(
        &args.txn_id,
        authed.user_id(),
        authed.device_id(),
        Some(&args.room_id),
        &endpoint,
    )
    .await?
    {
        return json_ok(SendMessageResBody::new(event_id));
    }

    let mut unsigned = BTreeMap::new();
    unsigned.insert(
        "transaction_id".to_owned(),
        to_raw_value(&args.txn_id).expect("TxnId is valid json"),
    );

    let event_id = timeline::build_and_append_pdu(
        PduBuilder {
            event_type: args.event_type.to_string().into(),
            content: to_raw_value(&content)?,
            unsigned,
            transaction_device: authed.device_id().map(ToOwned::to_owned),
            transaction_endpoint: Some(endpoint.clone()),
            timestamp: appservice_timestamp(authed.appservice().is_some(), args.timestamp),
            sticky_duration_ms: args.sticky_duration_ms,
            ..Default::default()
        },
        authed.user_id(),
        &args.room_id,
        &crate::room::get_version(&args.room_id).await?,
        &state_lock,
    )
    .await?
    .pdu
    .event_id;

    crate::data::room::transaction_id::add_scoped_txn_id(
        &args.txn_id,
        authed.user_id(),
        authed.device_id(),
        Some(&args.room_id),
        Some(&event_id),
        &endpoint,
    )
    .await?;

    json_ok(SendMessageResBody::new((*event_id).to_owned()))
}

/// #POST /_matrix/client/r0/rooms/{room_id}/send/{event_type}
/// Send a message event into the room.
///
/// - Is a NOOP if the txn id was already used before and returns the same event id again
/// - The only requirement for the content is that it has to be valid json
/// - Tries to send the event into the room, auth rules will determine if it is allowed
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn post_message(
    _aa: AuthArgs,
    args: CreateMessageReqArgs,
    req: &mut Request,
    depot: &mut Depot,
) -> JsonResult<SendMessageResBody> {
    let authed = depot.authed_info()?;

    let conf = config::get();
    // Forbid m.room.encrypted if encryption is disabled
    if TimelineEventType::RoomEncrypted == args.event_type.to_string().into()
        && !conf.allow_encryption
    {
        return Err(MatrixError::forbidden("Encryption has been disabled", None).into());
    }

    let payload = req.payload().await?;
    let content = parse_event_content(payload)?;

    let state_lock = room::lock_state(&args.room_id).await;
    let event_id = timeline::build_and_append_pdu(
        PduBuilder {
            event_type: args.event_type.to_string().into(),
            content: to_raw_value(&content)?,
            unsigned: BTreeMap::new(),
            timestamp: appservice_timestamp(authed.appservice().is_some(), args.timestamp),
            sticky_duration_ms: args.sticky_duration_ms,
            ..Default::default()
        },
        authed.user_id(),
        &args.room_id,
        &crate::room::get_version(&args.room_id).await?,
        &state_lock,
    )
    .await?
    .pdu
    .event_id;

    json_ok(SendMessageResBody::new((*event_id).to_owned()))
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
