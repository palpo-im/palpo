use std::collections::{BTreeMap, BTreeSet};

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};

use crate::core::encryption::{CrossSigningKey, DeviceKeys, OneTimeKey};
use crate::core::identifiers::*;
use crate::core::serde::{CanonicalJsonObject, JsonValue};
use crate::core::signatures::to_canonical_json_string_for_signing;
use crate::core::{DeviceKeyAlgorithm, Seqnum, UnixMillis};
use crate::schema::*;
use crate::{DataResult, connect};

#[derive(Identifiable, Insertable, Queryable, Debug, Clone)]
#[diesel(table_name = e2e_cross_signing_keys)]
pub struct DbCrossSigningKey {
    pub id: i64,

    pub user_id: OwnedUserId,
    pub key_type: String,
    pub key_data: JsonValue,
}
#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = e2e_cross_signing_keys)]
pub struct NewDbCrossSigningKey {
    pub user_id: OwnedUserId,
    pub key_type: String,
    pub key_data: JsonValue,
}

#[derive(Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = e2e_cross_signing_sigs)]
pub struct DbCrossSignature {
    pub id: i64,

    pub origin_user_id: OwnedUserId,
    pub origin_key_id: OwnedDeviceKeyId,
    pub target_user_id: OwnedUserId,
    pub target_device_id: OwnedDeviceId,
    pub signature: String,
}
#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = e2e_cross_signing_sigs)]
pub struct NewDbCrossSignature {
    pub origin_user_id: OwnedUserId,
    pub origin_key_id: OwnedDeviceKeyId,
    pub target_user_id: OwnedUserId,
    pub target_device_id: OwnedDeviceId,
    pub signature: String,
}

#[derive(Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = e2e_fallback_keys)]
pub struct DbFallbackKey {
    pub id: i64,

    pub user_id: OwnedUserId,
    pub device_id: OwnedDeviceId,
    pub algorithm: String,
    pub key_id: OwnedDeviceKeyId,
    pub key_data: JsonValue,
    pub used_at: Option<i64>,
    pub created_at: UnixMillis,
}
#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = e2e_fallback_keys)]
pub struct NewDbFallbackKey {
    pub user_id: OwnedUserId,
    pub device_id: OwnedDeviceId,
    pub algorithm: String,
    pub key_id: OwnedDeviceKeyId,
    pub key_data: JsonValue,
    pub used_at: Option<i64>,
    pub created_at: UnixMillis,
}

#[derive(Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = e2e_one_time_keys)]
pub struct DbOneTimeKey {
    pub id: i64,

    pub user_id: OwnedUserId,
    pub device_id: OwnedDeviceId,
    pub algorithm: String,
    pub key_id: OwnedDeviceKeyId,
    pub key_data: JsonValue,
    pub created_at: UnixMillis,
}
#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = e2e_one_time_keys)]
pub struct NewDbOneTimeKey {
    pub user_id: OwnedUserId,
    pub device_id: OwnedDeviceId,
    pub algorithm: String,
    pub key_id: OwnedDeviceKeyId,
    pub key_data: JsonValue,
    pub created_at: UnixMillis,
}

#[derive(Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = e2e_device_keys)]
pub struct DbDeviceKey {
    pub id: i64,

    pub user_id: OwnedUserId,
    pub device_id: OwnedDeviceId,
    pub algorithm: String,
    pub stream_id: i64,
    pub display_name: Option<String>,
    pub key_data: JsonValue,
    pub created_at: UnixMillis,
}
#[derive(Insertable, AsChangeset, Debug, Clone)]
#[diesel(table_name = e2e_device_keys)]
pub struct NewDbDeviceKey {
    pub user_id: OwnedUserId,
    pub device_id: OwnedDeviceId,
    pub stream_id: i64,
    pub display_name: Option<String>,
    pub key_data: JsonValue,
    pub created_at: UnixMillis,
}

#[derive(Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = e2e_key_changes)]
pub struct DbKeyChange {
    pub id: i64,

    pub user_id: OwnedUserId,
    pub room_id: Option<OwnedRoomId>,
    pub occur_sn: i64,
    pub changed_at: UnixMillis,
}
#[derive(Insertable, AsChangeset, Debug, Clone)]
#[diesel(table_name = e2e_key_changes)]
pub struct NewDbKeyChange {
    pub user_id: OwnedUserId,
    pub room_id: Option<OwnedRoomId>,
    pub occur_sn: i64,
    pub changed_at: UnixMillis,
}

pub async fn count_one_time_keys(
    user_id: &UserId,
    device_id: &DeviceId,
) -> DataResult<BTreeMap<DeviceKeyAlgorithm, u64>> {
    let list = e2e_one_time_keys::table
        .filter(e2e_one_time_keys::user_id.eq(user_id))
        .filter(e2e_one_time_keys::device_id.eq(device_id))
        .group_by(e2e_one_time_keys::algorithm)
        .select((e2e_one_time_keys::algorithm, diesel::dsl::count_star()))
        .load::<(String, i64)>(&mut crate::db())
        .await?;
    Ok(BTreeMap::from_iter(
        list.into_iter()
            .map(|(k, v)| (DeviceKeyAlgorithm::from(k), v as u64)),
    ))
}

async fn lock_user_key_material(
    conn: &mut diesel_async::AsyncPgConnection,
    user_id: &UserId,
) -> DataResult<()> {
    diesel::sql_query("SELECT pg_advisory_xact_lock(hashtextextended($1, 7141319))")
        .bind::<diesel::sql_types::Text, _>(user_id.as_str())
        .execute(conn)
        .await?;
    Ok(())
}

fn signable_canonical_json(value: &JsonValue) -> DataResult<String> {
    let object = serde_json::from_value::<CanonicalJsonObject>(value.clone())?;
    to_canonical_json_string_for_signing(&object)
        .map_err(|e| crate::DataError::internal(e.to_string()))
}

pub async fn add_device_keys(
    user_id: &UserId,
    device_id: &DeviceId,
    device_keys: &DeviceKeys,
) -> DataResult<()> {
    add_device_keys_with_raw(user_id, device_id, device_keys, None).await
}

