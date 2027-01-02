mod event;
pub(super) mod membership;
mod message;
mod private_creation;
mod receipt;
mod relation;
mod space;
mod state;
pub mod summary;
mod thread;
use std::cmp::max;
use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

pub(crate) use membership::knock_room;
use salvo::extract::*;
use salvo::prelude::*;
use serde_json::json;
use serde_json::value::to_raw_value;
use tokio::sync::{Semaphore, SemaphorePermit};
use ulid::Ulid;

use crate::core::UnixMillis;
use crate::core::client::directory::{PublicRoomsFilteredReqBody, PublicRoomsReqArgs};
use crate::core::client::room::{
    AliasesResBody, CreateRoomReqBody, CreateRoomResBody, CreationContent, InitialSyncReqArgs,
    InitialSyncResBody, PaginationChunk, RoomPreset, SetReadMarkerReqBody, UpgradeRoomReqBody,
    UpgradeRoomResBody,
};
use crate::core::directory::{PublicRoomFilter, PublicRoomsResBody, RoomNetwork};
use crate::core::events::fully_read::{FullyReadEvent, FullyReadEventContent};
use crate::core::events::receipt::{Receipt, ReceiptType};
use crate::core::events::room::canonical_alias::RoomCanonicalAliasEventContent;
use crate::core::events::room::create::RoomCreateEventContent;
use crate::core::events::room::guest_access::{GuestAccess, RoomGuestAccessEventContent};
use crate::core::events::room::history_visibility::{
    HistoryVisibility, RoomHistoryVisibilityEventContent,
};
use crate::core::events::room::join_rule::RoomJoinRulesEventContent;
use crate::core::events::room::member::{MembershipState, RoomMemberEventContent};
use crate::core::events::room::name::RoomNameEventContent;
use crate::core::events::room::power_levels::RoomPowerLevelsEventContent;
use crate::core::events::room::tombstone::RoomTombstoneEventContent;
use crate::core::events::room::topic::RoomTopicEventContent;
use crate::core::events::{self, RoomAccountDataEventType, StateEventType, TimelineEventType};
use crate::core::federation::peek::{PeekReqArgs, PeekResBody, peek_request};
use crate::core::identifiers::*;
use crate::core::room::{JoinRule, Visibility};
use crate::core::room_version_rules::{AuthorizationRules, RoomIdFormatVersion, RoomVersionRules};
use crate::core::serde::{CanonicalJsonObject, JsonValue, RawJson};
use crate::core::state::events::RoomCreateEvent;
use crate::event::{PduBuilder, PduEvent, gen_event_id_canonical_json};
use crate::room::timeline;
use crate::user::user_is_ignored;
use crate::{
    AppResult, AuthArgs, DepotExt, EmptyResult, GetUrlOrigin, JsonResult, MatrixError,
    RoomMutexGuard, config, data, empty_ok, hoops, json_ok, room, sending,
};

const LIMIT_MAX: usize = 100;

pub fn authed_router() -> Router {
    Router::with_path("rooms")
        .push(
            Router::with_hoop(hoops::limit_rate).push(
                Router::with_path("{room_id}")
                    .push(Router::with_path("forget").post(membership::forget_room))
                    .push(Router::with_path("leave").post(membership::leave_room))
                    .push(Router::with_path("join").post(membership::join_room_by_id))
                    .push(Router::with_path("invite").post(membership::invite_user))
                    .push(Router::with_path("read_markers").post(set_read_markers))
                    .push(Router::with_path("aliases").get(get_aliases))
                    .push(Router::with_path("hierarchy").get(space::get_hierarchy))
                    .push(Router::with_path("threads").get(thread::list_threads))
                    .push(Router::with_path("typing/{user_id}").put(state::send_typing))
                    .push(
                        Router::with_path("receipt/{receipt_type}/{event_id}")
                            .post(receipt::send_receipt)
                            .put(receipt::send_receipt),
                    )
                    .push(Router::with_path("timestamp_to_event").get(event::timestamp_to_event))
                    .push(Router::with_path("initialSync").get(initial_sync))
                    .push(Router::with_path("peek").post(peek_room))
                    .push(Router::with_path("unpeek").post(unpeek_room)),
            ),
        )
        .push(
            Router::with_hoop(hoops::limit_rate).push(
                Router::with_path("{room_id}")
                    .push(Router::with_path("ban").post(membership::ban_user))
                    .push(Router::with_path("unban").post(membership::unban_user))
                    .push(Router::with_path("kick").post(membership::kick_user))
                    .push(Router::with_path("members").get(membership::get_members))
                    .push(Router::with_path("joined_members").get(membership::joined_members))
                    .push(
                        Router::with_path("state").get(state::get_state).push(
                            Router::with_path("{event_type}")
                                .put(state::send_state_for_empty_key)
                                .get(state::state_for_empty_key)
                                .push(
                                    Router::with_path("{state_key}")
                                        .put(state::send_state_for_key)
                                        .get(state::state_for_key),
                                ),
                        ),
                    )
                    .push(
                        Router::with_path("context")
                            .push(Router::with_path("{event_id}").get(event::get_context)),
                    )
                    .push(
                        Router::with_path("relations").push(
                            Router::with_path("{event_id}")
                                .get(relation::get_relation)
                                .push(
                                    Router::with_path("{rel_type}")
                                        .get(relation::get_relation_by_rel_type)
                                        .push(Router::with_path("{event_type}").get(
                                            relation::get_relation_by_rel_type_and_event_type,
                                        )),
                                ),
                        ),
                    )
                    .push(Router::with_path("upgrade").post(upgrade))
                    .push(Router::with_path("messages").get(message::get_messages))
                    .push(Router::with_path("send/{event_type}").post(message::post_message))
                    .push(
                        Router::with_path("send/{event_type}/{txn_id}").put(message::send_message),
                    )
                    .push(Router::with_path("report/{event_id}").post(state::report))
                    .push(Router::with_path("redact/{event_id}/{txn_id}").put(event::send_redact))
                    .push(
                        Router::with_path("event").push(
                            Router::with_path("{event_id}")
                                .get(event::get_room_event)
                                .post(event::report),
                        ),
                    ),
            ),
        )
}

