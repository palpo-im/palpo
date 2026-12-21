use salvo::extract::*;
use salvo::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::core::client::space::{HierarchyReqArgs, HierarchyResBody};
use crate::core::identifiers::*;
use crate::exts::IsRemoteOrLocal;
use crate::{AuthArgs, DepotExt, JsonResult, MatrixError, admin, json_ok, room};

pub fn router() -> Router {
    Router::new()
        .push(
            Router::with_path("v1")
                .push(
                    Router::with_path("rooms").get(list_rooms).push(
                        Router::with_path("{room_id}")
                            .get(get_room)
                            .push(Router::with_path("hierarchy").get(get_hierarchy))
                            .push(Router::with_path("members").get(get_room_members))
                            .push(Router::with_path("aliases").get(get_local_aliases))
                            .push(Router::with_path("make_room_admin").post(make_room_admin))
                            .push(Router::with_path("state").get(get_room_state))
                            .push(Router::with_path("messages").get(get_room_messages))
                            .push(
                                Router::with_path("block")
                                    .get(get_room_block)
                                    .put(set_room_block),
                            )
                            .push(
                                Router::with_path("forward_extremities")
                                    .get(get_forward_extremities),
                            ),
                    ),
                )
                .push(Router::with_path("purge_history/{room_id}").post(purge_history)),
        )
        .push(
            Router::with_path("v2").push(Router::with_path("rooms/{room_id}").delete(delete_room)),
        )
}

/// Room info response (detailed)
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct RoomInfoResponse {
    pub room_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_alias: Option<String>,
    pub joined_members: u64,
    pub joined_local_members: u64,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encryption: Option<String>,
    pub federatable: bool,
    pub public: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub join_rules: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_access: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_visibility: Option<String>,
    pub state_events: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    pub forgotten: bool,
}

/// Room list response
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct RoomsListResponse {
    pub rooms: Vec<RoomInfoResponse>,
    pub offset: i64,
    pub total_rooms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_batch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_batch: Option<String>,
}

/// Room members response
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct RoomMembersResponse {
    pub members: Vec<String>,
    pub total: u64,
}

/// Room state response
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct RoomStateResponse {
    pub state: Vec<JsonValue>,
}

/// Room messages response
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct RoomMessagesResponse {
    pub chunk: Vec<JsonValue>,
    pub start: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
}

/// Room block status
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize, Deserialize)]
pub struct RoomBlockStatus {
    pub block: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
}

/// Delete room request
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct DeleteRoomReqBody {
    #[serde(default)]
    pub block: bool,
    #[serde(default = "default_purge")]
    pub purge: bool,
}

fn default_purge() -> bool {
    true
}

/// Delete room response
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct DeleteRoomResponse {
    pub kicked_users: Vec<String>,
    pub failed_to_kick_users: Vec<String>,
    pub local_aliases: Vec<String>,
    pub new_room_id: Option<String>,
}

