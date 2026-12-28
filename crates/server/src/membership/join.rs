use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use diesel::prelude::*;
use horme::RunQueryDsl;
use indexmap::IndexMap;
use palpo_core::serde::JsonValue;
use palpo_core::state::Event;
use palpo_data::user::DbUser;
use salvo::http::StatusError;
use tokio::sync::RwLock;

use crate::appservice::RegistrationInfo;
use crate::core::UnixMillis;
use crate::core::client::membership::{JoinRoomResBody, ThirdPartySigned};
use crate::core::device::DeviceListUpdateContent;
use crate::core::events::room::member::{MembershipState, RoomMemberEventContent};
use crate::core::events::{StateEventType, TimelineEventType};
use crate::core::federation::membership::{
    MakeJoinReqArgs, MakeJoinResBody, SendJoinArgs, SendJoinReqBody, SendJoinResBodyV2,
};
use crate::core::federation::transaction::Edu;
use crate::core::identifiers::*;
use crate::core::room::JoinRule;
use crate::core::serde::{
    CanonicalJsonObject, CanonicalJsonValue, to_canonical_value, to_raw_json_value,
};
use crate::data::diesel_exists;
use crate::data::room::NewDbEvent;
use crate::data::schema::*;
use crate::event::handler::process_join_response_pdu;
use crate::event::{PduBuilder, PduEvent, ensure_event_sn, gen_event_id_canonical_json};
use crate::federation::maybe_strip_event_id;
use crate::room::state::{CompressedEvent, DeltaInfo};
use crate::room::{state, timeline};
use crate::sending::send_edu_server;
use crate::{
    AppError, AppResult, GetUrlOrigin, IsRemoteOrLocal, MatrixError, SnPduEvent, config, data,
    room, sending,
};

const MAX_MAKE_JOIN_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_SEND_JOIN_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

const MAKE_JOIN_INVITE_RACE_RETRY_LIMIT: usize = 3;
const MAKE_JOIN_INVITE_RACE_RETRY_MESSAGE: &str = "cannot join a room that is not `public`";

// Membership notifications can precede the first full room snapshot. Never
// treat an unreadable frame or a partial room with other state as a placeholder.
pub(crate) async fn competing_join_state(
    room_id: &RoomId,
    create_field: i64,
) -> AppResult<Option<IndexMap<i64, OwnedEventId>>> {
    let Some(frame) = data::room::get_room_frame_id(room_id, None).await? else {
        return Ok(None);
    };
    let current = state::get_full_state_ids(frame).await?;
    if current.contains_key(&create_field) {
        return Ok(Some(current));
    }
    let ids: Vec<_> = current.values().cloned().collect();
    let members = timeline::get_pdus(&ids).await?;
    if ids.is_empty() || members.len() != ids.len() {
        return Err(AppError::internal("incomplete pre-join state"));
    }
    for member in members {
        if member.room_id != room_id
            || member.event_ty != TimelineEventType::RoomMember
            || member.rejected()
            || member.state_key.is_none()
            // A resident also sends withdrawals and bans to the target server.
            || !matches!(
                member.get_content::<RoomMemberEventContent>()?.membership,
                MembershipState::Invite | MembershipState::Knock | MembershipState::Leave | MembershipState::Ban
            )
        {
            return Err(AppError::internal("room state lacks its create event"));
        }
    }
    Ok(None)
}

fn is_room_create_event(event_value: &CanonicalJsonObject) -> bool {
    event_value.get("type").and_then(|ty| ty.as_str()) == Some("m.room.create")
        && event_value.get("state_key").and_then(|key| key.as_str()) == Some("")
}

fn can_discard_unverifiable_join_event(
    event_id: &EventId,
    is_create: bool,
    join_auth_events: &[OwnedEventId],
    error: &AppError,
) -> bool {
    !is_create
        && !join_auth_events.iter().any(|id| id == event_id)
        && matches!(
            error,
            AppError::Matrix(err) if err.kind == crate::core::error::ErrorKind::InvalidParam
        )
}

