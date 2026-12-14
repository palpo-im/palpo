use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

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

#[inline]
fn field_key_shard_index(event_ty: &StateEventType, state_key: &str) -> usize {
    let mut hasher = DefaultHasher::new();
    event_ty.hash(&mut hasher);
    state_key.hash(&mut hasher);
    (hasher.finish() as usize) & (FIELD_CACHE_SHARDS - 1)
}

pub struct ShardedStateFieldIdCache {
    shards: [Mutex<LruCache<(StateEventType, String), i64>>; FIELD_CACHE_SHARDS],
}

impl ShardedStateFieldIdCache {
    pub fn new(total_capacity: usize) -> Self {
        let per_shard = total_capacity.div_ceil(FIELD_CACHE_SHARDS).max(1);
        Self {
            shards: std::array::from_fn(|_| Mutex::new(LruCache::new(per_shard))),
        }
    }

    pub fn get(&self, event_ty: &StateEventType, state_key: &str) -> Option<i64> {
        let key = (event_ty.clone(), state_key.to_owned());
        self.shards[field_key_shard_index(event_ty, state_key)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&key)
            .copied()
    }

    pub fn insert(&self, event_ty: StateEventType, state_key: String, field_id: i64) {
        STATE_FIELD_ID_MISS_CACHE.invalidate(&event_ty, &state_key);
        let shard = field_key_shard_index(&event_ty, &state_key);
        self.shards[shard]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((event_ty, state_key), field_id);
    }

    pub fn clear(&self) {
        STATE_FIELD_ID_MISS_CACHE.clear();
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

const FIELD_MISS_TTL: Duration = Duration::from_secs(5);

pub struct ShardedStateFieldIdMissCache {
    shards: [Mutex<LruCache<(StateEventType, String), Instant>>; FIELD_CACHE_SHARDS],
}

impl ShardedStateFieldIdMissCache {
    pub fn new(total_capacity: usize) -> Self {
        let per_shard = total_capacity.div_ceil(FIELD_CACHE_SHARDS).max(1);
        Self {
            shards: std::array::from_fn(|_| Mutex::new(LruCache::new(per_shard))),
        }
    }

    pub fn is_recent_miss(&self, event_ty: &StateEventType, state_key: &str) -> bool {
        let key = (event_ty.clone(), state_key.to_owned());
        let mut shard = self.shards[field_key_shard_index(event_ty, state_key)]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(recorded_at) = shard.get_mut(&key) {
            if recorded_at.elapsed() < FIELD_MISS_TTL {
                return true;
            }
            shard.remove(&key);
        }
        false
    }

    pub fn record_miss(&self, event_ty: StateEventType, state_key: String) {
        let shard = field_key_shard_index(&event_ty, &state_key);
        self.shards[shard]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((event_ty, state_key), Instant::now());
    }

    pub fn invalidate(&self, event_ty: &StateEventType, state_key: &str) {
        let key = (event_ty.clone(), state_key.to_owned());
        self.shards[field_key_shard_index(event_ty, state_key)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            shard.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }
}

/// Short-lived negative cache for `(event_ty, state_key)` misses that have never been inserted.
/// Invalidated immediately when a field is created or discovered in this process.
pub static STATE_FIELD_ID_MISS_CACHE: LazyLock<ShardedStateFieldIdMissCache> =
    LazyLock::new(|| ShardedStateFieldIdMissCache::new(50_000));

/// Immutable `(id -> (event_ty, state_key))` dictionary cache sharded across 16 locks.
pub static STATE_FIELD_CACHE: LazyLock<ShardedStateFieldCache> =
    LazyLock::new(|| ShardedStateFieldCache::new(100_000));

/// Immutable `((event_ty, state_key) -> id)` reverse dictionary cache sharded across 16 locks.
pub static STATE_FIELD_ID_CACHE: LazyLock<ShardedStateFieldIdCache> =
    LazyLock::new(|| ShardedStateFieldIdCache::new(100_000));

pub async fn get_field(field_id: i64) -> AppResult<DbRoomStateField> {
    if let Some(cached) = STATE_FIELD_CACHE.get(field_id) {
        return Ok(cached);
    }
    let field = data::room::get_state_field(field_id).await?;
    STATE_FIELD_ID_CACHE.insert(field.event_ty.clone(), field.state_key.clone(), field.id);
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
            STATE_FIELD_ID_CACHE.insert(row.event_ty.clone(), row.state_key.clone(), row.id);
            STATE_FIELD_CACHE.insert(row.clone());
            resolved.insert(row.id, row);
        }
    }

    Ok(resolved)
}

pub async fn get_field_id(event_ty: &StateEventType, state_key: &str) -> AppResult<i64> {
    if let Some(id) = STATE_FIELD_ID_CACHE.get(event_ty, state_key) {
        return Ok(id);
    }
    if STATE_FIELD_ID_MISS_CACHE.is_recent_miss(event_ty, state_key) {
        return Err(diesel::result::Error::NotFound.into());
    }
    let id = match data::room::get_state_field_id(event_ty, state_key).await {
        Ok(id) => id,
        Err(err) => {
            if err.is_not_found() {
                STATE_FIELD_ID_MISS_CACHE.record_miss(event_ty.clone(), state_key.to_owned());
            }
            return Err(err.into());
        }
    };
    STATE_FIELD_ID_CACHE.insert(event_ty.clone(), state_key.to_owned(), id);
    STATE_FIELD_CACHE.insert(DbRoomStateField {
        id,
        event_ty: event_ty.clone(),
        state_key: state_key.to_owned(),
    });
    Ok(id)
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
    if let Some(id) = STATE_FIELD_ID_CACHE.get(event_ty, state_key) {
        return Ok(id);
    }
    let id = data::room::ensure_state_field_id(event_ty, state_key).await?;
    STATE_FIELD_ID_CACHE.insert(event_ty.clone(), state_key.to_owned(), id);
    STATE_FIELD_CACHE.insert(DbRoomStateField {
        id,
        event_ty: event_ty.clone(),
        state_key: state_key.to_owned(),
    });
    Ok(id)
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
    STATE_FIELD_ID_CACHE.insert(field.event_ty.clone(), field.state_key.clone(), field.id);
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
        assert_eq!(STATE_FIELD_ID_CACHE.get(&event_ty, key), Some(field.id));
    }