pub async fn add_device_keys_with_raw(
    user_id: &UserId,
    device_id: &DeviceId,
    device_keys: &DeviceKeys,
    raw_device_keys: Option<&JsonValue>,
) -> DataResult<()> {
    if device_keys.user_id != user_id {
        return Err(crate::core::MatrixError::invalid_param(
            "Device keys user_id does not match the authenticated user.",
        )
        .into());
    }
    if device_keys.device_id != device_id {
        return Err(crate::core::MatrixError::invalid_param(
            "Device keys device_id does not match the authenticated device.",
        )
        .into());
    }
    for key_id in device_keys.keys.keys() {
        if key_id.key_name() != device_id {
            return Err(crate::core::MatrixError::invalid_param(
                "Device key ID does not match the authenticated device.",
            )
            .into());
        }
    }

    let new_key_data = match raw_device_keys {
        Some(raw) => raw.clone(),
        None => serde_json::to_value(device_keys)?,
    };
    let new_signable = signable_canonical_json(&new_key_data)?;
    let new_device_key = NewDbDeviceKey {
        user_id: user_id.to_owned(),
        device_id: device_id.to_owned(),
        stream_id: 0,
        display_name: device_keys.unsigned.device_display_name.clone(),
        key_data: new_key_data,
        created_at: UnixMillis::now(),
    };

    connect()
        .transaction::<_, crate::DataError, _>(async |conn| {
            lock_user_key_material(conn, user_id).await?;
            let existing_value = e2e_device_keys::table
                .filter(e2e_device_keys::user_id.eq(user_id))
                .filter(e2e_device_keys::device_id.eq(device_id))
                .select(e2e_device_keys::key_data)
                .first::<JsonValue>(conn)
                .await
                .optional()?;

            match existing_value {
                Some(existing_value) => {
                    let same_signable = signable_canonical_json(&existing_value).ok().as_deref()
                        == Some(new_signable.as_str());
                    if !same_signable {
                        diesel::delete(
                            e2e_cross_signing_sigs::table
                                .filter(e2e_cross_signing_sigs::target_user_id.eq(user_id))
                                .filter(e2e_cross_signing_sigs::target_device_id.eq(device_id)),
                        )
                        .execute(conn)
                        .await?;

                        if let Ok(existing_keys) =
                            serde_json::from_value::<DeviceKeys>(existing_value)
                        {
                            let superseded_origins: Vec<OwnedDeviceKeyId> = existing_keys
                                .keys
                                .into_iter()
                                .filter(|(key_id, pub_key)| {
                                    device_keys.keys.get(key_id) != Some(pub_key)
                                })
                                .map(|(key_id, _)| key_id)
                                .collect();
                            if !superseded_origins.is_empty() {
                                diesel::delete(
                                    e2e_cross_signing_sigs::table
                                        .filter(e2e_cross_signing_sigs::origin_user_id.eq(user_id))
                                        .filter(
                                            e2e_cross_signing_sigs::origin_key_id
                                                .eq_any(&superseded_origins),
                                        ),
                                )
                                .execute(conn)
                                .await?;
                                let superseded_set: BTreeSet<OwnedDeviceKeyId> =
                                    superseded_origins.into_iter().collect();
                                scrub_superseded_inline_device_signatures(
                                    conn,
                                    user_id,
                                    &superseded_set,
                                )
                                .await?;
                            }
                        }
                    }
                }
                None => {
                    diesel::delete(
                        e2e_cross_signing_sigs::table
                            .filter(e2e_cross_signing_sigs::target_user_id.eq(user_id))
                            .filter(e2e_cross_signing_sigs::target_device_id.eq(device_id)),
                    )
                    .execute(conn)
                    .await?;

                    let mut fresh_origins: Vec<OwnedDeviceKeyId> =
                        device_keys.keys.keys().cloned().collect();
                    let default_ed25519 =
                        DeviceKeyId::from_parts(DeviceKeyAlgorithm::Ed25519, device_id);
                    if !fresh_origins.contains(&default_ed25519) {
                        fresh_origins.push(default_ed25519);
                    }
                    diesel::delete(
                        e2e_cross_signing_sigs::table
                            .filter(e2e_cross_signing_sigs::origin_user_id.eq(user_id))
                            .filter(e2e_cross_signing_sigs::origin_key_id.eq_any(&fresh_origins)),
                    )
                    .execute(conn)
                    .await?;
                }
            }

            diesel::insert_into(e2e_device_keys::table)
                .values(&new_device_key)
                .on_conflict((e2e_device_keys::user_id, e2e_device_keys::device_id))
                .do_update()
                .set(&new_device_key)
                .execute(conn)
                .await?;
            Ok(())
        })
        .await
}

pub async fn get_device_keys(
    user_id: &UserId,
    device_id: &DeviceId,
) -> DataResult<Option<DeviceKeys>> {
    e2e_device_keys::table
        .filter(e2e_device_keys::user_id.eq(user_id))
        .filter(e2e_device_keys::device_id.eq(device_id))
        .select(e2e_device_keys::key_data)
        .first::<JsonValue>(&mut crate::db())
        .await
        .optional()?
        .map(|v| serde_json::from_value(v).map_err(Into::into))
        .transpose()
}

pub async fn all_device_key_ids(user_id: &UserId) -> DataResult<Vec<OwnedDeviceId>> {
    e2e_device_keys::table
        .filter(e2e_device_keys::user_id.eq(user_id))
        .select(e2e_device_keys::device_id)
        .load::<OwnedDeviceId>(&mut crate::db())
        .await
        .map_err(Into::into)
}

pub async fn get_device_keys_and_sigs(
    user_id: &UserId,
    device_id: &DeviceId,
) -> DataResult<Option<DeviceKeys>> {
    connect()
        .build_transaction()
        .read_only()
        .repeatable_read()
        .run::<_, crate::DataError, _>(async |conn| {
            let Some(raw) = e2e_device_keys::table
                .filter(e2e_device_keys::user_id.eq(user_id))
                .filter(e2e_device_keys::device_id.eq(device_id))
                .select(e2e_device_keys::key_data)
                .first::<JsonValue>(conn)
                .await
                .optional()?
            else {
                return Ok(None);
            };
            let mut device_keys: DeviceKeys = serde_json::from_value(raw)?;
            let signatures = e2e_cross_signing_sigs::table
                .filter(e2e_cross_signing_sigs::origin_user_id.eq(user_id))
                .filter(e2e_cross_signing_sigs::target_user_id.eq(user_id))
                .filter(e2e_cross_signing_sigs::target_device_id.eq(device_id))
                .load::<DbCrossSignature>(conn)
                .await?;
            for DbCrossSignature {
                origin_key_id,
                signature,
                ..
            } in signatures
            {
                device_keys
                    .signatures
                    .entry(user_id.to_owned())
                    .or_default()
                    .insert(origin_key_id, signature);
            }
            Ok(Some(device_keys))
        })
        .await
}

pub async fn delete_device_key_material(user_id: &UserId, device_id: &DeviceId) -> DataResult<()> {
    connect()
        .transaction::<_, crate::DataError, _>(async |conn| {
            delete_device_key_material_on_connection(conn, user_id, device_id).await
        })
        .await
}