pub async fn join_room(
    sender: &DbUser,
    device_id: Option<&DeviceId>,
    room_id: &RoomId,
    reason: Option<String>,
    servers: &[OwnedServerName],
    _third_party_signed: Option<&ThirdPartySigned>,
    appservice: Option<&RegistrationInfo>,
    extra_data: BTreeMap<String, JsonValue>,
) -> AppResult<JoinRoomResBody> {
    if sender.is_guest && appservice.is_none() && !room::guest_can_join(room_id).await {
        return Err(
            MatrixError::forbidden("guests are not allowed to join this room", None).into(),
        );
    }
    let sender_id = &sender.id;
    if room::user::is_joined(sender_id, room_id).await? {
        return Ok(JoinRoomResBody {
            room_id: room_id.into(),
        });
    }

    let membership = room::get_member(room_id, sender_id, None).await;
    if let Ok(membership) = &membership
        && membership.membership == MembershipState::Ban
    {
        tracing::warn!(
            "{} is banned from {room_id} but attempted to join",
            sender_id
        );
        return Err(MatrixError::forbidden("you are banned from the room", None).into());
    }

    // Ask a remote server if we are not participating in this room
    let (should_remote, servers) =
        room::should_join_on_remote_servers(sender_id, room_id, servers).await?;

    if !should_remote {
        info!("we can join locally");
        let join_rule = room::get_join_rule(room_id).await?;

        // A local invite-only room has no remote join fallback. Reject an
        // uninvited request before building, signing and attempting to append
        // a membership event. Successful joins still go through event auth.
        if room_id.is_local()
            && matches!(join_rule, JoinRule::Invite | JoinRule::Knock)
            && match &membership {
                Ok(member) => matches!(
                    member.membership,
                    MembershipState::Leave | MembershipState::Knock
                ),
                Err(error) => error.is_not_found(),
            }
        {
            return Err(MatrixError::forbidden(MAKE_JOIN_INVITE_RACE_RETRY_MESSAGE, None).into());
        }

        let event = RoomMemberEventContent {
            membership: MembershipState::Join,
            display_name: data::user::display_name(sender_id).await.ok().flatten(),
            avatar_url: data::user::avatar_url(sender_id).await.ok().flatten(),
            is_direct: None,
            third_party_invite: None,
            blurhash: data::user::blurhash(sender_id).await.ok().flatten(),
            reason: reason.clone(),
            join_authorized_via_users_server: get_first_user_can_issue_invite(
                room_id,
                sender_id,
                &join_rule.restriction_rooms(),
            )
            .await
            .ok(),
            #[cfg(feature = "unstable-msc4293")]
            redact_events: false,
            extra_data: extra_data.clone(),
        };
        match timeline::build_and_append_pdu(
            PduBuilder {
                event_type: TimelineEventType::RoomMember,
                content: to_raw_json_value(&event).expect("event is valid, we just created it"),
                state_key: Some(sender_id.to_string()),
                ..Default::default()
            },
            sender_id,
            room_id,
            &crate::room::get_version(room_id).await?,
            &room::lock_state(room_id).await,
        )
        .await
        {
            Ok(pdu) => {
                if let Some(device_id) = device_id {
                    crate::user::mark_device_key_update_with_joined_rooms(
                        sender_id,
                        device_id,
                        &[room_id.to_owned()],
                    )
                    .await?;
                }

                if let Err(e) = sending::send_pdu_room(room_id, &pdu.event_id, &[], &[]).await {
                    error!("failed to notify banned user server: {e}");
                }
                return Ok(JoinRoomResBody::new(room_id.to_owned()));
            }
            Err(e) => {
                if !matches!(
                    e,
                    AppError::State(crate::core::state::StateError::Forbidden(_))
                ) {
                    tracing::error!("failed to append join event locally: {e}");
                }
                if servers.is_empty() || servers.iter().all(|s| s.is_local()) {
                    return Err(e);
                }
            }
        }
    }

    info!("joining {room_id} over federation");
    let (make_join_response, remote_server) =
        make_join_request(sender_id, room_id, &servers).await?;

    info!("make join finished");
    let room_version = match make_join_response.room_version {
        Some(room_version) if config::supported_room_versions().contains(&room_version) => {
            room_version
        }
        _ => return Err(AppError::public("room version is not supported")),
    };

    let mut join_event_stub: CanonicalJsonObject =
        serde_json::from_str(make_join_response.event.get())
            .map_err(|_| AppError::public("invalid make_join event json received from server"))?;

    let join_authorized_via_users_server = join_event_stub
        .get("content")
        .map(|s| {
            s.as_object()?
                .get("join_authorised_via_users_server")?
                .as_str()
        })
        .and_then(|s| OwnedUserId::try_from(s.unwrap_or_default()).ok());

    // TODO: Is origin needed?
    join_event_stub.insert(
        "origin".to_owned(),
        CanonicalJsonValue::String(config::get().server_name.as_str().to_owned()),
    );
    if !join_event_stub.contains_key("origin_server_ts") {
        join_event_stub.insert(
            "origin_server_ts".to_owned(),
            CanonicalJsonValue::Integer(UnixMillis::now().get() as i64),
        );
    }
    join_event_stub.insert(
        "content".to_owned(),
        // `extra_data` is client-controlled JSON; floats are invalid in
        // canonical JSON, so map the error instead of panicking.
        to_canonical_value(RoomMemberEventContent {
            membership: MembershipState::Join,
            display_name: data::user::display_name(sender_id).await?,
            avatar_url: data::user::avatar_url(sender_id).await?,
            is_direct: None,
            third_party_invite: None,
            blurhash: data::user::blurhash(sender_id).await?,
            reason,
            join_authorized_via_users_server,
            #[cfg(feature = "unstable-msc4293")]
            redact_events: false,
            extra_data: extra_data.clone(),
        })
        .map_err(|e| {
            tracing::warn!(error = ?e, "join content is not valid canonical JSON");
            MatrixError::bad_json(format!("join content is not valid canonical JSON: {e}"))
        })?,
    );

    // We keep the "event_id" in the pdu only in v1 or v2 rooms
    maybe_strip_event_id(&mut join_event_stub, &room_version);

    // In order to create a compatible ref hash (EventID) the `hashes` field needs to be present
    crate::server_key::hash_and_sign_event(&mut join_event_stub, &room_version)?;

    // Generate event id
    let event_id = crate::event::gen_event_id(&join_event_stub, &room_version)?;

    // Add event_id back
    join_event_stub.insert(
        "event_id".to_owned(),
        CanonicalJsonValue::String(event_id.as_str().to_owned()),
    );

    // It has enough fields to be called a proper event now
    let mut join_event = join_event_stub;

    // Strip event_id for V3+ rooms before converting to federation wire format.
    // We must do this here because convert_to_outgoing_federation_event cannot look
    // up the room version — this room isn't in our DB yet during a federation join.
    let mut outgoing = join_event.clone();
    maybe_strip_event_id(&mut outgoing, &room_version);
    let body =
        SendJoinReqBody(crate::sending::convert_to_outgoing_federation_event(outgoing).await);
    info!("asking {remote_server} for send_join");
    let send_join_request = crate::core::federation::membership::send_join_request(
        &remote_server.origin().await,
        SendJoinArgs {
            room_id: room_id.to_owned(),
            event_id: event_id.to_owned(),
            omit_members: false,
        },
        body,
    )?
    .into_inner();

    let send_join_body = {
        let response =
            crate::sending::send_federation_request(&remote_server, send_join_request, None)
                .await?;
        let bytes =
            crate::utils::read_response_limited(response, MAX_SEND_JOIN_RESPONSE_BYTES).await?;
        serde_json::from_slice::<SendJoinResBodyV2>(&bytes)?
    };

    info!("send_join finished");

    if let Some(signed_raw) = &send_join_body.0.event {
        info!(
            "there is a signed event. this room is probably using restricted joins. adding signature to our event"
        );
        let (signed_event_id, signed_value) =
            match gen_event_id_canonical_json(signed_raw, &room_version) {
                Ok(t) => t,
                Err(_) => {
                    // Event could not be converted to canonical json
                    return Err(MatrixError::invalid_param(
                        "could not convert event to canonical json",
                    )
                    .into());
                }
            };

        if signed_event_id != event_id {
            return Err(MatrixError::invalid_param("server sent event with wrong event id").into());
        }

        // Only signatures are copied from the returned event, and they cover the redacted
        // event that its (matching) event ID already commits to, so a content hash
        // mismatch in the returned copy does not affect ours. An event whose signatures do
        // not verify contributes nothing, as before supplementary signatures were merged.
        match crate::server_key::verify_event(&signed_value, &room_version).await {
            Ok(_) => {
                crate::federation::merge_supplementary_signatures(&mut join_event, &signed_value)?;
            }
            Err(e) => {
                warn!(
                    "server {remote_server} returned join event {event_id} with invalid signatures: {e}"
                );
            }
        }
    }

    // Enforce the room's Policy Server before anything from this join is persisted, so
    // that a refusal (or an unreachable Policy Server) leaves no partial join behind. The
    // state returned by send_join is the only room state available to us at this point.
    crate::room::policy::check_remote_join_event(
        room_id,
        &mut join_event,
        &room_version,
        &send_join_body.0.state,
    )
    .await?;

    room::ensure_room(room_id, &room_version).await?;

    let parsed_join_pdu = PduEvent::from_canonical_object(room_id, &event_id, join_event.clone())
        .map_err(|e| {
        warn!("invalid pdu in send_join response: {}", e);
        AppError::public("invalid join event pdu")
    })?;
    parsed_join_pdu.check_dag_bounds()?;
    let (join_event_sn, event_guard) = ensure_event_sn(room_id, &parsed_join_pdu.event_id).await?;

    let mut state = IndexMap::new();
    let pub_key_map = RwLock::new(BTreeMap::new());

    info!("acquiring server signing keys for response events");
    let resp_events = &send_join_body.0;
    let resp_state = &resp_events.state;
    let resp_auth = &resp_events.auth_chain;
    crate::server_key::acquire_events_pubkeys(resp_auth.iter().chain(resp_state.iter())).await;

    // Import the response as outliers in a single deduplicated pass. Publish its
    // resolved state together under `lock_event_append`, then the actual join;
    // historical joins must not establish eligibility, and unverified events must
    // never bypass signature verification.
    let mut parsed_pdus = IndexMap::new();
    let mut state_event_ids = Vec::with_capacity(resp_state.len());
    for auth_pdu in resp_auth {
        let (event_id, mut event_value) =
            super::validate_and_add_event_id(auth_pdu, &room_version, &pub_key_map).await?;
        maybe_strip_event_id(&mut event_value, &room_version);
        if let Some(parsed_room_id) = event_value
            .get("room_id")
            .and_then(|id| RoomId::parse(id.as_str()?).ok())
            && parsed_room_id != room_id
        {
            return Err(MatrixError::invalid_param("mismatched room_id in fetched pdu").into());
        }
        crate::event::check_create_event_for_room(room_id, &room_version, &event_id, &event_value)?;
        parsed_pdus.entry(event_id).or_insert(event_value);
    }
    for state_pdu in resp_state {
        let (event_id, mut event_value) =
            super::validate_and_add_event_id(state_pdu, &room_version, &pub_key_map).await?;
        maybe_strip_event_id(&mut event_value, &room_version);
        if let Some(parsed_room_id) = event_value
            .get("room_id")
            .and_then(|id| RoomId::parse(id.as_str()?).ok())
            && parsed_room_id != room_id
        {
            return Err(MatrixError::invalid_param("mismatched room_id in fetched pdu").into());
        }
        crate::event::check_create_event_for_room(room_id, &room_version, &event_id, &event_value)?;
        state_event_ids.push(event_id.clone());
        parsed_pdus.entry(event_id).or_insert(event_value);
    }
    // Validate and store auth/state in depth order so predecessors are present
    // without unnecessary missing-event federation requests. Each unique event ID
    // undergoes Ed25519 signature verification and persistence once.
    let mut ordered_pdus: Vec<_> = parsed_pdus.into_iter().collect();
    ordered_pdus
        .sort_by_key(|(_, value)| value.get("depth").and_then(|v| v.as_integer()).unwrap_or(0));
    let mut dropped_events = HashSet::new();
    for (event_id, event_value) in ordered_pdus {
        let is_create = is_room_create_event(&event_value);
        if let Err(e) = process_join_response_pdu(
            &remote_server,
            &event_id,
            room_id,
            &room_version,
            event_value,
        )
        .await
        {
            // Unverifiable historical events (missing/bad signatures or
            // unobtainable keys) in /send_join must not block joining unless
            // the join event itself directly depends on them for authorization.
            // Drop them before the batch read so we never fall back to a cached
            // copy or include an unverified event in room state.
            if can_discard_unverifiable_join_event(
                &event_id,
                is_create,
                &parsed_join_pdu.auth_events,
                &e,
            ) {
                warn!("discarding unverifiable send_join event {event_id}: {e}");
                dropped_events.insert(event_id);
            } else {
                return Err(e);
            }
        }
    }

    info!("collecting validated send_join response room_state");
    state_event_ids.retain(|id| !dropped_events.contains(id));
    let pdus = timeline::get_pdus(&state_event_ids).await?;
    if pdus.len() != state_event_ids.len() {
        return Err(AppError::internal("missing send_join state event"));
    }
    for pdu in pdus {
        if pdu.rejected() || pdu.room_id != room_id {
            return Err(AppError::internal("invalid send_join state event"));
        }
        let key = pdu
            .state_key
            .as_deref()
            .ok_or_else(|| AppError::internal("missing send_join state key"))?;
        let field = state::ensure_field_id(&pdu.event_ty.to_string().into(), key).await?;
        if state
            .insert(field, (pdu.event_id.clone(), pdu.event_sn))
            .is_some()
        {
            return Err(AppError::internal("duplicate send_join state field"));
        }
    }
    let create_field = state::get_field_id(&StateEventType::RoomCreate, "").await?;
    if !state.contains_key(&create_field) {
        return Err(AppError::internal("send_join state lacks its create event"));
    }

    info!("running send_join auth check");
    // Acquire in-process room state lock first, then PostgreSQL `lock_event_append`
    // (canonical lock order) before mutating `rooms.state_frame_id`. Release the
    // coordination connection before calling `timeline::append_pdu`, which opens its own.
    let state_lock = room::lock_state(room_id).await;

    info!("saving state from send_join");
    let guards = crate::data::coordination_connect()
        .transaction::<_, AppError, _>(async |conn| {
            crate::data::room::timeline::lock_event_append(conn, room_id).await?;
            let (new_room_state, guards) = match competing_join_state(room_id, create_field).await?
            {
                Some(current) => {
                    let incoming = state.iter().map(|(k, (id, _))| (*k, id.clone())).collect();
                    crate::event::resolver::resolve_with_current(
                        room_id,
                        &room_version,
                        current,
                        incoming,
                    )
                    .await?
                }
                None => {
                    let compressed: state::CompressedState = state
                        .iter()
                        .map(|(k, (_id, event_sn))| CompressedEvent::new(*k, *event_sn))
                        .collect();
                    (Arc::new(compressed), Vec::new())
                }
            };
            let DeltaInfo {
                frame_id,
                appended,
                disposed,
            } = state::save_state(room_id, new_room_state).await?;

            state::force_state(room_id, frame_id, appended, disposed).await?;
            Ok(guards)
        })
        .await?;

    info!("appending new room join event");
    let mut db_join_event = NewDbEvent::from_canonical_json_with_room_id(
        &event_id,
        join_event_sn,
        &join_event,
        false,
        room_id,
    )?;
    db_join_event.is_outlier = true;
    diesel::insert_into(events::table)
        .values(db_join_event)
        .on_conflict_do_nothing()
        .execute(&mut crate::data::db())
        .await?;

    let join_pdu = SnPduEvent {
        pdu: parsed_join_pdu,
        event_sn: join_event_sn,
        is_outlier: true,
        soft_failed: false,
        is_backfill: false,
    };

    timeline::append_pdu(&join_pdu, join_event, &state_lock).await?;
    drop(guards);
    drop(event_guard);
    drop(state_lock);

    notify_remote_join_device_list(sender_id, device_id, room_id).await?;

    Ok(JoinRoomResBody::new(room_id.to_owned()))
}

