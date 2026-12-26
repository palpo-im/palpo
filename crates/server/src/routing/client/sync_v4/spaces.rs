//! Direct space children shared by the lists in one sync computation.
use diesel::sql_types::Array;
use tokio::sync::OnceCell;

use super::*;
use crate::data::schema::{event_points, room_state_fields};

type Children = BTreeMap<OwnedRoomId, BTreeSet<String>>;

pub(super) struct SpaceFilter<'a> {
    body: &'a v4::SyncEventsReqBody,
    rooms: &'a [MemberRoom],
    children: OnceCell<Children>,
}

#[derive(QueryableByName)]
struct JoinedSpace {
    #[diesel(sql_type = Text)]
    room_id: OwnedRoomId,
    #[diesel(sql_type = BigInt)]
    frame_id: i64,
}

impl<'a> SpaceFilter<'a> {
    pub(super) fn new(body: &'a v4::SyncEventsReqBody, rooms: &'a [MemberRoom]) -> Self {
        Self {
            body,
            rooms,
            children: OnceCell::new(),
        }
    }

    pub(super) async fn matches(
        &self,
        user: &UserId,
        spaces: &[OwnedRoomId],
        room: &RoomId,
    ) -> AppResult<bool> {
        let children = self.children.get_or_try_init(|| self.load(user)).await?;
        Ok(spaces.iter().any(|space| {
            children
                .get(space)
                .is_some_and(|ids| ids.contains(room.as_str()))
        }))
    }

    async fn load(&self, user: &UserId) -> AppResult<Children> {
        let ids: BTreeSet<_> = self
            .body
            .lists
            .values()
            .flat_map(|list| list.filters.spaces.iter().map(|id| id.as_str()))
            .collect();
        // Match is_joined's latest row and get_frame_id(None) in one snapshot.
        // Check membership after DISTINCT ON so a past join grants no access.
        let joined = diesel::sql_query(
            "WITH space_memberships AS (
                SELECT DISTINCT ON (room_id) room_id, membership FROM room_users
                WHERE user_id=$1 AND room_id=ANY($2) ORDER BY room_id,id DESC
             )
             SELECT m.room_id, r.state_frame_id AS frame_id
             FROM space_memberships m JOIN rooms r ON r.id=m.room_id
             WHERE m.membership='join' AND r.state_frame_id IS NOT NULL",
        )
        .bind::<Text, _>(user)
        .bind::<Array<Text>, _>(ids.into_iter().collect::<Vec<_>>())
        .load::<JoinedSpace>(&mut data::db())
        .await?;
        let mut children = Children::new();
        if joined.is_empty() {
            return Ok(children);
        }
        let fields = room_state_fields::table
            .filter(room_state_fields::event_ty.eq(StateEventType::SpaceChild.to_string()))
            .filter(
                room_state_fields::state_key.eq_any(self.rooms.iter().map(|m| m.room_id.as_str())),
            )
            .select(room_state_fields::id)
            .load::<i64>(&mut data::db())
            .await?;
        for space in joined {
            let layers = room::state::load_frame_info_arc(space.frame_id).await?;
            let frame = &layers.last().expect("at least one frame").full_state;
            let sns: Vec<_> = fields
                .iter()
                .filter_map(|&field| room::state::find_compressed_event(frame, field))
                .map(|event| event.event_sn())
                .collect();
            if sns.is_empty() {
                continue;
            }
            let events = event_points::table
                .filter(event_points::room_id.eq(&space.room_id))
                .filter(event_points::event_sn.eq_any(sns))
                .select(event_points::event_id)
                .load::<OwnedEventId>(&mut data::db())
                .await?;
            let mut active = BTreeSet::new();
            for pdu in room::timeline::get_pdus(&events).await? {
                if let Some(key) = &pdu.state_key
                    && pdu.get_content::<serde_json::Value>()?["via"]
                        .as_array()
                        .is_some_and(|a| !a.is_empty())
                {
                    active.insert(key.clone());
                }
            }
            children.insert(space.room_id, active);
        }
        Ok(children)
    }
}