/// Forward extremities response
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct ForwardExtremitiesResponse {
    pub count: u64,
    pub results: Vec<ForwardExtremity>,
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct ForwardExtremity {
    pub event_id: String,
    pub state_group: Option<i64>,
    pub depth: i64,
    pub received_ts: i64,
}

async fn get_detailed_room_info(room_id: &RoomId) -> RoomInfoResponse {
    let basic_info = admin::get_room_info(room_id).await;

    let version = room::get_version(room_id)
        .await
        .map(|v| v.to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    let creator = room::get_create(room_id)
        .await
        .ok()
        .and_then(|c| c.creator().ok().map(|u| u.to_string()));

    let canonical_alias = room::get_canonical_alias(room_id)
        .await
        .ok()
        .flatten()
        .map(|a| a.to_string());

    let encryption = room::get_encryption(room_id)
        .await
        .ok()
        .map(|e| e.to_string());

    let join_rules = room::get_join_rule(room_id)
        .await
        .ok()
        .map(|r| format!("{:?}", r).to_lowercase());

    let history_visibility = room::get_history_visibility(room_id)
        .await
        .ok()
        .map(|h| format!("{:?}", h).to_lowercase());

    let topic = room::get_topic(room_id).await.ok();

    let avatar = room::get_avatar_url(room_id)
        .await
        .ok()
        .flatten()
        .map(|u| u.to_string());

    let room_type = room::get_room_type(room_id)
        .await
        .ok()
        .flatten()
        .map(|t| t.to_string());

    let joined_local_members = room::local_users_in_room(room_id)
        .await
        .map(|u| u.len() as u64)
        .unwrap_or(0);

    let state_events = match room::get_current_frame_id(room_id).await.ok().flatten() {
        Some(frame_id) => room::state::get_full_state_ids(frame_id)
            .await
            .map(|s| s.len() as u64)
            .unwrap_or(0),
        None => 0,
    };

    let guest_access = room::guest_can_join(room_id).await;

    let is_public = crate::data::room::is_public(room_id).await.unwrap_or(false);

    RoomInfoResponse {
        room_id: room_id.to_string(),
        name: Some(basic_info.name).filter(|n| !n.is_empty()),
        canonical_alias,
        joined_members: basic_info.joined_members,
        joined_local_members,
        version,
        creator,
        encryption,
        federatable: true,
        public: is_public,
        join_rules,
        guest_access: Some(
            if guest_access {
                "can_join"
            } else {
                "forbidden"
            }
            .to_string(),
        ),
        history_visibility,
        state_events,
        room_type,
        topic,
        avatar,
        forgotten: false,
    }
}

/// List all rooms
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn list_rooms(
    from: QueryParam<i64, false>,
    limit: QueryParam<i64, false>,
    order_by: QueryParam<String, false>,
    dir: QueryParam<String, false>,
    search_term: QueryParam<String, false>,
    public: QueryParam<bool, false>,
    encrypted: QueryParam<bool, false>,
) -> JsonResult<RoomsListResponse> {
    let offset = from.into_inner().unwrap_or(0).max(0);
    let limit = limit.into_inner().unwrap_or(100).clamp(1, 1000);
    let search_term = search_term.into_inner();
    let dir = dir.into_inner().unwrap_or_else(|| "f".to_string());
    let order_by_field = order_by.into_inner().unwrap_or_else(|| "name".to_string());

    let all_rooms = crate::room::all_room_ids().await?;

    let mut rooms: Vec<RoomInfoResponse> = Vec::with_capacity(all_rooms.len());
    for room_id in &all_rooms {
        rooms.push(get_detailed_room_info(room_id).await);
    }

    json_ok(filter_room_page(
        rooms,
        offset,
        limit,
        &order_by_field,
        &dir,
        search_term.as_deref(),
        RoomFilters {
            public: public.into_inner(),
            encrypted: encrypted.into_inner(),
        },
    ))
}

// Filtering must precede both the total and the page slice. A client-side
// filter of one page can hide matching rooms on later pages and reports an unfiltered total.
#[derive(Default)]
struct RoomFilters {
    public: Option<bool>,
    encrypted: Option<bool>,
}

fn filter_room_page(
    mut rooms: Vec<RoomInfoResponse>,
    offset: i64,
    limit: i64,
    order_by_field: &str,
    dir: &str,
    search_term: Option<&str>,
    filters: RoomFilters,
) -> RoomsListResponse {
    rooms.retain(|room| {
        filters.public.is_none_or(|value| room.public == value)
            && filters
                .encrypted
                .is_none_or(|value| room.encryption.is_some() == value)
    });
    // Filter by search term
    if let Some(term) = search_term {
        let term_lower = term.to_lowercase();
        rooms.retain(|r| {
            r.room_id.to_lowercase().contains(&term_lower)
                || r.name
                    .as_ref()
                    .is_some_and(|n| n.to_lowercase().contains(&term_lower))
                || r.canonical_alias
                    .as_ref()
                    .is_some_and(|a| a.to_lowercase().contains(&term_lower))
        });
    }

    // Sort rooms
    match order_by_field {
        "joined_members" => rooms.sort_by_key(|r| r.joined_members),
        "joined_local_members" => rooms.sort_by_key(|r| r.joined_local_members),
        "version" => rooms.sort_by(|a, b| a.version.cmp(&b.version)),
        "creator" => rooms.sort_by(|a, b| a.creator.cmp(&b.creator)),
        "canonical_alias" => rooms.sort_by(|a, b| a.canonical_alias.cmp(&b.canonical_alias)),
        "state_events" => rooms.sort_by_key(|r| r.state_events),
        "room_type" => rooms.sort_by(|a, b| a.room_type.cmp(&b.room_type)),
        _ => rooms.sort_by(|a, b| a.name.cmp(&b.name)),
    }

    if dir == "b" {
        rooms.reverse();
    }

    let total_rooms = rooms.len() as i64;

    let rooms: Vec<RoomInfoResponse> = rooms
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .collect();

    let next_batch = if (offset + rooms.len() as i64) < total_rooms {
        Some((offset + rooms.len() as i64).to_string())
    } else {
        None
    };

    let prev_batch = if offset > 0 {
        Some((offset - limit).max(0).to_string())
    } else {
        None
    };

    RoomsListResponse {
        rooms,
        offset,
        total_rooms,
        next_batch,
        prev_batch,
    }
}

/// Get room details
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_room(room_id: PathParam<OwnedRoomId>) -> JsonResult<RoomInfoResponse> {
    let room_id = room_id.into_inner();

    if !room::room_exists(&room_id).await? {
        return Err(MatrixError::not_found("Room not found").into());
    }

    json_ok(get_detailed_room_info(&room_id).await)
}

/// Get room hierarchy
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_hierarchy(
    _aa: AuthArgs,
    args: HierarchyReqArgs,
    depot: &mut Depot,
) -> JsonResult<HierarchyResBody> {
    let authed = depot.authed_info()?;
    let res_body = crate::room::space::get_room_hierarchy(authed.user_id(), &args).await?;
    json_ok(res_body)
}

/// List directory mappings, independently of preferred aliases and room membership.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_local_aliases(room_id: PathParam<OwnedRoomId>) -> JsonResult<JsonValue> {
    if !room::room_exists(&room_id).await? {
        return Err(MatrixError::not_found("Room not found").into());
    }
    let mut aliases = room::local_aliases_for_room(&room_id).await?;
    aliases.sort();
    json_ok(serde_json::json!({"aliases":aliases}))
}

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MakeRoomAdminBody {
    pub user_id: OwnedUserId,
}

/// Promote an existing member using a joined local actor with actual room authority.
/// Server-admin authentication does not bypass Matrix event authorization or invent
/// an unavailable remote signer. Rooms with no suitable local actor fail explicitly.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn make_room_admin(
    room_id: PathParam<OwnedRoomId>,
    body: JsonBody<MakeRoomAdminBody>,
) -> JsonResult<JsonValue> {
    use crate::core::events::StateEventType;
    use crate::core::events::room::power_levels::{RoomPowerLevels, RoomPowerLevelsEventContent};
    let room_id = room_id.into_inner();
    let target = &body.user_id;
    let lock = room::lock_state(&room_id).await;
    let create = room::get_create(&room_id).await?;
    let version = create.room_version()?;
    let rules = room::get_version_rules(&version)?;
    if !room::user::is_joined(target, &room_id).await? {
        return Err(MatrixError::invalid_param("Target must already be joined to the room").into());
    }
    let event = match room::get_state(&room_id, &StateEventType::RoomPowerLevels, "", None).await {
        Ok(event) => Some(event),
        Err(error) if error.is_not_found() => None,
        Err(error) => return Err(error),
    };
    let content = event
        .as_ref()
        .map(|event| event.get_content::<RoomPowerLevelsEventContent>())
        .transpose()?;
    let powers = RoomPowerLevels::new(content.into(), &rules.authorization, create.creators()?);
    let required = 100
        .max(powers.state_default)
        .max(powers.for_state(StateEventType::RoomPowerLevels));
    if powers.for_user(target) >= required {
        return json_ok(serde_json::json!({"user_id":target,"already_admin":true}));
    }
    let mut actors = room::local_users_in_room(&room_id).await?;
    actors.sort_by_key(|actor| std::cmp::Reverse(powers.for_user(actor)));
    let actor = actors
        .into_iter()
        .find(|actor| {
            powers.for_user(actor) >= required
                && powers.user_can_change_user_power_level(actor, target)
        })
        .ok_or_else(|| {
            MatrixError::forbidden("No joined local user can grant room administration", None)
        })?;
    let mut content: JsonValue = match event {
        Some(event) => serde_json::from_str(event.content.get())?,
        None => serde_json::to_value(
            RoomPowerLevelsEventContent::try_from(powers)
                .map_err(|_| MatrixError::invalid_param("Invalid room power levels"))?,
        )?,
    };
    if content.get("users").is_none() {
        content["users"] = serde_json::json!({});
    }
    content["users"][target.as_str()] = serde_json::json!(required);
    let event = room::timeline::build_and_append_pdu(
        crate::event::PduBuilder {
            event_type: StateEventType::RoomPowerLevels.to_string().into(),
            content: serde_json::value::to_raw_value(&content)?,
            state_key: Some(String::new()),
            ..Default::default()
        },
        &actor,
        &room_id,
        &version,
        &lock,
    )
    .await?;
    json_ok(
        serde_json::json!({"user_id":target,"power_level":required,"event_id":event.event_id,"sender":actor}),
    )
}