async fn notify_remote_join_device_list(
    sender_id: &UserId,
    device_id: Option<&DeviceId>,
    room_id: &RoomId,
) -> AppResult<()> {
    if let Some(device_id) = device_id
        && let Ok(room_server_id) = room_id.server_name()
    {
        let query = room_users::table
            .filter(room_users::room_id.ne(room_id))
            .filter(room_users::user_id.eq(sender_id))
            .filter(room_users::room_server_id.eq(room_server_id));
        if !diesel_exists!(query, &mut crate::data::db())? {
            // Joining changes who receives the list, not the list itself.
            // Use the persisted revision also served by snapshots and queued
            // placeholders; allocating an unrelated event position invents a
            // second version for the same list (including the initial zero).
            let content = DeviceListUpdateContent::new(
                sender_id.to_owned(),
                device_id.to_owned(),
                data::user::key::device_list_stream_id(sender_id).await? as u64,
            );
            let edu = Edu::DeviceListUpdate(content);
            send_edu_server(room_server_id, &edu).await?;
        }
    }

    Ok(())
}

pub async fn get_first_user_can_issue_invite(
    room_id: &RoomId,
    invitee_id: &UserId,
    restriction_rooms: &[OwnedRoomId],
) -> AppResult<OwnedUserId> {
    let mut invitee_in_restriction_room = false;
    for restriction_room_id in restriction_rooms.iter() {
        if room::user::is_joined(invitee_id, restriction_room_id)
            .await
            .unwrap_or(false)
        {
            invitee_in_restriction_room = true;
            break;
        }
    }
    if !invitee_in_restriction_room {
        debug!(
            "get_first_user_can_issue_invite: invitee {invitee_id} not in any restriction room {:?}",
            restriction_rooms
        );
    }
    if invitee_in_restriction_room {
        if let Some(user) = local_invite_authorizer(room_id, invitee_id).await? {
            return Ok(user);
        }
        debug!(
            "get_first_user_can_issue_invite: no local user with invite power in room {room_id}"
        );
    }
    Err(MatrixError::not_found("no user can issue invite in this room").into())
}

