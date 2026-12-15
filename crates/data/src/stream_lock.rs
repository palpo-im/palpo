//! Single-statement advisory lock fencing for capturing `occur_sn_seq` snapshots.

use diesel::sql_types::{Array, BigInt, Integer, Text};
use horme::RunQueryDsl;

use crate::DataResult;
use crate::core::{DeviceId, Seqnum, UserId};

/// An advisory lock to acquire inside `palpo_locked_stream_sn` in list order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamLock {
    /// `pg_advisory_xact_lock_shared(key)`
    SharedKey(i64),
    /// `pg_advisory_xact_lock(key)`
    ExclusiveKey(i64),
    /// `pg_advisory_xact_lock_shared(first, second)`
    SharedPair(i32, i32),
    /// `pg_advisory_xact_lock(first, second)`
    ExclusivePair(i32, i32),
    /// `pg_advisory_xact_lock_shared(hashtextextended(scope, namespace))`
    SharedHash { scope: String, namespace: i64 },
    /// `pg_advisory_xact_lock(hashtextextended(scope, namespace))`
    ExclusiveHash { scope: String, namespace: i64 },
}

pub const PRESENCE_STREAM_LOCK: i64 = 0x50414c50524553;
pub const TYPING_STREAM_LOCK: i64 = 0x50414c54595045;
pub const PROFILE_STREAM_LOCK_ID: i64 = 1_346_426_200;
pub const INBOX_STREAM_LOCK_NAMESPACE: i64 = 1_346_456_656;
pub const INBOX_BATCH_STREAM_LOCK_NAMESPACE: i32 = 1_346_456_656;
pub const KEY_CHANGE_STREAM_LOCK: i64 = 0x50414c4b455953;
pub const ACCOUNT_DATA_STREAM_LOCK_NAMESPACE: i64 = 0x50414c41434354;
pub const RECEIPT_STREAM_LOCK: i64 = 0x50414c52435054;

pub fn presence_shared() -> StreamLock {
    StreamLock::SharedKey(PRESENCE_STREAM_LOCK)
}

pub fn typing_shared() -> StreamLock {
    StreamLock::SharedKey(TYPING_STREAM_LOCK)
}

pub fn profile_shared() -> StreamLock {
    StreamLock::SharedKey(PROFILE_STREAM_LOCK_ID)
}

pub fn inbox_batch_shared() -> StreamLock {
    StreamLock::SharedPair(INBOX_BATCH_STREAM_LOCK_NAMESPACE, 0)
}

pub fn inbox_exclusive(user_id: &UserId, device_id: &DeviceId) -> StreamLock {
    StreamLock::ExclusiveHash {
        scope: format!("{}:{user_id}{device_id}", user_id.as_str().len()),
        namespace: INBOX_STREAM_LOCK_NAMESPACE,
    }
}

pub fn key_change_snapshot() -> StreamLock {
    StreamLock::ExclusiveKey(KEY_CHANGE_STREAM_LOCK)
}

pub fn account_data_snapshot(user_id: &UserId) -> StreamLock {
    StreamLock::ExclusiveHash {
        scope: user_id.as_str().to_owned(),
        namespace: ACCOUNT_DATA_STREAM_LOCK_NAMESPACE,
    }
}

pub fn receipt_snapshot() -> StreamLock {
    StreamLock::ExclusiveKey(RECEIPT_STREAM_LOCK)
}

#[derive(diesel::QueryableByName)]
struct SnRow {
    #[diesel(sql_type = BigInt)]
    sn: Seqnum,
}

fn encode_locks(locks: &[StreamLock]) -> (Vec<&'static str>, Vec<i64>, Vec<i32>, Vec<&str>) {
    let mut modes = Vec::with_capacity(locks.len());
    let mut keys = Vec::with_capacity(locks.len());
    let mut seconds = Vec::with_capacity(locks.len());
    let mut scopes = Vec::with_capacity(locks.len());
    for lock in locks {
        match lock {
            StreamLock::SharedKey(k) => {
                modes.push("shared_key");
                keys.push(*k);
                seconds.push(0);
                scopes.push("");
            }
            StreamLock::ExclusiveKey(k) => {
                modes.push("exclusive_key");
                keys.push(*k);
                seconds.push(0);
                scopes.push("");
            }
            StreamLock::SharedPair(first, second) => {
                modes.push("shared_pair");
                keys.push(i64::from(*first));
                seconds.push(*second);
                scopes.push("");
            }
            StreamLock::ExclusivePair(first, second) => {
                modes.push("exclusive_pair");
                keys.push(i64::from(*first));
                seconds.push(*second);
                scopes.push("");
            }
            StreamLock::SharedHash { scope, namespace } => {
                modes.push("shared_hash");
                keys.push(*namespace);
                seconds.push(0);
                scopes.push(scope.as_str());
            }
            StreamLock::ExclusiveHash { scope, namespace } => {
                modes.push("exclusive_hash");
                keys.push(*namespace);
                seconds.push(0);
                scopes.push(scope.as_str());
            }
        }
    }
    (modes, keys, seconds, scopes)
}

/// Acquire `locks` in exact order and read `occur_sn_seq.last_value` in a single
/// autocommit statement so transaction-scoped advisory locks are held for one round trip.
pub async fn locked_stream_sn(locks: &[StreamLock]) -> DataResult<Seqnum> {
    let (modes, keys, seconds, scopes) = encode_locks(locks);
    let row = diesel::sql_query("SELECT palpo_locked_stream_sn($1, $2, $3, $4) AS sn")
        .bind::<Array<Text>, _>(&modes)
        .bind::<Array<BigInt>, _>(&keys)
        .bind::<Array<Integer>, _>(&seconds)
        .bind::<Array<Text>, _>(&scopes)
        .get_result::<SnRow>(&mut crate::db())
        .await?;
    Ok(row.sn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_locks_preserves_order_and_modes() {
        let user: crate::core::OwnedUserId = "@alice:example.org".try_into().unwrap();
        let device: crate::core::OwnedDeviceId = "DEV1".into();
        let locks = [
            presence_shared(),
            typing_shared(),
            inbox_batch_shared(),
            inbox_exclusive(&user, &device),
            key_change_snapshot(),
            account_data_snapshot(&user),
            receipt_snapshot(),
        ];
        let (modes, keys, seconds, scopes) = encode_locks(&locks);
        assert_eq!(
            modes,
            vec![
                "shared_key",
                "shared_key",
                "shared_pair",
                "exclusive_hash",
                "exclusive_key",
                "exclusive_hash",
                "exclusive_key",
            ]
        );
        assert_eq!(keys.len(), locks.len());
        assert_eq!(seconds.len(), locks.len());
        assert_eq!(scopes[3], "18:@alice:example.orgDEV1");
        assert_eq!(scopes[5], "@alice:example.org");
    }
}