/// Get room members
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_room_members(
    room_id: PathParam<OwnedRoomId>,
    from: QueryParam<i64, false>,
    limit: QueryParam<i64, false>,
) -> JsonResult<RoomMembersResponse> {
    use diesel::prelude::*;
    use horme::RunQueryDsl;

    use crate::data::schema::room_users;
    let offset = from.into_inner().unwrap_or(0);
    let limit = limit.into_inner();
    if offset < 0 || limit.is_some_and(|limit| !(1..=1000).contains(&limit)) {
        return Err(MatrixError::invalid_param(
            "from must be non-negative and limit must be 1..1000",
        )
        .into());
    }
    let room_id = room_id.into_inner();

    if !room::room_exists(&room_id).await? {
        return Err(MatrixError::not_found("Room not found").into());
    }

    let total = room_users::table
        .filter(room_users::room_id.eq(&room_id))
        .count()
        .get_result::<i64>(&mut crate::data::db())
        .await? as u64;
    let members = room_users::table
        .filter(room_users::room_id.eq(&room_id))
        .order((room_users::user_id.asc(), room_users::id.asc()))
        .offset(offset)
        .limit(limit.unwrap_or(i64::MAX))
        .select(room_users::user_id)
        .load::<OwnedUserId>(&mut crate::data::db())
        .await?
        .into_iter()
        .map(|user| user.to_string())
        .collect();
    json_ok(RoomMembersResponse { members, total })
}