// `#GET /_matrix/client/r0/rooms/{room_id}/initialSync`
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn initial_sync(
    _aa: AuthArgs,
    args: InitialSyncReqArgs,
    depot: &mut Depot,
) -> JsonResult<InitialSyncResBody> {
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();
    let room_id = match OwnedRoomId::try_from(args.room_id.as_str()) {
        Ok(room_id) => room_id,
        Err(_) => {
            return Err(MatrixError::forbidden("No room preview available.", None).into());
        }
    };
    let room_id = &room_id;

    // If the room is not known locally, it may be a remote room the user is
    // trying to preview (e.g. opening `#room:other.server` without joining).
    // This is a one-shot snapshot only — it never establishes a persistent
    // federation peek, so a throwaway preview can't leave an ownerless
    // subscription running forever. A live, owned peek is established only via
    // the explicit MSC2753 `POST /rooms/{id}/peek` endpoint (which has a
    // matching unpeek teardown). Local-only unknown rooms have nothing to show.
    if !room::room_exists(room_id).await? {
        if room_id
            .server_name()
            .is_ok_and(|server| *server != config::get().server_name)
        {
            return remote_peek_preview(sender_id, room_id, args.limit.unwrap_or(20)).await;
        }
        return Err(MatrixError::forbidden("No room preview available.", None).into());
    }

    if !room::state::user_can_see_events(sender_id, room_id).await? {
        return Err(MatrixError::forbidden("No room preview available.", None).into());
    }

    let limit = LIMIT_MAX;
    let events =
        timeline::stream::load_pdus_backward(Some(sender_id), room_id, None, None, None, limit)
            .await?;

    let frame_id = room::get_frame_id(room_id, None).await.unwrap_or_default();
    let state: Vec<_> = room::state::get_full_state(frame_id)
        .await
        .unwrap_or_default()
        .into_values()
        .map(|event| event.to_state_event_for(sender_id, authed.device_id()))
        .collect::<Vec<_>>();

    let messages = PaginationChunk {
        start: events
            .last()
            .map(|(sn, _)| sn)
            .as_ref()
            .map(ToString::to_string),
        end: events
            .first()
            .map(|(sn, _)| sn)
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        chunk: events
            .into_iter()
            .map(|(_sn, event)| event.to_room_event_for(sender_id, authed.device_id()))
            .collect(),
    };

    json_ok(InitialSyncResBody {
        room_id: room_id.to_owned(),
        account_data: None,
        state: state.into(),
        messages: if !messages.chunk.is_empty() {
            Some(messages)
        } else {
            None
        },
        visibility: room::directory::visibility(room_id).await.into(),
        membership: room::user::membership(sender_id, room_id).await.ok(),
    })
}

/// Render a preview for a room hosted on another server via a federated peek.
///
/// The user has not joined the room (we have no local copy of it). We ask the
/// room's home server for a snapshot — current state plus a page of recent
/// messages — of a world-readable room and render directly from the response
/// without persisting anything locally, so a transient preview never mutates
/// real room state. To follow live updates the user performs a normal join.
///
/// Any failure (room not world-readable, federation disabled, server
/// unreachable, malformed response) collapses to a clean "no preview" error so
/// the client falls back to showing the join prompt instead of a hard error.
async fn remote_peek_preview(
    recipient: &UserId,
    room_id: &RoomId,
    limit: usize,
) -> JsonResult<InitialSyncResBody> {
    let no_preview = || MatrixError::forbidden("No room preview available.", None);

    let server = room_id.server_name().map_err(|_| no_preview())?;

    let request = peek_request(
        &server.origin().await,
        PeekReqArgs {
            room_id: room_id.to_owned(),
            limit: limit.min(LIMIT_MAX),
        },
    )
    .map_err(|e| {
        tracing::warn!("failed to build peek request for {room_id}: {e}");
        no_preview()
    })?
    .into_inner();

    let body = sending::send_federation_request(server, request, None)
        .await
        .map_err(|e| {
            tracing::warn!("federated peek of {room_id} via {server} failed: {e}");
            no_preview()
        })?
        .json::<PeekResBody>()
        .await
        .map_err(|e| {
            tracing::warn!("invalid peek response for {room_id} from {server}: {e}");
            no_preview()
        })?;

    let room_version = body.room_version;

    let state: Vec<_> = body
        .pdus
        .iter()
        .filter_map(|raw| {
            parse_peek_pdu(room_id, &room_version, raw)
                .map(|pdu| pdu.to_state_event_for(recipient, None))
        })
        .collect();

    // Nothing usable came back — treat as no preview rather than an empty room.
    if state.is_empty() {
        return Err(no_preview().into());
    }

    let chunk: Vec<_> = body
        .messages
        .iter()
        .filter_map(|raw| {
            parse_peek_pdu(room_id, &room_version, raw)
                .map(|pdu| pdu.to_room_event_for(recipient, None))
        })
        .collect();

    let messages = if chunk.is_empty() {
        None
    } else {
        Some(PaginationChunk {
            // No persistent pagination tokens exist for a remote snapshot.
            start: None,
            end: String::new(),
            chunk,
        })
    };

    json_ok(InitialSyncResBody {
        room_id: room_id.to_owned(),
        account_data: None,
        state: Some(state),
        messages,
        // `visibility` here is the /publicRooms *directory* visibility, which is
        // independent of world-readable history visibility and unknown to us for
        // a remote room — omit it rather than mislabel an unlisted room public.
        visibility: None,
        // The user is previewing, not a member.
        membership: None,
    })
}

/// Parse one federation PDU from a peek response into a [`PduEvent`], computing
/// its event id from the room version. Returns `None` on malformed input.
fn parse_peek_pdu(
    room_id: &RoomId,
    room_version: &RoomVersionId,
    raw: &crate::core::serde::RawJsonValue,
) -> Option<PduEvent> {
    let (event_id, value) = gen_event_id_canonical_json(raw, room_version).ok()?;
    PduEvent::from_canonical_object(room_id, &event_id, value).ok()
}

/// #POST /_matrix/client/v3/rooms/{room_id}/peek  (MSC2753)
/// Begin peeking a world-readable room without joining it. For a remote room not
/// yet known locally this first establishes an MSC2444 federation peek so the
/// room is mirrored locally and kept live. The room then appears in this user's
/// sync `peek` section until they unpeek.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn peek_room(
    _aa: AuthArgs,
    room_id: PathParam<OwnedRoomId>,
    depot: &mut Depot,
) -> JsonResult<JsonValue> {
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();
    let device_id = authed.require_device_id()?;
    let room_id = room_id.into_inner();

    // For a remote room, ensure a live federation peek (idempotent: it no-ops if
    // already peeking or already participating). Calling this even when a stale
    // local copy exists re-subscribes so updates resume.
    if room_id
        .server_name()
        .is_ok_and(|server| *server != config::get().server_name)
    {
        crate::federation::peek::ensure_peek(&room_id).await?;
    }

    // Peeking is only allowed for world-readable rooms.
    if !room::is_world_readable(&room_id).await {
        return Err(MatrixError::forbidden("Room is not peekable.", None).into());
    }

    data::room::peek::add_user_peek(sender_id, device_id, &room_id).await?;
    json_ok(json!({ "room_id": room_id }))
}