pub(crate) async fn local_invite_authorizer(
    room_id: &RoomId,
    invitee_id: &UserId,
) -> AppResult<Option<OwnedUserId>> {
    for user in room::joined_users(room_id, None).await? {
        if user.server_name() == config::server_name()
            && room::user_can_invite(room_id, &user, invitee_id).await
        {
            return Ok(Some(user));
        }
    }
    Ok(None)
}
pub async fn get_users_can_issue_invite(
    room_id: &RoomId,
    invitee_id: &UserId,
    restriction_rooms: &[OwnedRoomId],
) -> AppResult<Vec<OwnedUserId>> {
    let mut users = vec![];
    let mut invitee_in_restriction_room = false;
    for restriction_room_id in restriction_rooms.iter() {
        if room::user::is_joined(invitee_id, restriction_room_id)
            .await
            .unwrap_or(false)
        {
            invitee_in_restriction_room = true;
            break;
        }
    }
    if invitee_in_restriction_room {
        for joined_user in room::joined_users(room_id, None).await? {
            if joined_user.server_name() == config::get().server_name
                && room::user_can_invite(room_id, &joined_user, invitee_id).await
            {
                users.push(joined_user);
            }
        }
    }
    Ok(users)
}

async fn make_join_request(
    user_id: &UserId,
    room_id: &RoomId,
    servers: &[OwnedServerName],
) -> AppResult<(MakeJoinResBody, OwnedServerName)> {
    let invited_locally = room::user::is_invited(user_id, room_id)
        .await
        .unwrap_or(false);
    let mut last_join_error = Err(StatusError::bad_request()
        .brief("no server available to assist in joining")
        .into());

    'outer: for remote_server in servers {
        if remote_server == &config::get().server_name {
            continue;
        }
        for attempt in 0..=MAKE_JOIN_INVITE_RACE_RETRY_LIMIT {
            info!("asking {remote_server} for make_join");
            let make_join_request = crate::core::federation::membership::make_join_request(
                &remote_server.origin().await,
                MakeJoinReqArgs {
                    room_id: room_id.to_owned(),
                    user_id: user_id.to_owned(),
                    ver: config::supported_room_versions(),
                },
            )?
            .into_inner();
            let make_join_response =
                crate::sending::send_federation_request(remote_server, make_join_request, None)
                    .await;
            match make_join_response {
                Ok(make_join_response) => {
                    last_join_error = match crate::utils::read_response_limited(
                        make_join_response,
                        MAX_MAKE_JOIN_RESPONSE_BYTES,
                    )
                    .await
                    {
                        Ok(bytes) => serde_json::from_slice::<MakeJoinResBody>(&bytes)
                            .map(|r| (r, remote_server.clone()))
                            .map_err(Into::into),
                        Err(e) => Err(e),
                    };
                }
                Err(e) => {
                    tracing::error!("make_join_request failed: {e:?}");
                    last_join_error = Err(e);
                }
            }

            if last_join_error.is_ok() {
                // Stop trying further servers once we have a successful make_join
                // response. Otherwise the loop would continue to the next server
                // and overwrite the success with a later failure.
                break 'outer;
            }

            if let Err(ref error) = last_join_error
                && should_retry_make_join_after_error(error, invited_locally, attempt)
            {
                let delay_ms = 50 * (attempt as u64 + 1);
                tracing::warn!(
                    ?remote_server,
                    ?room_id,
                    ?user_id,
                    attempt = attempt + 1,
                    delay_ms,
                    "retrying transient make_join invite visibility race"
                );
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                continue;
            }

            break;
        }
    }

    last_join_error
}