/// Get room state
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_room_state(room_id: PathParam<OwnedRoomId>) -> JsonResult<RoomStateResponse> {
    let room_id = room_id.into_inner();

    if !room::room_exists(&room_id).await? {
        return Err(MatrixError::not_found("Room not found").into());
    }

    let frame_id = room::get_current_frame_id(&room_id)
        .await?
        .ok_or_else(|| MatrixError::not_found("Room has no state"))?;

    let state_map = room::state::get_full_state(frame_id).await?;

    let state: Vec<JsonValue> = state_map
        .values()
        .filter_map(|pdu| serde_json::to_value(pdu).ok())
        .collect();

    json_ok(RoomStateResponse { state })
}

/// Get room messages
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_room_messages(
    room_id: PathParam<OwnedRoomId>,
    from: QueryParam<String, false>,
    limit: QueryParam<i64, false>,
    dir: QueryParam<String, false>,
) -> JsonResult<RoomMessagesResponse> {
    let room_id = room_id.into_inner();
    let from_token = from.into_inner();
    let limit = limit.into_inner().unwrap_or(10).clamp(1, 1000);
    let dir = dir.into_inner().unwrap_or_else(|| "b".to_string()); // Default backward like Synapse

    if !room::room_exists(&room_id).await? {
        return Err(MatrixError::not_found("Room not found").into());
    }

    let backward = dir == "b";

    // Parse from_sn from token, or use appropriate default based on direction
    let from_sn: Option<i64> = from_token
        .as_ref()
        .and_then(|t| t.strip_prefix("sn_"))
        .and_then(|s| s.parse().ok());

    let db_events =
        crate::data::room::timeline::get_pdus_by_room(&room_id, from_sn, limit, backward).await?;

    // Get actual PDU content from event_datas
    let mut chunk: Vec<JsonValue> = Vec::new();
    for e in &db_events {
        if let Ok(pdu) = room::timeline::get_pdu(&e.id).await
            && let Ok(value) = serde_json::to_value(&pdu.pdu)
        {
            chunk.push(value);
        }
    }

    let start = from_token.unwrap_or_else(|| {
        db_events
            .first()
            .map(|e| format!("sn_{}", e.sn))
            .unwrap_or_else(|| "sn_0".to_string())
    });
    let end = db_events.last().map(|e| format!("sn_{}", e.sn));

    json_ok(RoomMessagesResponse { chunk, start, end })
}