pub(super) async fn delete_device_key_material_on_connection(
    conn: &mut diesel_async::AsyncPgConnection,
    user_id: &UserId,
    device_id: &DeviceId,
) -> DataResult<()> {
    lock_user_key_material(conn, user_id).await?;
    let existing_raw = e2e_device_keys::table
        .filter(e2e_device_keys::user_id.eq(user_id))
        .filter(e2e_device_keys::device_id.eq(device_id))
        .select(e2e_device_keys::key_data)
        .first::<JsonValue>(conn)
        .await
        .optional()?;
    let mut removed_origins = BTreeSet::<OwnedDeviceKeyId>::new();
    removed_origins.insert(DeviceKeyId::from_parts(
        DeviceKeyAlgorithm::Ed25519,
        device_id,
    ));
    if let Some(raw) = existing_raw
        && let Ok(existing_keys) = serde_json::from_value::<DeviceKeys>(raw)
    {
        removed_origins.extend(existing_keys.keys.into_keys());
    }

    diesel::delete(
        e2e_device_keys::table
            .filter(e2e_device_keys::user_id.eq(user_id))
            .filter(e2e_device_keys::device_id.eq(device_id)),
    )
    .execute(conn)
    .await?;

    diesel::delete(
        e2e_one_time_keys::table
            .filter(e2e_one_time_keys::user_id.eq(user_id))
            .filter(e2e_one_time_keys::device_id.eq(device_id)),
    )
    .execute(conn)
    .await?;

    diesel::delete(
        e2e_fallback_keys::table
            .filter(e2e_fallback_keys::user_id.eq(user_id))
            .filter(e2e_fallback_keys::device_id.eq(device_id)),
    )
    .execute(conn)
    .await?;

    // Drop cross-signing signatures targeting or originating from this device so neither
    // device ID reuse nor sibling device re-uploads see orphaned signatures.
    diesel::delete(
        e2e_cross_signing_sigs::table
            .filter(e2e_cross_signing_sigs::target_user_id.eq(user_id))
            .filter(e2e_cross_signing_sigs::target_device_id.eq(device_id)),
    )
    .execute(conn)
    .await?;

    let removed_origin_vec: Vec<OwnedDeviceKeyId> = removed_origins.iter().cloned().collect();
    diesel::delete(
        e2e_cross_signing_sigs::table
            .filter(e2e_cross_signing_sigs::origin_user_id.eq(user_id))
            .filter(e2e_cross_signing_sigs::origin_key_id.eq_any(&removed_origin_vec)),
    )
    .execute(conn)
    .await?;
    scrub_superseded_inline_device_signatures(conn, user_id, &removed_origins).await?;

    Ok(())
}

async fn scrub_superseded_inline_device_signatures<
    P: horme::GetConnection<Connection = diesel_async::AsyncPgConnection>,
