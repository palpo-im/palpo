use std::fmt::Debug;

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use palpo_core::push::PusherIds;

use crate::core::UnixMillis;
use crate::core::events::AnySyncTimelineEvent;
use crate::core::events::room::power_levels::RoomPowerLevels;
use crate::core::identifiers::*;
use crate::core::push::{
    Action, FlattenedJson, PushConditionPowerLevelsCtx, PushConditionRoomCtx, Pusher, PusherKind,
    Ruleset,
};
use crate::core::serde::{JsonValue, RawJson};
use crate::schema::*;
use crate::{DataError, DataResult};

#[derive(Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = user_pushers)]
pub struct DbPusher {
    pub id: i64,

    pub user_id: OwnedUserId,
    pub kind: String,
    pub app_id: String,
    pub app_display_name: String,
    pub device_id: OwnedDeviceId,
    pub device_display_name: String,
    pub access_token_id: Option<i64>,
    pub profile_tag: Option<String>,
    pub pushkey: String,
    pub lang: String,
    pub data: JsonValue,
    pub enabled: bool,
    pub last_stream_ordering: Option<i64>,
    pub last_success: Option<i64>,
    pub failing_since: Option<i64>,
    pub created_at: UnixMillis,
}
#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = user_pushers)]
pub struct NewDbPusher {
    pub user_id: OwnedUserId,
    pub kind: String,
    pub app_id: String,
    pub app_display_name: String,
    pub device_id: OwnedDeviceId,
    pub device_display_name: String,
    pub access_token_id: Option<i64>,
    pub profile_tag: Option<String>,
    pub pushkey: String,
    pub lang: String,
    pub data: JsonValue,
    pub enabled: bool,
    pub created_at: UnixMillis,
}
impl TryInto<Pusher> for DbPusher {
    type Error = DataError;
    fn try_into(self) -> DataResult<Pusher> {
        let Self {
            profile_tag,
            kind,
            app_id,
            app_display_name,
            device_display_name,
            pushkey,
            lang,
            data,
            ..
        } = self;
        Ok(Pusher {
            ids: PusherIds { app_id, pushkey },
            profile_tag,
            kind: PusherKind::try_new(&kind, data)?,
            app_display_name,
            device_display_name,
            lang,
        })
    }
}

pub async fn get_pusher(user_id: &UserId, pushkey: &str) -> DataResult<Option<Pusher>> {
    get_pusher_registration(user_id, pushkey)
        .await?
        .map(TryInto::try_into)
        .transpose()
}

/// Keep the row identity and raw gateway data alongside a delivery attempt so
/// a delayed rejection cannot remove a registration replaced while in flight.
pub async fn get_pusher_registration(
    user_id: &UserId,
    pushkey: &str,
) -> DataResult<Option<DbPusher>> {
    let pusher = user_pushers::table
        .filter(user_pushers::user_id.eq(user_id))
        .filter(user_pushers::pushkey.eq(pushkey))
        .order_by(user_pushers::id.desc())
        .first::<DbPusher>(&mut crate::db())
        .await
        .optional()?;
    Ok(pusher)
}

pub async fn get_pushers(user_id: &UserId) -> DataResult<Vec<DbPusher>> {
    user_pushers::table
        .filter(user_pushers::user_id.eq(user_id))
        .order_by(user_pushers::id.desc())
        .load::<DbPusher>(&mut crate::db())
        .await
        .map_err(Into::into)
}

/// Evaluates `ruleset` for `pdu` on behalf of `user`.
///
/// `member_count` is the number of joined members in the room, which the
/// `room_member_count` condition is matched against (the default
/// `.m.rule.room_one_to_one` rules, for instance, match when it is 2).
pub async fn get_actions<'a>(
    user: &UserId,
    ruleset: &'a Ruleset,
    power_levels: &RoomPowerLevels,
    pdu: &RawJson<AnySyncTimelineEvent>,
    room_id: &RoomId,
    member_count: u64,
) -> DataResult<&'a [Action]> {
    let event = FlattenedJson::from_raw(pdu);
    if event
        .get_str("sender")
        .is_some_and(|sender| sender == user.as_str())
    {
        return Ok(&[]);
    }
    let power_levels = PushConditionPowerLevelsCtx {
        users: power_levels.users.clone(),
        users_default: power_levels.users_default,
        notifications: power_levels.notifications.clone(),
        rules: power_levels.rules.clone(),
    };
    get_actions_flattened(user, ruleset, &power_levels, &event, room_id, member_count).await
}

