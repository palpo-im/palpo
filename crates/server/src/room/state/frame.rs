use std::convert::Infallible;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use lru_cache::LruCache;

use super::{CompressedState, StateDiff};
use crate::core::identifiers::*;
use crate::{AppResult, MatrixError, data};

const FRAME_CACHE_SHARDS: usize = 16;

#[inline]
fn frame_shard_index(frame_id: i64) -> usize {
    let mut z = frame_id as u64;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    (z as usize) & (FRAME_CACHE_SHARDS - 1)
}

pub struct ShardedFrameInfoCache {
    shards: [Mutex<LruCache<i64, Arc<[FrameInfo]>>>; FRAME_CACHE_SHARDS],
}

pub struct ShardedFrameInfoCacheGuard<'a> {
    guards: [MutexGuard<'a, LruCache<i64, Arc<[FrameInfo]>>>; FRAME_CACHE_SHARDS],
}

impl ShardedFrameInfoCacheGuard<'_> {
    pub fn clear(&mut self) {
        for guard in &mut self.guards {
            guard.clear();
        }
    }

    pub fn len(&self) -> usize {
        self.guards.iter().map(|guard| guard.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl ShardedFrameInfoCache {
    pub fn new(total_capacity: usize) -> Self {
        let per_shard = total_capacity.div_ceil(FRAME_CACHE_SHARDS).max(1);
        Self {
            shards: std::array::from_fn(|_| Mutex::new(LruCache::new(per_shard))),
        }
    }

    pub fn get(&self, frame_id: i64) -> Option<Arc<[FrameInfo]>> {
        self.shards[frame_shard_index(frame_id)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&frame_id)
            .cloned()
    }

    pub fn insert(&self, frame_id: i64, info: Arc<[FrameInfo]>) {
        self.shards[frame_shard_index(frame_id)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(frame_id, info);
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

    /// Acquire all shards in deterministic order for test inspection/reset callers.
    pub fn lock(&self) -> Result<ShardedFrameInfoCacheGuard<'_>, Infallible> {
        let guards =
            std::array::from_fn(|idx| self.shards[idx].lock().unwrap_or_else(|e| e.into_inner()));
        Ok(ShardedFrameInfoCacheGuard { guards })
    }
}

pub static STATE_INFO_CACHE: LazyLock<ShardedFrameInfoCache> =
    LazyLock::new(|| ShardedFrameInfoCache::new(100_000));

#[derive(Clone, Default)]
pub struct FrameInfo {
    pub frame_id: i64,
    pub full_state: Arc<CompressedState>,
    pub appended: Arc<CompressedState>,
    pub disposed: Arc<CompressedState>,
}

/// Returns an `Arc`-shared slice of frame layers from root to `frame_id`,
/// avoiding deep `Vec<FrameInfo>` cloning on every cache hit.
pub async fn load_frame_info_arc(frame_id: i64) -> AppResult<Arc<[FrameInfo]>> {
    if let Some(cached) = STATE_INFO_CACHE.get(frame_id) {
        return Ok(cached);
    }

    let StateDiff {
        parent_id,
        appended,
        disposed,
    } = super::load_state_diff(frame_id).await?;

    if let Some(parent_id) = parent_id {
        let parent_info = Box::pin(load_frame_info_arc(parent_id)).await?;
        let mut full_state = (*parent_info.last().expect("at least one frame").full_state).clone();
        full_state.extend(appended.iter().copied());
        for r in disposed.iter() {
            full_state.remove(r);
        }

        let mut info = Vec::with_capacity(parent_info.len() + 1);
        info.extend_from_slice(&parent_info);
        info.push(FrameInfo {
            frame_id,
            full_state: Arc::new(full_state),
            appended,
            disposed,
        });
        let arc: Arc<[FrameInfo]> = info.into();
        STATE_INFO_CACHE.insert(frame_id, Arc::clone(&arc));

        Ok(arc)
    } else {
        let arc: Arc<[FrameInfo]> = vec![FrameInfo {
            frame_id,
            full_state: Arc::clone(&appended),
            appended,
            disposed,
        }]
        .into();
        STATE_INFO_CACHE.insert(frame_id, Arc::clone(&arc));
        Ok(arc)
    }
}

/// Returns a stack with info on state_hash, full state, added diff and removed diff for the
/// selected state_hash and each parent layer.
pub async fn load_frame_info(frame_id: i64) -> AppResult<Vec<FrameInfo>> {
    Ok(load_frame_info_arc(frame_id).await?.to_vec())
}

/// Initial state and remote membership stubs can legitimately have no local
/// parent frame. A failed lookup, however, must never start a new state chain.
pub(super) fn frame_if_present(result: AppResult<i64>) -> AppResult<Option<i64>> {
    match result {
        Ok(id) => Ok(Some(id)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error),
    }
}

pub async fn get_room_frame_id(room_id: &RoomId, until_sn: Option<i64>) -> AppResult<i64> {
    data::room::get_room_frame_id(room_id, until_sn)
        .await?
        .ok_or(MatrixError::not_found("room frame is not found").into())
}

pub async fn get_pdu_frame_id(event_id: &EventId) -> AppResult<i64> {
    data::room::get_pdu_frame_id(event_id)
        .await?
        .ok_or(MatrixError::not_found("pdu frame is not found").into())
}

pub async fn get_pdu_before_frame_id(event_id: &EventId) -> AppResult<i64> {
    data::room::get_pdu_before_frame_id(event_id)
        .await?
        .ok_or(MatrixError::not_found("pdu state-before frame is not found").into())
}
/// Returns (state_hash, already_existed)
pub async fn ensure_frame(room_id: &RoomId, hash_data: Vec<u8>) -> AppResult<i64> {
    Ok(data::room::ensure_state_frame(room_id, hash_data).await?)
}

pub async fn get_frame_id(room_id: &RoomId, hash_data: &[u8]) -> AppResult<i64> {
    Ok(data::room::get_state_frame_id(room_id, hash_data).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AppError;

    #[test]
    fn only_missing_frames_can_start_a_new_state_chain() {
        assert_eq!(frame_if_present(Ok(17)).unwrap(), Some(17));
        let absent = MatrixError::not_found("room frame is not found").into();
        assert_eq!(frame_if_present(Err(absent)).unwrap(), None);
        let missing_hash = data::DataError::Diesel(diesel::result::Error::NotFound);
        assert_eq!(frame_if_present(Err(missing_hash.into())).unwrap(), None);
        let failure = data::DataError::internal("frame read failed");
        assert!(matches!(
            frame_if_present(Err(failure.into())),
            Err(AppError::Data(data::DataError::Internal(_)))
        ));
    }
}