/// #POST /_matrix/client/v3/rooms/{room_id}/unpeek  (MSC2753)
/// Stop peeking a room. When the last local user stops peeking a remote room we
/// also tear down the federation peek subscription.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn unpeek_room(
    _aa: AuthArgs,
    room_id: PathParam<OwnedRoomId>,
    depot: &mut Depot,
) -> EmptyResult {
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();
    let device_id = authed.require_device_id()?;
    let room_id = room_id.into_inner();

    data::room::peek::remove_user_peek(sender_id, device_id, &room_id).await?;
    if data::room::peek::room_peeker_count(&room_id).await? == 0 {
        // No local user is peeking anymore; drop the federation subscription.
        let _ = crate::federation::peek::stop_peek(&room_id).await;
    }
    empty_ok()
}

/// `#POST /_matrix/client/r0/rooms/{room_id}/read_markers`
/// Sets different types of read markers.
///
/// - Updates fully-read account data event to `fully_read`
/// - If `read_receipt` is set: Update private marker and public read receipt EDU
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn set_read_markers(
    _aa: AuthArgs,
    room_id: PathParam<OwnedRoomId>,
    body: JsonBody<SetReadMarkerReqBody>,
    depot: &mut Depot,
) -> EmptyResult {
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();
    let room_id = room_id.into_inner();
    // Check the whole request before writing even the first marker. In particular,
    // a valid fully-read target must not commit before a foreign receipt is refused.
    if !room::user::is_joined(sender_id, &room_id).await? {
        return Err(MatrixError::forbidden("You are not joined to this room.", None).into());
    }
    for event_id in [
        &body.fully_read,
        &body.private_read_receipt,
        &body.read_receipt,
    ]
    .into_iter()
    .flatten()
    {
        room::receipt::validate_client_event(sender_id, &room_id, event_id, None).await?;
    }
    if let Some(fully_read) = &body.fully_read {
        let fully_read_event = FullyReadEvent {
            content: FullyReadEventContent {
                event_id: fully_read.clone(),
            },
        };
        crate::data::user::set_data(
            sender_id,
            Some(room_id.clone()),
            &RoomAccountDataEventType::FullyRead.to_string(),
            serde_json::to_value(fully_read_event.content).expect("to json value always works"),
        )
        .await?;
    }

    if let Some(event_id) = &body.private_read_receipt {
        let event_sn = crate::event::get_event_sn(event_id).await?;
        room::receipt::record_client_receipt(
            sender_id,
            &room_id,
            event_id,
            event_sn,
            ReceiptType::ReadPrivate,
            &Receipt::new(UnixMillis::now()),
        )
        .await?;
    }

    if let Some(event) = &body.read_receipt {
        let event_sn = crate::event::get_event_sn(event).await?;
        room::receipt::record_client_receipt(
            sender_id,
            &room_id,
            event,
            event_sn,
            ReceiptType::Read,
            &Receipt::new(UnixMillis::now()),
        )
        .await?;
    }
    empty_ok()
}

/// #GET /_matrix/client/r0/rooms/{room_id}/aliases
/// Lists all aliases of the room.
///
/// - Only users joined to the room are allowed to call this, unless the room is world readable
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn get_aliases(
    _aa: AuthArgs,
    room_id: PathParam<OwnedRoomId>,
    depot: &mut Depot,
) -> JsonResult<AliasesResBody> {
    let authed = depot.authed_info()?;

    if !room::user::is_joined(authed.user_id(), &room_id).await?
        && !room::is_world_readable(&room_id).await
    {
        return Err(
            MatrixError::forbidden("you don't have permission to view this room", None).into(),
        );
    }

    json_ok(AliasesResBody {
        aliases: room::local_aliases_for_room(&room_id).await?,
    })
}