fn should_retry_make_join_after_error(
    error: &AppError,
    invited_locally: bool,
    attempt: usize,
) -> bool {
    invited_locally
        && attempt < MAKE_JOIN_INVITE_RACE_RETRY_LIMIT
        && matches!(
            error,
            AppError::Matrix(MatrixError {
                status_code: Some(status),
                ..
            }) if *status == salvo::http::StatusCode::FORBIDDEN
                && error.to_string().contains(MAKE_JOIN_INVITE_RACE_RETRY_MESSAGE)
        )
}

#[cfg(test)]
mod tests {
    use salvo::http::StatusCode;

    use super::*;

    #[test]
    fn retries_only_transient_invite_visibility_errors_for_invited_users() {
        let mut error = MatrixError::forbidden("cannot join a room that is not `public`", None);
        error.status_code = Some(StatusCode::FORBIDDEN);

        assert!(should_retry_make_join_after_error(
            &AppError::Matrix(error.clone()),
            true,
            0
        ));
        assert!(!should_retry_make_join_after_error(
            &AppError::Matrix(error),
            false,
            0
        ));
    }

    #[test]
    fn does_not_retry_after_retry_budget_is_exhausted_or_for_other_errors() {
        let mut forbidden = MatrixError::forbidden("cannot join a room that is not `public`", None);
        forbidden.status_code = Some(StatusCode::FORBIDDEN);
        assert!(!should_retry_make_join_after_error(
            &AppError::Matrix(forbidden),
            true,
            3
        ));

        let mut different = MatrixError::forbidden("some real permission failure", None);
        different.status_code = Some(StatusCode::FORBIDDEN);
        assert!(!should_retry_make_join_after_error(
            &AppError::Matrix(different),
            true,
            0
        ));
    }

