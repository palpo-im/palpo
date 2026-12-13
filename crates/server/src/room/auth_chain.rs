use std::collections::{BTreeSet, HashSet, VecDeque};
use std::fmt::Debug;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use lru_cache::LruCache;

use crate::core::Seqnum;
use crate::core::identifiers::*;
use crate::data::schema::*;
use crate::room::timeline;
use crate::{AppResult, MatrixError};

type Bucket<'a> = BTreeSet<(Seqnum, &'a EventId)>;
const AUTH_CHAIN_CACHE_SHARDS: usize = 16;

#[inline]
fn auth_chain_shard_index(cache_key: &[Seqnum]) -> usize {
    let mut h: u64 = 0x9e37_79b9_7f4a_7c15;
    for &sn in cache_key {
        let mut z = (sn as u64) ^ h;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h = z ^ (z >> 27);
    }
    (h as usize) & (AUTH_CHAIN_CACHE_SHARDS - 1)
}

pub(crate) struct ShardedAuthChainCache {
    shards: [Mutex<LruCache<Vec<Seqnum>, Arc<[Seqnum]>>>; AUTH_CHAIN_CACHE_SHARDS],
}

impl ShardedAuthChainCache {
    fn new(total_capacity: usize) -> Self {
        let per_shard = total_capacity.div_ceil(AUTH_CHAIN_CACHE_SHARDS).max(1);
        Self {
            shards: std::array::from_fn(|_| Mutex::new(LruCache::new(per_shard))),
        }
    }

    pub(crate) fn get(&self, cache_key: &[Seqnum]) -> Option<Arc<[Seqnum]>> {
        self.shards[auth_chain_shard_index(cache_key)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(cache_key)
            .cloned()
    }

    pub(crate) fn insert(&self, cache_key: Vec<Seqnum>, chain_sns: Arc<[Seqnum]>) {
        self.shards[auth_chain_shard_index(&cache_key)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cache_key, chain_sns);
    }

    #[cfg(test)]
    pub(crate) fn clear(&self) {
        for shard in &self.shards {
            shard.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }
}

// Mutex is used per shard instead of RwLock because LruCache mutates internal state on reads
// (access ordering). 16 shards + Arc<[Seqnum]> eliminate global lock contention and Vec cloning.
pub(crate) static AUTH_CHAIN_CACHE: LazyLock<ShardedAuthChainCache> =
    LazyLock::new(|| ShardedAuthChainCache::new(100_000));

pub async fn get_auth_chain_ids<'a, I>(
    room_id: &'a RoomId,
    starting_event_ids: I,
) -> AppResult<Vec<OwnedEventId>>
where
    I: Iterator<Item = &'a EventId> + Clone + Debug + Send,
{
    let chain_sns = get_auth_chain_sns(room_id, starting_event_ids).await?;

    let full_auth_chain = events::table
        .filter(events::sn.eq_any(&chain_sns))
        .order_by(events::sn.asc())
        .select(events::id)
        .load::<OwnedEventId>(&mut crate::data::db())
        .await?;
    Ok(full_auth_chain)
}
pub async fn get_auth_chain_sns<'a, I>(
    room_id: &'a RoomId,
    starting_event_ids: I,
) -> AppResult<Vec<Seqnum>>
where
    I: Iterator<Item = &'a EventId> + Clone + Debug + Send,
{
    const NUM_BUCKETS: usize = 50; //TODO: change possible w/o disrupting db?
    const BUCKET: Bucket<'_> = BTreeSet::new();

    let started = Instant::now();
    let starting_events = events::table
        .filter(events::id.eq_any(starting_event_ids.clone()))
        .filter(events::sn.is_not_null())
        .select((events::id, events::sn, events::room_id))
        .load::<(OwnedEventId, Seqnum, OwnedRoomId)>(&mut crate::data::db())
        .await?
        .into_iter()
        .collect::<Vec<_>>();

    let mut buckets = [BUCKET; NUM_BUCKETS];
    for (event_id, event_sn, event_room_id) in &starting_events {
        // Cached chains are indexed by globally unique event sequence numbers.
        // Validate the caller's room before consulting either cache, just as
        // the uncached traversal validates every event it follows.
        if event_room_id != room_id {
            return Err(MatrixError::forbidden("auth event for incorrect room", None).into());
        }
        let index = event_sn % NUM_BUCKETS as i64;
        buckets[index as usize].insert((*event_sn, event_id));
    }

    debug!(
        starting_events = ?starting_events.len(),
        elapsed = ?started.elapsed(),
        "start",
    );

    let mut full_auth_chain: Vec<Seqnum> = Vec::with_capacity(starting_events.len());
    for bucket in buckets {
        let bucket_key: Vec<Seqnum> = bucket.iter().map(|i| i.0).collect();

        if bucket_key.is_empty() {
            continue;
        }

        if let Ok(Some(cached)) = get_cached_auth_chain(&bucket_key).await {
            full_auth_chain.extend_from_slice(&cached);
            continue;
        }

        let mut bucket_cache: Vec<_> = vec![];
        for (event_sn, event_id) in bucket {
            if let Ok(Some(cached)) = get_cached_auth_chain(&[event_sn]).await {
                bucket_cache.extend_from_slice(&cached);
                continue;
            }

            let auth_chain = get_event_auth_chain(room_id, event_id).await?;
            let _ = cache_auth_chain(vec![event_sn], auth_chain.as_slice()).await;
            bucket_cache.extend(auth_chain);
            debug!(
                ?event_id,
                elapsed = ?started.elapsed(),
                "Cache missed event"
            );
        }

        let _ = cache_auth_chain(bucket_key, bucket_cache.as_slice()).await;
        debug!(
            bucket_cache_length = ?bucket_cache.len(),
            elapsed = ?started.elapsed(),
            "Cache missed bucket",
        );

        full_auth_chain.extend(bucket_cache);
    }
    full_auth_chain.sort_unstable();
    full_auth_chain.dedup();
    debug!(
        chain_length = ?full_auth_chain.len(),
        elapsed = ?started.elapsed(),
        "done",
    );

    Ok(full_auth_chain)
}