/// #POST /_matrix/client/r0/rooms/{room_id}/upgrade
/// Upgrades the room.
///
/// - Creates a replacement room
/// - Sends a tombstone event into the current room
/// - Sender user joins the room
/// - Transfers some state events
/// - Moves local aliases
/// - Modifies old room power levels to prevent users from speaking
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn upgrade(
    _aa: AuthArgs,
    room_id: PathParam<OwnedRoomId>,
    body: JsonBody<UpgradeRoomReqBody>,
    depot: &mut Depot,
) -> JsonResult<UpgradeRoomResBody> {
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();
    let room_id = room_id.into_inner();

    if !config::supported_room_versions().contains(&body.new_version) {
        return Err(MatrixError::unsupported_room_version(
            "This server does not support that room version.",
        )
        .into());
    }

    let conf = config::get();
    let version_rules = crate::room::get_version_rules(&body.new_version)?;

    let state_lock = room::lock_state(&room_id).await;

    if !room::room_exists(&room_id).await? {
        return Err(MatrixError::not_found("Room does not exist.").into());
    }

    if !room::user::is_joined(sender_id, &room_id).await? {
        return Err(
            MatrixError::forbidden("You must be joined to the room to upgrade it.", None).into(),
        );
    }

    let old_version = crate::room::get_version(&room_id).await?;
    let old_version_rules = crate::room::get_version_rules(&old_version)?;
    let old_power_levels = room::get_power_levels(&room_id).await?;
    if !old_power_levels.user_can_send_state(sender_id, StateEventType::RoomTombstone) {
        return Err(MatrixError::forbidden(
            "You do not have permission to upgrade this room.",
            None,
        )
        .into());
    }

    // Use the m.room.tombstone event as the predecessor
    let predecessor = Some(events::room::create::PreviousRoom::new(room_id.clone()));

    // Get the old room creation event
    let mut create_event_content = room::get_state_content::<CanonicalJsonObject>(
        &room_id,
        &StateEventType::RoomCreate,
        "",
        None,
    )
    .await?;
    if !version_rules.authorization.use_room_create_sender {
        create_event_content.insert(
            "creator".into(),
            json!(sender_id)
                .try_into()
                .map_err(|_| MatrixError::bad_json("error forming creation event"))?,
        );
    } else {
        // "creator" key no longer exists in V11+ rooms
        create_event_content.remove("creator");
    }
    if version_rules.authorization.additional_room_creators {
        if !body.additional_creators.is_empty() {
            let mut additional_creators = body.additional_creators.clone();
            additional_creators.sort();
            additional_creators.dedup();
            create_event_content.insert(
                "additional_creators".into(),
                json!(&additional_creators)
                    .try_into()
                    .map_err(|_| MatrixError::bad_json("error forming additional_creators"))?,
            );
        } else {
            create_event_content.remove("additional_creators");
        }
    } else {
        create_event_content.remove("additional_creators");
    }

    create_event_content.insert(
        "room_version".into(),
        json!(&body.new_version)
            .try_into()
            .map_err(|_| MatrixError::bad_json("error forming creation event"))?,
    );
    create_event_content.insert(
        "predecessor".into(),
        json!(predecessor)
            .try_into()
            .map_err(|_| MatrixError::bad_json("error forming creation event"))?,
    );
    // Validate creation event content before creating the replacement room.
    let create_content_raw = to_raw_value(&create_event_content)
        .map_err(|_| MatrixError::bad_json("error forming creation event"))?;
    if serde_json::from_str::<CanonicalJsonObject>(create_content_raw.get()).is_err() {
        return Err(MatrixError::bad_json("error forming creation event").into());
    }

    // Create a replacement room (for V12+, `build_and_append_pdu` derives the real V2 room ID
    // from the signed create event hash without persisting the temporary `!placehold_*` ID).
    let initial_new_room_id = if version_rules.authorization.room_create_event_id_as_room_id {
        OwnedRoomId::try_from(format!("!placehold_{}", Ulid::generate()))
            .expect("room id should be valid")
    } else {
        RoomId::new_v1(&conf.server_name)
    };
    let initial_new_state_lock = room::lock_state(&initial_new_room_id).await;

    let new_create_event = timeline::build_and_append_pdu(
        PduBuilder {
            event_type: TimelineEventType::RoomCreate,
            content: create_content_raw,
            state_key: Some("".to_owned()),
            ..Default::default()
        },
        sender_id,
        &initial_new_room_id,
        &body.new_version,
        &initial_new_state_lock,
    )
    .await?;

    // Room Version 12+ derives the final room ID from the create event hash.
    let new_room_id = new_create_event.room_id.clone();
    let new_state_lock = if new_room_id == initial_new_room_id {
        initial_new_state_lock
    } else {
        drop(initial_new_state_lock);
        room::lock_state(&new_room_id).await
    };

    let new_create_event = RoomCreateEvent::new(new_create_event.pdu);

    // Send a m.room.tombstone event to the old room to indicate that it is not intended to be used
    // any further.
    timeline::build_and_append_pdu(
        PduBuilder {
            event_type: TimelineEventType::RoomTombstone,
            content: to_raw_value(&RoomTombstoneEventContent {
                body: "This room has been replaced".to_owned(),
                replacement_room: new_room_id.clone(),
            })?,
            state_key: Some("".to_owned()),
            ..Default::default()
        },
        sender_id,
        &room_id,
        &old_version,
        &state_lock,
    )
    .await?;

    // Join the new room
    timeline::build_and_append_pdu(
        PduBuilder {
            event_type: TimelineEventType::RoomMember,
            content: to_raw_value(&RoomMemberEventContent {
                membership: MembershipState::Join,
                display_name: crate::data::user::display_name(sender_id)
                    .await
                    .ok()
                    .flatten(),
                avatar_url: crate::data::user::avatar_url(sender_id)
                    .await
                    .ok()
                    .flatten(),
                is_direct: None,
                third_party_invite: None,
                blurhash: crate::data::user::blurhash(sender_id).await.ok().flatten(),
                reason: None,
                join_authorized_via_users_server: None,
                #[cfg(feature = "unstable-msc4293")]
                redact_events: false,
                extra_data: Default::default(),
            })
            .expect("event is valid, we just created it"),
            state_key: Some(sender_id.to_string()),
            ..Default::default()
        },
        sender_id,
        &new_room_id,
        &body.new_version,
        &new_state_lock,
    )
    .await?;

    // Recommended transferable state events list from the specs
    #[allow(unused_mut)]
    let mut transferable_state_events = vec![
        StateEventType::RoomServerAcl,
        StateEventType::RoomEncryption,
        StateEventType::RoomName,
        StateEventType::RoomAvatar,
        StateEventType::RoomTopic,
        StateEventType::RoomGuestAccess,
        StateEventType::RoomHistoryVisibility,
        StateEventType::RoomJoinRules,
        StateEventType::RoomPowerLevels,
    ];
    // MSC4495 asks that a room's presence-sharing hint survive an upgrade. Losing it
    // would make the replacement room fall back to `forbid`, silently changing every
    // member's effective recipient set.
    #[cfg(feature = "unstable-msc4495")]
    transferable_state_events.push(StateEventType::RoomPresenceSharing);

    // Replicate transferable state events to the new room
    for event_ty in transferable_state_events {
        if event_ty == StateEventType::RoomPowerLevels {
            continue; // Handled later
        }
        let event_content = match room::get_state(&room_id, &event_ty, "", None).await {
            Ok(v) => v.content.clone(),
            _ => continue, // Skipping missing events.
        };

        timeline::build_and_append_pdu(
            PduBuilder {
                event_type: event_ty.to_string().into(),
                content: event_content,
                state_key: Some("".to_owned()),
                ..Default::default()
            },
            sender_id,
            &new_room_id,
            &body.new_version,
            &new_state_lock,
        )
        .await?;
    }

    // Moves any local aliases to the new room
    for alias in room::local_aliases_for_room(&room_id).await? {
        room::alias::move_alias(&alias, &room_id, &new_room_id, sender_id).await?;
    }

    // Load the old room power levels before mutating them so the replacement room retains
    // the original `events_default` and `invite` permissions instead of the tombstoned lockdown.
    let old_power_levels_content = match room::get_state_content::<RoomPowerLevelsEventContent>(
        &room_id,
        &StateEventType::RoomPowerLevels,
        "",
        None,
    )
    .await
    {
        Ok(content) => content,
        Err(error) if error.is_not_found() => RoomPowerLevelsEventContent {
            ban: old_power_levels.ban,
            events: old_power_levels.events.clone(),
            events_default: old_power_levels.events_default,
            invite: old_power_levels.invite,
            kick: old_power_levels.kick,
            redact: old_power_levels.redact,
            state_default: old_power_levels.state_default,
            users: old_power_levels.users.clone(),
            users_default: old_power_levels.users_default,
            notifications: old_power_levels.notifications.clone(),
        },
        Err(error) => return Err(error),
    };

    let mut new_power_levels_event_content = old_power_levels_content.clone();

    // Modify the power levels in the old room to prevent sending of events and inviting new users.
    if old_power_levels.user_can_send_state(sender_id, StateEventType::RoomPowerLevels) {
        let mut locked_power_levels_content = old_power_levels_content;
        let desired_restricted_level = max(50, locked_power_levels_content.users_default + 1);
        let sender_pl = old_power_levels.for_user(sender_id);
        let restricted_level = match sender_pl {
            crate::core::events::room::power_levels::UserPowerLevel::Infinite => {
                desired_restricted_level
            }
            crate::core::events::room::power_levels::UserPowerLevel::Int(pl) => {
                desired_restricted_level.min(pl)
            }
        };
        if locked_power_levels_content.events_default < restricted_level
            && sender_pl >= locked_power_levels_content.events_default
        {
            locked_power_levels_content.events_default = restricted_level;
        }
        if locked_power_levels_content.invite < restricted_level
            && sender_pl >= locked_power_levels_content.invite
        {
            locked_power_levels_content.invite = restricted_level;
        }
        let _ = timeline::build_and_append_pdu(
            PduBuilder {
                event_type: TimelineEventType::RoomPowerLevels,
                content: to_raw_value(&locked_power_levels_content)
                    .expect("event is valid, we just created it"),
                state_key: Some("".to_owned()),
                ..Default::default()
            },
            sender_id,
            &room_id,
            &old_version,
            &state_lock,
        )
        .await?;
    }

    if version_rules
        .authorization
        .explicitly_privilege_room_creators
    {
        let creators = new_create_event.creators()?;
        for creator in &creators {
            new_power_levels_event_content.users.remove(creator);
        }
        new_power_levels_event_content.users.remove(sender_id);
        if !old_version_rules
            .authorization
            .explicitly_privilege_room_creators
        {
            let tombstone_pl = new_power_levels_event_content
                .events
                .entry(TimelineEventType::RoomTombstone)
                .or_insert(150);
            if *tombstone_pl <= 100 {
                *tombstone_pl = 150;
            }
        }
    } else if old_power_levels.for_user(sender_id)
        == crate::core::events::room::power_levels::UserPowerLevel::Infinite
        || old_version_rules
            .authorization
            .explicitly_privilege_room_creators
    {
        new_power_levels_event_content
            .users
            .entry(sender_id.to_owned())
            .or_insert(100);
    }
    let _ = timeline::build_and_append_pdu(
        PduBuilder {
            event_type: TimelineEventType::RoomPowerLevels,
            content: to_raw_value(&new_power_levels_event_content)
                .expect("event is valid, we just created it"),
            state_key: Some("".to_owned()),
            ..Default::default()
        },
        sender_id,
        &new_room_id,
        &body.new_version,
        &new_state_lock,
    )
    .await?;

    // Return the replacement room id
    json_ok(UpgradeRoomResBody {
        replacement_room: new_room_id,
    })
}