    #[test]
    fn join_content_rejects_float_in_extra_data() {
        let mut extra = BTreeMap::new();
        extra.insert("num".to_owned(), serde_json::json!(1.5));

        let content = RoomMemberEventContent {
            membership: MembershipState::Join,
            display_name: None,
            avatar_url: None,
            is_direct: None,
            third_party_invite: None,
            blurhash: None,
            reason: None,
            join_authorized_via_users_server: None,
            #[cfg(feature = "unstable-msc4293")]
            redact_events: false,
            extra_data: extra,
        };

        assert!(
            to_canonical_value(content).is_err(),
            "canonical JSON must reject floats; join_room's map_err relies on this"
        );
    }
}

#[cfg(test)]
mod device_list_producer_tests {
    use diesel_async::SimpleAsyncConnection;
    use salvo::Service;
    use salvo::http::StatusCode;
    use salvo::test::{ResponseExt, TestClient};
    use serde_json::{Value, json};

    use super::*;
    use crate::core::federation::discovery::{ServerSigningKeys, VerifyKey};
    use crate::core::signatures::{Ed25519KeyPair, sign_json};

    const LOCAL: &str = "join-device-versions.example";
    const REMOTE: &str = "remote-join-devices.example";

    async fn snapshot(service: &Service, key: &Ed25519KeyPair, user: &UserId) -> Value {
        let path = format!("/_matrix/federation/v1/user/devices/{user}");
        let mut signed: CanonicalJsonObject = serde_json::from_value(json!({
            "method":"GET","uri":path,"origin":REMOTE,"destination":LOCAL
        }))
        .unwrap();
        sign_json(REMOTE, key, &mut signed).unwrap();
        let signed = serde_json::to_value(signed).unwrap();
        let signature = signed["signatures"][REMOTE]["ed25519:join_versions"]
            .as_str()
            .unwrap();
        let mut response = TestClient::get(format!("http://localhost{path}"))
            .add_header("authorization", format!(
                "X-Matrix origin=\"{REMOTE}\",destination=\"{LOCAL}\",key=\"ed25519:join_versions\",sig=\"{signature}\""
            ), true)
            .send(service).await;
        let body: Value = response.take_json().await.unwrap();
        assert_eq!(response.status_code, Some(StatusCode::OK), "{body}");
        body
    }

    async fn queued_updates() -> Vec<Value> {
        outgoing_requests::table
            .filter(outgoing_requests::server_id.eq(REMOTE))
            .filter(outgoing_requests::edu_json.is_not_null())
            .order(outgoing_requests::id.asc())
            .select(outgoing_requests::edu_json)
            .load::<Option<Vec<u8>>>(&mut crate::data::db())
            .await
            .unwrap()
            .into_iter()
            .map(|bytes| serde_json::from_slice(&bytes.unwrap()).unwrap())
            .collect()
    }