>(
    conn: &mut P,
    user_id: &UserId,
    superseded_origins: &BTreeSet<OwnedDeviceKeyId>,
) -> DataResult<()> {
    let devices = e2e_device_keys::table
        .filter(e2e_device_keys::user_id.eq(user_id))
        .select((e2e_device_keys::id, e2e_device_keys::key_data))
        .load::<(i64, JsonValue)>(conn)
        .await?;
    for (row_id, mut raw) in devices {
        let mut scrubbed = false;
        if let Some(user_sigs) = raw
            .get_mut("signatures")
            .and_then(JsonValue::as_object_mut)
            .and_then(|sigs| sigs.get_mut(user_id.as_str()))
            .and_then(JsonValue::as_object_mut)
        {
            let before = user_sigs.len();
            user_sigs.retain(|k, _| {
                DeviceKeyId::parse(k)
                    .map(|parsed| !superseded_origins.contains(&parsed))
                    .unwrap_or(true)
            });
            scrubbed = user_sigs.len() != before;
        }
        if scrubbed {
            diesel::update(e2e_device_keys::table.find(row_id))
                .set(e2e_device_keys::key_data.eq(raw))
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

async fn scrub_unregistered_inline_device_signatures<
    P: horme::GetConnection<Connection = diesel_async::AsyncPgConnection>,
>(
    conn: &mut P,
    user_id: &UserId,
) -> DataResult<()> {
    let devices = e2e_device_keys::table
        .filter(e2e_device_keys::user_id.eq(user_id))
        .select((e2e_device_keys::id, e2e_device_keys::key_data))
        .load::<(i64, JsonValue)>(conn)
        .await?;
    if devices.is_empty() {
        return Ok(());
    }

    let mut allowed_origins = BTreeSet::<OwnedDeviceKeyId>::new();
    for (_, raw) in &devices {
        if let Ok(device_keys) = serde_json::from_value::<DeviceKeys>(raw.clone()) {
            allowed_origins.extend(device_keys.keys.into_keys());
        }
    }
    let cross_signing_rows = e2e_cross_signing_keys::table
        .filter(e2e_cross_signing_keys::user_id.eq(user_id))
        .select(e2e_cross_signing_keys::key_data)
        .load::<JsonValue>(conn)
        .await?;
    for key_data in cross_signing_rows {
        if let Ok(cross_key) = serde_json::from_value::<CrossSigningKey>(key_data) {
            allowed_origins.extend(cross_key.keys.into_keys());
        }
    }

    for (row_id, mut raw) in devices {
        let mut scrubbed = false;
        if let Some(user_sigs) = raw
            .get_mut("signatures")
            .and_then(JsonValue::as_object_mut)
            .and_then(|sigs| sigs.get_mut(user_id.as_str()))
            .and_then(JsonValue::as_object_mut)
        {
            let before = user_sigs.len();
            user_sigs.retain(|k, _| {
                DeviceKeyId::parse(k).is_ok_and(|parsed| allowed_origins.contains(&parsed))
            });
            scrubbed = user_sigs.len() != before;
        }
        if scrubbed {
            diesel::update(e2e_device_keys::table.find(row_id))
                .set(e2e_device_keys::key_data.eq(raw))
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

pub async fn delete_all_device_keys(user_id: &UserId) -> DataResult<()> {
    connect()
        .transaction::<_, crate::DataError, _>(async |conn| {
            lock_user_key_material(conn, user_id).await?;
            let device_ids = e2e_device_keys::table
                .filter(e2e_device_keys::user_id.eq(user_id))
                .select(e2e_device_keys::device_id)
                .load::<OwnedDeviceId>(conn)
                .await?;

            if !device_ids.is_empty() {
                diesel::delete(
                    e2e_cross_signing_sigs::table
                        .filter(e2e_cross_signing_sigs::target_user_id.eq(user_id))
                        .filter(e2e_cross_signing_sigs::target_device_id.eq_any(&device_ids)),
                )
                .execute(conn)
                .await?;
            }
            diesel::delete(e2e_device_keys::table.filter(e2e_device_keys::user_id.eq(user_id)))
                .execute(conn)
                .await?;
            diesel::delete(e2e_one_time_keys::table.filter(e2e_one_time_keys::user_id.eq(user_id)))
                .execute(conn)
                .await?;
            diesel::delete(e2e_fallback_keys::table.filter(e2e_fallback_keys::user_id.eq(user_id)))
                .execute(conn)
                .await?;
            Ok(())
        })
        .await
}

pub async fn keys_changed_users(
    user_id: &UserId,
    since_sn: Seqnum,
    until_sn: Option<Seqnum>,
) -> DataResult<Vec<OwnedUserId>> {
    let room_ids = crate::user::joined_rooms(user_id).await?;
    if let Some(until_sn) = until_sn {
        e2e_key_changes::table
            .filter(
                e2e_key_changes::room_id
                    .eq_any(&room_ids)
                    .or(e2e_key_changes::user_id.eq(user_id)),
            )
            .filter(e2e_key_changes::occur_sn.ge(since_sn))
            .filter(e2e_key_changes::occur_sn.le(until_sn))
            .select(e2e_key_changes::user_id)
            .load::<OwnedUserId>(&mut crate::db())
            .await
            .map_err(Into::into)
    } else {
        e2e_key_changes::table
            .filter(
                e2e_key_changes::room_id
                    .eq_any(&room_ids)
                    .or(e2e_key_changes::user_id.eq(user_id)),
            )
            .filter(e2e_key_changes::occur_sn.ge(since_sn))
            .select(e2e_key_changes::user_id)
            .load::<OwnedUserId>(&mut crate::db())
            .await
            .map_err(Into::into)
    }
}

/// Immutable user-level changes in the half-open sync position interval.
pub async fn keys_changed_in_window(
    users: &[OwnedUserId],
    from: Seqnum,
    to: Seqnum,
) -> DataResult<Vec<OwnedUserId>> {
    #[derive(QueryableByName)]
    struct ChangedUser {
        #[diesel(sql_type = diesel::sql_types::Text)]
        user_id: OwnedUserId,
    }
    Ok(diesel::sql_query(
        "SELECT DISTINCT user_id FROM e2e_key_change_history WHERE occur_sn >= $1 AND occur_sn < $2 AND user_id = ANY($3)",
    )
    .bind::<diesel::sql_types::BigInt, _>(from)
    .bind::<diesel::sql_types::BigInt, _>(to)
    .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(users)
    .load::<ChangedUser>(&mut crate::db())
    .await?
    .into_iter()
    .map(|row| row.user_id)
    .collect())
}

/// Check if user has a master cross-signing key
pub async fn has_master_cross_signing_key(user_id: &UserId) -> DataResult<bool> {
    let count = e2e_cross_signing_keys::table
        .filter(e2e_cross_signing_keys::user_id.eq(user_id))
        .filter(e2e_cross_signing_keys::key_type.eq("master"))
        .count()
        .get_result::<i64>(&mut crate::db())
        .await?;
    Ok(count > 0)
}

/// Set the timestamp until which cross-signing key replacement is allowed without UIA
pub async fn set_cross_signing_replacement_allowed(
    user_id: &UserId,
    expires_ts: i64,
) -> DataResult<()> {
    diesel::insert_into(e2e_cross_signing_uia_bypass::table)
        .values((
            e2e_cross_signing_uia_bypass::user_id.eq(user_id),
            e2e_cross_signing_uia_bypass::updatable_before_ts.eq(expires_ts),
        ))
        .on_conflict(e2e_cross_signing_uia_bypass::user_id)
        .do_update()
        .set(e2e_cross_signing_uia_bypass::updatable_before_ts.eq(expires_ts))
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

/// Get the timestamp until which cross-signing key replacement is allowed without UIA
pub async fn get_cross_signing_replacement_allowed(user_id: &UserId) -> DataResult<Option<i64>> {
    e2e_cross_signing_uia_bypass::table
        .filter(e2e_cross_signing_uia_bypass::user_id.eq(user_id))
        .select(e2e_cross_signing_uia_bypass::updatable_before_ts)
        .first::<i64>(&mut crate::db())
        .await
        .optional()
        .map_err(Into::into)
}

/// Return the raw `key_data` JSON of the latest cross-signing key of a kind.
pub async fn get_cross_signing_key(
    user_id: &UserId,
    key_type: &str,
) -> DataResult<Option<JsonValue>> {
    e2e_cross_signing_keys::table
        .filter(e2e_cross_signing_keys::user_id.eq(user_id))
        .filter(e2e_cross_signing_keys::key_type.eq(key_type))
        .order_by(e2e_cross_signing_keys::id.desc())
        .select(e2e_cross_signing_keys::key_data)
        .first::<JsonValue>(&mut crate::db())
        .await
        .optional()
        .map_err(Into::into)
}

/// Return the latest cross-signing key of a kind with uploaded signatures attached.
pub async fn get_cross_signing_key_and_sigs<F>(
    user_id: &UserId,
    key_type: &str,
    allowed_signature_origin: F,
) -> DataResult<Option<JsonValue>>
where
    F: Fn(&UserId) -> bool,
{
    let loaded = connect()
        .build_transaction()
        .read_only()
        .repeatable_read()
        .run::<_, crate::DataError, _>(async |conn| {
            let Some(key_data) = e2e_cross_signing_keys::table
                .filter(e2e_cross_signing_keys::user_id.eq(user_id))
                .filter(e2e_cross_signing_keys::key_type.eq(key_type))
                .order_by(e2e_cross_signing_keys::id.desc())
                .select(e2e_cross_signing_keys::key_data)
                .first::<JsonValue>(conn)
                .await
                .optional()?
            else {
                return Ok(None);
            };

            let key = serde_json::from_value::<CrossSigningKey>(key_data)?;
            let target_ids: Vec<OwnedDeviceId> = key
                .keys
                .keys()
                .map(|target_key_id| OwnedDeviceId::from(target_key_id.key_name().as_str()))
                .collect();
            let signatures = if target_ids.is_empty() {
                Vec::new()
            } else {
                e2e_cross_signing_sigs::table
                    .filter(e2e_cross_signing_sigs::target_user_id.eq(user_id))
                    .filter(e2e_cross_signing_sigs::target_device_id.eq_any(&target_ids))
                    .load::<DbCrossSignature>(conn)
                    .await?
            };
            Ok(Some((key, signatures)))
        })
        .await?;

    let Some((mut key, signatures)) = loaded else {
        return Ok(None);
    };
    for DbCrossSignature {
        origin_user_id,
        origin_key_id,
        signature,
        ..
    } in signatures
    {
        if !allowed_signature_origin(&origin_user_id) {
            continue;
        }
        key.signatures
            .entry(origin_user_id)
            .or_default()
            .insert(origin_key_id, signature);
    }

    serde_json::to_value(key).map(Some).map_err(Into::into)
}

/// Insert or replace a cross-signing key of the given kind, pruning invalidated signatures.
pub async fn add_cross_signing_key(
    user_id: &UserId,
    key_type: &str,
    key: &CrossSigningKey,
) -> DataResult<()> {
    let new_key_data = serde_json::to_value(key)?;
    let new_signable = signable_canonical_json(&new_key_data)?;

    connect()
        .transaction::<_, crate::DataError, _>(async |conn| {
            lock_user_key_material(conn, user_id).await?;
            let existing_rows = e2e_cross_signing_keys::table
                .filter(e2e_cross_signing_keys::user_id.eq(user_id))
                .filter(e2e_cross_signing_keys::key_type.eq(key_type))
                .order_by(e2e_cross_signing_keys::id.desc())
                .load::<DbCrossSigningKey>(conn)
                .await?;

            let latest_same = existing_rows
                .first()
                .and_then(|row| signable_canonical_json(&row.key_data).ok())
                .as_deref()
                == Some(new_signable.as_str());

            if !existing_rows.is_empty() && !latest_same {
                let mut superseded_targets = BTreeSet::<OwnedDeviceId>::new();
                let mut superseded_origins = BTreeSet::<OwnedDeviceKeyId>::new();

                for key_id in key.keys.keys() {
                    superseded_targets.insert(OwnedDeviceId::from(key_id.key_name().as_str()));
                }
                for row in &existing_rows {
                    if let Ok(old_key) =
                        serde_json::from_value::<CrossSigningKey>(row.key_data.clone())
                    {
                        for (old_key_id, old_pub) in old_key.keys {
                            superseded_targets
                                .insert(OwnedDeviceId::from(old_key_id.key_name().as_str()));
                            if key.keys.get(&old_key_id) != Some(&old_pub) {
                                superseded_origins.insert(old_key_id);
                            }
                        }
                    }
                }

                if key_type == "master" {
                    let subordinate_rows = e2e_cross_signing_keys::table
                        .filter(e2e_cross_signing_keys::user_id.eq(user_id))
                        .filter(
                            e2e_cross_signing_keys::key_type
                                .eq_any(["self_signing", "user_signing"]),
                        )
                        .load::<DbCrossSigningKey>(conn)
                        .await?;
                    for sub_row in subordinate_rows {
                        if let Ok(sub_key) =
                            serde_json::from_value::<CrossSigningKey>(sub_row.key_data)
                        {
                            for (sub_key_id, _) in sub_key.keys {
                                superseded_targets
                                    .insert(OwnedDeviceId::from(sub_key_id.key_name().as_str()));
                                superseded_origins.insert(sub_key_id);
                            }
                        }
                    }
                    diesel::delete(
                        e2e_cross_signing_keys::table
                            .filter(e2e_cross_signing_keys::user_id.eq(user_id))
                            .filter(
                                e2e_cross_signing_keys::key_type
                                    .eq_any(["self_signing", "user_signing"]),
                            ),
                    )
                    .execute(conn)
                    .await?;
                }

                if !superseded_targets.is_empty() {
                    let targets: Vec<OwnedDeviceId> = superseded_targets.into_iter().collect();
                    diesel::delete(
                        e2e_cross_signing_sigs::table
                            .filter(e2e_cross_signing_sigs::target_user_id.eq(user_id))
                            .filter(e2e_cross_signing_sigs::target_device_id.eq_any(&targets)),
                    )
                    .execute(conn)
                    .await?;
                }
                if !superseded_origins.is_empty() {
                    let origins: Vec<OwnedDeviceKeyId> =
                        superseded_origins.iter().cloned().collect();
                    diesel::delete(
                        e2e_cross_signing_sigs::table
                            .filter(e2e_cross_signing_sigs::origin_user_id.eq(user_id))
                            .filter(e2e_cross_signing_sigs::origin_key_id.eq_any(&origins)),
                    )
                    .execute(conn)
                    .await?;

                    // Scrub superseded cross-signing signatures embedded inline in device key JSON.
                    scrub_superseded_inline_device_signatures(conn, user_id, &superseded_origins)
                        .await?;
                }
            }

            if latest_same {
                let latest_id = existing_rows[0].id;
                diesel::update(e2e_cross_signing_keys::table.find(latest_id))
                    .set(e2e_cross_signing_keys::key_data.eq(&new_key_data))
                    .execute(conn)
                    .await?;
                if existing_rows.len() > 1 {
                    let stale_ids: Vec<i64> =
                        existing_rows.iter().skip(1).map(|row| row.id).collect();
                    diesel::delete(
                        e2e_cross_signing_keys::table
                            .filter(e2e_cross_signing_keys::id.eq_any(&stale_ids)),
                    )
                    .execute(conn)
                    .await?;
                }
            } else {
                diesel::delete(
                    e2e_cross_signing_keys::table
                        .filter(e2e_cross_signing_keys::user_id.eq(user_id))
                        .filter(e2e_cross_signing_keys::key_type.eq(key_type)),
                )
                .execute(conn)
                .await?;
                diesel::insert_into(e2e_cross_signing_keys::table)
                    .values(NewDbCrossSigningKey {
                        user_id: user_id.to_owned(),
                        key_type: key_type.to_owned(),
                        key_data: new_key_data,
                    })
                    .execute(conn)
                    .await?;
                if existing_rows.is_empty() && key_type == "self_signing" {
                    // Prune any pre-bootstrap inline signature from an aborted initial setup
                    // attempt that does not belong to the registered cross-signing or device keys.
                    scrub_unregistered_inline_device_signatures(conn, user_id).await?;
                }
            }
            Ok(())
        })
        .await
}

/// Store a validated cross-signing signature idempotently across recovery retries.
pub async fn add_cross_signing_sig(signature: NewDbCrossSignature) -> DataResult<()> {
    diesel::insert_into(e2e_cross_signing_sigs::table)
        .values(signature)
        .on_conflict((
            e2e_cross_signing_sigs::origin_user_id,
            e2e_cross_signing_sigs::origin_key_id,
            e2e_cross_signing_sigs::target_user_id,
            e2e_cross_signing_sigs::target_device_id,
        ))
        .do_update()
        .set(
            e2e_cross_signing_sigs::signature
                .eq(diesel::upsert::excluded(e2e_cross_signing_sigs::signature)),
        )
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

/// Insert or replace a one-time key for a device.
pub async fn add_one_time_key(
    user_id: &UserId,
    device_id: &DeviceId,
    key_id: &DeviceKeyId,
    one_time_key: &OneTimeKey,
) -> DataResult<()> {
    diesel::insert_into(e2e_one_time_keys::table)
        .values(&NewDbOneTimeKey {
            user_id: user_id.to_owned(),
            device_id: device_id.to_owned(),
            algorithm: key_id.algorithm().to_string(),
            key_id: key_id.to_owned(),
            key_data: serde_json::to_value(one_time_key)?,
            created_at: UnixMillis::now(),
        })
        .on_conflict((
            e2e_one_time_keys::user_id,
            e2e_one_time_keys::device_id,
            e2e_one_time_keys::algorithm,
            e2e_one_time_keys::key_id,
        ))
        .do_update()
        .set(e2e_one_time_keys::key_data.eq(serde_json::to_value(one_time_key)?))
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

/// Insert or replace a fallback key for a device and algorithm.
pub async fn add_fallback_key(
    user_id: &UserId,
    device_id: &DeviceId,
    key_id: &DeviceKeyId,
    fallback_key: &OneTimeKey,
) -> DataResult<()> {
    let new_key = NewDbFallbackKey {
        user_id: user_id.to_owned(),
        device_id: device_id.to_owned(),
        algorithm: key_id.algorithm().to_string(),
        key_id: key_id.to_owned(),
        key_data: serde_json::to_value(fallback_key)?,
        used_at: None,
        created_at: UnixMillis::now(),
    };
    connect()
        .transaction::<_, crate::DataError, _>(async |conn| {
            let identity =
                serde_json::to_string(&(user_id.as_str(), device_id.as_str(), &new_key.algorithm))?;
            diesel::sql_query("SELECT pg_advisory_xact_lock(hashtextextended($1, 7141313))")
                .bind::<diesel::sql_types::Text, _>(identity)
                .execute(conn)
                .await?;
            let previous = e2e_fallback_keys::table
                .filter(e2e_fallback_keys::user_id.eq(user_id))
                .filter(e2e_fallback_keys::device_id.eq(device_id))
                .filter(e2e_fallback_keys::algorithm.eq(&new_key.algorithm))
                .first::<DbFallbackKey>(conn)
                .await
                .optional()?;
            if let Some(previous) = previous
                && previous.key_id == key_id
            {
                if previous.key_data != new_key.key_data {
                    return Err(crate::core::MatrixError::invalid_param(
                        "A fallback key ID cannot be reused for different key material.",
                    )
                    .into());
                }
                // Identical retries after a claim preserve the already-used state.
                return Ok(());
            }
            diesel::insert_into(e2e_fallback_keys::table)
                .values(&new_key)
                .on_conflict((
                    e2e_fallback_keys::user_id,
                    e2e_fallback_keys::device_id,
                    e2e_fallback_keys::algorithm,
                ))
                .do_update()
                .set((
                    e2e_fallback_keys::key_id.eq(key_id.as_str()),
                    e2e_fallback_keys::key_data.eq(&new_key.key_data),
                    e2e_fallback_keys::used_at.eq(None::<i64>),
                    e2e_fallback_keys::created_at.eq(UnixMillis::now()),
                ))
                .execute(conn)
                .await?;
            Ok(())
        })
        .await
}

pub async fn unused_fallback_key_types(
    user_id: &UserId,
    device_id: &DeviceId,
) -> DataResult<Vec<DeviceKeyAlgorithm>> {
    Ok(e2e_fallback_keys::table
        .filter(e2e_fallback_keys::user_id.eq(user_id))
        .filter(e2e_fallback_keys::device_id.eq(device_id))
        .filter(e2e_fallback_keys::used_at.is_null())
        .select(e2e_fallback_keys::algorithm)
        .load::<String>(&mut crate::db())
        .await?
        .into_iter()
        .map(Into::into)
        .collect())
}

/// Claim (read and remove) the oldest one-time key for a device and algorithm.
pub async fn claim_one_time_key(
    user_id: &UserId,
    device_id: &DeviceId,
    key_algorithm: &DeviceKeyAlgorithm,
) -> DataResult<Option<(OwnedDeviceKeyId, OneTimeKey)>> {
    #[derive(QueryableByName)]
    struct ClaimedKey {
        #[diesel(sql_type = diesel::sql_types::Text)]
        key_id: OwnedDeviceKeyId,
        #[diesel(sql_type = diesel::sql_types::Json)]
        key_data: JsonValue,
    }

    // The provider releases each lease before fallback selection or its update,
    // including when a query result is used as an if-let condition.
    let mut conn = crate::db();

    // Select and delete on the same connection in one statement. Returning only a
    // successfully deleted row prevents concurrent callers from receiving the
    // same key. Locked candidates belong to another claim and may be skipped.
    let one_time_key = diesel::sql_query(
        "DELETE FROM e2e_one_time_keys WHERE id = (\
             SELECT id FROM e2e_one_time_keys \
             WHERE user_id = $1 AND device_id = $2 AND algorithm = $3 \
             ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED\
         ) RETURNING key_id, key_data",
    )
    .bind::<diesel::sql_types::Text, _>(user_id.as_str())
    .bind::<diesel::sql_types::Text, _>(device_id.as_str())
    .bind::<diesel::sql_types::Text, _>(key_algorithm.as_ref())
    .get_result::<ClaimedKey>(&mut conn)
    .await
    .optional()?;
    if let Some(ClaimedKey { key_id, key_data }) = one_time_key {
        Ok(Some((
            key_id,
            serde_json::from_value::<OneTimeKey>(key_data)?,
        )))
    } else if let Some(DbFallbackKey {
        id,
        key_id,
        key_data,
        used_at,
        ..
    }) = e2e_fallback_keys::table
        .filter(e2e_fallback_keys::user_id.eq(user_id))
        .filter(e2e_fallback_keys::device_id.eq(device_id))
        .filter(e2e_fallback_keys::algorithm.eq(key_algorithm.as_ref()))
        .order(e2e_fallback_keys::id.desc())
        .first::<DbFallbackKey>(&mut conn)
        .await
        .optional()?
    {
        if used_at.is_none() {
            diesel::update(
                e2e_fallback_keys::table
                    .find(id)
                    .filter(e2e_fallback_keys::key_id.eq(&key_id)),
            )
            .set(e2e_fallback_keys::used_at.eq(UnixMillis::now().get() as i64))
            .execute(&mut conn)
            .await?;
        }
        Ok(Some((
            key_id,
            serde_json::from_value::<OneTimeKey>(key_data)?,
        )))
    } else {
        Ok(None)
    }
}

/// The persisted revision used by device-list EDUs and federation resyncs.
pub async fn device_list_stream_id(user_id: &UserId) -> DataResult<Seqnum> {
    Ok(device_streams::table
        .filter(device_streams::user_id.eq(user_id))
        .select(diesel::dsl::max(device_streams::id))
        .first::<Option<i64>>(&mut crate::db())
        .await?
        .unwrap_or_default())
}

// Publishers may run concurrently. A cursor capture takes the exclusive form
// briefly, waiting for every earlier allocation to commit or roll back before
// reading occur_sn_seq. Acquire this lock before allocating a key-change SN.
const KEY_CHANGE_STREAM_LOCK: i64 = 0x50414c4b455953;

/// Serialize all marker mutations for one user before their stream allocation.
/// This also prevents opposite multi-scope row-lock ordering between key
/// replacement, remote-version deletion and bulk device revocation.
pub async fn lock_key_change_user(
    conn: &mut diesel_async::AsyncPgConnection,
    user: &UserId,
) -> horme::Result<()> {
    diesel::sql_query("SELECT pg_advisory_xact_lock(hashtextextended($1, $2))")
        .bind::<diesel::sql_types::Text, _>(user.as_str())
        .bind::<diesel::sql_types::BigInt, _>(1_757_253_914_i64)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn lock_key_change_stream(
    conn: &mut diesel_async::AsyncPgConnection,
) -> horme::Result<()> {
    diesel::sql_query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind::<diesel::sql_types::BigInt, _>(KEY_CHANGE_STREAM_LOCK)
        .execute(conn)
        .await?;
    Ok(())
}

/// Snapshot lock, taken after presence/profile/live/inbox locks. Key publishers
/// never acquire those locks while holding this stream lock.
pub async fn lock_key_change_snapshot(
    conn: &mut diesel_async::AsyncPgConnection,
) -> horme::Result<()> {
    diesel::sql_query("SELECT pg_advisory_xact_lock($1)")
        .bind::<diesel::sql_types::BigInt, _>(KEY_CHANGE_STREAM_LOCK)
        .execute(conn)
        .await?;
    Ok(())
}

/// Publish one live device/signing change and all scopes at a commit-safe SN.
pub async fn publish_key_change(
    user: &UserId,
    rooms: &[OwnedRoomId],
    global: bool,
) -> DataResult<()> {
    if rooms.is_empty() && !global {
        return Ok(());
    }
    connect()
        .transaction::<_, crate::DataError, _>(async |conn| {
            lock_key_change_user(conn, user).await?;
            lock_key_change_stream(conn).await?;
            let occur_sn =
                diesel::dsl::sql::<diesel::sql_types::BigInt>("SELECT nextval('occur_sn_seq')")
                    .get_result::<Seqnum>(conn)
                    .await?;
            let changed_at = UnixMillis::now();
            let scopes: std::collections::BTreeSet<_> = rooms
                .iter()
                .cloned()
                .map(Some)
                .chain(global.then_some(None))
                .collect();
            let changes: Vec<_> = scopes
                .into_iter()
                .map(|room_id| NewDbKeyChange {
                    user_id: user.to_owned(),
                    room_id,
                    occur_sn,
                    changed_at,
                })
                .collect();
            use diesel::query_dsl::methods::FilterDsl;
            for chunk in changes.chunks(1_000) {
                diesel::insert_into(e2e_key_changes::table)
                    .values(chunk)
                    .on_conflict((e2e_key_changes::user_id, e2e_key_changes::room_id))
                    .do_update()
                    .set((
                        e2e_key_changes::occur_sn
                            .eq(diesel::upsert::excluded(e2e_key_changes::occur_sn)),
                        e2e_key_changes::changed_at
                            .eq(diesel::upsert::excluded(e2e_key_changes::changed_at)),
                    ))
                    .filter(
                        e2e_key_changes::occur_sn
                            .lt(diesel::upsert::excluded(e2e_key_changes::occur_sn)),
                    )
                    .execute(conn)
                    .await?;
            }
            Ok(())
        })
        .await
}

/// Import an already-published historical position, retaining the latest marker.
/// Live producers must use [`publish_key_change`] rather than reserve an SN
/// before starting their marker transaction.
pub async fn replace_key_change(change: &NewDbKeyChange) -> DataResult<()> {
    use diesel::query_dsl::methods::FilterDsl;
    diesel::insert_into(e2e_key_changes::table)
        .values(change)
        .on_conflict((e2e_key_changes::user_id, e2e_key_changes::room_id))
        .do_update()
        .set((
            e2e_key_changes::occur_sn.eq(diesel::upsert::excluded(e2e_key_changes::occur_sn)),
            e2e_key_changes::changed_at.eq(diesel::upsert::excluded(e2e_key_changes::changed_at)),
        ))
        // A delayed older notification cannot move a client's stream boundary backwards.
        .filter(e2e_key_changes::occur_sn.lt(diesel::upsert::excluded(e2e_key_changes::occur_sn)))
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

async fn remote_device_shared_rooms(
    conn: &mut impl horme::GetConnection<Connection = diesel_async::AsyncPgConnection>,
    user_id: &UserId,
    local_server: &ServerName,
) -> horme::Result<Vec<OwnedRoomId>> {
    #[derive(diesel::QueryableByName)]
    struct SharedRoom {
        #[diesel(sql_type = diesel::sql_types::Text)]
        room_id: OwnedRoomId,
    }
    // One statement keeps remote and local membership in one MVCC snapshot.
    // INTERSECT also avoids a quadratic join for users in many shared rooms.
    Ok(diesel::sql_query(
        "WITH remote_memberships AS MATERIALIZED (
            SELECT DISTINCT ON (room_id) room_id, membership FROM room_users
            WHERE user_id = $1 ORDER BY room_id, id DESC
         ), local_memberships AS MATERIALIZED (
            SELECT DISTINCT ON (room_id, user_id) room_id, membership FROM room_users
            WHERE user_server_id = $2 AND room_id IN
                (SELECT room_id FROM remote_memberships WHERE membership = 'join')
            ORDER BY room_id, user_id, id DESC
         )
         SELECT room_id FROM remote_memberships WHERE membership = 'join'
         INTERSECT
         SELECT room_id FROM local_memberships WHERE membership = 'join'",
    )
    .bind::<diesel::sql_types::Text, _>(user_id.as_str())
    .bind::<diesel::sql_types::Text, _>(local_server.as_str())
    .load::<SharedRoom>(conn)
    .await?
    .into_iter()
    .map(|room| room.room_id)
    .collect())
}

pub async fn is_remote_device_list_tracked(
    user_id: &UserId,
    local_server: &ServerName,
) -> DataResult<bool> {
    let mut conn = connect();
    Ok(
        !remote_device_shared_rooms(&mut conn, user_id, local_server)
            .await?
            .is_empty(),
    )
}

/// Remember only a successfully fetched snapshot that predates local tracking.
/// The caller must finish fetching before calling this function, then publish
/// the first membership afterwards. A concurrent already-published membership
/// makes initialization ineligible; it must never replace an active stream.
pub async fn initialize_remote_device_list_snapshot(
    user_id: &UserId,
    stream_id: u64,
    local_server: &ServerName,
) -> DataResult<bool> {
    let initialized = connect()
        .transaction::<_, crate::DataError, _>(async |conn| {
            diesel::sql_query("SELECT pg_advisory_xact_lock(hashtextextended($1, $2))")
                .bind::<diesel::sql_types::Text, _>(user_id.as_str())
                .bind::<diesel::sql_types::BigInt, _>(1_757_253_913i64)
                .execute(conn)
                .await?;
            let shared = remote_device_shared_rooms(conn, user_id, local_server).await?;
            if !shared.is_empty() {
                return Ok(false);
            }
            // Start a new tracking epoch from a proven current snapshot.
            // Neither old opaque versions nor arbitrary unsolicited EDUs may
            // be mistaken for a snapshot of the newly established relation.
            diesel::delete(
                remote_device_list_versions::table
                    .filter(remote_device_list_versions::user_id.eq(user_id)),
            )
            .execute(conn)
            .await?;
            diesel::insert_into(remote_device_list_versions::table)
                .values((
                    remote_device_list_versions::user_id.eq(user_id),
                    remote_device_list_versions::stream_id.eq(stream_id.to_string()),
                    remote_device_list_versions::is_initial_snapshot.eq(true),
                ))
                .execute(conn)
                .await?;
            Ok(true)
        })
        .await?;
    Ok(initialized)
}

/// Accept a tracked remote user's opaque version and publish its invalidation
/// atomically. The latest 256 accepted versions survive process restarts, ordered
/// by local receipt rather than the remote ID. Older evicted versions conservatively
/// invalidate again; the cache cannot grow with a user's entire device history.
pub async fn apply_remote_device_list_version(
    user_id: &UserId,
    stream_id: u64,
    local_server: &ServerName,
) -> DataResult<bool> {
    let stream_id = stream_id.to_string();
    let changed_at = UnixMillis::now();
    let applied = connect()
        .transaction::<_, crate::DataError, _>(async |conn| {
                    // Different versions for one user also replace the same marker rows.
            // Serialize that replacement without holding a second pool connection.
            diesel::sql_query("SELECT pg_advisory_xact_lock(hashtextextended($1, $2))")
                .bind::<diesel::sql_types::Text, _>(user_id.as_str())
                .bind::<diesel::sql_types::BigInt, _>(1_757_253_913i64)
                .execute(conn)
                .await?;
            lock_key_change_user(conn,user_id).await?;
            // One statement gives both sides the same READ COMMITTED snapshot.
            // Two SELECTs could otherwise combine a departed remote member with
            // a newly joined local member who never shared the room with them.
            let joined_rooms = remote_device_shared_rooms(conn, user_id, local_server).await?;
            if joined_rooms.is_empty() {
                // A verified snapshot was fetched before the first shared
                // membership is published. Unsolicited EDUs must not erase
                // that proven baseline in this publication gap, nor insert
                // any version of their own while the user remains untracked.
                diesel::delete(remote_device_list_versions::table
                    .filter(remote_device_list_versions::user_id.eq(user_id))
                    .filter(remote_device_list_versions::is_initial_snapshot.eq(false)))
                .execute(conn)
                .await?;
                return Ok(false);
            }
            let inserted = diesel::insert_into(remote_device_list_versions::table)
                .values((
                    remote_device_list_versions::user_id.eq(user_id),
                    remote_device_list_versions::stream_id.eq(&stream_id),
                ))
                .on_conflict_do_nothing()
                .execute(conn)
                .await?;
            if inserted == 0 {
                diesel::update(remote_device_list_versions::table
                    .filter(remote_device_list_versions::user_id.eq(user_id))
                    .filter(remote_device_list_versions::stream_id.eq(&stream_id))
                    .filter(remote_device_list_versions::is_initial_snapshot.eq(true)))
                    .set(remote_device_list_versions::is_initial_snapshot.eq(false))
                    .execute(conn)
                    .await?;
                return Ok(false);
            }
            lock_key_change_stream(conn).await?;
            let occur_sn =
                diesel::dsl::sql::<diesel::sql_types::BigInt>("SELECT nextval('occur_sn_seq')")
                    .get_result::<Seqnum>(conn)
                    .await?;
            diesel::delete(
                e2e_key_changes::table
                    .filter(e2e_key_changes::user_id.eq(user_id))
                    .filter(
                        e2e_key_changes::room_id
                            .eq_any(&joined_rooms)
                            .or(e2e_key_changes::room_id.is_null()),
                    ),
            )
            .execute(conn)
            .await?;
            let changes = joined_rooms
                .iter()
                .cloned()
                .map(Some)
                .chain(std::iter::once(None))
                .map(|room_id| NewDbKeyChange {
                    user_id: user_id.to_owned(),
                    room_id,
                    occur_sn,
                    changed_at,
                })
                .collect::<Vec<_>>();
            // Keep every marker and its sequence in the same transaction while
            // staying below PostgreSQL's bind-parameter limit for large accounts.
            for chunk in changes.chunks(1_000) {
                diesel::insert_into(e2e_key_changes::table)
                    .values(chunk)
                    .execute(conn)
                    .await?;
            }
            diesel::sql_query(
                "DELETE FROM remote_device_list_versions WHERE user_id = $1 AND received_order NOT IN \
                 (SELECT received_order FROM remote_device_list_versions WHERE user_id = $1 \
                  ORDER BY received_order DESC LIMIT 256)",
            )
            .bind::<diesel::sql_types::Text, _>(user_id.as_str())
            .execute(conn)
            .await?;
            Ok(true)
        })
        .await?;
    Ok(applied)
}

#[cfg(test)]
mod recovery_idempotency_tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires a disposable PostgreSQL database; run explicitly in CI"]
    async fn cross_signing_retries_and_key_change_markers_are_atomic() {
        let url = std::env::var("PALPO_TEST_DATABASE_URL").expect("set PALPO_TEST_DATABASE_URL");
        assert!(
            url::Url::parse(&url)
                .unwrap()
                .path()
                .starts_with("/palpo_crypto_test_"),
            "use a disposable crypto regression database"
        );
        let config: crate::DbConfig =
            serde_json::from_value(serde_json::json!({"url":url,"pool_size":10})).unwrap();
        tokio::task::spawn_blocking(move || crate::init(&config))
            .await
            .unwrap()
            .unwrap();
        let user =
            UserId::parse(format!("@crypto_{}:example.test", rand::random::<u64>())).unwrap();
        let mut signature = NewDbCrossSignature {
            origin_user_id: user.clone(),
            origin_key_id: DeviceKeyId::parse("ed25519:SIGNER").unwrap(),
            target_user_id: user.clone(),
            target_device_id: "DEVICE".into(),
            signature: "verified-one".into(),
        };
        add_cross_signing_sig(signature.clone()).await.unwrap();
        add_cross_signing_sig(signature.clone())
            .await
            .expect("a repeated signature is a successful retry");
        signature.signature = "verified-two".into();
        add_cross_signing_sig(signature.clone()).await.unwrap();
        let mut jobs = Vec::new();
        for _ in 0..32 {
            let signature = signature.clone();
            jobs.push(tokio::spawn(async move {
                add_cross_signing_sig(signature).await.unwrap();
            }));
        }
        for job in jobs {
            job.await.unwrap();
        }
        let signatures = e2e_cross_signing_sigs::table
            .filter(e2e_cross_signing_sigs::origin_user_id.eq(&user))
            .select(e2e_cross_signing_sigs::signature)
            .load::<String>(&mut crate::db())
            .await
            .unwrap();
        assert_eq!(signatures, vec!["verified-two"]);

        for room in [None, Some(RoomId::parse("!crypto:example.test").unwrap())] {
            let mut jobs = Vec::new();
            for sequence in 100..132 {
                let change = NewDbKeyChange {
                    user_id: user.clone(),
                    room_id: room.clone(),
                    occur_sn: sequence,
                    changed_at: UnixMillis(sequence as u64),
                };
                jobs.push(tokio::spawn(async move {
                    replace_key_change(&change).await.unwrap();
                }));
            }
            for job in jobs {
                job.await.unwrap();
            }
            // An old request completing last must not hide a newer change from
            // a client's since-stream query.
            replace_key_change(&NewDbKeyChange {
                user_id: user.clone(),
                room_id: room.clone(),
                occur_sn: 99,
                changed_at: UnixMillis(99),
            })
            .await
            .unwrap();
            replace_key_change(&NewDbKeyChange {
                user_id: user.clone(),
                room_id: room.clone(),
                occur_sn: 131,
                changed_at: UnixMillis(131),
            })
            .await
            .unwrap();
            let rows = e2e_key_changes::table
                .filter(e2e_key_changes::user_id.eq(&user))
                .select((
                    e2e_key_changes::room_id,
                    e2e_key_changes::occur_sn,
                    e2e_key_changes::changed_at,
                ))
                .load::<(Option<OwnedRoomId>, i64, UnixMillis)>(&mut crate::db())
                .await
                .unwrap();
            let matches = rows
                .iter()
                .filter(|(candidate, ..)| candidate == &room)
                .collect::<Vec<_>>();
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].1, 131);
            assert_eq!(matches[0].2, UnixMillis(131));
        }
        diesel::delete(e2e_key_changes::table.filter(e2e_key_changes::user_id.eq(&user)))
            .execute(&mut crate::db())
            .await
            .unwrap();
        diesel::delete(
            e2e_cross_signing_sigs::table.filter(e2e_cross_signing_sigs::origin_user_id.eq(&user)),
        )
        .execute(&mut crate::db())
        .await
        .unwrap();
    }
}