/// #GET /_matrix/client/r0/publicRooms
/// Lists the public rooms on this server.
///
/// - Rooms are ordered by the number of joined members
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn get_public_rooms(
    _aa: AuthArgs,
    args: PublicRoomsReqArgs,
) -> JsonResult<PublicRoomsResBody> {
    let body = crate::directory::get_public_rooms(
        args.server.as_deref(),
        args.limit,
        args.since.as_deref(),
        &PublicRoomFilter::default(),
        &RoomNetwork::Matrix,
    )
    .await?;
    json_ok(body)
}

/// #POST /_matrix/client/r0/publicRooms
/// Lists the public rooms on this server.
///
/// - Rooms are ordered by the number of joined members
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn get_filtered_public_rooms(
    _aa: AuthArgs,
    server: QueryParam<OwnedServerName, false>,
    args: JsonBody<PublicRoomsFilteredReqBody>,
) -> JsonResult<PublicRoomsResBody> {
    let server = server.into_inner();
    let body = crate::directory::get_public_rooms(
        server.as_deref().or(args.server.as_deref()),
        args.limit,
        args.since.as_deref(),
        &args.filter,
        &args.room_network,
    )
    .await?;
    json_ok(body)
}

// Each initial state event checks out another append fence. Admit a burst
// before any room writes, leaving one coordination slot for ordinary sends
// whenever the pool has more than one connection.
static ROOM_CREATIONS: LazyLock<Semaphore> =
    LazyLock::new(|| creation_gate(data::coordination_status().max_size));

fn creation_gate(capacity: usize) -> Semaphore {
    Semaphore::new(capacity.saturating_sub(1).max(1))
}

async fn admit_creation(
    gate: &Semaphore,
    wait: Duration,
) -> Result<SemaphorePermit<'_>, MatrixError> {
    tokio::time::timeout(wait, gate.acquire())
        .await
        .map(|permit| permit.expect("room creation semaphore is never closed"))
        .map_err(|_| {
            MatrixError::limit_exceeded(
                "Too many concurrent room creations",
                Some(crate::core::error::RetryAfter::Delay(Duration::from_secs(
                    1,
                ))),
            )
        })
}