/// Get room block status
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_room_block(room_id: PathParam<OwnedRoomId>) -> JsonResult<RoomBlockStatus> {
    let room_id = room_id.into_inner();
    let blocked = crate::data::room::is_banned(&room_id).await?;

    json_ok(RoomBlockStatus {
        block: blocked,
        user_id: None,
    })
}

/// Set room block status
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn set_room_block(
    room_id: PathParam<OwnedRoomId>,
    body: JsonBody<RoomBlockStatus>,
) -> JsonResult<RoomBlockStatus> {
    let room_id = room_id.into_inner();
    let body = body.into_inner();

    room::ban_room(&room_id, body.block).await?;

    json_ok(RoomBlockStatus {
        block: body.block,
        user_id: None,
    })
}

/// Delete room (v2)
///
/// Disable admission, publish local member departures, remove local aliases, then
/// optionally purge non-state history. Errors propagate; a retry resumes from the
/// remaining members/aliases rather than reporting unfinished work as successful.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn delete_room(
    room_id: PathParam<OwnedRoomId>,
    body: JsonBody<DeleteRoomReqBody>,
) -> JsonResult<DeleteRoomResponse> {
    let room_id = room_id.into_inner();
    let body = body.into_inner();

    if !room::room_exists(&room_id).await? {
        return Err(MatrixError::not_found("Room not found").into());
    }

    let members = room::local_users_in_room(&room_id).await?;
    let mut kicked_users = Vec::new();

    let snapshots = crate::data::room::alias_snapshots_for_room(&room_id).await?;
    let local_aliases: Vec<String> = snapshots.iter().map(|a| a.alias_id.to_string()).collect();

    if body.block {
        room::ban_room(&room_id, true).await?;
    }

    // Disable ordinary admission before publishing departures.
    room::disable_room(&room_id, true).await?;

    for member in members
        .iter()
        .filter(|member| member.server_name().is_local())
    {
        crate::membership::leave_room(
            member,
            &room_id,
            Some("Room deleted by administrator".into()),
        )
        .await?;
        kicked_users.push(member.to_string());
    }
    for expected in snapshots {
        if !crate::data::room::remove_alias(&expected).await?
            && crate::data::room::get_alias(&expected.alias_id)
                .await?
                .is_some_and(|current| current.room_id == room_id)
        {
            return Err(room::alias::alias_conflict(
                "Room alias changed during room deletion; retry",
            ));
        }
    }
    if body.purge {
        crate::data::room::timeline::purge_room_history(&room_id, i64::MAX).await?;
    }

    json_ok(DeleteRoomResponse {
        kicked_users,
        failed_to_kick_users: Vec::new(),
        local_aliases,
        new_room_id: None,
    })
}

/// Purge history request
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Deserialize)]
pub struct PurgeHistoryReqBody {
    #[serde(default)]
    pub purge_up_to_ts: Option<i64>,
    #[serde(default)]
    pub purge_up_to_event_id: Option<String>,
}

/// Purge history response
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Serialize)]
pub struct PurgeHistoryResponse {
    pub purge_id: String,
    pub deleted_events: i64,
}

/// Purge room history before a given timestamp or event
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn purge_history(
    room_id: PathParam<OwnedRoomId>,
    body: JsonBody<PurgeHistoryReqBody>,
) -> JsonResult<PurgeHistoryResponse> {
    let room_id = room_id.into_inner();
    let body = body.into_inner();

    if !room::room_exists(&room_id).await? {
        return Err(MatrixError::not_found("Room not found").into());
    }

    let before_ts = if let Some(ts) = body.purge_up_to_ts {
        ts
    } else if let Some(ref event_id) = body.purge_up_to_event_id {
        let event_id = <&EventId>::try_from(event_id.as_str())
            .map_err(|_| MatrixError::invalid_param("Invalid event_id"))?;
        let sn_pdu = room::timeline::get_pdu(event_id)
            .await
            .map_err(|_| MatrixError::not_found("Event not found"))?;
        sn_pdu.pdu.origin_server_ts.get() as i64
    } else {
        return Err(MatrixError::missing_param(
            "Must provide purge_up_to_ts or purge_up_to_event_id",
        )
        .into());
    };

    let deleted_events =
        crate::data::room::timeline::purge_room_history(&room_id, before_ts).await?;

    let purge_id = format!("{}_{}", room_id, jiff::Timestamp::now().as_millisecond());

    json_ok(PurgeHistoryResponse {
        purge_id,
        deleted_events,
    })
}