    async fn assert_producers_agree(
        service: &Service,
        key: &Ed25519KeyPair,
        user: &UserId,
        room: &RoomId,
        device: &DeviceId,
        expected_devices: usize,
    ) -> u64 {
        // Exercise the same eligibility, durable queue write and wakeup used
        // by join_room, rather than constructing an expected EDU in the test.
        let queued_before = queued_updates().await.len();
        let before = data::curr_sn().await.unwrap();
        notify_remote_join_device_list(user, Some(device), room)
            .await
            .unwrap();
        let queued = queued_updates().await;
        assert_eq!(queued.len(), queued_before + 1);
        let join_update = queued.last().unwrap();
        assert_eq!(join_update["edu_type"], "m.device_list_update");
        assert_eq!(join_update["content"]["device_id"], device.as_str());

        // Read the real signed federation snapshot and the real pending EDU
        // selection, including its placeholder producer and persisted cursor.
        let snapshot = snapshot(service, key, user).await;
        assert_eq!(
            snapshot["devices"].as_array().unwrap().len(),
            expected_devices
        );
        let (edus, ..) = sending::guard::select_edus(REMOTE.try_into().unwrap())
            .await
            .unwrap();
        let placeholder = edus
            .iter()
            .map(|bytes| serde_json::from_slice::<Value>(bytes).unwrap())
            .find(|edu| edu["edu_type"] == "m.device_list_update")
            .expect("the pending local key marker must produce a placeholder");
        assert_eq!(placeholder["content"]["device_id"], "placeholder");
        assert_eq!(placeholder["content"]["stream_id"], snapshot["stream_id"]);
        assert_eq!(
            join_update["content"]["stream_id"], snapshot["stream_id"],
            "joining a room invented a device version absent from the snapshot and placeholder"
        );
        assert_eq!(
            data::curr_sn().await.unwrap(),
            before,
            "changing recipients must not invent a device-list revision"
        );
        snapshot["stream_id"].as_u64().unwrap()
    }

    async fn upload(service: &Service, user: &UserId, device: &str, token: &str) {
        let queued_before = queued_updates().await.len();
        let version_before = data::user::key::device_list_stream_id(user).await.unwrap();
        let mut response = TestClient::post("http://localhost/_matrix/client/v3/keys/upload")
            .add_header("authorization", format!("Bearer {token}"), true)
            .json(&json!({"device_keys":{"user_id":user,"device_id":device,
                "algorithms":["m.olm.v1.curve25519-aes-sha2"],"keys":{},"signatures":{}}}))
            .send(service)
            .await;
        let body: Value = response.take_json().await.unwrap();
        assert_eq!(response.status_code, Some(StatusCode::OK), "{body}");
        let version = data::user::key::device_list_stream_id(user).await.unwrap();
        assert!(version > version_before);
        // Inspect immediately, before any join helper could enqueue a similar
        // notification and conceal a missing real key-upload notification.
        let queued = queued_updates().await;
        assert_eq!(queued.len(), queued_before + 1);
        let update = queued.last().unwrap();
        assert_eq!(update["content"]["user_id"], user.as_str());
        assert_eq!(update["content"]["device_id"], device);
        assert_eq!(update["content"]["stream_id"], version);
    }