/// #POST /_matrix/client/r0/createRoom
/// Creates a new room.
///
/// - Room ID is randomly generated
/// - Create alias if room_alias_name is set
/// - Send create event
/// - Join sender user
/// - Send power levels event
/// - Send canonical room alias
/// - Send join rules
/// - Send history visibility
/// - Send guest access
/// - Send events listed in initial state
/// - Send events implied by `name` and `topic`
/// - Send invite events
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn create_room(
    _aa: AuthArgs,
    body: JsonBody<CreateRoomReqBody>,
    depot: &mut Depot,
) -> JsonResult<CreateRoomResBody> {
    let authed = depot.authed_info()?;
    let sender_id = authed.user_id();

    let conf = config::get();
    // let room_version =   conf.default_room_version.clone();
    let room_version = match body.room_version.clone() {
        Some(room_version) => {
            if config::supports_room_version(&room_version) {
                room_version
            } else {
                return Err(MatrixError::unsupported_room_version(
                    "this server does not support that room version",
                )
                .into());
            }
        }
        None => conf.default_room_version.clone(),
    };
    let version_rules = crate::room::get_version_rules(&room_version)?;

    if !conf.allow_room_creation && authed.appservice.is_none() && !authed.is_admin() {
        return Err(MatrixError::forbidden("room creation has been disabled", None).into());
    }

    // Inviting by email or phone number needs an identity server, which this server does not
    // support. Refuse before creating anything rather than create the room and silently drop
    // the invites, and use the same error as the other third-party identifier endpoints.
    if !body.invite_3pid.is_empty() {
        return Err(MatrixError::threepid_denied(
            "Inviting by third-party identifier is not supported",
        )
        .into());
    }

    let creation = admit_creation(
        &ROOM_CREATIONS,
        Duration::from_millis(conf.db.connection_timeout),
    )
    .await?;
    let alias: Option<OwnedRoomAliasId> = if let Some(localpart) = &body.room_alias_name {
        // TODO: Check for invalid characters and maximum length
        let alias = RoomAliasId::parse(format!("#{}:{}", localpart, conf.server_name))
            .map_err(|_| MatrixError::invalid_param("Invalid alias."))?;

        room::alias::check_client_alias_namespace(&alias, authed.appservice()).await?;
        if room::resolve_local_alias(&alias).await.is_ok() {
            return Err(MatrixError::room_in_use("room alias already exists").into());
        }
        room::alias::ensure_can_claim_alias(&alias, sender_id).await?;
        Some(alias)
    } else {
        None
    };

    // Figure out preset. We need it for preset specific events
    let preset = body.preset.clone().unwrap_or(match &body.visibility {
        Visibility::Private => RoomPreset::PrivateChat,
        Visibility::Public => RoomPreset::PublicChat,
        _ => RoomPreset::PrivateChat, // Room visibility should not be custom
    });

    let private = crate::data::room_creation_policy::read()
        .await?
        .effective(conf.private_room_creation);
    let add_encryption = if private {
        private_creation::validate(&body, conf.allow_encryption)?
    } else {
        false
    };

    let (room_id, state_lock) = match version_rules.room_id_format {
        RoomIdFormatVersion::V1 => {
            create_create_event_legacy(sender_id, &body, &room_version, &version_rules).await?
        }
        RoomIdFormatVersion::V2 => {
            create_create_event(sender_id, &body, &preset, &room_version, &version_rules).await?
        }
    };

    // 2. Let the room creator join
    timeline::build_and_append_pdu(
        PduBuilder {
            event_type: TimelineEventType::RoomMember,
            content: to_raw_value(&RoomMemberEventContent {
                membership: MembershipState::Join,
                display_name: crate::data::user::display_name(sender_id)
                    .await
                    .ok()
                    .flatten(),
                avatar_url: crate::data::user::avatar_url(sender_id)
                    .await
                    .ok()
                    .flatten(),
                is_direct: Some(body.is_direct),
                third_party_invite: None,
                blurhash: crate::data::user::blurhash(sender_id).await.ok().flatten(),
                reason: None,
                join_authorized_via_users_server: None,
                #[cfg(feature = "unstable-msc4293")]
                redact_events: false,
                extra_data: Default::default(),
            })
            .expect("event is valid, we just created it"),
            state_key: Some(sender_id.to_string()),
            ..Default::default()
        },
        sender_id,
        &room_id,
        &room_version,
        &state_lock,
    )
    .await?;

    // 3. Power levels
    let mut users = BTreeMap::new();
    if !version_rules
        .authorization
        .explicitly_privilege_room_creators
    {
        users.insert(sender_id.to_owned(), 100);
        if preset == RoomPreset::TrustedPrivateChat {
            for invitee_id in &body.invite {
                if user_is_ignored(sender_id, invitee_id).await
                    || user_is_ignored(invitee_id, sender_id).await
                {
                    continue;
                }
                users.insert(invitee_id.to_owned(), 100);
            }
        }
    }

    let power_levels_content = default_power_levels_content(
        &version_rules.authorization,
        body.preset.as_ref(),
        body.power_level_content_override.as_ref(),
        &body.visibility,
        users,
    )?;

    timeline::build_and_append_pdu(
        PduBuilder {
            event_type: TimelineEventType::RoomPowerLevels,
            content: to_raw_value(&power_levels_content)?,
            state_key: Some("".to_owned()),
            ..Default::default()
        },
        sender_id,
        &room_id,
        &room_version,
        &state_lock,
    )
    .await?;

    // 4. Canonical room alias
    if let Some(room_alias_id) = &alias {
        timeline::build_and_append_pdu(
            PduBuilder {
                event_type: TimelineEventType::RoomCanonicalAlias,
                content: to_raw_value(&RoomCanonicalAliasEventContent {
                    alias: Some(room_alias_id.to_owned()),
                    alt_aliases: vec![],
                })
                .expect("we checked that alias earlier, it must be fine"),
                state_key: Some("".to_owned()),
                ..Default::default()
            },
            sender_id,
            &room_id,
            &room_version,
            &state_lock,
        )
        .await
        .unwrap();
    }

    // 5. Events set by preset
    // 5.1 Join Rules
    timeline::build_and_append_pdu(
        PduBuilder {
            event_type: TimelineEventType::RoomJoinRules,
            content: to_raw_value(&RoomJoinRulesEventContent::new(match preset {
                RoomPreset::PublicChat => JoinRule::Public,
                // according to spec "invite" is the default
                _ => JoinRule::Invite,
            }))
            .expect("event is valid, we just created it"),
            state_key: Some("".to_owned()),
            ..Default::default()
        },
        sender_id,
        &room_id,
        &room_version,
        &state_lock,
    )
    .await?;

    // 5.2 History Visibility
    timeline::build_and_append_pdu(
        PduBuilder {
            event_type: TimelineEventType::RoomHistoryVisibility,
            content: to_raw_value(&RoomHistoryVisibilityEventContent::new(if private {
                HistoryVisibility::Joined
            } else {
                HistoryVisibility::Shared
            }))
            .expect("event is valid, we just created it"),
            state_key: Some("".to_owned()),
            ..Default::default()
        },
        sender_id,
        &room_id,
        &room_version,
        &state_lock,
    )
    .await?;

    // 5.2b Presence sharing hint (MSC4495)
    //
    // Private rooms are where presence is actually wanted -- small groups, DMs -- so they
    // invite clients to offer it; public rooms, whose size is the reason presence is
    // expensive, do not. The event is written either way so a room's stance is explicit
    // rather than resting on the "forbid by default" fallback.
    #[cfg(feature = "unstable-msc4495")]
    {
        use crate::core::events::StaticEventContent;
        use crate::core::events::room::presence_sharing::{
            PresenceSharingHint, RoomPresenceSharingEventContent,
        };

        timeline::build_and_append_pdu(
            PduBuilder {
                event_type: RoomPresenceSharingEventContent::TYPE.into(),
                content: to_raw_value(&RoomPresenceSharingEventContent::new(match preset {
                    RoomPreset::PublicChat => PresenceSharingHint::Forbid,
                    _ => PresenceSharingHint::Suggest,
                }))
                .expect("event is valid, we just created it"),
                state_key: Some("".to_owned()),
                ..Default::default()
            },
            sender_id,
            &room_id,
            &room_version,
            &state_lock,
        )
        .await?;
    }

    // 5.3 Guest Access
    // timeline::build_and_append_pdu(
    //     PduBuilder {
    //         event_type: TimelineEventType::RoomGuestAccess,
    //         content: to_raw_value(&RoomGuestAccessEventContent::new(match preset {
    //             RoomPreset::PublicChat => GuestAccess::Forbidden,
    //             _ => GuestAccess::CanJoin,
    //         }))
    //         .expect("event is valid, we just created it"),
    //         state_key: Some("".to_owned()),
    //         ..Default::default()
    //     },
    //     sender_id,
    //     &room_id,
    //     &state_lock,
    // )?;
    if preset != RoomPreset::PublicChat {
        timeline::build_and_append_pdu(
            PduBuilder {
                event_type: TimelineEventType::RoomGuestAccess,
                content: to_raw_value(&RoomGuestAccessEventContent::new(if private {
                    GuestAccess::Forbidden
                } else {
                    GuestAccess::CanJoin
                }))
                .expect("event is valid, we just created it"),
                state_key: Some("".to_owned()),
                ..Default::default()
            },
            sender_id,
            &room_id,
            &room_version,
            &state_lock,
        )
        .await?;
    }

    if add_encryption {
        timeline::build_and_append_pdu(
            PduBuilder {
                event_type: TimelineEventType::RoomEncryption,
                content: to_raw_value(&json!({"algorithm": "m.megolm.v1.aes-sha2"}))
                    .expect("static encryption event"),
                state_key: Some(String::new()),
                ..Default::default()
            },
            sender_id,
            &room_id,
            &room_version,
            &state_lock,
        )
        .await?;
    }

    // 6. Events listed in initial_state
    for event in &body.initial_state {
        let mut pdu_builder = event.deserialize_as::<PduBuilder>().map_err(|e| {
            warn!("Invalid initial state event: {:?}", e);
            MatrixError::invalid_param("Invalid initial state event.")
        })?;

        // Implicit state key defaults to ""
        pdu_builder.state_key.get_or_insert_with(|| "".to_owned());

        // Silently skip encryption events if they are not allowed
        if pdu_builder.event_type == TimelineEventType::RoomEncryption && !conf.allow_encryption {
            continue;
        }

        timeline::build_and_append_pdu(
            pdu_builder,
            sender_id,
            &room_id,
            &room_version,
            &state_lock,
        )
        .await?;
    }

    // 7. Events implied by name and topic
    if let Some(name) = &body.name {
        timeline::build_and_append_pdu(
            PduBuilder {
                event_type: TimelineEventType::RoomName,
                content: to_raw_value(&RoomNameEventContent::new(name.clone()))
                    .expect("event is valid, we just created it"),
                state_key: Some("".to_owned()),
                ..Default::default()
            },
            sender_id,
            &room_id,
            &room_version,
            &state_lock,
        )
        .await?;
    }

    if let Some(topic) = &body.topic {
        timeline::build_and_append_pdu(
            PduBuilder {
                event_type: TimelineEventType::RoomTopic,
                content: to_raw_value(&RoomTopicEventContent::new(topic.clone()))
                    .expect("event is valid, we just created it"),
                state_key: Some("".to_owned()),
                ..Default::default()
            },
            sender_id,
            &room_id,
            &room_version,
            &state_lock,
        )
        .await?;
    }
    drop(state_lock);
    drop(creation);

    // 8. Events implied by invite (`invite_3pid` was rejected above)
    for user_id in &body.invite {
        if let Err(e) =
            crate::membership::invite_user(sender_id, user_id, &room_id, None, body.is_direct).await
        {
            tracing::error!("Failed to invite user {}: {:?}", user_id, e);
        }
    }

    // Homeserver specific stuff
    if let Some(alias) = alias
        && !room::alias::claim_alias(&room_id, &alias, sender_id).await?
    {
        return Err(MatrixError::room_in_use("room alias already exists").into());
    }

    if body.visibility == Visibility::Public {
        room::directory::set_public(&room_id, true).await?;
    }

    info!("{} created a room", sender_id);
    json_ok(CreateRoomResBody { room_id })
}