    #[test]
    fn sharded_state_field_id_cache_roundtrip_and_clear() {
        let cache = ShardedStateFieldIdCache::new(64);
        assert!(cache.is_empty());
        assert_eq!(cache.get(&StateEventType::RoomCreate, ""), None);

        cache.insert(StateEventType::RoomCreate, String::new(), 42);
        cache.insert(
            StateEventType::RoomMember,
            "@alice:example.org".to_owned(),
            99,
        );

        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&StateEventType::RoomCreate, ""), Some(42));
        assert_eq!(
            cache.get(&StateEventType::RoomMember, "@alice:example.org"),
            Some(99)
        );
        assert_eq!(cache.get(&StateEventType::RoomEncryption, ""), None);

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.get(&StateEventType::RoomCreate, ""), None);

        let miss_cache = ShardedStateFieldIdMissCache::new(64);
        assert!(!miss_cache.is_recent_miss(&StateEventType::RoomEncryption, ""));
        miss_cache.record_miss(StateEventType::RoomEncryption, String::new());
        assert!(miss_cache.is_recent_miss(&StateEventType::RoomEncryption, ""));
        miss_cache.invalidate(&StateEventType::RoomEncryption, "");
        assert!(!miss_cache.is_recent_miss(&StateEventType::RoomEncryption, ""));
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_state_lookups_reuse_immutable_ids() {
        use salvo::prelude::*;
        use salvo::test::{ResponseExt, TestClient};
        use serde_json::{Value, json};

        use crate::core::room::RoomType;

        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(json!({
                "server_name": "cache.example",
                "db": {"url": "unused-test-config"},
                "ip_range_denylist": [],
            }))
            .unwrap()
        });
        let service = Service::new(crate::routing::root());

        let alice =
            crate::core::UserId::parse(format!("@cache_alice:{}", crate::config::server_name()))
                .unwrap();
        let device_id: crate::core::OwnedDeviceId = "CACHE_DEV".into();
        let token = "cache_alice_token";
        crate::data::user::create_user(&crate::data::user::NewDbUser {
            id: alice.clone(),
            ty: None,
            is_admin: false,
            is_guest: false,
            is_local: true,
            localpart: alice.localpart().to_owned(),
            server_name: alice.server_name().to_owned(),
            appservice_id: None,
            created_at: crate::core::UnixMillis::now(),
        })
        .await
        .unwrap();
        crate::data::user::device::create_device(&alice, &device_id, token, None, None)
            .await
            .unwrap();

        let mut create_res = TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .add_header("Authorization", format!("Bearer {token}"), true)
            .json(&json!({
                "name": "Cache Test Space",
                "creation_content": { "type": "m.space" }
            }))
            .send(&service)
            .await;
        let create_body = create_res.take_json::<Value>().await.unwrap();
        assert_eq!(
            create_res.status_code,
            Some(StatusCode::OK),
            "{create_body}"
        );
        let room_id: crate::core::OwnedRoomId =
            create_body["room_id"].as_str().unwrap().try_into().unwrap();

        // Clear all immutable lookup caches so the first calls warm them from PostgreSQL.
        STATE_FIELD_CACHE.clear();
        STATE_FIELD_ID_CACHE.clear();
        crate::event::EVENT_ID_BY_SN_CACHE.clear();
        crate::room::ROOM_TYPE_CACHE.clear();
        crate::room::ENCRYPTED_ROOM_CACHE.clear();

        let create_field_id = get_field_id(&StateEventType::RoomCreate, "").await.unwrap();
        let frame_id = crate::room::state::get_room_frame_id(&room_id, None)
            .await
            .unwrap();
        let create_event_id =
            crate::room::state::get_state_event_id(frame_id, &StateEventType::RoomCreate, "")
                .await
                .unwrap();
        let create_event_sn = crate::event::get_event_sn(&create_event_id).await.unwrap();
        assert_eq!(
            crate::event::get_event_id_by_sn(create_event_sn)
                .await
                .unwrap(),
            create_event_id
        );
        assert_eq!(
            crate::room::get_room_type(&room_id).await.unwrap(),
            Some(RoomType::Space)
        );
        assert!(!crate::room::is_encrypted(&room_id).await);

        // Warm caches must serve repeated immutable lookups with 0 SQL queries.
        let spy = crate::test_database::sql_spy::SqlSpy::install().await;
        assert_eq!(
            get_field_id(&StateEventType::RoomCreate, "").await.unwrap(),
            create_field_id
        );
        assert_eq!(
            crate::event::get_event_id_by_sn(create_event_sn)
                .await
                .unwrap(),
            create_event_id
        );
        assert_eq!(
            crate::room::get_room_type(&room_id).await.unwrap(),
            Some(RoomType::Space)
        );
        let warm_queries = spy.snapshot();
        assert_eq!(
            warm_queries.len(),
            0,
            "warm immutable lookup caches must execute 0 SQL queries, got: {warm_queries:#?}"
        );

        // Negative is_encrypted must NOT be cached: enabling encryption later must be observed.
        spy.uninstall().await;
        let mut enc_res = TestClient::put(format!(
            "http://localhost/_matrix/client/v3/rooms/{room_id}/state/m.room.encryption/"
        ))
        .add_header("Authorization", format!("Bearer {token}"), true)
        .json(&json!({ "algorithm": "m.megolm.v1.aes-sha2" }))
        .send(&service)
        .await;
        let enc_body = enc_res.take_json::<Value>().await.unwrap();
        assert_eq!(enc_res.status_code, Some(StatusCode::OK), "{enc_body}");

        assert!(crate::room::is_encrypted(&room_id).await);

        let spy = crate::test_database::sql_spy::SqlSpy::install().await;
        assert!(crate::room::is_encrypted(&room_id).await);
        let enc_warm_queries = spy.snapshot();
        assert_eq!(
            enc_warm_queries.len(),
            0,
            "positive is_encrypted cache must execute 0 SQL queries, got: {enc_warm_queries:#?}"
        );
        spy.uninstall().await;
    }
}