/// Evaluates `ruleset` for a pre-flattened `pdu` on behalf of `user`.
pub async fn get_actions_flattened<'a>(
    user: &UserId,
    ruleset: &'a Ruleset,
    power_levels: &PushConditionPowerLevelsCtx,
    pdu: &FlattenedJson,
    room_id: &RoomId,
    member_count: u64,
) -> DataResult<&'a [Action]> {
    if pdu
        .get_str("sender")
        .is_some_and(|sender| sender == user.as_str())
    {
        return Ok(&[]);
    }
    let display_name = crate::user::display_name(user)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| user.localpart().to_owned());
    let mut ctx = PushConditionRoomCtx::new(
        room_id.to_owned(),
        member_count,
        user.to_owned(),
        display_name,
    );
    ctx.power_levels = Some(power_levels.clone());
    #[cfg(feature = "unstable-msc4563")]
    {
        use palpo_core::events::direct::DirectEventContent;

        ctx.is_direct =
            match crate::user::get_global_data::<DirectEventContent>(user, "m.direct").await {
                Ok(Some(direct)) => direct.0.values().flatten().any(|id| id == room_id),
                Ok(None) | Err(DataError::SerdeJson(_)) => false,
                Err(error) => return Err(error),
            };
    }

    Ok(ruleset.get_actions_flattened(pdu, &ctx).await)
}

pub async fn get_push_keys(user_id: &UserId) -> DataResult<Vec<String>> {
    user_pushers::table
        .filter(user_pushers::user_id.eq(user_id))
        .select(user_pushers::pushkey)
        .load::<String>(&mut crate::db())
        .await
        .map_err(Into::into)
}

pub async fn delete_user_pushers(user_id: &UserId) -> DataResult<()> {
    diesel::delete(user_pushers::table.filter(user_pushers::user_id.eq(user_id)))
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

pub async fn delete_device_pushers(user_id: &UserId, device_id: &DeviceId) -> DataResult<()> {
    diesel::delete(
        user_pushers::table
            .filter(user_pushers::user_id.eq(user_id))
            .filter(user_pushers::device_id.eq(device_id)),
    )
    .execute(&mut crate::db())
    .await?;
    Ok(())
}

/// Remove the pusher identified by `(user_id, app_id, pushkey)`.
pub async fn delete_pusher(user_id: &UserId, app_id: &str, pushkey: &str) -> DataResult<()> {
    diesel::delete(
        user_pushers::table
            .filter(user_pushers::user_id.eq(user_id))
            .filter(user_pushers::pushkey.eq(pushkey))
            .filter(user_pushers::app_id.eq(app_id)),
    )
    .execute(&mut crate::db())
    .await?;
    Ok(())
}

/// Acknowledge only the exact registration that was sent to the gateway.
/// `set_pusher` replaces rows, so the id fences even an ABA URL change; raw
/// JSON comparison also protects against an in-place gateway-data update.
pub async fn delete_rejected_pusher(registration: &DbPusher) -> DataResult<()> {
    diesel::delete(
        user_pushers::table
            .filter(user_pushers::id.eq(registration.id))
            .filter(user_pushers::user_id.eq(&registration.user_id))
            .filter(user_pushers::app_id.eq(&registration.app_id))
            .filter(user_pushers::pushkey.eq(&registration.pushkey))
            .filter(user_pushers::kind.eq(&registration.kind))
            .filter(
                diesel::dsl::sql::<diesel::sql_types::Bool>("data::jsonb = ")
                    .bind::<diesel::sql_types::Jsonb, _>(&registration.data),
            ),
    )
    .execute(&mut crate::db())
    .await?;
    Ok(())
}

/// Create or replace the pusher identified by `(user_id, app_id, pushkey)`.
///
/// A user has at most one pusher per `(app_id, pushkey)`, so an existing one is replaced.
/// Unless `append` is set, pushers with the same `(app_id, pushkey)` belonging to other users
/// are removed as well, as `POST /pushers/set` requires: a device that is now signed in to
/// another account must stop receiving notifications for the previous one.
pub async fn set_pusher(new_pusher: &NewDbPusher, append: bool) -> DataResult<()> {
    let mut conn = crate::db();
    conn.transaction::<_, DataError, _>(async |conn| {
        let same_key = user_pushers::table
            .filter(user_pushers::app_id.eq(&new_pusher.app_id))
            .filter(user_pushers::pushkey.eq(&new_pusher.pushkey));
        if append {
            diesel::delete(same_key.filter(user_pushers::user_id.eq(&new_pusher.user_id)))
                .execute(conn)
                .await?;
        } else {
            diesel::delete(same_key).execute(conn).await?;
        }
        diesel::insert_into(user_pushers::table)
            .values(new_pusher)
            .execute(conn)
            .await?;
        Ok(())
    })
    .await
}