async fn create_create_event_legacy(
    sender_id: &UserId,
    body: &CreateRoomReqBody,
    room_version: &RoomVersionId,
    version_rules: &RoomVersionRules,
) -> AppResult<(OwnedRoomId, RoomMutexGuard)> {
    let mut content = match &body.creation_content {
        Some(content) => content
            .deserialize_as::<CanonicalJsonObject>()
            .map_err(|_| MatrixError::bad_json("Invalid creation content"))?,
        None => {
            let content = if version_rules.authorization.use_room_create_sender {
                RoomCreateEventContent::new_v11()
            } else {
                RoomCreateEventContent::new_v1(sender_id.to_owned())
            };
            serde_json::from_str::<CanonicalJsonObject>(
                to_raw_value(&content)
                    .map_err(|_| MatrixError::bad_json("Invalid creation content"))?
                    .get(),
            )
            .map_err(|_| MatrixError::bad_json("Invalid creation content"))?
        }
    };

    if version_rules.authorization.use_room_create_sender {
        content.remove("creator");
    } else {
        content.insert(
            "creator".into(),
            json!(sender_id)
                .try_into()
                .map_err(|_| MatrixError::bad_json("Invalid creation content"))?,
        );
    }
    content.insert(
        "room_version".into(),
        json!(room_version.as_str())
            .try_into()
            .map_err(|_| MatrixError::bad_json("Invalid creation content"))?,
    );

    // Validate creation content before creating the room row.
    let raw_content =
        to_raw_value(&content).map_err(|_| MatrixError::bad_json("Invalid creation content"))?;
    if serde_json::from_str::<CanonicalJsonObject>(raw_content.get()).is_err() {
        return Err(MatrixError::bad_json("Invalid creation content").into());
    }

    let room_id = RoomId::new_v1(&config::get().server_name);
    let state_lock = room::lock_state(&room_id).await;

    // 1. The room create event
    timeline::build_and_append_pdu(
        PduBuilder {
            event_type: TimelineEventType::RoomCreate,
            content: raw_content,
            state_key: Some("".to_owned()),
            ..Default::default()
        },
        sender_id,
        &room_id,
        room_version,
        &state_lock,
    )
    .await?;

    Ok((room_id, state_lock))
}

