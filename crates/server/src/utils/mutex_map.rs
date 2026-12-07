use std::collections::HashMap;
use std::fmt::Debug;
use std::hash::Hash;
use std::sync::Arc;
use std::sync::TryLockError::WouldBlock;

use tokio::sync::OwnedMutexGuard as Omg;

use crate::{AppError, AppResult};

/// Map of Mutexes
pub struct MutexMap<Key, Val> {
    map: Arc<std::sync::Mutex<HashMap<Key, Arc<tokio::sync::Mutex<Val>>>>>,
}

pub struct MutexMapGuard<Key: Eq + Hash, Val> {
    key: Key,
    map: Arc<std::sync::Mutex<HashMap<Key, Arc<tokio::sync::Mutex<Val>>>>>,
    val: Omg<Val>,
}

impl<Key, Val> MutexMap<Key, Val>
where
    Key: Clone + Eq + Hash + Send,
    Val: Default + Send,
{
    #[must_use]
    pub fn new() -> Self {
        Self {
            map: Default::default(),
        }
    }

    #[tracing::instrument(level = "trace", skip(self))]
    pub async fn lock<'a, K>(&'a self, k: &'a K) -> MutexMapGuard<Key, Val>
    where
        K: Debug + Send + ?Sized + Sync,
        Key: TryFrom<&'a K>,
        <Key as TryFrom<&'a K>>::Error: Debug,
    {
        let key: Key = k.try_into().expect("failed to construct key");
        let val = self
            .map
            .lock()
            .expect("locked")
            .entry(key.clone())
            .or_default()
            .clone();

        MutexMapGuard::<Key, Val> {
            key,
            map: Arc::clone(&self.map),
            val: val.lock_owned().await,
        }
    }

    #[tracing::instrument(level = "trace", skip(self))]
    pub fn try_lock<'a, K>(&self, k: &'a K) -> AppResult<MutexMapGuard<Key, Val>>
    where
        K: Debug + Send + ?Sized + Sync,
        Key: TryFrom<&'a K>,
        <Key as TryFrom<&'a K>>::Error: Debug,
    {
        let key: Key = k.try_into().expect("failed to construct key");
        let val = self
            .map
            .lock()
            .expect("locked")
            .entry(key.clone())
            .or_default()
            .clone();

        Ok(MutexMapGuard::<Key, Val> {
            key,
            map: Arc::clone(&self.map),
            val: val
                .try_lock_owned()
                .map_err(|_| AppError::internal("would yield"))?,
        })
    }

    #[tracing::instrument(level = "trace", skip(self))]
    pub fn try_try_lock<'a, K>(&self, k: &'a K) -> AppResult<MutexMapGuard<Key, Val>>
    where
        K: Debug + Send + ?Sized + Sync,
        Key: TryFrom<&'a K>,
        <Key as TryFrom<&'a K>>::Error: Debug,
    {
        let key: Key = k.try_into().expect("failed to construct key");
        let val = self
            .map
            .try_lock()
            .map_err(|e| match e {
                WouldBlock => AppError::internal("would block"),
                _ => panic!("{e:?}"),
            })?
            .entry(key.clone())
            .or_default()
            .clone();

        Ok(MutexMapGuard::<Key, Val> {
            key,
            map: Arc::clone(&self.map),
            val: val
                .try_lock_owned()
                .map_err(|_| AppError::internal("would yield"))?,
        })
    }

    #[must_use]
    pub fn contains(&self, k: &Key) -> bool {
        self.map.lock().expect("locked").contains_key(k)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.lock().expect("locked").is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.map.lock().expect("locked").len()
    }
}

impl<Key, Val> Default for MutexMap<Key, Val>
where
    Key: Clone + Eq + Hash + Send,
    Val: Default + Send,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<Key: Eq + Hash, Val> Drop for MutexMapGuard<Key, Val> {
    #[tracing::instrument(name = "unlock", level = "trace", skip_all)]
    fn drop(&mut self) {
        let mutex = Omg::mutex(&self.val);
        if Arc::strong_count(mutex) <= 2 {
            let mut map = self.map.lock().expect("locked");
            if map
                .get(&self.key)
                .is_some_and(|stored| Arc::ptr_eq(stored, mutex) && Arc::strong_count(stored) == 2)
            {
                map.remove(&self.key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn releasing_one_key_preserves_other_holders_and_waiters() {
        let map = MutexMap::<String, ()>::new();
        let first = map.lock("first").await;
        let second = map.try_lock("second").unwrap();
        let mut waiter = Box::pin(map.lock("first"));
        assert!(futures_util::poll!(&mut waiter).is_pending());
        drop(first);
        assert!(map.try_try_lock("first").is_err());
        let next = waiter.await;
        drop(second);
        assert_eq!(map.len(), 1);
        drop(next);
        assert!(map.is_empty());
    }
}