#[tracing::instrument(level = "trace", skip(room_id))]
async fn get_event_auth_chain(room_id: &RoomId, event_id: &EventId) -> AppResult<Vec<Seqnum>> {
    let mut todo: VecDeque<_> = [event_id.to_owned()].into();
    let mut found = HashSet::new();

    while let Some(event_id) = todo.pop_front() {
        trace!(?event_id, "processing auth event");

        let pdu = timeline::get_pdu(&event_id).await?;
        if pdu.room_id != room_id {
            tracing::error!(
                ?event_id,
                ?room_id,
                wrong_room_id = ?pdu.room_id,
                "auth event for incorrect room"
            );
            return Err(MatrixError::forbidden("auth event for incorrect room", None).into());
        }

        let auth_events = events::table
            .filter(events::sn.is_not_null())
            .filter(events::id.eq_any(pdu.auth_events.iter().map(|e| &**e)))
            .select((events::id, events::sn, events::room_id))
            .load::<(OwnedEventId, Seqnum, OwnedRoomId)>(&mut crate::data::db())
            .await?;
        for (auth_event_id, auth_event_sn, auth_room_id) in auth_events {
            if auth_room_id != room_id {
                return Err(MatrixError::forbidden("auth event for incorrect room", None).into());
            }
            if found.insert(auth_event_sn) {
                // A profile change authenticates against its predecessor. Its
                // already resolved chain is a transitive subset of this one.
                // Check the room before consulting the shared cache.
                if let Some(chain) = AUTH_CHAIN_CACHE.get(&[auth_event_sn]) {
                    found.extend(chain.iter().copied());
                    continue;
                }
                tracing::trace!(
                    ?auth_event_id,
                    ?auth_event_sn,
                    "adding auth event to processing queue"
                );

                todo.push_back(auth_event_id);
            }
        }
    }

    Ok(found.into_iter().collect())
}

async fn get_cached_auth_chain(cache_key: &[Seqnum]) -> AppResult<Option<Arc<[Seqnum]>>> {
    // Check sharded RAM cache
    if let Some(result) = AUTH_CHAIN_CACHE.get(cache_key) {
        return Ok(Some(result));
    }

    let chain_sns = event_auth_chains::table
        .find(cache_key)
        .select(event_auth_chains::chain_sns)
        .first::<Vec<Option<Seqnum>>>(&mut crate::data::db())
        .await
        .optional()?;

    if let Some(chain_sns) = chain_sns {
        let chain_sns: Arc<[Seqnum]> = chain_sns.into_iter().flatten().collect::<Vec<_>>().into();
        // Cache in RAM
        AUTH_CHAIN_CACHE.insert(cache_key.to_owned(), Arc::clone(&chain_sns));

        return Ok(Some(chain_sns));
    }

    Ok(None)
}

pub async fn cache_auth_chain(cache_key: Vec<Seqnum>, chain_sns: &[Seqnum]) -> AppResult<()> {
    diesel::insert_into(event_auth_chains::table)
        .values((
            event_auth_chains::cache_key.eq(&cache_key),
            event_auth_chains::chain_sns.eq(chain_sns),
        ))
        .on_conflict(event_auth_chains::cache_key)
        .do_update()
        .set(event_auth_chains::chain_sns.eq(chain_sns))
        .execute(&mut crate::data::db())
        .await
        .ok();

    let chain_sns: Arc<[Seqnum]> = Arc::from(chain_sns);
    // Cache in RAM
    AUTH_CHAIN_CACHE.insert(cache_key, chain_sns);

    Ok(())
}

#[cfg(test)]
#[path = "auth_chain/federation_access_tests.rs"]
mod federation_access_tests;