async fn create_create_event(
    sender_id: &UserId,
    body: &CreateRoomReqBody,
    preset: &RoomPreset,
    room_version: &RoomVersionId,
    version_rules: &RoomVersionRules,
) -> AppResult<(OwnedRoomId, RoomMutexGuard)> {
    let mut create_content = match &body.creation_content {
        Some(content) => {
            let mut content = content
                .deserialize_as::<CanonicalJsonObject>()
                .map_err(|_| MatrixError::bad_json("Invalid creation content"))?;

            if version_rules.authorization.use_room_create_sender {
                content.remove("creator");
            }

            content.insert(
                "room_version".into(),
                json!(room_version.as_str())
                    .try_into()
                    .map_err(|e| MatrixError::bad_json(format!("invalid creation content: {e}")))?,
            );

            content
        }
        None => {
            let content = RoomCreateEventContent::new_v11();

            let mut content = serde_json::from_str::<CanonicalJsonObject>(
                to_raw_value(&content)
                    .map_err(|_| MatrixError::bad_json("Invalid creation content"))?
                    .get(),
            )
            .map_err(|_| MatrixError::bad_json("Invalid creation content"))?;

            content.insert(
                "room_version".into(),
                json!(room_version.as_str())
                    .try_into()
                    .map_err(|_| MatrixError::bad_json("Invalid creation content"))?,
            );
            content
        }
    };

    if version_rules.authorization.additional_room_creators {
        let mut additional_creators = body
            .creation_content
            .as_ref()
            .and_then(|c| c.deserialize_as::<CreationContent>().ok())
            .unwrap_or_default()
            .additional_creators;

        if *preset == RoomPreset::TrustedPrivateChat {
            additional_creators.extend(body.invite.clone());
        }

        additional_creators.sort();
        additional_creators.dedup();
        if !additional_creators.is_empty() {
            create_content.insert(
                "additional_creators".into(),
                json!(additional_creators)
                    .try_into()
                    .map_err(|_| MatrixError::bad_json("Invalid creation content"))?,
            );
        }
    }

    let raw_content = to_raw_value(&create_content)
        .map_err(|_| MatrixError::bad_json("Invalid creation content"))?;

    // 1. The room create event, using a unique non-persisted placeholder room_id until the V2
    // room_id is derived from the signed create event hash inside `PduBuilder::hash_sign`.
    let temp_room_id = OwnedRoomId::try_from(format!("!placehold_{}", Ulid::generate()))
        .expect("placeholder room id should be valid");
    let temp_state_lock = room::lock_state(&temp_room_id).await;
    let create_event = timeline::build_and_append_pdu(
        PduBuilder {
            event_type: TimelineEventType::RoomCreate,
            content: raw_content,
            state_key: Some("".to_owned()),
            ..Default::default()
        },
        sender_id,
        &temp_room_id,
        room_version,
        &temp_state_lock,
    )
    .await?;
    drop(temp_state_lock);

    let state_lock = room::lock_state(&create_event.room_id).await;

    Ok((create_event.room_id.clone(), state_lock))
}

// /// if a room is being created with a custom room ID, run our checks against it
// async fn custom_room_id_check(custom_room_id: &str) -> AppResult<OwnedRoomId> {
//     let conf = crate::config::get();
//     // apply forbidden room alias checks to custom room IDs too
//     if conf.forbidden_alias_names.is_match(custom_room_id) {
//         return Err(MatrixError::unknown("Custom room ID is forbidden.").into());
//     }

//     if custom_room_id.contains(':') {
//         return Err(MatrixError::invalid_param(
//             "Custom room ID contained `:` which is not allowed. Please note that this expects a \
// 			 localpart, not the full room ID.",
//         )
//         .into());
//     } else if custom_room_id.contains(char::is_whitespace) {
//         return Err(MatrixError::invalid_param(
//             "Custom room ID contained spaces which is not valid.",
//         )
//         .into());
//     }

//     let full_room_id = format!("!{custom_room_id}:{}", conf.server_name);

//     let room_id = OwnedRoomId::parse(full_room_id)
//         .inspect(|full_room_id| debug!(?full_room_id, "Full custom room ID"))
//         .inspect_err(|e| {
//             warn!(
//                 ?e,
//                 ?custom_room_id,
//                 "Failed to create room with custom room ID"
//             );
//         })?;

//     // check if room ID doesn't already exist instead of erroring on auth check
//     if room::room_exists(&room_id)? {
//         return Err(
//             MatrixError::room_in_use("Room with that custom room ID already exists").into(),
//         );
//     }

//     Ok(room_id)
// }

/// creates the power_levels_content for the PDU builder
fn default_power_levels_content(
    auth_rules: &AuthorizationRules,
    preset: Option<&RoomPreset>,
    power_level_content_override: Option<&RawJson<RoomPowerLevelsEventContent>>, /* must be raw_json */
    visibility: &Visibility,
    users: BTreeMap<OwnedUserId, i64>,
) -> AppResult<serde_json::Value> {
    let mut power_levels_content = json!(RoomPowerLevelsEventContent {
        users,
        ..RoomPowerLevelsEventContent::new(auth_rules)
    });

    // secure proper defaults of sensitive/dangerous permissions that moderators
    // (power level 50) should not have easy access to
    power_levels_content["events"]["m.room.power_levels"] = json!(100);
    power_levels_content["events"]["m.room.server_acl"] = json!(100);
    if auth_rules.explicitly_privilege_room_creators {
        power_levels_content["events"]["m.room.tombstone"] = json!(150);
    } else {
        power_levels_content["events"]["m.room.tombstone"] = json!(100);
    }

    power_levels_content["events"]["m.room.encryption"] = json!(100);
    power_levels_content["events"]["m.room.history_visibility"] = json!(100);

    // always allow users to respond (not post new) to polls. this is primarily
    // useful in read-only announcement rooms that post a public poll.
    power_levels_content["events"]["org.matrix.msc3381.poll.response"] = json!(0);
    power_levels_content["events"]["m.poll.response"] = json!(0);

    // synapse does this too. clients do not expose these permissions. it prevents
    // default users from calling public rooms, for obvious reasons.
    if *visibility == Visibility::Public {
        power_levels_content["events"]["m.call.invite"] = json!(50);
        power_levels_content["events"]["m.call"] = json!(50);
        power_levels_content["events"]["m.call.member"] = json!(50);
        power_levels_content["events"]["org.matrix.msc3401.call"] = json!(50);
        power_levels_content["events"]["org.matrix.msc3401.call.member"] = json!(50);
    }

    if preset == Some(&RoomPreset::TrustedPrivateChat) || preset == Some(&RoomPreset::PrivateChat) {
        power_levels_content["invite"] = json!(0);
    }

    if let Some(power_level_content_override) = power_level_content_override {
        let JsonValue::Object(json) =
            serde_json::from_str(power_level_content_override.inner().get())
                .map_err(|_| MatrixError::bad_json("invalid power_level_content_override"))?
        else {
            return Err(MatrixError::bad_json("invalid power_level_content_override").into());
        };

        for (key, value) in json {
            power_levels_content[key] = value;
        }
    }

    Ok(power_levels_content)
}

#[cfg(test)]
#[path = "room_upgrade_review_tests.rs"]
mod room_upgrade_review_tests;

#[cfg(test)]
mod creation_tests {
    use super::*;
    use crate::core::error::{ErrorKind, RetryAfter};

    #[tokio::test]
    async fn concurrent_room_creation_leaves_append_capacity_and_recovers() {
        for (pool, capacity) in [(1, 1), (2, 1), (8, 7)] {
            let gate = creation_gate(pool);
            let held = gate.try_acquire_many(capacity).unwrap();
            assert_eq!(gate.available_permits(), 0);
            let error = admit_creation(&gate, Duration::from_millis(1))
                .await
                .unwrap_err();
            assert!(matches!(error.kind, ErrorKind::LimitExceeded {
                retry_after: Some(RetryAfter::Delay(delay))
            } if delay == Duration::from_secs(1)));
            drop(held);
            drop(admit_creation(&gate, Duration::from_secs(1)).await.unwrap());
            assert_eq!(gate.available_permits(), capacity as usize);
        }
    }
}