    async fn run() {
        crate::test_database::init();
        crate::config::CONFIG
            .set(
                serde_json::from_value(json!({
                    "server_name":LOCAL,"db":{"url":"unused-test-config"},
                    "presence":{"allow_local":false,"allow_incoming":false,"allow_outgoing":false},
                    "read_receipt":{"allow_outgoing":false}
                }))
                .unwrap(),
            )
            .expect("run this HTTP regression alone");
        let (sender, _receiver) = tokio::sync::mpsc::channel(128);
        sending::MPSC_SENDER.set(sender).unwrap();
        let user = UserId::parse(format!("@alice:{LOCAL}")).unwrap();
        let room = RoomId::parse(format!("!join-device-versions:{REMOTE}")).unwrap();
        data::user::create_user(&data::user::NewDbUser {
            id: user.clone(),
            ty: None,
            is_admin: false,
            is_guest: false,
            is_local: true,
            localpart: user.localpart().into(),
            server_name: user.server_name().to_owned(),
            appservice_id: None,
            created_at: UnixMillis::now(),
        })
        .await
        .unwrap();
        data::user::device::create_device(&user, "FIRST".into(), "join-device-first", None, None)
            .await
            .unwrap();
        let mut conn = crate::data::checkout().await.unwrap();
        diesel::insert_into(rooms::table)
            .values(data::room::NewDbRoom {
                id: room.clone(),
                version: "11".into(),
                is_public: false,
                min_depth: 0,
                has_auth_chain_index: false,
                created_at: UnixMillis::now(),
            })
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::insert_into(room_users::table)
            .values(data::room::NewDbRoomUser {
                event_id: "$join-device-alice".try_into().unwrap(),
                event_sn: 1,
                room_id: room.clone(),
                room_server_id: Some(REMOTE.try_into().unwrap()),
                user_id: user.clone(),
                user_server_id: LOCAL.try_into().unwrap(),
                sender_id: user.clone(),
                membership: "join".into(),
                forgotten: false,
                display_name: None,
                avatar_url: None,
                state_data: None,
                created_at: UnixMillis::now(),
            })
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::insert_into(room_joined_servers::table)
            .values((
                room_joined_servers::room_id.eq(&room),
                room_joined_servers::server_id.eq(REMOTE),
                room_joined_servers::occur_sn.eq(1_i64),
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        drop(conn);
        data::sending::initialize_edu_cursor(REMOTE.try_into().unwrap(), 0)
            .await
            .unwrap();
        crate::user::mark_device_key_update(&user, "FIRST".into())
            .await
            .unwrap();
        let key =
            Ed25519KeyPair::from_der(&Ed25519KeyPair::generate().unwrap(), "join_versions".into())
                .unwrap();
        let mut keys = ServerSigningKeys::new(
            REMOTE.try_into().unwrap(),
            UnixMillis(UnixMillis::now().0 + 86_400_000),
        );
        keys.verify_keys.insert(
            "ed25519:join_versions".try_into().unwrap(),
            VerifyKey::from_bytes(key.public_key().to_vec()),
        );
        crate::server_key::seed_verified_keys(keys, &key).await;
        let service = Service::new(crate::routing::matrix());
        assert_eq!(
            assert_producers_agree(&service, &key, &user, &room, "FIRST".into(), 0).await,
            0
        );

        upload(&service, &user, "FIRST", "join-device-first").await;
        let first = assert_producers_agree(&service, &key, &user, &room, "FIRST".into(), 1).await;
        assert!(first > 0);
        data::user::device::create_device(&user, "SECOND".into(), "join-device-second", None, None)
            .await
            .unwrap();
        upload(&service, &user, "SECOND", "join-device-second").await;
        let second = assert_producers_agree(&service, &key, &user, &room, "SECOND".into(), 2).await;
        assert!(
            second > first,
            "a real second device must advance the persisted version"
        );
        for (device, stream) in [("FIRST", first), ("SECOND", second)] {
            assert!(
                queued_updates()
                    .await
                    .iter()
                    .any(|edu| edu["content"]["device_id"] == device
                        && edu["content"]["stream_id"] == stream),
                "upload lost the explicit notification for {device}"
            );
        }
        crate::user::remove_device(&user, "SECOND".into())
            .await
            .unwrap();
        let deleted = assert_producers_agree(&service, &key, &user, &room, "FIRST".into(), 1).await;
        assert!(
            deleted > second,
            "deleting a device must advance the persisted version"
        );
        assert!(
            queued_updates()
                .await
                .iter()
                .any(|edu| edu["content"]["device_id"] == "SECOND"
                    && edu["content"]["stream_id"] == deleted)
        );
        // Unrelated global events and repeat joins cannot change the version.
        data::next_sn().await.unwrap();
        assert_eq!(
            assert_producers_agree(&service, &key, &user, &room, "FIRST".into(), 1).await,
            deleted
        );

        let before = data::curr_sn().await.unwrap();
        let mut conn = crate::data::checkout().await.unwrap();
        conn.batch_execute("CREATE FUNCTION fail_join_device_queue() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected join queue failure'; END $$; CREATE TRIGGER fail_join_device_queue BEFORE INSERT ON outgoing_requests FOR EACH ROW EXECUTE FUNCTION fail_join_device_queue();").await.unwrap();
        drop(conn);
        assert!(
            notify_remote_join_device_list(&user, Some("FIRST".into()), &room)
                .await
                .is_err(),
            "the actual join producer swallowed a durable queue failure"
        );
        assert_eq!(data::curr_sn().await.unwrap(), before);
    }

    #[test]
    fn unverifiable_send_join_event_discard_policy() {
        let create_id: OwnedEventId = "$create".try_into().unwrap();
        let join_rules_id: OwnedEventId = "$join_rules".try_into().unwrap();
        let name_id: OwnedEventId = "$name".try_into().unwrap();
        let member_id: OwnedEventId = "$member".try_into().unwrap();
        let join_auth_events = vec![create_id.clone(), join_rules_id.clone()];
        let sig_err: AppError = MatrixError::invalid_param("signature verification failed").into();
        let internal_err = AppError::internal("database failure");

        let make_obj = |ty: &str, state_key: &str| {
            let mut obj = CanonicalJsonObject::new();
            obj.insert("type".into(), CanonicalJsonValue::String(ty.into()));
            obj.insert(
                "state_key".into(),
                CanonicalJsonValue::String(state_key.into()),
            );
            obj
        };

        // Unverifiable room metadata and historical non-auth member events are discarded.
        assert!(can_discard_unverifiable_join_event(
            &name_id,
            is_room_create_event(&make_obj("m.room.name", "")),
            &join_auth_events,
            &sig_err,
        ));
        assert!(can_discard_unverifiable_join_event(
            &member_id,
            is_room_create_event(&make_obj("m.room.member", "@charlie:example.org")),
            &join_auth_events,
            &sig_err,
        ));

        // Direct join authorization dependencies, m.room.create, and storage errors fail the join.
        assert!(!can_discard_unverifiable_join_event(
            &create_id,
            is_room_create_event(&make_obj("m.room.create", "")),
            &join_auth_events,
            &sig_err,
        ));
        assert!(!can_discard_unverifiable_join_event(
            &join_rules_id,
            is_room_create_event(&make_obj("m.room.join_rules", "")),
            &join_auth_events,
            &sig_err,
        ));
        assert!(!can_discard_unverifiable_join_event(
            &name_id,
            is_room_create_event(&make_obj("m.room.name", "")),
            &join_auth_events,
            &internal_err,
        ));
    }

    #[test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    fn http_join_device_list_version_matches_other_producers() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(run());
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
