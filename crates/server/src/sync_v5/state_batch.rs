//! Read selected fields across current room frames in one snapshot.
use std::collections::{HashMap, HashSet};

use diesel::QueryableByName;
use diesel::sql_types::{Array, Json, Text};
use horme::RunQueryDsl;

use super::*;
use crate::core::events::room::member::RoomMemberEventContent;

#[derive(QueryableByName)]
struct FieldEvent {
    #[diesel(sql_type = Text)]
    room_id: OwnedRoomId,
    #[diesel(sql_type = Text)]
    event_id: OwnedEventId,
    #[diesel(sql_type = Text)]
    state_key: String,
    #[diesel(sql_type = Json)]
    json_data: serde_json::Value,
}

// Walk towards the base frame until the requested field was last changed.
// Replacing a field disposes its old event and appends the new one together.
async fn current_fields(
    rooms: &[&RoomId],
    ty: StateEventType,
    keys: &[&str],
) -> AppResult<Vec<FieldEvent>> {
    if rooms.is_empty() || keys.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<_> = rooms.iter().map(|r| r.as_str()).collect();
    Ok(diesel::sql_query(
        "WITH RECURSIVE fields AS (
            SELECT id, state_key FROM room_state_fields WHERE event_ty = $2 AND state_key = ANY($3)
        ), walk(room_id, field_id, state_key, frame_id, parent_id, added, removed) AS (
            SELECT r.id, f.id, f.state_key, d.frame_id, d.parent_id,
                   palpo_delta_field_sn(d.appended, f.id), palpo_delta_field_sn(d.disposed, f.id)
            FROM rooms r JOIN room_state_deltas d ON d.frame_id = r.state_frame_id AND d.room_id = r.id
            CROSS JOIN fields f WHERE r.id = ANY($1)
            UNION ALL
            SELECT w.room_id, w.field_id, w.state_key, d.frame_id, d.parent_id,
                   palpo_delta_field_sn(d.appended, w.field_id), palpo_delta_field_sn(d.disposed, w.field_id)
            FROM walk w JOIN room_state_deltas d ON d.frame_id = w.parent_id AND d.room_id = w.room_id
            WHERE w.added IS NULL AND w.removed IS NULL
        ) CYCLE frame_id SET cyclic USING path
        SELECT w.room_id, w.state_key, p.event_id, b.json_data FROM walk w
        JOIN event_points p ON p.room_id = w.room_id AND p.event_sn = w.added
        JOIN events e ON e.room_id = w.room_id AND e.id = p.event_id
        JOIN event_datas b ON b.room_id = w.room_id AND b.event_id = p.event_id
        WHERE NOT w.cyclic AND (w.parent_id IS NULL OR w.added IS DISTINCT FROM w.removed)",
    )
    .bind::<Array<Text>, _>(ids)
    .bind::<Text, _>(ty.to_string())
    .bind::<Array<Text>, _>(keys)
    .load(&mut data::db()).await?)
}

pub(super) async fn encrypted_rooms(rooms: &[&RoomId]) -> AppResult<HashSet<OwnedRoomId>> {
    let mut encrypted = HashSet::new();
    let mut missing = Vec::new();
    for &room in rooms {
        if room::ENCRYPTED_ROOM_CACHE.contains(room) {
            encrypted.insert(room.to_owned());
        } else {
            missing.push(room);
        }
    }
    for row in current_fields(&missing, StateEventType::RoomEncryption, &[""]).await? {
        if crate::PduEvent::from_json_value(&row.room_id, &row.event_id, row.json_data).is_ok() {
            room::ENCRYPTED_ROOM_CACHE.insert(row.room_id.clone());
            encrypted.insert(row.room_id);
        }
    }
    Ok(encrypted)
}

pub(super) async fn heroes(room: &RoomId, sender: &UserId) -> AppResult<Vec<SyncRoomHero>> {
    let candidates: Vec<_> = room::get_members_limit(room, 6)
        .await?
        .into_iter()
        .filter(|member| member != sender)
        .take(5)
        .collect();
    let keys: Vec<_> = candidates.iter().map(|user| user.as_str()).collect();
    let members: HashMap<_, _> = current_fields(&[room], StateEventType::RoomMember, &keys)
        .await?
        .into_iter()
        .filter_map(|row| {
            let pdu = crate::PduEvent::from_json_value(&row.room_id, &row.event_id, row.json_data)
                .ok()?;
            Some((
                row.state_key,
                pdu.get_content::<RoomMemberEventContent>().ok()?,
            ))
        })
        .collect();
    Ok(candidates
        .into_iter()
        .filter_map(|user_id| {
            let member = members.get(user_id.as_str())?;
            Some(SyncRoomHero {
                user_id,
                name: member.display_name.clone(),
                avatar: member.avatar_url.clone(),
            })
        })
        .collect())
}

pub(super) async fn member_fields(keys: &[&str]) -> AppResult<HashMap<String, i64>> {
    let ty = StateEventType::RoomMember;
    let mut fields = HashMap::with_capacity(keys.len());
    let mut missing = Vec::new();
    for &key in keys {
        if let Some(id) = state::STATE_FIELD_ID_CACHE.get(&ty, key) {
            fields.insert(key.to_owned(), id);
        } else {
            missing.push(key);
        }
    }
    if !missing.is_empty() {
        let rows = room_state_fields::table
            .filter(room_state_fields::event_ty.eq(&ty))
            .filter(room_state_fields::state_key.eq_any(missing))
            .load::<state::DbRoomStateField>(&mut data::db())
            .await?;
        for row in rows {
            fields.insert(row.state_key.clone(), row.id);
            state::STATE_FIELD_ID_CACHE.insert(ty.clone(), row.state_key.clone(), row.id);
            state::STATE_FIELD_CACHE.insert(row);
        }
    }
    Ok(fields)
}
