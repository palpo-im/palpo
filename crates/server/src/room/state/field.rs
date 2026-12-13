use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use diesel::prelude::*;
use horme::RunQueryDsl;
use lru_cache::LruCache;

use crate::core::events::StateEventType;
pub use crate::data::room::DbRoomStateField;
use crate::data::schema::room_state_fields;
use crate::{AppResult, data};

const FIELD_CACHE_SHARDS: usize = 16;

#[inline]
fn field_shard_index(field_id: i64) -> usize {
    let mut z = field_id as u64;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    (z as usize) & (FIELD_CACHE_SHARDS - 1)
}

pub struct ShardedStateFieldCache {
    shards: [Mutex<LruCache<i64, DbRoomStateField>>; FIELD_CACHE_SHARDS],
}

impl ShardedStateFieldCache {
    pub fn new(total_capacity: usize) -> Self {
        let per_shard = total_capacity.div_ceil(FIELD_CACHE_SHARDS).max(1);
        Self {
            shards: std::array::from_fn(|_| Mutex::new(LruCache::new(per_shard))),
        }
    }

    pub fn get(&self, field_id: i64) -> Option<DbRoomStateField> {
        self.shards[field_shard_index(field_id)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&field_id)
            .cloned()
    }

    pub fn insert(&self, field: DbRoomStateField) {
        self.shards[field_shard_index(field.id)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(field.id, field);
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            shard.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }

    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.lock().unwrap_or_else(|e| e.into_inner()).len())
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Immutable `(id -> (event_ty, state_key))` dictionary cache sharded across 16 locks.
pub static STATE_FIELD_CACHE: LazyLock<ShardedStateFieldCache> =
    LazyLock::new(|| ShardedStateFieldCache::new(100_000));

pub async fn get_field(field_id: i64) -> AppResult<DbRoomStateField> {
    if let Some(cached) = STATE_FIELD_CACHE.get(field_id) {
        return Ok(cached);
    }
    let field = data::room::get_state_field(field_id).await?;
    STATE_FIELD_CACHE.insert(field.clone());
    Ok(field)
}

/// Batch-resolve state fields by ID, querying PostgreSQL only for cache misses.
pub async fn get_fields(field_ids: &[i64]) -> AppResult<HashMap<i64, DbRoomStateField>> {
    if field_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut resolved = HashMap::with_capacity(field_ids.len());
    let mut missing = Vec::new();
    let mut missing_seen = HashSet::new();

    for &field_id in field_ids {
        if resolved.contains_key(&field_id) || missing_seen.contains(&field_id) {
            continue;
        }
        if let Some(cached) = STATE_FIELD_CACHE.get(field_id) {
            resolved.insert(field_id, cached);
        } else {
            missing_seen.insert(field_id);
            missing.push(field_id);
        }
    }

    for chunk in missing.chunks(1_000) {
        let rows = room_state_fields::table
            .filter(room_state_fields::id.eq_any(chunk))
            .load::<DbRoomStateField>(&mut data::db())
            .await?;
        for row in rows {
            STATE_FIELD_CACHE.insert(row.clone());
            resolved.insert(row.id, row);
        }
    }

    Ok(resolved)
}

pub async fn get_field_id(event_ty: &StateEventType, state_key: &str) -> AppResult<i64> {
    Ok(data::room::get_state_field_id(event_ty, state_key).await?)
}

/// Reuse immutable field IDs within a single snapshot or predecessor walk.
/// Multiple generations of a state event share the same field.
#[derive(Default)]
pub(crate) struct StateFieldIds(HashMap<(StateEventType, String), i64>);

impl StateFieldIds {
    pub(crate) async fn ensure(&mut self, ty: StateEventType, key: &str) -> AppResult<i64> {
        use std::collections::hash_map::Entry;
        match self.0.entry((ty, key.to_owned())) {
            Entry::Occupied(entry) => Ok(*entry.get()),
            Entry::Vacant(entry) => {
                let (ty, key) = entry.key();
                let id = ensure_field_id(ty, key).await?;
                Ok(*entry.insert(id))
            }
        }
    }
}

pub async fn ensure_field_id(event_ty: &StateEventType, state_key: &str) -> AppResult<i64> {
    Ok(data::room::ensure_state_field_id(event_ty, state_key).await?)
}

pub async fn ensure_field(
    event_ty: &StateEventType,
    state_key: &str,
) -> AppResult<DbRoomStateField> {
    // The unique key and the returned id are the entire immutable field.
    let field = DbRoomStateField {
        id: ensure_field_id(event_ty, state_key).await?,
        event_ty: event_ty.clone(),
        state_key: state_key.to_owned(),
    };
    STATE_FIELD_CACHE.insert(field.clone());
    Ok(field)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_state_field_creation_shares_the_winning_id_and_warms_the_cache() {
        crate::test_database::init();
        let event_ty = StateEventType::RoomMember;
        let key = "@state-field-race:example.org";
        let (field, id) = tokio::join!(
            ensure_field(&event_ty, key),
            ensure_field_id(&event_ty, key)
        );
        let field = field.unwrap();
        assert_eq!(field.id, id.unwrap());
        let cached = STATE_FIELD_CACHE.get(field.id).unwrap();
        let stored = data::room::get_state_field(field.id).await.unwrap();
        assert_eq!(stored.event_ty, event_ty);
        assert_eq!(stored.state_key, key);
        assert_eq!(cached.event_ty, stored.event_ty);
        assert_eq!(cached.state_key, stored.state_key);
    }
}