/// Get forward extremities
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub async fn get_forward_extremities(
    room_id: PathParam<OwnedRoomId>,
) -> JsonResult<ForwardExtremitiesResponse> {
    let room_id = room_id.into_inner();

    if !room::room_exists(&room_id).await? {
        return Err(MatrixError::not_found("Room not found").into());
    }

    let extremities = room::state::get_forward_extremities(&room_id).await?;

    let mut results: Vec<ForwardExtremity> = Vec::new();
    for event_id in extremities {
        if let Ok(pdu) = room::timeline::get_pdu(&event_id).await {
            results.push(ForwardExtremity {
                event_id: event_id.to_string(),
                state_group: None,
                depth: pdu.depth as i64,
                received_ts: pdu.origin_server_ts.get() as i64,
            });
        }
    }

    json_ok(ForwardExtremitiesResponse {
        count: results.len() as u64,
        results,
    })
}

#[cfg(test)]
mod room_filter_tests {
    use super::*;

    fn fixture() -> Vec<RoomInfoResponse> {
        (0..7)
            .map(|n| RoomInfoResponse {
                room_id: format!("!filter-{n}:example.test"),
                name: Some(format!("Room {n}")),
                canonical_alias: None,
                joined_members: n,
                joined_local_members: n,
                version: "10".into(),
                creator: None,
                encryption: (n % 2 == 1).then(|| "m.megolm.v1.aes-sha2".into()),
                federatable: true,
                public: n % 2 == 0,
                join_rules: None,
                guest_access: None,
                history_visibility: None,
                state_events: 0,
                room_type: None,
                topic: None,
                avatar: None,
                forgotten: false,
            })
            .collect()
    }

    #[test]
    fn room_filters_apply_before_count_sort_and_pagination() {
        let first = filter_room_page(
            fixture(),
            0,
            2,
            "name",
            "f",
            None,
            RoomFilters {
                encrypted: Some(true),
                ..Default::default()
            },
        );
        assert_eq!(first.total_rooms, 3);
        assert_eq!(
            first
                .rooms
                .iter()
                .map(|r| r.name.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["Room 1", "Room 3"]
        );
        assert_eq!(first.next_batch.as_deref(), Some("2"));
        assert_eq!(first.prev_batch, None);
        let second = filter_room_page(
            fixture(),
            2,
            2,
            "name",
            "f",
            None,
            RoomFilters {
                encrypted: Some(true),
                ..Default::default()
            },
        );
        assert_eq!(second.total_rooms, 3);
        assert_eq!(second.rooms.len(), 1);
        assert_eq!(second.rooms[0].name.as_deref(), Some("Room 5"));
        assert_eq!(second.next_batch, None);
        assert_eq!(second.prev_batch.as_deref(), Some("0"));
    }

    #[test]
    fn room_filters_combine_with_search_visibility_and_sort() {
        let all = filter_room_page(fixture(), 0, 25, "name", "f", None, RoomFilters::default());
        assert_eq!(all.total_rooms, 7);
        for (public, count) in [(true, 4), (false, 3)] {
            let result = filter_room_page(
                fixture(),
                0,
                25,
                "joined_members",
                "b",
                None,
                RoomFilters {
                    public: Some(public),
                    ..Default::default()
                },
            );
            assert_eq!(result.total_rooms, count);
            assert!(result.rooms.iter().all(|r| r.public == public));
            assert!(
                result
                    .rooms
                    .windows(2)
                    .all(|w| w[0].joined_members > w[1].joined_members)
            );
        }
        let found = filter_room_page(
            fixture(),
            0,
            25,
            "name",
            "f",
            Some("ROOM 5"),
            RoomFilters {
                public: Some(false),
                encrypted: Some(true),
            },
        );
        assert_eq!(found.total_rooms, 1);
        assert_eq!(found.rooms.len(), 1);
        let empty = filter_room_page(
            fixture(),
            0,
            25,
            "name",
            "f",
            None,
            RoomFilters {
                public: Some(true),
                encrypted: Some(true),
            },
        );
        assert_eq!(empty.total_rooms, 0);
        assert!(empty.rooms.is_empty());
        assert_eq!(empty.next_batch, None);
        let plaintext = filter_room_page(
            fixture(),
            0,
            25,
            "name",
            "f",
            None,
            RoomFilters {
                encrypted: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(plaintext.total_rooms, 4);
    }
}
