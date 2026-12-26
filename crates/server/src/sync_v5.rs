use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicI64, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, Mutex};

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::core::client::filter::RoomEventFilter;
use crate::core::client::sync_events::v5::*;
use crate::core::client::sync_events::{self};
use crate::core::events::direct::DirectEventContent;
use crate::core::events::receipt::{
    ReceiptEventContent, ReceiptType, SyncReceiptEvent, combine_receipt_event_contents,
};
use crate::core::events::room::member::MembershipState;
use crate::core::events::{
    AnyRawAccountDataEvent, GlobalAccountDataEventType, StateEventType, TimelineEventType,
};
use crate::core::identifiers::*;
use crate::core::{Seqnum, UnixMillis};
use crate::data::schema::*;
use crate::data::{DataResult, connect};
use crate::event::{BatchToken, ignored_filter_with_ignored_users};
use crate::room::{self, filter_rooms, state};
use crate::sync_v3::{DEFAULT_BUMP_TYPES, TimelineData};
use crate::{AppResult, data, extract_variant};

#[cfg(test)]
mod cache_coalesce_review_tests;
#[cfg(test)]
mod invitation_tests;
#[cfg(test)]
mod lazy_member_tests;
#[cfg(test)]
mod membership_tests;
#[cfg(test)]
mod multi_instance_fence_review_tests;
#[cfg(feature = "unstable-msc4559")]
mod presence;
#[cfg(feature = "unstable-msc4262")]
mod profiles;
#[cfg(test)]
mod resource_review_tests;
mod state_batch;
#[cfg(feature = "unstable-msc4480")]
mod sticky;
#[cfg(test)]
mod typing_batch_review_tests;

/// Apply a sliding-sync list's filter pipeline to the candidate room sets.
///
/// Returns the rooms (in input order) that survive the `is_invite`,
/// `room_types`, `not_room_types`, `is_dm`, and `is_encrypted` filters from
/// the request. Used by both `process_lists` (which sorts and slices the
/// result for ops) and the `since_sn > curr_sn` fast path (for counts and
/// deciding whether selected rooms still need delivery).
async fn compute_active_rooms<'a>(
    list: &sync_events::v5::ReqList,
    all_invited_rooms: &[&'a RoomId],
    all_joined_rooms: &[&'a RoomId],
    all_rooms: &[&'a RoomId],
    dm_rooms: &HashSet<OwnedRoomId>,
) -> AppResult<Vec<&'a RoomId>> {
    let mut active_rooms: Vec<&'a RoomId> = match list.filters.as_ref().and_then(|f| f.is_invite) {
        Some(true) => all_invited_rooms.to_vec(),
        Some(false) => all_joined_rooms.to_vec(),
        None => all_rooms.to_vec(),
    };

    // Apply not_room_types filter
    if let Some(filter) = list.filters.as_ref().map(|f| &f.not_room_types)
        && !filter.is_empty()
    {
        active_rooms = filter_rooms(&active_rooms, filter, true).await;
    }

    // Apply room_types filter
    if let Some(filter) = list.filters.as_ref().and_then(|f| {
        if f.room_types.is_empty() {
            None
        } else {
            Some(&f.room_types)
        }
    }) {
        active_rooms = filter_rooms(&active_rooms, filter, false).await;
    }

    // Apply is_dm filter
    match list.filters.as_ref().and_then(|f| f.is_dm) {
        Some(true) => active_rooms.retain(|r| dm_rooms.contains(*r)),
        Some(false) => active_rooms.retain(|r| !dm_rooms.contains(*r)),
        None => {}
    }

    // Apply is_encrypted filter
    if let Some(want_encrypted) = list.filters.as_ref().and_then(|f| f.is_encrypted) {
        let encrypted = state_batch::encrypted_rooms(&active_rooms).await?;
        active_rooms.retain(|room| encrypted.contains(*room) == want_encrypted);
    }

    Ok(active_rooms)
}

/// The idle path can fall through to process_lists. Share one lazy snapshot
/// across both paths, without querying activity for count-only polls.
struct ListActivity<'a> {
    user: &'a UserId,
    all: &'a [&'a RoomId],
    joined: &'a [&'a RoomId],
    invited: &'a [&'a RoomId],
    knocked: &'a [&'a RoomId],
    next_batch: Seqnum,
    snapshot: tokio::sync::OnceCell<BTreeMap<String, Seqnum>>,
}

impl<'a> ListActivity<'a> {
    async fn candidates(
        &self,
        list: &ReqList,
        dm_rooms: &HashSet<OwnedRoomId>,
    ) -> AppResult<Vec<&'a RoomId>> {
        compute_active_rooms(list, self.invited, self.joined, self.all, dm_rooms).await
    }

    async fn load(&self) -> AppResult<BTreeMap<String, Seqnum>> {
        use diesel::sql_types::{Array, BigInt, Text};

        #[derive(QueryableByName)]
        struct Activity {
            #[diesel(sql_type = Text)]
            room_id: String,
            #[diesel(sql_type = BigInt)]
            sn: Seqnum,
        }

        // One descending index seek per joined room. For stripped state only
        // the user's own membership is visible. Remote invites and knocks
        // may have a membership sequence but no live event point.
        let joined: Vec<_> = self.joined.iter().map(|r| r.as_str()).collect();
        let stripped: Vec<_> = self
            .invited
            .iter()
            .chain(self.knocked)
            .map(|r| r.as_str())
            .collect();
        let rows = diesel::sql_query(
            "SELECT r.room_id, p.live_published_sn AS sn
             FROM unnest($1::text[]) AS r(room_id)
             CROSS JOIN LATERAL (
                 SELECT live_published_sn FROM event_points
                 WHERE room_id = r.room_id AND live_published_sn < $2
                 ORDER BY live_published_sn DESC LIMIT 1
             ) p
             UNION ALL
             SELECT m.room_id, COALESCE(p.live_published_sn, m.event_sn) AS sn
             FROM unnest($3::text[]) AS r(room_id)
             CROSS JOIN LATERAL (
                 SELECT room_id, event_id, event_sn, membership FROM room_users
                 WHERE user_id = $4 AND room_id = r.room_id
                 ORDER BY id DESC LIMIT 1
             ) m
             LEFT JOIN event_points p ON p.room_id = m.room_id AND p.event_id = m.event_id
             WHERE m.membership IN ('invite', 'knock')
               AND COALESCE(p.live_published_sn, m.event_sn) < $2",
        )
        .bind::<Array<Text>, _>(&joined)
        .bind::<BigInt, _>(self.next_batch)
        .bind::<Array<Text>, _>(&stripped)
        .bind::<Text, _>(self.user)
        .load::<Activity>(&mut data::db())
        .await?;
        Ok(rows.into_iter().map(|row| (row.room_id, row.sn)).collect())
    }

    async fn sort(&self, rooms: &mut [&RoomId]) -> AppResult<()> {
        if rooms.len() < 2 {
            return Ok(());
        }
        let activity = self.snapshot.get_or_try_init(|| self.load()).await?;
        rooms.sort_unstable_by(|a, b| {
            activity
                .get(b.as_str())
                .cmp(&activity.get(a.as_str()))
                .then_with(|| a.cmp(b))
        });
        Ok(())
    }
}

type ListWindow = BTreeMap<usize, OwnedRoomId>;
pub(crate) type ListWindows = BTreeMap<String, ListWindow>;
type RequiredStateMap = BTreeMap<OwnedRoomId, BTreeMap<String, BTreeMap<String, Seqnum>>>;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct SlidingSyncCache {
    #[cfg(feature = "unstable-msc4480")]
    #[serde(default)]
    sticky_delivery: sticky::Delivery,
    lists: BTreeMap<String, sync_events::v5::ReqList>,
    #[serde(default)]
    list_counts: BTreeMap<String, usize>,
    subscriptions: BTreeMap<OwnedRoomId, sync_events::v5::RoomSubscription>,
    known_rooms: KnownRooms, // For every room, the room_since_sn number
    /// The exact positions last served for each list, independently of event cursors.
    #[serde(default)]
    list_windows: ListWindows,
    /// Windows offered in responses, awaiting the exact response token.
    #[serde(default)]
    pending_list_windows: BTreeMap<String, ListWindows>,
    /// Legacy caches recorded offered windows without client acknowledgement.
    #[serde(default)]
    list_window_acknowledgements: bool,
    extensions: sync_events::v5::ExtensionsConfig,
    // Legacy event-only history cannot be pruned by room/key. Re-send its
    // current state once when migrating to the bounded projection below.
    #[serde(default, skip_serializing)]
    required_state: BTreeSet<Seqnum>,
    #[serde(default)]
    required_state_by_room: RequiredStateMap,
    #[serde(default)]
    pending_required_state: BTreeMap<String, RequiredStateMap>,
    #[serde(default)]
    required_state_refresh: bool,
    #[serde(default)]
    required_state_config: Vec<u8>,
    #[serde(default)]
    required_state_generation: u64,
    /// Rooms whose full member profiles this connection has acknowledged (MSC4262).
    ///
    /// Tracked separately from `known_rooms` because a room can have been delivered long
    /// before the profiles extension was switched on, or before a selector started
    /// covering it -- and in both cases it still needs its snapshot.
    #[serde(default)]
    profile_rooms: BTreeSet<OwnedRoomId>,
    /// Snapshots sent in responses that the client has not acknowledged with their token.
    #[serde(default)]
    pending_profile_rooms: BTreeMap<Seqnum, BTreeSet<OwnedRoomId>>,
    /// Users whose non-null profile data this client has acknowledged.
    #[serde(default)]
    profile_users: BTreeSet<OwnedUserId>,
    /// User tracking changes awaiting acknowledgement of their response token.
    #[serde(default)]
    pending_profile_users: BTreeMap<Seqnum, PendingProfileUsers>,
    /// Currently visible users whose initial MSC4559 state this connection has acknowledged.
    #[cfg(feature = "unstable-msc4559")]
    #[serde(default)]
    presence_users: BTreeSet<OwnedUserId>,
    /// Initial states sent in responses that have not been acknowledged yet.
    #[cfg(feature = "unstable-msc4559")]
    #[serde(default)]
    pending_presence_users: BTreeMap<String, PendingPresenceUsers>,
    /// Latest unsent presence stream position for each currently visible user.
    #[cfg(feature = "unstable-msc4559")]
    #[serde(default)]
    presence_queue: BTreeMap<OwnedUserId, Seqnum>,
    /// The `sliding_sync_connections.version` this copy was loaded or last written at, or
    /// `None` when no row was known to exist. Stored in its own column, not in the blob.
    #[serde(skip)]
    db_version: Option<i64>,
    /// Last persisted `sliding_sync_connections.updated_at` timestamp observed for this row.
    #[serde(skip)]
    db_updated_at: i64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct PendingProfileUsers {
    added: BTreeSet<OwnedUserId>,
    removed: BTreeSet<OwnedUserId>,
}

#[cfg(feature = "unstable-msc4559")]
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct PendingPresenceUsers {
    sent: BTreeMap<OwnedUserId, Seqnum>,
    initial: BTreeSet<OwnedUserId>,
    removed: BTreeSet<OwnedUserId>,
}

fn require_list_window_acknowledgements(cached: &mut SlidingSyncCache) {
    if !cached.list_window_acknowledgements {
        cached.list_windows.clear();
        cached.pending_list_windows.clear();
        cached.list_window_acknowledgements = true;
    }
}

#[cfg(feature = "unstable-msc4262")]
fn apply_sticky_profiles_config(
    current: &mut sync_events::v5::ProfilesConfig,
    cached: &sync_events::v5::ProfilesConfig,
) {
    some_or_sticky(&mut current.enabled, cached.enabled);
    some_or_sticky(&mut current.lists, cached.lists.clone());
    some_or_sticky(&mut current.rooms, cached.rooms.clone());
    some_or_sticky(&mut current.fields, cached.fields.clone());
}

#[cfg(feature = "unstable-msc4559")]
fn apply_sticky_presence_config(
    current: &mut sync_events::v5::PresenceConfig,
    cached: &sync_events::v5::PresenceConfig,
) {
    some_or_sticky(&mut current.enabled, cached.enabled);
    some_or_sticky(&mut current.lists, cached.lists.clone());
    some_or_sticky(&mut current.rooms, cached.rooms.clone());
}

#[cfg(feature = "unstable-msc4559")]
fn acknowledge_presence_updates(cached: &mut SlidingSyncCache, delivery: &str) -> bool {
    let Some(users) = cached.pending_presence_users.remove(delivery) else {
        return false;
    };
    // A returned token identifies the response the client actually received. Older or
    // concurrently prepared offers must never be accepted later as if they were returned.
    cached.pending_presence_users.clear();
    for user_id in users.removed {
        cached.presence_users.remove(&user_id);
    }
    cached.presence_users.extend(users.initial);
    for (user_id, sent_sn) in users.sent {
        if cached
            .presence_queue
            .get(&user_id)
            .is_some_and(|queued_sn| *queued_sn <= sent_sn)
        {
            cached.presence_queue.remove(&user_id);
        }
    }
    true
}

#[cfg(feature = "unstable-msc4262")]
fn profile_snapshot_config_changed(
    previous: &sync_events::v5::ProfilesConfig,
    current: &sync_events::v5::ProfilesConfig,
) -> bool {
    let enabled_now = current.enabled.unwrap_or(false);
    let newly_enabled = enabled_now && !previous.enabled.unwrap_or(false);
    newly_enabled || current.fields != previous.fields
}

#[cfg(feature = "unstable-msc4262")]
fn acknowledge_profile_updates(cached: &mut SlidingSyncCache, since_sn: Seqnum) -> bool {
    let stale_rooms: Vec<Seqnum> = cached
        .pending_profile_rooms
        .range(..since_sn)
        .map(|(sn, _)| *sn)
        .collect();
    let stale_users: Vec<Seqnum> = cached
        .pending_profile_users
        .range(..since_sn)
        .map(|(sn, _)| *sn)
        .collect();
    let accepted_rooms = cached.pending_profile_rooms.remove(&since_sn);
    let accepted_users = cached.pending_profile_users.remove(&since_sn);
    let changed = accepted_rooms.is_some()
        || accepted_users.is_some()
        || !stale_rooms.is_empty()
        || !stale_users.is_empty();
    if !changed {
        return false;
    }
    for sn in stale_rooms {
        cached.pending_profile_rooms.remove(&sn);
    }
    for sn in stale_users {
        cached.pending_profile_users.remove(&sn);
    }
    if let Some(rooms) = accepted_rooms {
        cached.profile_rooms.extend(rooms);
    }
    if let Some(users) = accepted_users {
        cached.profile_users.extend(users.added);
        for user_id in users.removed {
            cached.profile_users.remove(&user_id);
        }
    }
    true
}

type ConnectionKey = (OwnedUserId, OwnedDeviceId, Option<String>);

fn connection_key(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
) -> ConnectionKey {
    (user_id.to_owned(), device_id.to_owned(), conn_id.clone())
}

/// One sliding sync connection's cache as held by this process.
///
/// The database row is authoritative across instances; this copy is only trusted while its
/// `db_version` matches the row's. See [`refresh_connection`] and [`update_connection`].
struct Connection {
    cache: Mutex<SlidingSyncCache>,
    last_access: AtomicI64,
    /// Serializes this process's writes and reloads of the connection, so that in-process
    /// requests never conflict with each other -- only with other instances.
    write: tokio::sync::Mutex<()>,
}

impl Connection {
    fn new(cache: SlidingSyncCache) -> Self {
        Self {
            cache: Mutex::new(cache),
            last_access: AtomicI64::new(UnixMillis::now().get() as i64),
            write: tokio::sync::Mutex::new(()),
        }
    }

    fn touch(&self) {
        self.last_access
            .store(UnixMillis::now().get() as i64, AtomicOrdering::Relaxed);
    }

    fn lock(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, SlidingSyncCache>> {
        self.cache.lock()
    }
}

/// In-memory cache backed by database for cross-instance persistence.
/// The local cache provides fast access; the versioned database row is authoritative.
static CONNECTIONS: LazyLock<Mutex<BTreeMap<ConnectionKey, Arc<Connection>>>> =
    LazyLock::new(Default::default);

/// How many times a write that lost a race with another instance is rebased and retried.
const MAX_CONNECTION_WRITE_ATTEMPTS: usize = 3;

const MAX_CACHED_CONNECTIONS: usize = 4096;
const MAX_DEVICE_CACHED_CONNECTIONS: usize = 16;
const MEMORY_CONNECTION_EXPIRY_MS: i64 = 60 * 60 * 1000;

/// Independent of database rows, including entries whose first INSERT failed.
fn expire_memory_connections(cache: &mut BTreeMap<ConnectionKey, Arc<Connection>>, now: i64) {
    cache.retain(|_, entry| {
        Arc::strong_count(entry) > 1
            || now.saturating_sub(entry.last_access.load(AtomicOrdering::Relaxed))
                < MEMORY_CONNECTION_EXPIRY_MS
    });
}

fn evict_oldest_connection(
    cache: &mut BTreeMap<ConnectionKey, Arc<Connection>>,
    device: Option<(&UserId, &DeviceId)>,
) -> bool {
    let oldest = cache
        .iter()
        .filter(|((user, id, _), entry)| {
            Arc::strong_count(entry) == 1
                && device.is_none_or(|(wanted_user, wanted_device)| {
                    user == wanted_user && id == wanted_device
                })
        })
        .min_by_key(|(_, entry)| entry.last_access.load(AtomicOrdering::Relaxed))
        .map(|(key, _)| key.clone());
    oldest.is_some_and(|key| cache.remove(&key).is_some())
}

/// Whether this process's copy of a connection is out of date with the database.
///
/// Versions come from a global sequence, so any difference -- including a row that was
/// deleted, or created, by another instance -- means someone else wrote it.
fn connection_needs_reload(cached_version: Option<i64>, db_version: Option<i64>) -> bool {
    cached_version != db_version
}

/// Reads a connection's persisted cache, or `None` when it has no row.
async fn read_connection(key: &ConnectionKey) -> DataResult<Option<SlidingSyncCache>> {
    let (user_id, device_id, conn_id) = key;
    let row = sliding_sync_connections::table
        .filter(sliding_sync_connections::user_id.eq(user_id.as_str()))
        .filter(sliding_sync_connections::device_id.eq(device_id.as_str()))
        .filter(sliding_sync_connections::conn_id.eq(conn_id.as_deref().unwrap_or("")))
        .select((
            sliding_sync_connections::cache_data,
            sliding_sync_connections::version,
            sliding_sync_connections::updated_at,
        ))
        .first::<(serde_json::Value, i64, i64)>(&mut crate::data::db())
        .await
        .optional()?;
    Ok(row.map(|(json, version, updated_at)| {
        let mut cache = serde_json::from_value::<SlidingSyncCache>(json).unwrap_or_default();
        cache.db_version = Some(version);
        cache.db_updated_at = updated_at;
        cache
    }))
}

#[cfg(test)]
async fn read_connection_version(key: &ConnectionKey) -> DataResult<Option<i64>> {
    Ok(read_connection_version_and_updated_at(key)
        .await?
        .map(|(version, _)| version))
}

async fn read_connection_version_and_updated_at(
    key: &ConnectionKey,
) -> DataResult<Option<(i64, i64)>> {
    let (user_id, device_id, conn_id) = key;
    sliding_sync_connections::table
        .filter(sliding_sync_connections::user_id.eq(user_id.as_str()))
        .filter(sliding_sync_connections::device_id.eq(device_id.as_str()))
        .filter(sliding_sync_connections::conn_id.eq(conn_id.as_deref().unwrap_or("")))
        .select((
            sliding_sync_connections::version,
            sliding_sync_connections::updated_at,
        ))
        .first::<(i64, i64)>(&mut crate::data::db())
        .await
        .optional()
        .map_err(Into::into)
}

/// Minimum interval between expiry-only refreshes of `sliding_sync_connections.updated_at`
/// when a polling connection's serialized `cache_data` remains unchanged (15 minutes).
const CONNECTION_TOUCH_INTERVAL_MS: i64 = 15 * 60 * 1000;

/// Refreshes `sliding_sync_connections.updated_at` without rewriting `cache_data` or bumping
/// `version`, keeping active connections alive across `cleanup_expired_connections` while
/// preserving no-op JSONB write coalescing.
async fn touch_connection_updated_at(key: &ConnectionKey, now: i64) {
    let (user_id, device_id, conn_id) = key;
    if let Err(e) = diesel::update(
        sliding_sync_connections::table
            .filter(sliding_sync_connections::user_id.eq(user_id.as_str()))
            .filter(sliding_sync_connections::device_id.eq(device_id.as_str()))
            .filter(sliding_sync_connections::conn_id.eq(conn_id.as_deref().unwrap_or("")))
            .filter(sliding_sync_connections::updated_at.lt(now)),
    )
    .set(sliding_sync_connections::updated_at.eq(now))
    .execute(&mut crate::data::db())
    .await
    {
        tracing::warn!("failed to refresh sliding sync connection expiry: {e}");
    }
}

/// Load a connection cache from the database if not present in memory.
async fn load_or_create_connection(
    user_id: &OwnedUserId,
    device_id: &OwnedDeviceId,
    conn_id: &Option<String>,
) -> Arc<Connection> {
    let key = (user_id.clone(), device_id.clone(), conn_id.clone());
    if let Some(entry) = CONNECTIONS.lock().unwrap().get(&key) {
        entry.touch();
        return Arc::clone(entry);
    }

    // Try to load from database
    let db_cache = read_connection(&key)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

    // Re-check under the lock: another task may have loaded/created (and possibly
    // already mutated and persisted) the entry for this key while we were awaiting
    // the DB load above. Keep the existing entry if so; only insert our freshly
    // loaded default when the key is still vacant. Without this, the last writer
    // would clobber a concurrent task's cache, losing sticky list/subscription/
    // required-state updates on startup or after expiry.
    let mut cache = CONNECTIONS.lock().unwrap();
    expire_memory_connections(&mut cache, UnixMillis::now().get() as i64);
    if let Some(entry) = cache.get(&key) {
        entry.touch();
        return Arc::clone(entry);
    }
    let device_entries = cache
        .keys()
        .filter(|(user, device, _)| user == user_id && device == device_id)
        .count();
    if device_entries >= MAX_DEVICE_CACHED_CONNECTIONS
        && !evict_oldest_connection(&mut cache, Some((user_id, device_id)))
    {
        // All slots are currently in use. Serve this request from a detached
        // database-backed entry; never grow the cache or evict an active lock.
        return Arc::new(Connection::new(db_cache));
    }
    if cache.len() >= MAX_CACHED_CONNECTIONS && !evict_oldest_connection(&mut cache, None) {
        return Arc::new(Connection::new(db_cache));
    }
    let entry = cache
        .entry(key)
        .or_insert_with(|| Arc::new(Connection::new(db_cache)));
    Arc::clone(entry)
}

/// Replaces this process's copy with the database's. Returns false if it could not be read.
async fn reload_connection(key: &ConnectionKey, entry: &Connection) -> bool {
    match read_connection(key).await {
        Ok(stored) => {
            *entry.lock().unwrap() = stored.unwrap_or_default();
            true
        }
        Err(e) => {
            tracing::warn!("failed to reload sliding sync connection: {e}");
            false
        }
    }
}

/// Brings this process's copy of a connection up to date if another instance wrote it.
///
/// Called at the start of each request. Without it, an instance that served an earlier
/// request would keep answering from its own stale copy -- for MSC4262 that means missing
/// acknowledgements recorded elsewhere, and so missing departure `null`s.
async fn refresh_connection(user_id: &UserId, device_id: &DeviceId, conn_id: &Option<String>) {
    let key = connection_key(user_id, device_id, conn_id);
    let entry = load_or_create_connection(&key.0, &key.1, &key.2).await;
    let _write = entry.write.lock().await;
    let cached_version = entry.lock().unwrap().db_version;
    let now = UnixMillis::now().get() as i64;
    match read_connection_version_and_updated_at(&key).await {
        Ok(db_state)
            if connection_needs_reload(cached_version, db_state.map(|(version, _)| version)) =>
        {
            reload_connection(&key, &entry).await;
            let needs_touch = {
                let cached = entry.lock().unwrap();
                cached.db_version.is_some()
                    && now.saturating_sub(cached.db_updated_at) >= CONNECTION_TOUCH_INTERVAL_MS
            };
            if needs_touch {
                touch_connection_updated_at(&key, now).await;
                entry.lock().unwrap().db_updated_at = now;
            }
        }
        Ok(Some((_, db_updated_at))) => {
            entry.lock().unwrap().db_updated_at = db_updated_at;
            if now.saturating_sub(db_updated_at) >= CONNECTION_TOUCH_INTERVAL_MS {
                touch_connection_updated_at(&key, now).await;
                entry.lock().unwrap().db_updated_at = now;
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("failed to check sliding sync connection version: {e}"),
    }
}

/// Maximum age for sliding sync connections before they are expired (7 days).
const CONNECTION_EXPIRY_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// If more than this many rooms have updates and last sync was >1 hour ago,
/// force the client to do a fresh sync.
const NUM_ROOMS_THRESHOLD: usize = 100;

/// 1 hour in milliseconds.
const STALE_SYNC_THRESHOLD_MS: i64 = 60 * 60 * 1000;

/// Delete expired sliding sync connections from both memory and database.
pub async fn cleanup_expired_connections() {
    let now = UnixMillis::now().get() as i64;
    let cutoff = now - CONNECTION_EXPIRY_MS;

    expire_memory_connections(&mut CONNECTIONS.lock().unwrap(), now);

    // Clean up database
    let _ = diesel::delete(
        sliding_sync_connections::table.filter(sliding_sync_connections::updated_at.lt(cutoff)),
    )
    .execute(&mut connect())
    .await;
}

/// Check if the connection is stale and has too many room updates,
/// requiring a fresh sync.
fn check_connection_staleness(
    since_sn: Seqnum,
    todo_room_count: usize,
    conn_updated_at: i64,
) -> bool {
    let now = UnixMillis::now().get() as i64;
    let time_since_last_sync = now - conn_updated_at;

    // If there are too many rooms with updates and the connection is stale,
    // signal the client to do a fresh sync
    todo_room_count > NUM_ROOMS_THRESHOLD
        && time_since_last_sync > STALE_SYNC_THRESHOLD_MS
        && since_sn > 0
}

/// Get the last update timestamp for a connection.
async fn get_connection_updated_at(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
) -> i64 {
    let conn_id_str = conn_id.as_deref().unwrap_or("");
    let updated_at = sliding_sync_connections::table
        .filter(sliding_sync_connections::user_id.eq(user_id.as_str()))
        .filter(sliding_sync_connections::device_id.eq(device_id.as_str()))
        .filter(sliding_sync_connections::conn_id.eq(conn_id_str))
        .select(sliding_sync_connections::updated_at)
        .first::<i64>(&mut crate::data::db())
        .await
        .ok();
    updated_at.unwrap_or(0)
}

#[derive(QueryableByName)]
struct WrittenVersion {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    version: i64,
}

/// Writes a connection's cache if the row is still at the version it was loaded at.
///
/// Returns the new version, or `None` when another instance wrote (or created, or deleted)
/// the row in the meantime; the caller must then not overwrite it.
async fn write_connection(
    key: &ConnectionKey,
    cached: &SlidingSyncCache,
) -> DataResult<Option<(i64, i64)>> {
    use diesel::sql_types::{BigInt, Jsonb, Text};

    let (user_id, device_id, conn_id) = key;
    let cache_data = serde_json::to_value(cached)?;
    let now = UnixMillis::now().get() as i64;
    let mut conn = crate::data::db();
    let written = match cached.db_version {
        None => {
            diesel::sql_query(
                "INSERT INTO sliding_sync_connections \
                 (user_id, device_id, conn_id, cache_data, updated_at, version) \
                 VALUES ($1, $2, $3, $4, $5, nextval('sliding_sync_connection_version_seq')) \
                 ON CONFLICT (user_id, device_id, conn_id) DO NOTHING \
                 RETURNING version",
            )
            .bind::<Text, _>(user_id.as_str())
            .bind::<Text, _>(device_id.as_str())
            .bind::<Text, _>(conn_id.as_deref().unwrap_or(""))
            .bind::<Jsonb, _>(&cache_data)
            .bind::<BigInt, _>(now)
            .get_result::<WrittenVersion>(&mut conn)
            .await
        }
        Some(expected) => {
            diesel::sql_query(
                "UPDATE sliding_sync_connections \
                 SET cache_data = $4, updated_at = $5, \
                     version = nextval('sliding_sync_connection_version_seq') \
                 WHERE user_id = $1 AND device_id = $2 AND conn_id = $3 AND version = $6 \
                 RETURNING version",
            )
            .bind::<Text, _>(user_id.as_str())
            .bind::<Text, _>(device_id.as_str())
            .bind::<Text, _>(conn_id.as_deref().unwrap_or(""))
            .bind::<Jsonb, _>(&cache_data)
            .bind::<BigInt, _>(now)
            .bind::<BigInt, _>(expected)
            .get_result::<WrittenVersion>(&mut conn)
            .await
        }
    };
    Ok(written.optional()?.map(|written| (written.version, now)))
}

/// Applies `mutate` to a connection's cache and persists it for cross-instance access.
///
/// Persistence is optimistic: if another instance wrote the connection since this copy was
/// loaded, the newer row is never overwritten. Instead this copy is replaced by it and
/// `mutate` is re-applied on top, so neither side's change is lost -- in particular MSC4262
/// delivery tracking, where losing an `added` user would later suppress their departure
/// `null`. `mutate` must therefore be safe to run again on a different base; its last
/// result is returned.
///
/// Only when the rebase keeps losing ([`MAX_CONNECTION_WRITE_ATTEMPTS`]) is this change
/// dropped in favour of the database's version, and logged.
async fn update_connection<R>(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
    mut mutate: impl FnMut(&mut SlidingSyncCache) -> R,
) -> R {
    let key = connection_key(user_id, device_id, conn_id);
    let entry = load_or_create_connection(&key.0, &key.1, &key.2).await;
    let _write = entry.write.lock().await;
    let mut attempt = 1;
    loop {
        let (result, snapshot) = {
            let mut cached = entry.lock().unwrap();
            let result = mutate(&mut cached);
            (result, cached.clone())
        };
        match write_connection(&key, &snapshot).await {
            Ok(Some((version, written_at))) => {
                let mut cached = entry.lock().unwrap();
                cached.db_version = Some(version);
                cached.db_updated_at = written_at;
                return result;
            }
            Ok(None) if attempt < MAX_CONNECTION_WRITE_ATTEMPTS => {
                if !reload_connection(&key, &entry).await {
                    return result;
                }
                attempt += 1;
            }
            Ok(None) => {
                tracing::warn!(
                    "sliding sync connection kept changing on another instance; \
                     dropping this instance's update"
                );
                reload_connection(&key, &entry).await;
                return result;
            }
            Err(e) => {
                // As before versioning: keep serving from memory while the database is
                // unavailable. The unchanged `db_version` makes the next write conflict and
                // rebase rather than overwrite anything written meanwhile.
                tracing::warn!("failed to persist sliding sync connection: {e}");
                return result;
            }
        }
    }
}

/// Like [`update_connection`], but skips the database `UPDATE` when a row already exists and
/// `mutate` left the serialized cache payload completely unchanged.
async fn update_connection_if_changed<R>(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
    mut mutate: impl FnMut(&mut SlidingSyncCache) -> R,
) -> R {
    let key = connection_key(user_id, device_id, conn_id);
    let entry = load_or_create_connection(&key.0, &key.1, &key.2).await;
    let _write = entry.write.lock().await;
    let mut attempt = 1;
    loop {
        let (result, snapshot, should_write) = {
            let mut cached = entry.lock().unwrap();
            let before = cached
                .db_version
                .and_then(|_| serde_json::to_value(&*cached).ok());
            let result = mutate(&mut cached);
            let after = before
                .as_ref()
                .and_then(|_| serde_json::to_value(&*cached).ok());
            let unchanged = before.is_some() && before == after;
            (result, cached.clone(), !unchanged)
        };
        if !should_write {
            let now = UnixMillis::now().get() as i64;
            if now.saturating_sub(snapshot.db_updated_at) >= CONNECTION_TOUCH_INTERVAL_MS {
                touch_connection_updated_at(&key, now).await;
                entry.lock().unwrap().db_updated_at = now;
            }
            return result;
        }
        match write_connection(&key, &snapshot).await {
            Ok(Some((version, written_at))) => {
                let mut cached = entry.lock().unwrap();
                cached.db_version = Some(version);
                cached.db_updated_at = written_at;
                return result;
            }
            Ok(None) if attempt < MAX_CONNECTION_WRITE_ATTEMPTS => {
                if !reload_connection(&key, &entry).await {
                    return result;
                }
                attempt += 1;
            }
            Ok(None) => {
                tracing::warn!(
                    "sliding sync connection kept changing on another instance; \
                     dropping this instance's update"
                );
                reload_connection(&key, &entry).await;
                return result;
            }
            Err(e) => {
                tracing::warn!("failed to persist sliding sync connection: {e}");
                return result;
            }
        }
    }
}

/// Required-state delivery is part of a response's correctness. Unlike a
/// best-effort cache refresh, an exhausted CAS retry must fail the response so
/// its input cursor can be retried without acknowledging unsaved delivery.
async fn update_required_state_cache<R>(
    user: &UserId,
    device: &DeviceId,
    conn_id: &Option<String>,
    mutate: impl Fn(&mut SlidingSyncCache) -> R,
) -> AppResult<R> {
    let key = connection_key(user, device, conn_id);
    let entry = load_or_create_connection(&key.0, &key.1, &key.2).await;
    let _write = entry.write.lock().await;
    for _ in 0..MAX_CONNECTION_WRITE_ATTEMPTS {
        let mut snapshot = entry.lock().unwrap().clone();
        let result = mutate(&mut snapshot);
        if let Some((version, written_at)) = write_connection(&key, &snapshot).await? {
            snapshot.db_version = Some(version);
            snapshot.db_updated_at = written_at;
            *entry.lock().unwrap() = snapshot;
            return Ok(result);
        }
        if !reload_connection(&key, &entry).await {
            return Err(crate::AppError::internal(
                "failed to reload sliding sync delivery state",
            ));
        }
    }
    Err(crate::AppError::internal(
        "sliding sync connection changed; retry the request",
    ))
}

fn required_state_request_config(request: &SyncEventsReqBody) -> Vec<u8> {
    // Hash the merged request, never the mutable cache at response completion.
    // Ranges/filters matter too: an old window must not prune a newer window's
    // pending state or settle its snapshot refresh.
    let config = serde_json::to_vec(&(&request.lists, &request.room_subscriptions))
        .expect("sliding sync list and subscription configuration serializes");
    crate::utils::hash_keys(std::iter::once(config))
}

fn merge_required_state(target: &mut RequiredStateMap, updates: &RequiredStateMap) {
    for (room, types) in updates {
        for (ty, keys) in types {
            target
                .entry(room.clone())
                .or_default()
                .entry(ty.clone())
                .or_default()
                .extend(keys.clone());
        }
    }
}

fn retain_required_state(target: &mut RequiredStateMap, requested: &RequiredStateMap) {
    target.retain(|room, types| {
        let Some(wanted) = requested.get(room) else {
            return false;
        };
        types.retain(|ty, keys| {
            let Some(wanted) = wanted.get(ty) else {
                return false;
            };
            keys.retain(|key, _| wanted.contains_key(key));
            !keys.is_empty()
        });
        !types.is_empty()
    });
}

async fn acknowledge_required_state(
    user: &UserId,
    device: &DeviceId,
    conn_id: &Option<String>,
    token: Option<&str>,
) -> AppResult<()> {
    let Some(token) = token else {
        return Ok(());
    };
    let entry = load_or_create_connection(&user.to_owned(), &device.to_owned(), conn_id).await;
    if !entry
        .lock()
        .unwrap()
        .pending_required_state
        .contains_key(token)
    {
        return Ok(());
    }
    update_required_state_cache(user, device, conn_id, |cached| {
        if let Some(delivered) = cached.pending_required_state.remove(token) {
            merge_required_state(&mut cached.required_state_by_room, &delivered);
            // Only this exact response is acknowledged. Other offers may have
            // been prepared concurrently or lost in transit; replay is safe.
            cached.pending_required_state.clear();
        }
    })
    .await
}

async fn record_required_state(
    user: &UserId,
    device: &DeviceId,
    conn_id: &Option<String>,
    response: &mut SyncEventsResBody,
    requested: &RequiredStateMap,
    sent: &RequiredStateMap,
    request_config: &[u8],
    request_generation: Option<u64>,
) -> AppResult<()> {
    let entry = load_or_create_connection(&user.to_owned(), &device.to_owned(), conn_id).await;
    {
        let cached = entry.lock().unwrap();
        if cached.required_state_config != request_config
            || request_generation
                .is_some_and(|generation| generation != cached.required_state_generation)
        {
            return Ok(());
        }
        if sent.is_empty()
            && !cached.required_state_refresh
            && cached.required_state.is_empty()
            && cached.required_state_by_room == *requested
        {
            return Ok(());
        }
    }
    let old_token = response.pos.clone();
    let token = if sent.is_empty() {
        old_token.clone()
    } else {
        // Reuse the parser's existing opaque window component. A fresh token
        // prevents an older, same-position response from acknowledging states
        // it never contained. Its list-window offer is moved together below.
        let base = old_token
            .split('_')
            .filter(|part| !part.starts_with('w'))
            .collect::<Vec<_>>()
            .join("_");
        format!("{base}_w{}", crate::utils::random_string(24))
    };
    let recorded = update_required_state_cache(user, device, conn_id, |cached| {
        // A CAS rebase can reveal a request which changed configuration after
        // this response started. Its refresh and pending offers must win.
        if cached.required_state_config != request_config
            || request_generation
                .is_some_and(|generation| generation != cached.required_state_generation)
        {
            return false;
        }
        cached.required_state.clear();
        retain_required_state(&mut cached.required_state_by_room, requested);
        for offer in cached.pending_required_state.values_mut() {
            retain_required_state(offer, requested);
        }
        cached
            .pending_required_state
            .retain(|_, offer| !offer.is_empty());
        if !sent.is_empty() {
            if cached.pending_required_state.len() >= 16 {
                cached.pending_required_state.clear();
            }
            cached
                .pending_required_state
                .insert(token.clone(), sent.clone());
            if let Some(window) = cached.pending_list_windows.remove(&old_token) {
                cached.pending_list_windows.insert(token.clone(), window);
            }
        }
        cached.required_state_refresh = false;
        true
    })
    .await?;
    if recorded {
        response.pos = token;
    }
    Ok(())
}

fn apply_acknowledgements(cached: &mut SlidingSyncCache, since: &crate::event::SyncPosition) {
    if let Some(token) = since.original.as_deref()
        && let Some(delivered) = cached.pending_required_state.remove(token)
    {
        merge_required_state(&mut cached.required_state_by_room, &delivered);
        // Only this exact response is acknowledged. Other offers may have
        // been prepared concurrently or lost in transit; replay is safe.
        cached.pending_required_state.clear();
    }
    require_list_window_acknowledgements(cached);
    if let Some(token) = since.original.as_deref()
        && let Some(windows) = cached.pending_list_windows.remove(token)
    {
        cached.list_windows.extend(windows);
        cached.pending_list_windows.clear();
    }
    #[cfg(feature = "unstable-msc4262")]
    acknowledge_profile_updates(cached, since.event_sn);
    #[cfg(feature = "unstable-msc4559")]
    if let Some(delivery) = since.presence_batch.as_deref() {
        acknowledge_presence_updates(cached, delivery);
    }
}

async fn acknowledge_connection_deliveries(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
    since: &crate::event::SyncPosition,
) -> AppResult<()> {
    let entry =
        load_or_create_connection(&user_id.to_owned(), &device_id.to_owned(), conn_id).await;
    let (needs_required_state, needs_best_effort) = {
        let cached = entry.lock().unwrap();
        let needs_required_state = since
            .original
            .as_deref()
            .is_some_and(|token| cached.pending_required_state.contains_key(token));
        let needs_list_windows = !cached.list_window_acknowledgements
            || since
                .original
                .as_deref()
                .is_some_and(|token| cached.pending_list_windows.contains_key(token));
        #[cfg(feature = "unstable-msc4262")]
        let needs_profiles = profile_acknowledgement_due(&cached, since.event_sn);
        #[cfg(not(feature = "unstable-msc4262"))]
        let needs_profiles = false;
        #[cfg(feature = "unstable-msc4559")]
        let needs_presence = since
            .presence_batch
            .as_deref()
            .is_some_and(|delivery| cached.pending_presence_users.contains_key(delivery));
        #[cfg(not(feature = "unstable-msc4559"))]
        let needs_presence = false;
        (
            needs_required_state,
            needs_list_windows || needs_profiles || needs_presence,
        )
    };
    if needs_required_state {
        update_required_state_cache(user_id, device_id, conn_id, |cached| {
            apply_acknowledgements(cached, since);
        })
        .await?;
    } else if needs_best_effort {
        update_connection_if_changed(user_id, device_id, conn_id, |cached| {
            apply_acknowledgements(cached, since);
        })
        .await;
    }
    Ok(())
}

fn needs_strict_required_state(
    cached: &SlidingSyncCache,
    requested: &RequiredStateMap,
    sent: &RequiredStateMap,
    request_config: &[u8],
    request_generation: Option<u64>,
) -> bool {
    cached.required_state_config == request_config
        && request_generation
            .is_none_or(|generation| generation == cached.required_state_generation)
        && (!sent.is_empty()
            || cached.required_state_refresh
            || !cached.required_state.is_empty()
            || cached.required_state_by_room != *requested)
}

fn apply_required_state_sent(
    cached: &mut SlidingSyncCache,
    current_pos: &str,
    fresh_state_suffix: &str,
    requested: &RequiredStateMap,
    sent: &RequiredStateMap,
    request_config: &[u8],
    request_generation: Option<u64>,
) -> Option<String> {
    if !needs_strict_required_state(cached, requested, sent, request_config, request_generation) {
        return None;
    }
    cached.required_state.clear();
    retain_required_state(&mut cached.required_state_by_room, requested);
    for offer in cached.pending_required_state.values_mut() {
        retain_required_state(offer, requested);
    }
    cached
        .pending_required_state
        .retain(|_, offer| !offer.is_empty());
    let token = if sent.is_empty() {
        current_pos.to_owned()
    } else {
        let base = current_pos
            .split('_')
            .filter(|part| !part.starts_with('w'))
            .collect::<Vec<_>>()
            .join("_");
        let token = format!("{base}_w{fresh_state_suffix}");
        if cached.pending_required_state.len() >= 16 {
            cached.pending_required_state.clear();
        }
        cached
            .pending_required_state
            .insert(token.clone(), sent.clone());
        if let Some(window) = cached.pending_list_windows.remove(current_pos) {
            cached.pending_list_windows.insert(token.clone(), window);
        }
        token
    };
    cached.required_state_refresh = false;
    Some(token)
}
/// Run connection cleanup at most once per hour.
static LAST_CLEANUP: AtomicI64 = AtomicI64::new(0);

/// Frequency of connection cleanup (1 hour in milliseconds).
const CLEANUP_FREQUENCY_MS: i64 = 60 * 60 * 1000;

async fn maybe_cleanup_connections() {
    let now = UnixMillis::now().get() as i64;
    let last = AtomicI64::load(&LAST_CLEANUP, AtomicOrdering::Relaxed);
    if now - last > CLEANUP_FREQUENCY_MS
        && LAST_CLEANUP
            .compare_exchange(last, now, AtomicOrdering::Relaxed, AtomicOrdering::Relaxed)
            .is_ok()
    {
        cleanup_expired_connections().await;
    }
}

#[tracing::instrument(skip_all)]
pub async fn sync_events(
    sender_id: &UserId,
    device_id: &DeviceId,
    since: impl Into<crate::event::SyncPosition>,
    req_body: &SyncEventsReqBody,
    known_rooms: &KnownRooms,
) -> AppResult<SyncEventsResBody> {
    sync_events_at_position(
        sender_id,
        device_id,
        since.into(),
        req_body,
        known_rooms,
        None,
    )
    .await
}

/// Keep one request's configuration generation across response construction and
/// the handler's optional second pass after long polling.
pub async fn sync_events_for_request(
    sender_id: &UserId,
    device_id: &DeviceId,
    since: impl Into<crate::event::SyncPosition>,
    req_body: &SyncEventsReqBody,
    known_rooms: &KnownRooms,
    generation: u64,
) -> AppResult<SyncEventsResBody> {
    sync_events_at_position(
        sender_id,
        device_id,
        since.into(),
        req_body,
        known_rooms,
        Some(generation),
    )
    .await
}

async fn sync_events_at_position(
    sender_id: &UserId,
    device_id: &DeviceId,
    since: crate::event::SyncPosition,
    req_body: &SyncEventsReqBody,
    known_rooms: &KnownRooms,
    request_generation: Option<u64>,
) -> AppResult<SyncEventsResBody> {
    let since_sn = since.event_sn;
    #[cfg(feature = "unstable-msc4480")]
    sticky::acknowledge(sender_id, device_id, req_body, since.original.as_deref()).await?;
    // Refresh (and touch expiry if due) before periodic cleanup so an actively polling
    // connection that crossed the 7-day mark during a long poll is never deleted mid-request.
    refresh_connection(sender_id, device_id, &req_body.conn_id).await;
    // Periodically clean up expired connections
    maybe_cleanup_connections().await;
    acknowledge_connection_deliveries(sender_id, device_id, &req_body.conn_id, &since).await?;
    crate::membership::acknowledge_invite_delivery(sender_id, device_id, since.invite_batch)
        .await?;

    if req_body.extensions.account_data.enabled.unwrap_or(false) {
        crate::user::get_push_rules(sender_id).await?;
    }

    let curr_sn = crate::event::sticky::curr_sn_after_sync_writes(sender_id, device_id).await?;
    crate::seqnum_reach(curr_sn).await;

    let invite_snapshot =
        crate::membership::invited_rooms_for_sync(sender_id, 0, device_id, curr_sn).await?;
    let next_batch = curr_sn + 1;
    let to_device = collect_to_device(
        sender_id,
        device_id,
        &req_body.extensions.to_device,
        next_batch,
    )
    .await?;

    let all_joined_rooms = data::user::joined_rooms(sender_id).await?;
    let ignored_users = crate::user::ignored_users(sender_id).await;

    let all_invited_rooms: Vec<&RoomId> = invite_snapshot.rooms.keys().map(AsRef::as_ref).collect();

    let all_knocked_rooms = data::user::knocked_rooms(sender_id, 0).await?;
    let all_knocked_rooms: Vec<&RoomId> = all_knocked_rooms.iter().map(|r| r.0.as_ref()).collect();

    let all_rooms: Vec<&RoomId> = all_joined_rooms
        .iter()
        .map(AsRef::as_ref)
        .chain(all_invited_rooms.iter().copied())
        .chain(all_knocked_rooms.iter().copied())
        .collect();

    let all_joined_rooms: Vec<&RoomId> = all_joined_rooms.iter().map(AsRef::as_ref).collect();
    #[cfg(feature = "unstable-msc4480")]
    let sticky_enabled = req_body.extensions.sticky_events.enabled;
    #[cfg(not(feature = "unstable-msc4480"))]
    let sticky_enabled = false;

    // Load DM room set from m.direct account data
    let dm_rooms: HashSet<OwnedRoomId> = data::user::get_data::<DirectEventContent>(
        sender_id,
        None,
        &GlobalAccountDataEventType::Direct.to_string(),
    )
    .await
    .map(|direct| direct.0.values().flatten().cloned().collect())
    .unwrap_or_default();

    let activity = ListActivity {
        user: sender_id,
        all: &all_rooms,
        joined: &all_joined_rooms,
        invited: &all_invited_rooms,
        knocked: &all_knocked_rooms,
        next_batch,
        snapshot: Default::default(),
    };

    let previous_list_windows = load_or_create_connection(
        &sender_id.to_owned(),
        &device_id.to_owned(),
        &req_body.conn_id,
    )
    .await
    .lock()
    .unwrap()
    .list_windows
    .clone();

    // Fast path: client's pos is ahead of curr_sn (the typical idle case where
    // a client immediately re-polls with the pos we just handed it). There are
    // no new events to deliver, but selected invitations or profiles may still
    // need their first delivery. Otherwise emit each requested list's count
    // so sliding-sync clients (matrix-rust-sdk in particular) can compute
    // `fully_loaded` and stop tight-polling. Omitting `count` here makes the
    // SDK skip `update_request_generator_state`, which keeps `fully_loaded`
    // permanently false in `Running` mode and produces a `pos=N&timeout=0`
    // request flood.
    if since_sn > curr_sn {
        let mut res = SyncEventsResBody::new(next_batch.to_string());
        let mut lists_owe_update = false;
        #[cfg(feature = "unstable-msc4262")]
        let profiles_enabled = req_body.extensions.profiles.enabled.unwrap_or(false);
        #[cfg(feature = "unstable-msc4559")]
        let presence_enabled = req_body.extensions.presence.enabled.unwrap_or(false);
        #[cfg(not(feature = "unstable-msc4559"))]
        let presence_enabled = false;
        let mut invites_owe_delivery = req_body
            .room_subscriptions
            .keys()
            .any(|room_id| invite_snapshot.has_pending_delivery(room_id));
        #[cfg(feature = "unstable-msc4262")]
        let mut listed_rooms = BTreeMap::new();
        #[cfg(feature = "unstable-msc4262")]
        let mut room_subset = BTreeSet::new();
        for (list_id, list) in &req_body.lists {
            let mut active_rooms = activity.candidates(list, &dm_rooms).await?;
            activity.sort(&mut active_rooms).await?;
            let mut selected = BTreeSet::new();
            let mut window = ListWindow::new();
            let ranges = if list.ranges.is_empty() {
                vec![(0, 50)]
            } else {
                list.ranges.clone()
            };
            for (start, inclusive_end) in ranges {
                let start = start.min(active_rooms.len());
                let end = inclusive_end.saturating_add(1).min(active_rooms.len());
                if start < end {
                    window.extend(
                        (start..end).zip(
                            active_rooms[start..end]
                                .iter()
                                .map(|room_id| (*room_id).to_owned()),
                        ),
                    );
                    selected.extend(
                        active_rooms[start..end]
                            .iter()
                            .map(|room_id| (*room_id).to_owned()),
                    );
                }
            }
            lists_owe_update |= previous_list_windows.get(list_id) != Some(&window);
            invites_owe_delivery |= selected
                .iter()
                .any(|room_id| invite_snapshot.has_pending_delivery(room_id));
            #[cfg(feature = "unstable-msc4262")]
            if profiles_enabled {
                room_subset.extend(selected.iter().cloned());
                listed_rooms.insert(list_id.clone(), selected);
            }
            res.lists.insert(
                list_id.clone(),
                sync_events::v5::SyncList {
                    count: active_rooms.len(),
                    ops: Vec::new(),
                },
            );
        }
        #[cfg(feature = "unstable-msc4262")]
        let profiles_owe_snapshot = if profiles_enabled {
            room_subset.extend(req_body.room_subscriptions.keys().cloned());
            let joined: BTreeSet<OwnedRoomId> = all_joined_rooms
                .iter()
                .map(|room_id| (*room_id).to_owned())
                .collect();
            let selected = profiles::config_rooms(
                &req_body.extensions.profiles,
                &room_subset,
                &listed_rooms,
                &req_body.room_subscriptions,
            )
            .into_iter()
            .filter(|room_id| joined.contains(room_id))
            .collect();
            !unsnapshotted_profile_rooms(sender_id, device_id, &req_body.conn_id, selected)
                .await
                .is_empty()
        } else {
            false
        };
        #[cfg(not(feature = "unstable-msc4262"))]
        let profiles_owe_snapshot = false;

        let entry = load_or_create_connection(
            &sender_id.to_owned(),
            &device_id.to_owned(),
            &req_body.conn_id,
        )
        .await;
        let required_state_owed = {
            let cached = entry.lock().unwrap();
            cached.required_state_refresh || !cached.pending_required_state.is_empty()
        };
        if !profiles_owe_snapshot
            && !presence_enabled
            && !invites_owe_delivery
            && !lists_owe_update
            && !required_state_owed
            && !sticky_enabled
        {
            res.extensions.to_device = to_device;
            return Ok(res);
        }
    }

    let mut todo_rooms: TodoRooms = BTreeMap::new();

    let sync_info = SyncInfo {
        sender_id,
        device_id,
        since_sn,
        req_body,
    };
    let mut res_body = SyncEventsResBody {
        txn_id: req_body.txn_id.clone(),
        pos: next_batch.to_string(),
        lists: BTreeMap::new(),
        rooms: BTreeMap::new(),
        extensions: Extensions {
            #[cfg(feature = "unstable-msc4360")]
            threads: Default::default(),
            #[cfg(feature = "unstable-msc4480")]
            sticky_events: Default::default(),
            account_data: collect_account_data(sync_info, curr_sn).await?,
            e2ee: collect_e2ee(sync_info, &all_joined_rooms, curr_sn).await?,
            to_device,
            receipts: collect_receipts(sync_info),
            // Who is typing is for the members of a room, not for a user it has not let in.
            typing: collect_typing(sync_info, next_batch, all_joined_rooms.iter().cloned()).await?,
            #[cfg(feature = "unstable-msc4262")]
            profiles: Default::default(),
            #[cfg(feature = "unstable-msc4559")]
            presence: Default::default(),
        },
    };

    let listed_rooms = process_lists(
        sync_info,
        &activity,
        &dm_rooms,
        &mut todo_rooms,
        known_rooms,
        &mut res_body,
    )
    .await?;

    // known_rooms is updated when sending a response. Only the returned pos
    // confirms delivery, so replay snapshots for rooms outside the last
    // acknowledged window even when the previous attempt already selected them.
    for (list_id, selected) in &listed_rooms {
        let acknowledged: BTreeSet<_> = previous_list_windows
            .get(list_id)
            .into_iter()
            .flat_map(|window| window.values())
            .collect();
        for room_id in selected {
            if !acknowledged.contains(room_id)
                && let Some(room) = todo_rooms.get_mut(room_id)
            {
                room.room_since_sn = 0;
            }
        }
    }

    let known_subscription_rooms =
        fetch_subscriptions(sync_info, &all_invited_rooms, &mut todo_rooms, known_rooms).await?;
    #[cfg(feature = "unstable-msc4480")]
    let sticky_offer = sticky::collect(
        sync_info,
        since.original.as_deref(),
        &listed_rooms,
        &mut todo_rooms,
        next_batch,
    )
    .await?;

    // MSC4262 profile updates need the finished room subset, so they are collected after
    // the lists and subscriptions have been resolved rather than alongside the other
    // extensions.
    #[cfg(feature = "unstable-msc4262")]
    let snapshotted_profile_rooms = {
        let (profiles, snapshotted_rooms) = profiles::collect(
            sync_info,
            &all_joined_rooms,
            &todo_rooms,
            &listed_rooms,
            next_batch,
        )
        .await?;
        res_body.extensions.profiles = profiles;
        snapshotted_rooms
    };

    #[cfg(feature = "unstable-msc4559")]
    let (
        sent_presence_users,
        initial_presence_users,
        visible_presence_users,
        staged_presence_queue,
    ) = {
        let (presence, sent_users, initial_users, visible_users, staged_queue) =
            presence::collect(sync_info, &listed_rooms, curr_sn).await?;
        res_body.extensions.presence = presence;
        (sent_users, initial_users, visible_users, staged_queue)
    };

    let (rooms, requested_state, sent_state) = process_rooms(
        sync_info,
        &invite_snapshot,
        &dm_rooms,
        &ignored_users,
        &todo_rooms,
        known_rooms,
        &mut res_body,
        #[cfg(feature = "unstable-msc4480")]
        &sticky_offer,
    )
    .await?;
    res_body.rooms = rooms;
    // A room that the connection holds as an invitation or as a knock is not one it knows as
    // a joined room. A knock that stands is not in the response.
    let invited_or_knocked_rooms: BTreeSet<OwnedRoomId> = res_body
        .rooms
        .iter()
        .filter(|(_, room)| room.invite_state.is_some())
        .map(|(room_id, _)| room_id.clone())
        .chain(
            all_knocked_rooms
                .iter()
                .filter(|room_id| {
                    todo_rooms.contains_key(**room_id) && !res_body.rooms.contains_key(**room_id)
                })
                .map(|room_id| (**room_id).to_owned()),
        )
        .collect();
    #[cfg(feature = "unstable-msc4480")]
    sticky::render(sync_info, &sticky_offer, &mut res_body).await?;

    // Profile delivery becomes durable only after the complete response was built and is
    // accepted only when the client returns with this response token.
    #[cfg(feature = "unstable-msc4262")]
    let added_profile_users: BTreeSet<OwnedUserId> = res_body
        .extensions
        .profiles
        .users
        .iter()
        .filter_map(|(user_id, update)| update.as_ref().map(|_| user_id.clone()))
        .collect();
    #[cfg(feature = "unstable-msc4262")]
    let removed_profile_users: BTreeSet<OwnedUserId> = res_body
        .extensions
        .profiles
        .users
        .iter()
        .filter(|(_, update)| update.is_none())
        .map(|(user_id, _)| user_id.clone())
        .collect();

    let returned_invite_delivery = record_returned_invites(&invite_snapshot, &res_body).await?;
    let list_counts: BTreeMap<String, usize> = res_body
        .lists
        .iter()
        .map(|(list_id, list)| (list_id.clone(), list.count))
        .collect();
    let list_windows: Option<ListWindows> = (!res_body.lists.is_empty()).then(|| {
        res_body
            .lists
            .iter()
            .map(|(list_id, list)| (list_id.clone(), window_from_sync_ops(&list.ops)))
            .collect()
    });
    let request_config = required_state_request_config(req_body);
    let fresh_window_suffix = crate::utils::random_string(24);
    let fresh_state_suffix = crate::utils::random_string(24);
    #[cfg(feature = "unstable-msc4559")]
    let presence_delivery_id = crate::utils::random_string(24);

    let apply_response_updates = |cached: &mut SlidingSyncCache| -> String {
        for (list_id, new_cached_rooms) in &listed_rooms {
            apply_known_rooms_update(cached, list_id, new_cached_rooms, since_sn);
        }
        apply_known_rooms_update(cached, "subscriptions", &known_subscription_rooms, since_sn);
        apply_forget_invited_rooms(cached, &invited_or_knocked_rooms);
        cached.list_counts.clone_from(&list_counts);

        #[cfg(feature = "unstable-msc4262")]
        apply_profile_updates_sent(
            cached,
            &req_body.extensions.profiles.fields,
            next_batch,
            &snapshotted_profile_rooms,
            &added_profile_users,
            &removed_profile_users,
        );

        #[cfg(feature = "unstable-msc4559")]
        let presence_recorded = {
            if let Some((visible, changed)) = &staged_presence_queue {
                apply_presence_queue_updates(cached, visible, changed);
            }
            apply_presence_updates_sent(
                cached,
                &presence_delivery_id,
                &sent_presence_users,
                &initial_presence_users,
                &visible_presence_users,
            )
        };
        #[cfg(not(feature = "unstable-msc4559"))]
        let presence_recorded = false;

        let mut pos = next_batch.to_string();
        #[cfg(feature = "unstable-msc4559")]
        if presence_recorded {
            pos.push_str(&format!("_p{presence_delivery_id}"));
        }
        #[cfg(not(feature = "unstable-msc4559"))]
        let _ = presence_recorded;
        if let Some(delivery) = returned_invite_delivery {
            pos.push_str(&format!("_i{delivery}"));
        }
        if let Some(windows) = &list_windows {
            pos = apply_list_windows_sent(cached, windows, &pos, &fresh_window_suffix);
        }
        if let Some(state_pos) = apply_required_state_sent(
            cached,
            &pos,
            &fresh_state_suffix,
            &requested_state,
            &sent_state,
            &request_config,
            request_generation,
        ) {
            pos = state_pos;
        }
        pos
    };

    let strict_required_state = {
        let entry = load_or_create_connection(
            &sender_id.to_owned(),
            &device_id.to_owned(),
            &req_body.conn_id,
        )
        .await;
        let cached = entry.lock().unwrap();
        needs_strict_required_state(
            &cached,
            &requested_state,
            &sent_state,
            &request_config,
            request_generation,
        )
    };
    if strict_required_state {
        res_body.pos = update_required_state_cache(
            sender_id,
            device_id,
            &req_body.conn_id,
            apply_response_updates,
        )
        .await?;
    } else {
        res_body.pos = update_connection_if_changed(
            sender_id,
            device_id,
            &req_body.conn_id,
            apply_response_updates,
        )
        .await;
    }
    #[cfg(feature = "unstable-msc4480")]
    sticky::record(sync_info, sticky_offer, &mut res_body).await?;
    #[cfg(feature = "unstable-msc4360")]
    {
        res_body.extensions.threads = crate::room::thread::updates::for_sync(
            sender_id,
            device_id,
            since_sn,
            next_batch,
            &req_body.extensions.threads,
            &res_body.rooms,
        )
        .await?;
    }
    Ok(res_body)
}

fn window_from_sync_ops(ops: &[SyncListOp]) -> ListWindow {
    let mut window = ListWindow::new();
    for op in ops {
        if let SyncListOp::Sync { range, room_ids } = op {
            window.extend(
                room_ids
                    .iter()
                    .enumerate()
                    .map(|(offset, room_id)| (range.0 + offset, room_id.clone())),
            );
        }
    }
    window
}

/// Static SYNC operations are not updates; changed positions must reach the client
/// even if there are no new room events and the list count has not changed.
pub(crate) fn has_list_window_updates(
    response: &SyncEventsResBody,
    previous: &ListWindows,
) -> bool {
    response.lists.iter().any(|(list_id, list)| {
        !list.ops.is_empty()
            && (list
                .ops
                .iter()
                .any(|op| !matches!(op, SyncListOp::Sync { .. }))
                || previous.get(list_id) != Some(&window_from_sync_ops(&list.ops)))
    })
}

fn apply_list_windows_sent(
    cached: &mut SlidingSyncCache,
    windows: &ListWindows,
    base: &str,
    fresh_suffix: &str,
) -> String {
    if windows
        .iter()
        .all(|(id, window)| cached.list_windows.get(id) == Some(window))
    {
        return base.to_owned();
    }
    let fresh = format!("{base}_w{fresh_suffix}");
    let token = cached
        .pending_list_windows
        .iter()
        .find(|(token, offered)| {
            // State delivery certifies this exact response payload.
            // Another response with the same list window must not
            // borrow its token and acknowledge state it never sent.
            !cached.pending_required_state.contains_key(*token)
                && token
                    .strip_prefix(base)
                    .is_some_and(|suffix| suffix.starts_with("_w"))
                && **offered == *windows
        })
        .map(|(token, _)| token.clone())
        .unwrap_or(fresh);
    // Eviction only causes a safe refresh, never an acknowledgement.
    if cached.pending_list_windows.len() >= 16 {
        cached.pending_list_windows.clear();
    }
    cached
        .pending_list_windows
        .insert(token.clone(), windows.clone());
    token
}

async fn record_list_windows_sent(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
    response: &mut SyncEventsResBody,
) {
    if response.lists.is_empty() {
        return;
    }
    let windows: ListWindows = response
        .lists
        .iter()
        .map(|(list_id, list)| (list_id.clone(), window_from_sync_ops(&list.ops)))
        .collect();
    let base = response.pos.clone();
    let fresh_suffix = crate::utils::random_string(24);
    response.pos = update_connection(user_id, device_id, conn_id, |cached| {
        apply_list_windows_sent(cached, &windows, &base, &fresh_suffix)
    })
    .await;
}

async fn record_returned_invites(
    snapshot: &crate::membership::InviteSyncSnapshot,
    response: &SyncEventsResBody,
) -> AppResult<Option<i64>> {
    let returned: Vec<_> = response
        .rooms
        .iter()
        .filter(|(_, room)| room.invite_state.is_some())
        .map(|(room_id, _)| room_id.as_ref())
        .collect();
    snapshot.record_returned(&returned).await
}

async fn process_lists(
    SyncInfo {
        since_sn, req_body, ..
    }: SyncInfo<'_>,
    activity: &ListActivity<'_>,
    dm_rooms: &HashSet<OwnedRoomId>,
    todo_rooms: &mut TodoRooms,
    known_rooms: &KnownRooms,
    res_body: &mut SyncEventsResBody,
) -> AppResult<BTreeMap<String, BTreeSet<OwnedRoomId>>> {
    // What each list actually resolved to in this response. The cached `known_rooms` is
    // the previous request's answer, so it is empty on an initial sync and stale for any
    // room that has just entered a list.
    let mut selected: BTreeMap<String, BTreeSet<OwnedRoomId>> = BTreeMap::new();
    for (list_id, list) in &req_body.lists {
        let mut sorted_rooms = activity.candidates(list, dm_rooms).await?;
        activity.sort(&mut sorted_rooms).await?;
        let count = sorted_rooms.len();

        let mut new_known_rooms: BTreeSet<OwnedRoomId> = BTreeSet::new();
        let mut ops = Vec::new();
        let mut ranges = list.ranges.clone();
        if ranges.is_empty() {
            ranges.push((0, 50));
        }

        for range in &ranges {
            // Ranges are inclusive [start, end] per MSC4186
            let start = range.0.min(count);
            let end = range.1.saturating_add(1).min(count); // convert to exclusive

            if start >= end {
                continue;
            }

            let room_ids: Vec<&RoomId> = sorted_rooms[start..end].to_vec();
            let owned_room_ids: Vec<OwnedRoomId> =
                room_ids.iter().map(|r| (*r).to_owned()).collect();

            ops.push(sync_events::v5::SyncListOp::Sync {
                range: (start, end - 1), // back to inclusive for response
                room_ids: owned_room_ids.clone(),
            });

            new_known_rooms.extend(owned_room_ids);

            for room_id in room_ids {
                let todo_room = todo_rooms.entry(room_id.to_owned()).or_insert(TodoRoom {
                    required_state: BTreeSet::new(),
                    timeline_limit: 0_usize,
                    room_since_sn: since_sn,
                    include_heroes: false,
                });

                let limit = list.room_details.timeline_limit.min(100);

                todo_room.required_state.extend(
                    list.room_details
                        .required_state
                        .iter()
                        .map(|(ty, sk)| (ty.clone(), sk.as_str().into())),
                );

                todo_room.timeline_limit = todo_room.timeline_limit.max(limit);
                todo_room.include_heroes =
                    todo_room.include_heroes || list.include_heroes.unwrap_or(false);
                todo_room.room_since_sn = todo_room.room_since_sn.min(
                    known_rooms
                        .get(list_id.as_str())
                        .and_then(|k| k.get(room_id))
                        .copied()
                        .unwrap_or(since_sn),
                );
            }
        }

        res_body
            .lists
            .insert(list_id.clone(), sync_events::v5::SyncList { count, ops });

        selected.insert(list_id.clone(), new_known_rooms);
    }
    Ok(selected)
}

async fn fetch_subscriptions(
    SyncInfo {
        sender_id,
        since_sn,
        req_body,
        ..
    }: SyncInfo<'_>,
    all_invited_rooms: &[&RoomId],
    todo_rooms: &mut TodoRooms,
    known_rooms: &KnownRooms,
) -> AppResult<BTreeSet<OwnedRoomId>> {
    let mut known_subscription_rooms = BTreeSet::new();
    let ids: Vec<&RoomId> = req_body
        .room_subscriptions
        .keys()
        .map(AsRef::as_ref)
        .collect();
    let memberships = room::user::current_memberships(sender_id, &ids).await?;
    for (room_id, room) in &req_body.room_subscriptions {
        match memberships.get(room_id) {
            // A user subscribes to a room they have a part in: a room's ID alone opens
            // nothing of the room.
            None => continue,
            // Explicit subscriptions must obey the same invite filter as room lists.
            Some(current)
                if current.membership == MembershipState::Invite
                    && !all_invited_rooms.contains(&room_id.as_ref()) =>
            {
                continue;
            }
            Some(_) => {}
        }
        if !crate::room::room_exists(room_id).await? {
            continue;
        }
        let todo_room = todo_rooms.entry(room_id.clone()).or_insert(TodoRoom::new(
            BTreeSet::new(),
            0_usize,
            i64::MAX,
        ));

        let limit = usize::try_from(room.timeline_limit)
            .map_err(|_| crate::MatrixError::invalid_param("timeline_limit must not be negative"))?
            .min(100);

        todo_room.required_state.extend(
            room.required_state
                .iter()
                .map(|(ty, sk)| (ty.clone(), sk.as_str().into())),
        );
        todo_room.timeline_limit = todo_room.timeline_limit.max(limit);
        todo_room.include_heroes = todo_room.include_heroes || room.include_heroes.unwrap_or(false);
        todo_room.room_since_sn = todo_room.room_since_sn.min(
            known_rooms
                .get("subscriptions")
                .and_then(|k| k.get(room_id))
                .copied()
                .unwrap_or(since_sn),
        );
        known_subscription_rooms.insert(room_id.clone());
    }
    // Remove unsubscribed rooms
    for room_id in &req_body.unsubscribe_rooms {
        known_subscription_rooms.remove(room_id);
    }

    Ok(known_subscription_rooms)
}

// A field absent from this sync can be created on another worker before
// the next request. Never let a cached miss outlive the response.
async fn required_field_id(
    misses: &mut HashSet<(StateEventType, String)>,
    ty: &StateEventType,
    key: &str,
) -> AppResult<Option<i64>> {
    let field = (ty.clone(), key.to_owned());
    if misses.contains(&field) {
        return Ok(None);
    }
    match state::get_field_id(ty, key).await {
        Ok(id) => Ok(Some(id)),
        Err(error) if error.is_not_found() => {
            misses.insert(field);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_rooms(
    SyncInfo {
        sender_id,
        req_body,
        device_id,
        since_sn,
    }: SyncInfo<'_>,
    invite_snapshot: &crate::membership::InviteSyncSnapshot,
    dm_rooms: &HashSet<OwnedRoomId>,
    ignored_users: &BTreeSet<OwnedUserId>,
    todo_rooms: &TodoRooms,
    known_rooms: &KnownRooms,
    response: &mut SyncEventsResBody,
    #[cfg(feature = "unstable-msc4480")] sticky_offer: &sticky::Offer,
) -> AppResult<(
    BTreeMap<OwnedRoomId, sync_events::v5::SyncRoom>,
    RequiredStateMap,
    RequiredStateMap,
)> {
    let next_batch = if response.pos.is_empty() {
        data::curr_sn().await? + 1
    } else {
        response.pos.parse::<crate::event::SyncPosition>()?.event_sn
    };
    let mut rooms = BTreeMap::new();
    let entry = load_or_create_connection(
        &sender_id.to_owned(),
        &device_id.to_owned(),
        &req_body.conn_id,
    )
    .await;
    let acknowledged = entry.lock().unwrap().required_state_by_room.clone();
    let mut requested_state = RequiredStateMap::new();
    let mut sent_state = RequiredStateMap::new();
    let mut field_misses = HashSet::new();
    let receipts_enabled = req_body.extensions.receipts.enabled.unwrap_or(false);
    let account_data_enabled = req_body.extensions.account_data.enabled == Some(true);

    // Pre-batch cheap per-room facts in O(1) queries per list so idle rooms skip
    // per-room frame, timeline, timeline_gaps, account-data, and receipt queries.
    let all_todo_ids: Vec<&RoomId> = todo_rooms.keys().map(AsRef::as_ref).collect();
    let mut room_frames: std::collections::HashMap<OwnedRoomId, i64> =
        std::collections::HashMap::with_capacity(all_todo_ids.len());
    for chunk in all_todo_ids.chunks(512) {
        let rows = rooms::table
            .filter(rooms::id.eq_any(chunk))
            .filter(rooms::state_frame_id.is_not_null())
            .select((rooms::id, rooms::state_frame_id))
            .load::<(OwnedRoomId, Option<i64>)>(&mut data::db())
            .await?;
        for (id, frame) in rows {
            if let Some(frame) = frame {
                room_frames.insert(id, frame);
            }
        }
    }

    let mut incremental_ids = Vec::new();
    let mut min_incremental_since: Option<Seqnum> = None;
    for (room_id, todo) in todo_rooms {
        let is_new = !known_rooms
            .values()
            .any(|known| known.contains_key(room_id));
        if !is_new && todo.room_since_sn > 0 && todo.room_since_sn < next_batch {
            incremental_ids.push(room_id.clone());
            min_incremental_since = Some(match min_incremental_since {
                Some(cur) => cur.min(todo.room_since_sn),
                None => todo.room_since_sn,
            });
        }
    }

    // Notification counts are room fields even when the client opts out of receipts.
    let read_cursors = room::user::last_read_notifications(sender_id, &incremental_ids).await?;
    let mut timeline_max_pub: std::collections::HashMap<OwnedRoomId, Seqnum> =
        std::collections::HashMap::new();
    let mut timeline_gap_rooms: HashSet<OwnedRoomId> = HashSet::new();
    let mut account_data_changed_rooms: HashSet<OwnedRoomId> = HashSet::new();
    let mut receipt_changed_rooms: HashSet<OwnedRoomId> = HashSet::new();
    if let Some(min_since) = min_incremental_since {
        #[derive(diesel::QueryableByName)]
        struct RoomMaxSn {
            #[diesel(sql_type = diesel::sql_types::Text)]
            room_id: OwnedRoomId,
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            max_sn: Seqnum,
        }
        for chunk in incremental_ids.chunks(512) {
            let chunk_strs: Vec<&str> = chunk.iter().map(|id| id.as_str()).collect();
            let pub_rows = diesel::sql_query(
                "SELECT room_id, MAX(live_published_sn) AS max_sn \
                 FROM event_points \
                 WHERE room_id = ANY($1) \
                   AND live_published_sn >= $2 \
                   AND live_published_sn < $3 \
                 GROUP BY room_id",
            )
            .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(&chunk_strs)
            .bind::<diesel::sql_types::BigInt, _>(min_since)
            .bind::<diesel::sql_types::BigInt, _>(next_batch)
            .load::<RoomMaxSn>(&mut data::db())
            .await?;
            for row in pub_rows {
                timeline_max_pub.insert(row.room_id, row.max_sn);
            }

            let gap_rows = timeline_gaps::table
                .filter(timeline_gaps::room_id.eq_any(chunk))
                .filter(timeline_gaps::event_sn.ge(min_since))
                .filter(timeline_gaps::event_sn.lt(next_batch))
                .select(timeline_gaps::room_id)
                .distinct()
                .load::<OwnedRoomId>(&mut data::db())
                .await?;
            timeline_gap_rooms.extend(gap_rows);

            if account_data_enabled {
                let ad_rows = user_datas::table
                    .filter(user_datas::user_id.eq(sender_id))
                    .filter(user_datas::room_id.eq_any(chunk))
                    .filter(user_datas::occur_sn.ge(min_since))
                    .filter(user_datas::occur_sn.le(next_batch.saturating_sub(1)))
                    .select(user_datas::room_id)
                    .distinct()
                    .load::<Option<OwnedRoomId>>(&mut data::db())
                    .await?;
                account_data_changed_rooms.extend(ad_rows.into_iter().flatten());
            }

            if receipts_enabled {
                let rcpt_rows = event_receipts::table
                    .filter(event_receipts::room_id.eq_any(chunk))
                    .filter(event_receipts::sn.ge(min_since))
                    .filter(event_receipts::sn.lt(next_batch))
                    .filter(
                        event_receipts::ty
                            .ne(ReceiptType::ReadPrivate.to_string())
                            .or(event_receipts::user_id.eq(sender_id)),
                    )
                    .select(event_receipts::room_id)
                    .distinct()
                    .load::<OwnedRoomId>(&mut data::db())
                    .await?;
                receipt_changed_rooms.extend(rcpt_rows);
            }
        }
    }

    // Refresh after selection: list and subscription membership can change
    // while the request is being assembled.
    let mut memberships = room::user::current_memberships(sender_id, &all_todo_ids).await?;
    for (
        room_id,
        TodoRoom {
            required_state,
            timeline_limit,
            room_since_sn,
            include_heroes,
        },
    ) in todo_rooms
    {
        // What a user is sent of a room follows from their membership as it is now, whether a
        // list or a subscription named the room. The invitations were read when this request
        // began, and the user may have joined or declined since. Such a room must not go out
        // as an invitation: a client takes invite state for the room's membership and would
        // hold the room as invited again.
        let Some(room::user::CurrentMembership {
            membership,
            event_sn: membership_sn,
            stripped_state,
        }) = memberships.remove(room_id)
        else {
            // The user has no part in the room.
            continue;
        };
        let mut timestamp: Option<_> = None;
        let invite_state = match membership {
            // Never reload the invitation by room ID: that could render a different event.
            MembershipState::Invite => match invite_snapshot.rooms.get(room_id) {
                Some(state) => Some(state.clone()),
                // Explicit subscriptions must obey the same invite filter as room lists.
                None => continue,
            },
            // The room has not let a knocking user in. Like an invited user, they are sent
            // the stripped state kept with their membership. It holds the knock itself, by
            // which a client tells a knock from an invitation.
            MembershipState::Knock => {
                match stripped_state.and_then(|state| serde_json::from_value::<Vec<_>>(state).ok())
                {
                    Some(state) if !state.is_empty() => Some(state),
                    _ => continue,
                }
            }
            _ => None,
        };
        let is_member = membership == MembershipState::Join;
        // A user who left the room or was removed from it is sent their own membership, which
        // is what tells a client so, and no other state of the room. Their timeline holds
        // what the room's history visibility lets them see.
        let has_left = !is_member && invite_state.is_none();
        // A room this connection does not know as a joined room -- among them one it held as
        // an invitation until now -- is sent as a new room, with its full state: only the
        // user's own join event in the room state tells a client that it joined.
        let is_new = !known_rooms
            .values()
            .any(|rooms| rooms.contains_key(room_id));
        let is_initial = *room_since_sn == 0 || is_new;
        // A knock that stands is no news. It goes out until the client returns with the token
        // of a response that carried it, which the record of sent state keeps under the user's
        // own member event.
        if membership == MembershipState::Knock {
            let (ty, key) = (
                StateEventType::RoomMember.to_string(),
                sender_id.to_string(),
            );
            requested_state
                .entry(room_id.clone())
                .or_default()
                .entry(ty.clone())
                .or_default()
                .insert(key.clone(), membership_sn);
            if acknowledged
                .get(room_id)
                .and_then(|types| types.get(&ty))
                .and_then(|keys| keys.get(&key))
                == Some(&membership_sn)
            {
                continue;
            }
            sent_state
                .entry(room_id.clone())
                .or_default()
                .entry(ty)
                .or_default()
                .insert(key, membership_sn);
        }

        let can_use_incremental_batches = !is_initial && *room_since_sn < next_batch && is_member;
        let has_timeline_activity = !can_use_incremental_batches
            || timeline_max_pub
                .get(room_id)
                .is_some_and(|&sn| sn >= *room_since_sn)
            || timeline_gap_rooms.contains(room_id);

        let timeline = if invite_state.is_some() {
            TimelineData {
                events: Default::default(),
                limited: false,
                prev_batch: None,
                next_batch: None,
            }
        } else if is_initial {
            // Initial sync: use topological ordering for best DAG representation,
            // strictly bounded to events published before `next_batch`.
            crate::sync_v3::load_timeline_with_ignored(
                sender_id,
                room_id,
                None,
                Some(BatchToken::new_live(next_batch)),
                Some(&RoomEventFilter::with_limit(*timeline_limit)),
                Some(ignored_users),
            )
            .await?
        } else if *room_since_sn >= next_batch || !has_timeline_activity {
            TimelineData {
                events: Default::default(),
                limited: false,
                prev_batch: None,
                next_batch: None,
            }
        } else {
            // Incremental sync: use stream ordering to catch late-arriving events
            // strictly within `[room_since_sn, next_batch)`.
            crate::sync_v3::load_timeline_with_ignored(
                sender_id,
                room_id,
                Some(BatchToken::new_live(*room_since_sn)),
                Some(BatchToken::new_live(next_batch)),
                Some(&RoomEventFilter::with_limit(*timeline_limit)),
                Some(ignored_users),
            )
            .await?
        };

        if account_data_enabled
            && (!can_use_incremental_batches || account_data_changed_rooms.contains(room_id))
        {
            let room_account_data = data::user::data_changes(
                Some(room_id),
                sender_id,
                *room_since_sn,
                Some(next_batch.saturating_sub(1)),
            )
            .await?
            .into_iter()
            .filter_map(|e| extract_variant!(e, AnyRawAccountDataEvent::Room))
            .collect::<Vec<_>>();
            if !room_account_data.is_empty() {
                response
                    .extensions
                    .account_data
                    .rooms
                    .insert(room_id.to_owned(), room_account_data);
            }
        }

        // Who has read what is for the members of a room.
        let receipt_size = if receipts_enabled
            && is_member
            && (!can_use_incremental_batches || receipt_changed_rooms.contains(room_id))
        {
            let receipts =
                read_receipts_until(room_id, *room_since_sn, next_batch, Some(sender_id))
                    .await?
                    .into_iter()
                    .filter_map(|(_, read_user, content)| {
                        if !ignored_users.contains(&read_user) {
                            Some(content)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>();

            let size = receipts.len();

            if size > 0 {
                response.extensions.receipts.rooms.insert(
                    room_id.clone(),
                    SyncReceiptEvent {
                        content: combine_receipt_event_contents(receipts),
                    },
                );
            }
            size
        } else {
            0
        };

        let prev_batch = IndexMap::first(&timeline.events).and_then(|(sn, _)| {
            if *sn == 0 {
                None
            } else {
                Some(BatchToken::new_live(*sn).to_string())
            }
        });

        let room_events: Vec<_> = timeline
            .events
            .iter()
            .filter(|item| ignored_filter_with_ignored_users(*item, ignored_users))
            .map(|(_, pdu)| pdu.to_sync_room_event_for(sender_id, Some(device_id)))
            .collect();

        for (_, pdu) in &timeline.events {
            let ts = pdu.origin_server_ts;
            if DEFAULT_BUMP_TYPES.binary_search(&pdu.event_ty).is_ok()
                && timestamp.is_none_or(|time| time <= ts)
            {
                timestamp = Some(ts);
            }
        }

        let mut candidates: BTreeMap<(String, String), state::CompressedEvent> = BTreeMap::new();
        let mut lazy_senders_collected = false;
        // An invited or knocking user is sent the stripped state only, not the room's state.
        let own_membership = (StateEventType::RoomMember, "$ME".to_owned());
        let required_state_specs: Vec<_> = if is_member {
            required_state.iter().collect()
        } else if has_left
            && required_state.iter().any(|(event_type, key)| {
                *event_type == StateEventType::RoomMember
                    && (matches!(key.as_str(), "$ME" | "$LAZY" | "*")
                        || key.as_str() == sender_id.as_str())
            })
        {
            vec![&own_membership]
        } else {
            Vec::new()
        };
        if !required_state_specs.is_empty()
            && let Some(frame) = room_frames.get(room_id).copied()
        {
            let layers = state::load_frame_info_arc(frame).await?;
            let full_state_compressed = std::sync::Arc::clone(
                &layers.last().expect("there is always one layer").full_state,
            );
            let mut full_state_fields = None;
            for (event_type, key) in required_state_specs {
                match key.as_str() {
                    "$LAZY" if *event_type == StateEventType::RoomMember => {
                        if lazy_senders_collected {
                            continue;
                        }
                        lazy_senders_collected = true;
                        // The users the timeline names: its senders, and the targets of its
                        // membership events. An invite, kick or ban by another user changes the
                        // target's membership, which reaches the client only as state.
                        let mut users = BTreeSet::new();
                        for pdu in timeline.events.values() {
                            users.insert(pdu.sender.clone());
                            if pdu.event_ty == TimelineEventType::RoomMember
                                && let Some(Ok(target)) =
                                    pdu.state_key.as_deref().map(UserId::parse)
                            {
                                users.insert(target);
                            }
                        }
                        #[cfg(feature = "unstable-msc4480")]
                        let users = {
                            let mut all = users;
                            if let Some(senders_in_sticky) = sticky_offer.senders.get(room_id) {
                                all.extend(senders_in_sticky.iter().cloned());
                            }
                            all
                        };
                        let limit = if cfg!(feature = "unstable-msc4480") {
                            200
                        } else {
                            100
                        };
                        let keys: Vec<_> = users
                            .iter()
                            .take(limit)
                            .map(|u| u.as_str())
                            .filter(|key| {
                                !field_misses.contains(&(event_type.clone(), (*key).to_owned()))
                            })
                            .collect();
                        let fields = state_batch::member_fields(&keys).await?;
                        for key in keys {
                            if let Some(&id) = fields.get(key) {
                                if let Some(compressed) =
                                    state::find_compressed_event(&full_state_compressed, id)
                                {
                                    candidates.insert(
                                        (event_type.to_string(), key.to_owned()),
                                        compressed,
                                    );
                                }
                            } else {
                                field_misses.insert((event_type.clone(), key.to_owned()));
                            }
                        }
                    }
                    "*" => {
                        if full_state_fields.is_none() {
                            let field_ids: Vec<i64> = full_state_compressed
                                .iter()
                                .map(state::CompressedEvent::field_id)
                                .collect();
                            full_state_fields = Some(state::get_fields(&field_ids).await?);
                        }
                        if let Some(fields) = &full_state_fields {
                            for compressed in full_state_compressed.iter() {
                                if let Some(field) = fields.get(&compressed.field_id())
                                    && field.event_ty == *event_type
                                {
                                    candidates.insert(
                                        (field.event_ty.to_string(), field.state_key.clone()),
                                        *compressed,
                                    );
                                }
                            }
                        }
                    }
                    "$ME" => {
                        if let Some(field_id) =
                            required_field_id(&mut field_misses, event_type, sender_id.as_str())
                                .await?
                            && let Some(compressed) =
                                state::find_compressed_event(&full_state_compressed, field_id)
                        {
                            candidates.insert(
                                (event_type.to_string(), sender_id.as_str().to_owned()),
                                compressed,
                            );
                        }
                    }
                    key => {
                        if let Some(field_id) =
                            required_field_id(&mut field_misses, event_type, key).await?
                            && let Some(compressed) =
                                state::find_compressed_event(&full_state_compressed, field_id)
                        {
                            candidates.insert((event_type.to_string(), key.to_owned()), compressed);
                        }
                    }
                }
            }
        }
        // Compare event_sn against acknowledged state before loading any PDU from PostgreSQL.
        let mut to_load = Vec::new();
        for ((ty, key), compressed) in candidates {
            let event_sn = compressed.event_sn();
            requested_state
                .entry(room_id.clone())
                .or_default()
                .entry(ty.clone())
                .or_default()
                .insert(key.clone(), event_sn);
            if !is_new
                && acknowledged
                    .get(room_id)
                    .and_then(|types| types.get(&ty))
                    .and_then(|keys| keys.get(&key))
                    == Some(&event_sn)
            {
                continue;
            }
            to_load.push((ty, key, event_sn));
        }
        let mut required_state = Vec::new();
        if !to_load.is_empty() {
            let ids = crate::event::event_ids_by_sn(to_load.iter().map(|(_, _, sn)| *sn)).await?;
            let event_ids: Vec<_> = ids.values().cloned().collect();
            let loaded_pdus: std::collections::HashMap<_, _> = room::timeline::get_pdus(&event_ids)
                .await?
                .into_iter()
                .map(|pdu| (pdu.event_id.clone(), pdu))
                .collect();
            for (ty, key, event_sn) in to_load {
                let Some(pdu) = ids.get(&event_sn).and_then(|id| loaded_pdus.get(id)) else {
                    continue;
                };
                sent_state
                    .entry(room_id.clone())
                    .or_default()
                    .entry(ty)
                    .or_default()
                    .insert(key, event_sn);
                required_state.push(pdu.to_sync_state_event_for(sender_id, Some(device_id)));
            }
        }
        let counts_changed = can_use_incremental_batches
            && (read_cursors.get(room_id).is_some_and(|sn| (*room_since_sn..next_batch).contains(sn))
                // A zero-limit timeline still probes for a visible publication.
                || (*timeline_limit == 0 && timeline.limited));
        if !is_initial
            && !counts_changed
            && timeline.events.is_empty()
            && invite_state.is_none()
            && receipt_size == 0
            && required_state.is_empty()
        {
            continue;
        }

        // A room's name and avatar are in its stripped state too: they go to every user but
        // one who has left. Its members and their numbers are for its members; an invitation
        // carries them as before.
        let room_name = if has_left {
            None
        } else {
            room::get_name(room_id).await.ok()
        };
        let with_members = is_member || membership == MembershipState::Invite;
        // Heroes - only compute when requested or when room name isn't set
        let with_heroes = with_members && (*include_heroes || room_name.is_none());
        let (heroes, hero_name, heroes_avatar) = if with_heroes {
            let heroes = state_batch::heroes(room_id, sender_id).await?;
            let name = match heroes.len().cmp(&(1_usize)) {
                Ordering::Greater => {
                    let firsts = heroes[1..]
                        .iter()
                        .map(|h: &SyncRoomHero| {
                            h.name.clone().unwrap_or_else(|| h.user_id.to_string())
                        })
                        .collect::<Vec<_>>()
                        .join(", ");

                    let last = heroes[0]
                        .name
                        .clone()
                        .unwrap_or_else(|| heroes[0].user_id.to_string());

                    Some(format!("{firsts} and {last}"))
                }
                Ordering::Equal => Some(
                    heroes[0]
                        .name
                        .clone()
                        .unwrap_or_else(|| heroes[0].user_id.to_string()),
                ),
                Ordering::Less => None,
            };

            let avatar = if heroes.len() == 1 {
                heroes[0].avatar.clone()
            } else {
                None
            };

            (Some(heroes), name, avatar)
        } else {
            (None, None, None)
        };

        let notify_summary = room::user::notify_summary(sender_id, room_id).await?;
        rooms.insert(
            room_id.clone(),
            SyncRoom {
                name: room_name.or(hero_name),
                avatar: match heroes_avatar {
                    Some(ref heroes_avatar) => Some(heroes_avatar.clone()),
                    _ if has_left => None,
                    _ => room::get_avatar_url(room_id).await.ok().flatten(),
                },
                initial: Some(is_initial),
                is_dm: Some(dm_rooms.contains(room_id)),
                invite_state,
                unread_notifications: sync_events::UnreadNotificationsCount {
                    notification_count: Some(notify_summary.all_notification_count()),
                    highlight_count: Some(notify_summary.all_highlight_count()),
                },
                timeline: room_events,
                required_state,
                prev_batch,
                limited: timeline.limited,
                joined_count: if with_members {
                    Some(
                        crate::room::joined_member_count(room_id)
                            .await
                            .unwrap_or(0)
                            .try_into()
                            .unwrap_or(0),
                    )
                } else {
                    None
                },
                invited_count: if with_members {
                    Some(
                        crate::room::invited_member_count(room_id)
                            .await
                            .unwrap_or(0)
                            .try_into()
                            .unwrap_or(0),
                    )
                } else {
                    None
                },
                num_live: Some(
                    timeline
                        .events
                        .iter()
                        .filter(|(sn, _)| **sn > since_sn)
                        .count() as i64,
                ),
                bump_stamp: timestamp.map(|t| t.get() as i64),
                heroes,
            },
        );
    }
    Ok((rooms, requested_state, sent_state))
}
pub(crate) async fn read_receipts_until(
    room_id: &RoomId,
    since_sn: Seqnum,
    until_sn: Seqnum,
    viewer: Option<&UserId>,
) -> DataResult<Vec<(Seqnum, OwnedUserId, ReceiptEventContent)>> {
    if since_sn >= until_sn {
        return Ok(Vec::new());
    }
    let thread =
        diesel::dsl::sql::<diesel::sql_types::Text>("COALESCE(json_data->>'thread_id', '')");
    let mut rows = event_receipts::table
        .filter(event_receipts::sn.ge(since_sn))
        .filter(event_receipts::sn.lt(until_sn))
        .filter(event_receipts::room_id.eq(room_id))
        .filter(
            event_receipts::ty
                .ne(ReceiptType::ReadPrivate.to_string())
                .or(event_receipts::user_id.nullable().eq(viewer)),
        )
        .distinct_on((event_receipts::user_id, event_receipts::ty, thread.clone()))
        .order((
            event_receipts::user_id,
            event_receipts::ty,
            thread,
            event_receipts::sn.desc(),
        ))
        .load::<data::room::DbReceipt>(&mut crate::data::db())
        .await?;
    rows.sort_by_key(|row| row.sn);
    let mut receipts = Vec::with_capacity(rows.len());
    for item in rows {
        let content = ReceiptEventContent(BTreeMap::from([(
            item.event_id,
            BTreeMap::from([(
                ReceiptType::from(item.ty),
                BTreeMap::from([(
                    item.user_id.clone(),
                    serde_json::from_value(item.json_data).unwrap_or_default(),
                )]),
            )]),
        )]));
        receipts.push((item.sn, item.user_id, content));
    }
    Ok(receipts)
}

async fn collect_account_data(
    SyncInfo {
        sender_id,
        since_sn,
        req_body,
        ..
    }: SyncInfo<'_>,
    until_sn: Seqnum,
) -> AppResult<sync_events::v5::AccountData> {
    let mut account_data = sync_events::v5::AccountData {
        global: Vec::new(),
        rooms: BTreeMap::new(),
    };

    if !req_body.extensions.account_data.enabled.unwrap_or(false) {
        return Ok(sync_events::v5::AccountData::default());
    }

    account_data.global = data::user::data_changes(None, sender_id, since_sn, Some(until_sn))
        .await?
        .into_iter()
        .filter_map(|e| extract_variant!(e, AnyRawAccountDataEvent::Global))
        .collect();

    if let Some(rooms) = &req_body.extensions.account_data.rooms {
        for room in rooms {
            account_data.rooms.insert(
                room.clone(),
                data::user::data_changes(Some(room), sender_id, since_sn, Some(until_sn))
                    .await?
                    .into_iter()
                    .filter_map(|e| extract_variant!(e, AnyRawAccountDataEvent::Room))
                    .collect(),
            );
        }
    }

    Ok(account_data)
}

async fn collect_e2ee(
    SyncInfo {
        sender_id,
        device_id,
        since_sn,
        req_body,
    }: SyncInfo<'_>,
    _all_joined_rooms: &Vec<&RoomId>,
    until_sn: Seqnum,
) -> AppResult<sync_events::v5::E2ee> {
    if !req_body.extensions.e2ee.enabled.unwrap_or(false) {
        return Ok(sync_events::v5::E2ee::default());
    }
    let device_lists =
        crate::user::device_lists::changes(sender_id, since_sn, until_sn + 1).await?;
    Ok(E2ee {
        device_lists,
        device_one_time_keys_count: data::user::count_one_time_keys(sender_id, device_id).await?,
        device_unused_fallback_key_types: Some(
            data::user::key::unused_fallback_key_types(sender_id, device_id).await?,
        ),
    })
}

fn parse_to_device_since(since: Option<&str>, next_batch: Seqnum) -> AppResult<Option<Seqnum>> {
    let Some(raw) = since else {
        return Ok(None);
    };
    let parsed = raw
        .parse::<Seqnum>()
        .map_err(|_| crate::MatrixError::invalid_param("Invalid to_device since token"))?;
    if parsed < 0 || parsed > next_batch {
        return Err(crate::MatrixError::invalid_param("Invalid to_device since token").into());
    }
    Ok(Some(parsed))
}

async fn collect_to_device(
    sender_id: &UserId,
    device_id: &DeviceId,
    config: &sync_events::v5::ToDeviceConfig,
    next_batch: Seqnum,
) -> AppResult<Option<sync_events::v5::ToDevice>> {
    if !config.enabled.unwrap_or(false) {
        return Ok(None);
    }

    if let Some(ack_sn) = parse_to_device_since(config.since.as_deref(), next_batch)?
        && ack_sn > 0
    {
        data::user::device::remove_to_device_events(sender_id, device_id, ack_sn - 1).await?;
    }

    let events =
        data::user::device::get_to_device_events(sender_id, device_id, None, Some(next_batch))
            .await?;

    Ok(Some(sync_events::v5::ToDevice {
        next_batch: next_batch.to_string(),
        events,
    }))
}

fn collect_receipts(SyncInfo { req_body, .. }: SyncInfo<'_>) -> sync_events::v5::Receipts {
    if !req_body.extensions.receipts.enabled.unwrap_or(false) {
        return sync_events::v5::Receipts::default();
    }
    // Room-level receipts are collected in process_rooms; this returns
    // the container that process_rooms will populate.
    sync_events::v5::Receipts {
        rooms: BTreeMap::new(),
    }
}

async fn collect_typing<'a, Rooms>(
    SyncInfo {
        req_body, since_sn, ..
    }: SyncInfo<'_>,
    _next_batch: Seqnum,
    rooms: Rooms,
) -> AppResult<sync_events::v5::Typing>
where
    Rooms: Iterator<Item = &'a RoomId> + Send + 'a,
{
    use sync_events::v5::Typing;

    if !req_body.extensions.typing.enabled.unwrap_or(false) {
        return Ok(Typing::default());
    }

    let room_filter: Option<HashSet<&RoomId>> = req_body
        .extensions
        .typing
        .rooms
        .as_ref()
        .filter(|rooms| !rooms.is_empty())
        .map(|rooms| rooms.iter().map(AsRef::as_ref).collect());

    let candidate_rooms: Vec<&RoomId> = match &room_filter {
        Some(allowed) => rooms.filter(|room_id| allowed.contains(room_id)).collect(),
        None => rooms.collect(),
    };

    let mut typing = Typing::new();
    if candidate_rooms.is_empty() {
        return Ok(typing);
    }

    // A room whose typing changed since this connection's position is sent
    // even when nobody is typing any more: the empty list clears a client's
    // indicator without issuing per-room queries or read-path deletes.
    typing.rooms = room::typing::typings_for_sync(&candidate_rooms, since_sn).await?;
    Ok(typing)
}

pub async fn forget_sync_request_connection(
    user_id: OwnedUserId,
    device_id: OwnedDeviceId,
    conn_id: Option<String>,
) {
    CONNECTIONS
        .lock()
        .unwrap()
        .remove(&(user_id.clone(), device_id.clone(), conn_id.clone()));

    // Also remove from database
    let conn_id_str = conn_id.as_deref().unwrap_or("");
    let _ = diesel::delete(
        sliding_sync_connections::table
            .filter(sliding_sync_connections::user_id.eq(user_id.as_str()))
            .filter(sliding_sync_connections::device_id.eq(device_id.as_str()))
            .filter(sliding_sync_connections::conn_id.eq(conn_id_str)),
    )
    .execute(&mut connect())
    .await;
}
/// load params from cache if body doesn't contain it, as long as it's allowed
/// in some cases we may need to allow an empty list as an actual value
fn list_or_sticky<T: Clone>(target: &mut Vec<T>, cached: &Vec<T>) {
    if target.is_empty() {
        target.clone_from(cached);
    }
}
fn some_or_sticky<T>(target: &mut Option<T>, cached: Option<T>) {
    if target.is_none() {
        *target = cached;
    }
}
pub async fn update_sync_request_with_cache(
    user_id: OwnedUserId,
    device_id: OwnedDeviceId,
    req_body: &mut sync_events::v5::SyncEventsReqBody,
) -> (KnownRooms, BTreeMap<String, usize>, ListWindows) {
    let (known, counts, windows, _) =
        update_sync_request_with_cache_and_generation(user_id, device_id, req_body).await;
    (known, counts, windows)
}

pub async fn update_sync_request_with_cache_and_generation(
    user_id: OwnedUserId,
    device_id: OwnedDeviceId,
    req_body: &mut sync_events::v5::SyncEventsReqBody,
) -> (KnownRooms, BTreeMap<String, usize>, ListWindows, u64) {
    refresh_connection(&user_id, &device_id, &req_body.conn_id).await;
    // Sticky parameters are merged into a fresh copy of the request on every attempt, so a
    // write rebased onto another instance's newer cache merges against that cache.
    let original = req_body.clone();
    let (merged, known, list_counts, list_windows, generation) =
        update_connection_if_changed(&user_id, &device_id, &original.conn_id, |cached| {
            require_list_window_acknowledgements(cached);
            let mut req_body = original.clone();
            let mut reset_required_state = false;

            if !cached.required_state.is_empty() {
                cached.required_state.clear();
                cached.required_state_refresh = true;
                reset_required_state = true;
            }

            for (list_id, list) in &mut req_body.lists {
                if let Some(cached_list) = cached.lists.get(list_id) {
                    list_or_sticky(
                        &mut list.room_details.required_state,
                        &cached_list.room_details.required_state,
                    );
                    // some_or_sticky(&mut list.include_heroes, cached_list.include_heroes);

                    match (&mut list.filters, cached_list.filters.clone()) {
                        (Some(filters), Some(cached_filters)) => {
                            some_or_sticky(&mut filters.is_invite, cached_filters.is_invite);
                            some_or_sticky(&mut filters.is_dm, cached_filters.is_dm);
                            some_or_sticky(&mut filters.is_encrypted, cached_filters.is_encrypted);
                            list_or_sticky(&mut filters.room_types, &cached_filters.room_types);
                            list_or_sticky(
                                &mut filters.not_room_types,
                                &cached_filters.not_room_types,
                            );
                        }
                        (_, Some(cached_filters)) => list.filters = Some(cached_filters),
                        (Some(list_filters), _) => list.filters = Some(list_filters.clone()),
                        (..) => {}
                    }
                }
                if cached.lists.get(list_id).is_none_or(|previous| {
                    previous.room_details.required_state != list.room_details.required_state
                }) {
                    cached.required_state_by_room.clear();
                    cached.pending_required_state.clear();
                    cached.required_state_refresh = true;
                    reset_required_state = true;
                }
                cached.lists.insert(list_id.clone(), list.clone());
            }

            // Remove unsubscribed rooms from cache
            for room_id in &req_body.unsubscribe_rooms {
                if cached.subscriptions.remove(room_id).is_some() {
                    reset_required_state = true;
                }
                cached.required_state_by_room.remove(room_id);
                for pending in cached.pending_required_state.values_mut() {
                    pending.remove(room_id);
                }
            }

            for (room_id, subscription) in &req_body.room_subscriptions {
                if cached
                    .subscriptions
                    .get(room_id)
                    .is_none_or(|previous| previous.required_state != subscription.required_state)
                {
                    cached.required_state_by_room.remove(room_id);
                    for pending in cached.pending_required_state.values_mut() {
                        pending.remove(room_id);
                    }
                    cached.required_state_refresh = true;
                    reset_required_state = true;
                }
            }

            cached
                .subscriptions
                .extend(req_body.room_subscriptions.clone());
            req_body
                .room_subscriptions
                .extend(cached.subscriptions.clone());

            let required_config = required_state_request_config(&req_body);
            if cached.required_state_config != required_config || reset_required_state {
                cached.required_state_config = required_config;
                cached.required_state_generation =
                    cached.required_state_generation.saturating_add(1);
                cached.required_state_refresh = true;
            }

            req_body.extensions.e2ee.enabled = req_body
                .extensions
                .e2ee
                .enabled
                .or(cached.extensions.e2ee.enabled);

            req_body.extensions.to_device.enabled = req_body
                .extensions
                .to_device
                .enabled
                .or(cached.extensions.to_device.enabled);

            req_body.extensions.account_data.enabled = req_body
                .extensions
                .account_data
                .enabled
                .or(cached.extensions.account_data.enabled);
            req_body.extensions.account_data.lists = req_body
                .extensions
                .account_data
                .lists
                .clone()
                .or(cached.extensions.account_data.lists.clone());
            req_body.extensions.account_data.rooms = req_body
                .extensions
                .account_data
                .rooms
                .clone()
                .or(cached.extensions.account_data.rooms.clone());

            some_or_sticky(
                &mut req_body.extensions.typing.enabled,
                cached.extensions.typing.enabled,
            );
            some_or_sticky(
                &mut req_body.extensions.typing.rooms,
                cached.extensions.typing.rooms.clone(),
            );
            some_or_sticky(
                &mut req_body.extensions.typing.lists,
                cached.extensions.typing.lists.clone(),
            );
            some_or_sticky(
                &mut req_body.extensions.receipts.enabled,
                cached.extensions.receipts.enabled,
            );
            some_or_sticky(
                &mut req_body.extensions.receipts.rooms,
                cached.extensions.receipts.rooms.clone(),
            );
            some_or_sticky(
                &mut req_body.extensions.receipts.lists,
                cached.extensions.receipts.lists.clone(),
            );
            #[cfg(feature = "unstable-msc4262")]
            {
                let previous_profiles = cached.extensions.profiles.clone();
                apply_sticky_profiles_config(
                    &mut req_body.extensions.profiles,
                    &cached.extensions.profiles,
                );
                if profile_snapshot_config_changed(
                    &previous_profiles,
                    &req_body.extensions.profiles,
                ) {
                    // Re-enabling must cover users who joined or changed profile while the
                    // extension was off. A changed field filter likewise needs a new base.
                    cached.profile_rooms.clear();
                    cached.pending_profile_rooms.clear();
                }
            }
            #[cfg(feature = "unstable-msc4559")]
            {
                apply_sticky_presence_config(
                    &mut req_body.extensions.presence,
                    &cached.extensions.presence,
                );
                if req_body.extensions.presence.enabled == Some(false) {
                    // Disabling removes every user from the visible set. A later enablement
                    // must therefore send current states again, including changes that
                    // happened while the extension was disabled.
                    cached.presence_users.clear();
                    cached.pending_presence_users.clear();
                    cached.presence_queue.clear();
                }
            }

            #[cfg(feature = "unstable-msc4480")]
            sticky::configure(&mut cached.sticky_delivery, &req_body);
            cached.extensions = req_body.extensions.clone();
            let known = cached.known_rooms.clone();
            let list_counts = cached.list_counts.clone();
            let list_windows = cached.list_windows.clone();
            (
                req_body,
                known,
                list_counts,
                list_windows,
                cached.required_state_generation,
            )
        })
        .await;
    *req_body = merged;
    (known, list_counts, list_windows, generation)
}

pub async fn update_sync_list_counts(
    user_id: OwnedUserId,
    device_id: OwnedDeviceId,
    conn_id: Option<String>,
    list_counts: BTreeMap<String, usize>,
) {
    update_connection_if_changed(&user_id, &device_id, &conn_id, |cached| {
        cached.list_counts.clone_from(&list_counts);
    })
    .await;
}

pub async fn update_sync_subscriptions(
    user_id: OwnedUserId,
    device_id: OwnedDeviceId,
    conn_id: Option<String>,
    subscriptions: BTreeMap<OwnedRoomId, sync_events::v5::RoomSubscription>,
) {
    update_connection_if_changed(&user_id, &device_id, &conn_id, |cached| {
        cached.subscriptions.clone_from(&subscriptions);
    })
    .await;
}

fn apply_known_rooms_update(
    cached: &mut SlidingSyncCache,
    list_id: &str,
    new_cached_rooms: &BTreeSet<OwnedRoomId>,
    since_sn: i64,
) {
    let list = cached.known_rooms.entry(list_id.to_owned()).or_default();
    for (room_id, last_since) in list.iter_mut() {
        if !new_cached_rooms.contains(room_id) {
            *last_since = 0;
        }
    }
    for room_id in new_cached_rooms {
        list.insert(room_id.clone(), since_sn);
    }
}

pub async fn update_sync_known_rooms(
    user_id: OwnedUserId,
    device_id: OwnedDeviceId,
    conn_id: Option<String>,
    list_id: String,
    new_cached_rooms: BTreeSet<OwnedRoomId>,
    since_sn: i64,
) {
    update_connection_if_changed(&user_id, &device_id, &conn_id, |cached| {
        apply_known_rooms_update(cached, &list_id, &new_cached_rooms, since_sn);
    })
    .await;
}

fn apply_forget_invited_rooms(
    cached: &mut SlidingSyncCache,
    invited_rooms: &BTreeSet<OwnedRoomId>,
) {
    if invited_rooms.is_empty() {
        return;
    }
    for rooms in cached.known_rooms.values_mut() {
        rooms.retain(|room_id, _| !invited_rooms.contains(room_id));
    }
}

/// Records that a response carried `invited_rooms` as invitations. A client holds such a
/// room as an invitation, not as a joined room, so the rooms leave every list's known rooms:
/// once the user joins one, it goes out as a new room with its full state, whose own join
/// event is the only thing that tells the client the invitation became a membership.
async fn forget_invited_rooms(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
    invited_rooms: BTreeSet<OwnedRoomId>,
) {
    if invited_rooms.is_empty() {
        return;
    }
    update_connection_if_changed(user_id, device_id, conn_id, |cached| {
        apply_forget_invited_rooms(cached, &invited_rooms);
    })
    .await;
}

/// Of `rooms`, those whose profiles this connection has not been sent yet.
///
/// [MSC4262]: https://github.com/matrix-org/matrix-spec-proposals/pull/4262
#[cfg(feature = "unstable-msc4262")]
pub async fn unsnapshotted_profile_rooms(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
    rooms: BTreeSet<OwnedRoomId>,
) -> BTreeSet<OwnedRoomId> {
    let entry =
        load_or_create_connection(&user_id.to_owned(), &device_id.to_owned(), conn_id).await;
    let cached = entry.lock().unwrap();
    rooms
        .into_iter()
        .filter(|room_id| !cached.profile_rooms.contains(room_id))
        .collect()
}

#[cfg(feature = "unstable-msc4262")]
fn apply_profile_updates_sent(
    cached: &mut SlidingSyncCache,
    fields: &Option<Vec<crate::core::profile::ProfileFieldName>>,
    response_sn: Seqnum,
    rooms: &BTreeSet<OwnedRoomId>,
    added_users: &BTreeSet<OwnedUserId>,
    removed_users: &BTreeSet<OwnedUserId>,
) {
    if rooms.is_empty() && added_users.is_empty() && removed_users.is_empty() {
        return;
    }
    // Only snapshots taken under the connection's current field filter count: if a
    // concurrent request changed the filter after this response began, its cache
    // reset must win over this response's narrower snapshot. User tracking is
    // independent of the field filter and remains valid either way.
    if cached.extensions.profiles.fields == *fields {
        cached
            .pending_profile_rooms
            .entry(response_sn)
            .or_default()
            .extend(rooms.iter().cloned());
    }
    let pending_users = cached.pending_profile_users.entry(response_sn).or_default();
    pending_users.added.extend(added_users.iter().cloned());
    pending_users.removed.extend(removed_users.iter().cloned());
}

/// Records profile delivery as pending until the client acknowledges its response token.
#[cfg(feature = "unstable-msc4262")]
pub async fn record_profile_updates_sent(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
    fields: &Option<Vec<crate::core::profile::ProfileFieldName>>,
    response_sn: Seqnum,
    rooms: BTreeSet<OwnedRoomId>,
    added_users: BTreeSet<OwnedUserId>,
    removed_users: BTreeSet<OwnedUserId>,
) {
    if rooms.is_empty() && added_users.is_empty() && removed_users.is_empty() {
        return;
    }
    update_connection(user_id, device_id, conn_id, |cached| {
        apply_profile_updates_sent(
            cached,
            fields,
            response_sn,
            &rooms,
            &added_users,
            &removed_users,
        );
    })
    .await;
}

/// Whether a request at `since_sn` settles any pending profile delivery.
#[cfg(feature = "unstable-msc4262")]
fn profile_acknowledgement_due(cached: &SlidingSyncCache, since_sn: Seqnum) -> bool {
    cached
        .pending_profile_rooms
        .range(..=since_sn)
        .next()
        .is_some()
        || cached
            .pending_profile_users
            .range(..=since_sn)
            .next()
            .is_some()
}

/// Accepts profile delivery only when a later request proves the client received its token.
#[cfg(feature = "unstable-msc4262")]
pub async fn acknowledge_profile_delivery(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
    since_sn: Seqnum,
) {
    let entry =
        load_or_create_connection(&user_id.to_owned(), &device_id.to_owned(), conn_id).await;
    if !profile_acknowledgement_due(&entry.lock().unwrap(), since_sn) {
        return;
    }
    update_connection(user_id, device_id, conn_id, |cached| {
        acknowledge_profile_updates(cached, since_sn);
    })
    .await;
}

#[cfg(feature = "unstable-msc4262")]
pub async fn tracked_profile_users(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
) -> BTreeSet<OwnedUserId> {
    let entry =
        load_or_create_connection(&user_id.to_owned(), &device_id.to_owned(), conn_id).await;
    entry.lock().unwrap().profile_users.clone()
}

/// Currently visible users whose first MSC4559 state this connection has acknowledged.
#[cfg(feature = "unstable-msc4559")]
pub async fn tracked_presence_users(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
) -> BTreeSet<OwnedUserId> {
    let entry =
        load_or_create_connection(&user_id.to_owned(), &device_id.to_owned(), conn_id).await;
    entry.lock().unwrap().presence_users.clone()
}

#[cfg(feature = "unstable-msc4559")]
fn apply_presence_updates_sent(
    cached: &mut SlidingSyncCache,
    delivery: &str,
    sent: &BTreeMap<OwnedUserId, Seqnum>,
    initial: &BTreeSet<OwnedUserId>,
    visible: &BTreeSet<OwnedUserId>,
) -> bool {
    let removed = cached
        .presence_users
        .difference(visible)
        .cloned()
        .collect::<BTreeSet<_>>();
    if sent.is_empty() && removed.is_empty() {
        false
    } else {
        // Eviction only causes an initial-state refresh; it never acknowledges a batch.
        if cached.pending_presence_users.len() >= 16 {
            cached.pending_presence_users.clear();
        }
        cached.pending_presence_users.insert(
            delivery.to_owned(),
            PendingPresenceUsers {
                sent: sent.clone(),
                initial: initial.clone(),
                removed,
            },
        );
        true
    }
}

#[cfg(feature = "unstable-msc4559")]
fn apply_presence_queue_updates(
    cached: &mut SlidingSyncCache,
    visible: &BTreeSet<OwnedUserId>,
    changed: &BTreeMap<OwnedUserId, Seqnum>,
) {
    cached
        .presence_queue
        .retain(|queued_user, _| visible.contains(queued_user));
    for (changed_user, sn) in changed {
        let queued = cached
            .presence_queue
            .entry(changed_user.clone())
            .or_default();
        *queued = (*queued).max(*sn);
    }
}

/// Records initial presence states as pending until their response token is acknowledged.
#[cfg(feature = "unstable-msc4559")]
pub async fn record_presence_updates_sent(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
    response: &mut SyncEventsResBody,
    sent: BTreeMap<OwnedUserId, Seqnum>,
    initial: BTreeSet<OwnedUserId>,
    visible: BTreeSet<OwnedUserId>,
) {
    let delivery = crate::utils::random_string(24);
    let recorded = update_connection(user_id, device_id, conn_id, |cached| {
        apply_presence_updates_sent(cached, &delivery, &sent, &initial, &visible)
    })
    .await;
    if recorded {
        response.pos.push_str(&format!("_p{delivery}"));
    }
}

/// Compute a request-local preview of the connection's retry queue merged with `changed`.
///
/// The staged `(visible, changed)` update stays local to the calling request and is committed
/// atomically during its end-of-response cache flush, so overlapping requests on the same
/// connection cannot overwrite or clear each other's staged presence changes.
#[cfg(feature = "unstable-msc4559")]
pub async fn preview_presence_updates(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
    visible: &BTreeSet<OwnedUserId>,
    changed: &BTreeMap<OwnedUserId, Seqnum>,
) -> BTreeMap<OwnedUserId, Seqnum> {
    let entry =
        load_or_create_connection(&user_id.to_owned(), &device_id.to_owned(), conn_id).await;
    let mut preview = entry.lock().unwrap().presence_queue.clone();
    preview.retain(|queued_user, _| visible.contains(queued_user));
    for (changed_user, sn) in changed {
        let queued = preview.entry(changed_user.clone()).or_default();
        *queued = (*queued).max(*sn);
    }
    preview
}

/// Accepts initial presence delivery only when a request returns its response token.
#[cfg(feature = "unstable-msc4559")]
pub async fn acknowledge_presence_delivery(
    user_id: &UserId,
    device_id: &DeviceId,
    conn_id: &Option<String>,
    delivery: Option<&str>,
) {
    let Some(delivery) = delivery else {
        return;
    };
    let entry =
        load_or_create_connection(&user_id.to_owned(), &device_id.to_owned(), conn_id).await;
    if !entry
        .lock()
        .unwrap()
        .pending_presence_users
        .contains_key(delivery)
    {
        return;
    }
    update_connection(user_id, device_id, conn_id, |cached| {
        acknowledge_presence_updates(cached, delivery);
    })
    .await;
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    #[cfg(any(feature = "unstable-msc4262", feature = "unstable-msc4559"))]
    use std::collections::{BTreeMap, BTreeSet};

    #[cfg(any(feature = "unstable-msc4262", feature = "unstable-msc4559"))]
    use super::SlidingSyncCache;
    use super::compute_active_rooms;
    #[cfg(feature = "unstable-msc4559")]
    use super::{PendingPresenceUsers, acknowledge_presence_updates};
    #[cfg(feature = "unstable-msc4262")]
    use super::{
        PendingProfileUsers, acknowledge_profile_updates, apply_sticky_profiles_config,
        profile_snapshot_config_changed,
    };
    #[cfg(feature = "unstable-msc4262")]
    use crate::core::client::sync_events::v5::ProfilesConfig;
    use crate::core::client::sync_events::v5::{ReqList, ReqListFilters};
    #[cfg(any(feature = "unstable-msc4262", feature = "unstable-msc4559"))]
    use crate::core::identifiers::UserId;
    use crate::core::identifiers::{OwnedRoomId, RoomId};

    fn rid(s: &str) -> OwnedRoomId {
        RoomId::parse(s).unwrap().to_owned()
    }

    #[test]
    fn to_device_since_token_validation_bounds() {
        assert_eq!(super::parse_to_device_since(None, 10).unwrap(), None);
        assert_eq!(
            super::parse_to_device_since(Some("0"), 10).unwrap(),
            Some(0)
        );
        assert_eq!(
            super::parse_to_device_since(Some("10"), 10).unwrap(),
            Some(10)
        );
        assert!(super::parse_to_device_since(Some("-1"), 10).is_err());
        assert!(super::parse_to_device_since(Some("11"), 10).is_err());
        assert!(super::parse_to_device_since(Some("abc"), 10).is_err());
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_idle_sync_delivers_and_independently_acknowledges_to_device() {
        use salvo::prelude::*;
        use salvo::test::{ResponseExt, TestClient};
        use serde_json::{Value, json};

        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(json!({
                "server_name": "todevice.example",
                "db": {"url": "unused-test-config"},
                "ip_range_denylist": [],
            }))
            .unwrap()
        });
        let service = Service::new(crate::routing::root());
        let sync_url =
            "http://localhost/_matrix/client/unstable/org.matrix.simplified_msc3575/sync";

        let alice =
            crate::core::UserId::parse(format!("@td_alice:{}", crate::config::server_name()))
                .unwrap();
        let bob = crate::core::UserId::parse(format!("@td_bob:{}", crate::config::server_name()))
            .unwrap();
        for (user, token) in [(&alice, "td-alice-tok"), (&bob, "td-bob-tok")] {
            crate::data::user::create_user(&crate::data::user::NewDbUser {
                id: user.clone(),
                ty: None,
                is_admin: false,
                is_guest: false,
                is_local: true,
                localpart: user.localpart().to_owned(),
                server_name: user.server_name().to_owned(),
                appservice_id: None,
                created_at: crate::core::UnixMillis::now(),
            })
            .await
            .unwrap();
            let dev: crate::core::OwnedDeviceId = "D".into();
            crate::data::user::device::create_device(user, &dev, token, None, None)
                .await
                .unwrap();
        }

        // Send first to-device message while to_device extension is not yet enabled on alice's
        // connection.
        let r1 = TestClient::put(
            "http://localhost/_matrix/client/v3/sendToDevice/com.example.td/txn-td-1",
        )
        .add_header("Authorization", "Bearer td-bob-tok", true)
        .json(&json!({"messages": {alice.as_str(): {"D": {"seq": 1}}}}))
        .send(&service)
        .await;
        assert_eq!(r1.status_code, Some(StatusCode::OK));

        // Initial sync WITHOUT to_device enabled advances `pos` past message 1.
        let mut s0 = TestClient::post(format!("{sync_url}?timeout=0"))
            .add_header("Authorization", "Bearer td-alice-tok", true)
            .json(&json!({"conn_id": "td-conn"}))
            .send(&service)
            .await;
        assert_eq!(s0.status_code, Some(StatusCode::OK));
        let pos0 = s0.take_json::<Value>().await.unwrap()["pos"]
            .as_str()
            .unwrap()
            .to_owned();

        // Enabling to_device on an idle poll at pos0 must STILL deliver message 1 (not deleted by
        // pos!).
        let mut s1 = TestClient::post(format!("{sync_url}?timeout=0&pos={pos0}"))
            .add_header("Authorization", "Bearer td-alice-tok", true)
            .json(&json!({
                "conn_id": "td-conn",
                "extensions": { "to_device": { "enabled": true } }
            }))
            .send(&service)
            .await;
        assert_eq!(s1.status_code, Some(StatusCode::OK));
        let body1 = s1.take_json::<Value>().await.unwrap();
        let events1 = body1["extensions"]["to_device"]["events"]
            .as_array()
            .unwrap();
        assert_eq!(events1.len(), 1, "{body1}");
        assert_eq!(events1[0]["content"]["seq"], 1, "{body1}");
        let td_batch1 = body1["extensions"]["to_device"]["next_batch"]
            .as_str()
            .unwrap()
            .to_owned();
        let pos1 = body1["pos"].as_str().unwrap().to_owned();

        // Send message 2.
        let r2 = TestClient::put(
            "http://localhost/_matrix/client/v3/sendToDevice/com.example.td/txn-td-2",
        )
        .add_header("Authorization", "Bearer td-bob-tok", true)
        .json(&json!({"messages": {alice.as_str(): {"D": {"seq": 2}}}}))
        .send(&service)
        .await;
        assert_eq!(r2.status_code, Some(StatusCode::OK));

        // Advancing `pos` without `to_device.since` must NOT delete message 1: both 1 and 2 are
        // returned.
        let mut s2 = TestClient::post(format!("{sync_url}?timeout=0&pos={pos1}"))
            .add_header("Authorization", "Bearer td-alice-tok", true)
            .json(&json!({
                "conn_id": "td-conn",
                "extensions": { "to_device": { "enabled": true } }
            }))
            .send(&service)
            .await;
        assert_eq!(s2.status_code, Some(StatusCode::OK));
        let body2 = s2.take_json::<Value>().await.unwrap();
        assert_eq!(
            body2["extensions"]["to_device"]["events"]
                .as_array()
                .unwrap()
                .len(),
            2,
            "{body2}"
        );
        let pos2 = body2["pos"].as_str().unwrap().to_owned();

        // Passing td_batch1 as `since` removes only message 1 and returns message 2.
        let mut s3 = TestClient::post(format!("{sync_url}?timeout=0&pos={pos2}"))
            .add_header("Authorization", "Bearer td-alice-tok", true)
            .json(&json!({
                "conn_id": "td-conn",
                "extensions": { "to_device": { "enabled": true, "since": td_batch1 } }
            }))
            .send(&service)
            .await;
        assert_eq!(s3.status_code, Some(StatusCode::OK));
        let body3 = s3.take_json::<Value>().await.unwrap();
        let events3 = body3["extensions"]["to_device"]["events"]
            .as_array()
            .unwrap();
        assert_eq!(events3.len(), 1, "{body3}");
        assert_eq!(events3[0]["content"]["seq"], 2, "{body3}");
        let td_batch3 = body3["extensions"]["to_device"]["next_batch"]
            .as_str()
            .unwrap()
            .to_owned();
        let pos3 = body3["pos"].as_str().unwrap().to_owned();

        // Passing td_batch3 clears the queue. Empty `to_device.events` (and an otherwise empty
        // `extensions` object) are omitted on serialization by `skip_serializing_if`.
        let mut s4 = TestClient::post(format!("{sync_url}?timeout=0&pos={pos3}"))
            .add_header("Authorization", "Bearer td-alice-tok", true)
            .json(&json!({
                "conn_id": "td-conn",
                "extensions": { "to_device": { "enabled": true, "since": td_batch3 } }
            }))
            .send(&service)
            .await;
        assert_eq!(s4.status_code, Some(StatusCode::OK));
        let body4 = s4.take_json::<Value>().await.unwrap();
        assert!(
            body4["extensions"]["to_device"]
                .get("events")
                .is_none_or(|events| events.as_array().is_some_and(Vec::is_empty)),
            "{body4}"
        );
        let alice_dev: crate::core::OwnedDeviceId = "D".into();
        assert!(
            crate::data::user::device::get_to_device_events(&alice, &alice_dev, None, None)
                .await
                .unwrap()
                .is_empty()
        );

        // Invalid since values must be rejected with 400 M_INVALID_PARAM.
        let mut bad = TestClient::post(format!("{sync_url}?timeout=0&pos={pos3}"))
            .add_header("Authorization", "Bearer td-alice-tok", true)
            .json(&json!({
                "conn_id": "td-conn",
                "extensions": { "to_device": { "enabled": true, "since": "not-a-number" } }
            }))
            .send(&service)
            .await;
        assert_eq!(bad.status_code, Some(StatusCode::BAD_REQUEST));
        assert_eq!(
            bad.take_json::<Value>().await.unwrap()["errcode"],
            "M_INVALID_PARAM"
        );
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_idle_sync_delivers_growing_room_list() {
        use salvo::prelude::*;
        use salvo::test::{ResponseExt, TestClient};
        use serde_json::{Value, json};

        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(json!({
                "server_name": "growlist.example",
                "db": {"url": "unused-test-config"},
                "ip_range_denylist": [],
            }))
            .unwrap()
        });
        let service = Service::new(crate::routing::root());
        let sync_url =
            "http://localhost/_matrix/client/unstable/org.matrix.simplified_msc3575/sync";

        let alice =
            crate::core::UserId::parse(format!("@grow_alice:{}", crate::config::server_name()))
                .unwrap();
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
        let dev: crate::core::OwnedDeviceId = "D".into();
        crate::data::user::device::create_device(&alice, &dev, "grow-alice-tok", None, None)
            .await
            .unwrap();

        let mut room_ids = Vec::new();
        for i in 0..3 {
            let mut res = TestClient::post("http://localhost/_matrix/client/v3/createRoom")
                .add_header("Authorization", "Bearer grow-alice-tok", true)
                .json(&json!({"name": format!("Grow Room {i}")}))
                .send(&service)
                .await;
            assert_eq!(res.status_code, Some(StatusCode::OK));
            room_ids.push(
                res.take_json::<Value>().await.unwrap()["room_id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }

        // 1. Initial sync asks for range [0, 0] -> receives 1 room and count=3.
        let mut s1 = TestClient::post(format!("{sync_url}?timeout=0"))
            .add_header("Authorization", "Bearer grow-alice-tok", true)
            .json(&json!({
                "conn_id": "grow-conn",
                "lists": {
                    "all": {
                        "ranges": [[0, 0]],
                        "timeline_limit": 0
                    }
                }
            }))
            .send(&service)
            .await;
        assert_eq!(s1.status_code, Some(StatusCode::OK));
        let b1 = s1.take_json::<Value>().await.unwrap();
        assert_eq!(b1["lists"]["all"]["count"], 3, "{b1}");
        assert_eq!(b1["rooms"].as_object().unwrap().len(), 1, "{b1}");
        let pos1 = b1["pos"].as_str().unwrap().to_owned();

        // 2. Idle poll grows range to [0, 2] at the same event position -> must deliver the 2 new
        //    rooms with initial=true!
        let mut s2 = TestClient::post(format!("{sync_url}?timeout=0&pos={pos1}"))
            .add_header("Authorization", "Bearer grow-alice-tok", true)
            .json(&json!({
                "conn_id": "grow-conn",
                "lists": {
                    "all": {
                        "ranges": [[0, 2]],
                        "timeline_limit": 0
                    }
                }
            }))
            .send(&service)
            .await;
        assert_eq!(s2.status_code, Some(StatusCode::OK));
        let b2 = s2.take_json::<Value>().await.unwrap();
        assert_eq!(b2["lists"]["all"]["count"], 3, "{b2}");
        // The first room was already acknowledged by pos1. It may appear
        // in the expanded response but need not be replayed on retry.
        room_ids.retain(|id| b1["rooms"].get(id).is_none());
        assert_eq!(room_ids.len(), 2, "{b1}");
        for id in &room_ids {
            assert_eq!(b2["rooms"][id]["initial"], true, "{b2}");
        }
        let pos2 = b2["pos"].as_str().unwrap().to_owned();

        // 3. Retry with pos1 (simulating dropped s2 response) must still deliver the new window!
        let mut s2_retry = TestClient::post(format!("{sync_url}?timeout=0&pos={pos1}"))
            .add_header("Authorization", "Bearer grow-alice-tok", true)
            .json(&json!({
                "conn_id": "grow-conn",
                "lists": {
                    "all": {
                        "ranges": [[0, 2]],
                        "timeline_limit": 0
                    }
                }
            }))
            .send(&service)
            .await;
        assert_eq!(s2_retry.status_code, Some(StatusCode::OK));
        let b2_retry = s2_retry.take_json::<Value>().await.unwrap();
        assert!(
            room_ids
                .iter()
                .all(|id| b2_retry["rooms"][id]["initial"] == true),
            "unacknowledged grown range must be re-sent on retry: {b2_retry}"
        );

        // 4. Acknowledging pos2 with unchanged range [0, 2] returns count only (idle fast path).
        let mut s3 = TestClient::post(format!("{sync_url}?timeout=0&pos={pos2}"))
            .add_header("Authorization", "Bearer grow-alice-tok", true)
            .json(&json!({
                "conn_id": "grow-conn",
                "lists": {
                    "all": {
                        "ranges": [[0, 2]],
                        "timeline_limit": 0
                    }
                }
            }))
            .send(&service)
            .await;
        assert_eq!(s3.status_code, Some(StatusCode::OK));
        let b3 = s3.take_json::<Value>().await.unwrap();
        assert_eq!(b3["lists"]["all"]["count"], 3, "{b3}");
        assert!(
            b3.get("rooms")
                .is_none_or(|r| r.as_object().unwrap().is_empty()),
            "acknowledged unchanged range must return count only: {b3}"
        );
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_list_windows_share_visible_activity_before_next_batch() {
        use serde_json::json;

        use super::*;

        crate::test_database::init();
        let user = UserId::parse("@activity:example.org").unwrap();
        let a = rid("!activity_a:example.org");
        let b = rid("!activity_b:example.org");
        let c = rid("!activity_c:example.org");
        let d = rid("!activity_d:example.org");
        let joined: [&RoomId; 2] = [&a, &b];
        let all: [&RoomId; 4] = [&a, &b, &c, &d];
        let activity = ListActivity {
            user: &user,
            all: &all,
            joined: &joined,
            invited: &[&c],
            knocked: &[&d],
            next_batch: 10,
            snapshot: Default::default(),
        };
        // A later publication of an older event identity belongs to the
        // next response. An unpublished point must never affect either list.
        diesel::sql_query(
            "INSERT INTO event_points
                (event_id, event_sn, room_id, live_published_sn, live_published_frame_id)
             VALUES
                ('$activity_a', 3, '!activity_a:example.org', 5, 1),
                ('$activity_b', 2, '!activity_b:example.org', 6, 1),
                ('$activity_late', 1, '!activity_a:example.org', 10, 1),
                ('$activity_unpublished', 99, '!activity_b:example.org', NULL, NULL),
                ('$activity_hidden_invite', 7, '!activity_c:example.org', 8, 1),
                ('$activity_hidden_knock', 8, '!activity_d:example.org', 9, 1)",
        )
        .execute(&mut data::db())
        .await
        .unwrap();
        diesel::sql_query(
            "INSERT INTO room_users
                (event_id, event_sn, room_id, user_id, user_server_id, sender_id, membership, created_at)
             VALUES
                ('$activity_invite', 4, '!activity_c:example.org', '@activity:example.org',
                 'example.org', '@inviter:example.org', 'invite', 0),
                ('$activity_knock', 3, '!activity_d:example.org', '@activity:example.org',
                 'example.org', '@activity:example.org', 'knock', 0)",
        ).execute(&mut data::db()).await.unwrap();

        // The idle path may establish the ordering before process_lists runs.
        let mut idle = all;
        activity.sort(&mut idle).await.unwrap();
        assert_eq!(idle, [&*b, &*a, &*c, &*d]);
        // A live point now supersedes C's membership fallback. Re-reading
        // activity in the full path would move it behind D in this response.
        diesel::sql_query(
            "INSERT INTO event_points
                (event_id, event_sn, room_id, live_published_sn, live_published_frame_id)
             VALUES ('$activity_invite', 4, '!activity_c:example.org', 11, 1)",
        )
        .execute(&mut data::db())
        .await
        .unwrap();
        let request: SyncEventsReqBody = serde_json::from_value(json!({"lists": {
            "all": {"ranges": [[0, 2]], "timeline_limit": 0},
            "joined": {"ranges": [[0, 0]], "timeline_limit": 0, "filters": {"is_invite": false}}
        }}))
        .unwrap();
        let mut response = SyncEventsResBody::new(activity.next_batch.to_string());
        process_lists(
            SyncInfo {
                sender_id: &user,
                device_id: "ACTIVITY".into(),
                since_sn: 0,
                req_body: &request,
            },
            &activity,
            &HashSet::new(),
            &mut TodoRooms::new(),
            &KnownRooms::new(),
            &mut response,
        )
        .await
        .unwrap();
        let lists = serde_json::to_value(&response.lists).unwrap();
        assert_eq!(lists["all"]["ops"][0]["room_ids"], json!([b, a, c]));
        assert_eq!(lists["joined"]["ops"][0]["room_ids"], json!([b]));

        let next = ListActivity {
            next_batch: 11,
            snapshot: Default::default(),
            ..activity
        };
        next.sort(&mut idle).await.unwrap();
        assert_eq!(idle, [&*a, &*b, &*d, &*c]);
    }

    #[tokio::test]
    async fn tied_or_missing_activity_uses_room_id_in_both_input_orders() {
        use super::*;

        let user = UserId::parse("@activity:example.org").unwrap();
        let a = rid("!a:example.org");
        let b = rid("!b:example.org");
        let sorted: [&RoomId; 2] = [&a, &b];
        for snapshot in [
            BTreeMap::new(),
            BTreeMap::from([(a.to_string(), 2), (b.to_string(), 2)]),
        ] {
            let activity = ListActivity {
                user: &user,
                all: &sorted,
                joined: &sorted,
                invited: &[],
                knocked: &[],
                next_batch: 3,
                snapshot: tokio::sync::OnceCell::new_with(Some(snapshot)),
            };
            for mut input in [sorted, [&*b, &*a]] {
                activity.sort(&mut input).await.unwrap();
                assert_eq!(input, sorted);
            }
        }
    }

    fn list_with(filters: ReqListFilters) -> ReqList {
        ReqList {
            filters: Some(filters),
            ..Default::default()
        }
    }

    #[test]
    fn list_window_cache_preserves_positions_and_loads_legacy_connections() {
        let a = rid("!cached_a:example.org");
        let b = rid("!cached_b:example.org");
        let mut cached = super::SlidingSyncCache::default();
        cached
            .list_windows
            .insert("main".to_owned(), [(1, a.clone()), (3, b.clone())].into());
        cached
            .known_rooms
            .insert("main".to_owned(), [(a, 10), (b, 10)].into());
        let mut json = serde_json::to_value(&cached).unwrap();
        let restored: super::SlidingSyncCache = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(restored.list_windows, cached.list_windows);
        json.as_object_mut().unwrap().remove("list_windows");
        let legacy: super::SlidingSyncCache = serde_json::from_value(json).unwrap();
        assert!(legacy.list_windows.is_empty());
        assert_eq!(legacy.known_rooms, cached.known_rooms);
    }

    #[cfg(feature = "unstable-msc4494")]
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_membership_filtered_invite_cannot_be_subscribed_to() {
        use serde_json::json;

        use super::*;
        crate::test_database::init();
        let recipient: OwnedUserId = "@subscription_filter:dynamic.example".try_into().unwrap();
        let inviter: OwnedUserId = "@subscription_inviter:example.org".try_into().unwrap();
        let room = rid("!subscription_filter:example.org");
        diesel::insert_into(room_users::table)
            .values(data::room::NewDbRoomUser {
                event_id: "$subscription_filter:example.org".try_into().unwrap(),
                event_sn: 1,
                room_id: room.clone(),
                room_server_id: None,
                user_id: recipient.clone(),
                user_server_id: recipient.server_name().to_owned(),
                sender_id: inviter,
                membership: "invite".into(),
                forgotten: false,
                display_name: None,
                avatar_url: None,
                state_data: Some(json!([])),
                created_at: UnixMillis::now(),
            })
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        data::user::set_data(
            &recipient,
            None,
            "m.invite_permission_config",
            json!({"default_action": "uk.timedout.msc4494.deny_public"}),
        )
        .await
        .unwrap();
        let invites = crate::membership::invited_rooms_for_sync(
            &recipient,
            0,
            "TEST".into(),
            data::curr_sn().await.unwrap(),
        )
        .await
        .unwrap();
        assert!(invites.rooms.is_empty());
        let body: SyncEventsReqBody = serde_json::from_value(json!({})).unwrap();
        let device: OwnedDeviceId = "SUBSCRIPTION".into();
        let mut response = SyncEventsResBody::new((invites.until_sn + 1).to_string());
        let rooms = process_rooms(
            SyncInfo {
                sender_id: &recipient,
                device_id: &device,
                since_sn: 0,
                req_body: &body,
            },
            &invites,
            &HashSet::new(),
            &BTreeSet::new(),
            &[(room, TodoRoom::new(BTreeSet::new(), 10, 0))].into(),
            &KnownRooms::new(),
            &mut response,
            #[cfg(feature = "unstable-msc4480")]
            &sticky::Offer::default(),
        )
        .await
        .unwrap();
        assert!(rooms.0.is_empty());
        assert!(response.extensions.account_data.rooms.is_empty());
    }

    #[cfg(feature = "unstable-msc4494")]
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_sliding_sync_refreshes_ranges_shifted_by_an_unselected_invite() {
        use serde_json::json;

        use super::*;

        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(json!({
                "server_name": "dynamic.example", "db": {"url": "unused-test-config"}
            }))
            .unwrap()
        });
        let device: OwnedDeviceId = "WINDOW".into();
        for mode in ["before", "after", "multiple"] {
            let user: OwnedUserId = format!("@invite_window_{mode}:dynamic.example")
                .try_into()
                .unwrap();
            let sender: OwnedUserId = "@invite_window_sender:example.org".try_into().unwrap();
            let count = if mode == "multiple" { 5 } else { 3 };
            let mut targets = Vec::new();
            for i in 0..count {
                let room = rid(&format!("!invite_window_{mode}_{i}:example.org"));
                diesel::insert_into(rooms::table)
                    .values(data::room::NewDbRoom {
                        id: room.clone(),
                        version: "11".into(),
                        is_public: false,
                        min_depth: 0,
                        has_auth_chain_index: false,
                        created_at: UnixMillis::now(),
                    })
                    .execute(&mut crate::data::db())
                    .await
                    .unwrap();
                diesel::insert_into(room_users::table)
                    .values(data::room::NewDbRoomUser {
                        event_id: format!("$invite_window_{mode}_{i}:example.org")
                            .try_into()
                            .unwrap(),
                        event_sn: data::next_sn().await.unwrap(),
                        room_id: room.clone(),
                        room_server_id: None,
                        user_id: user.clone(),
                        user_server_id: user.server_name().to_owned(),
                        sender_id: sender.clone(),
                        membership: "invite".into(),
                        forgotten: false,
                        display_name: None,
                        avatar_url: None,
                        state_data: Some(json!([])),
                        created_at: UnixMillis::now(),
                    })
                    .execute(&mut crate::data::db())
                    .await
                    .unwrap();
                targets.push(room);
            }
            // Newest membership first. Put the pending invite last in "after".
            targets.reverse();
            if mode == "after" {
                targets.rotate_right(1);
            }
            let pending = &targets[0];
            data::user::set_data(
                &user,
                None,
                "m.invite_permission_config",
                json!({"default_action": "allow"}),
            )
            .await
            .unwrap();
            let early = crate::membership::invited_rooms_for_sync(
                &user,
                0,
                "EARLY".into(),
                data::curr_sn().await.unwrap(),
            )
            .await
            .unwrap();
            let subscriptions: serde_json::Map<_, _> = targets[1..]
                .iter()
                .map(|room| (room.to_string(), json!({"timeline_limit": 0})))
                .collect();
            let mut delivered_body: SyncEventsReqBody =
                serde_json::from_value(json!({"room_subscriptions": subscriptions})).unwrap();
            let known =
                update_sync_request_with_cache(user.clone(), device.clone(), &mut delivered_body)
                    .await
                    .0;
            let delivered = sync_events(&user, &device, 0, &delivered_body, &known)
                .await
                .unwrap();
            assert_eq!(delivered.rooms.len(), targets.len() - 1);
            assert!(!delivered.rooms.contains_key(pending));
            crate::membership::acknowledge_invite_delivery(
                &user,
                &device,
                crate::event::split_sync_token(&delivered.pos).unwrap().1,
            )
            .await
            .unwrap();
            data::user::set_data(
                &user,
                None,
                "m.invite_permission_config",
                json!({"default_action": "uk.timedout.msc4494.deny_public"}),
            )
            .await
            .unwrap();
            let ranges = if mode == "multiple" {
                json!([[1, 1], [3, 3]])
            } else {
                json!([[1, 1]])
            };
            let mut body: SyncEventsReqBody = serde_json::from_value(json!({
                "lists": {"main": {"timeline_limit": 0, "ranges": ranges, "filters": {"is_invite": true}}},
                "unsubscribe_rooms": targets[1..],
            })).unwrap();
            let known = update_sync_request_with_cache(user.clone(), device.clone(), &mut body)
                .await
                .0;
            let mut initial = sync_events(&user, &device, 0, &body, &known).await.unwrap();
            let initial_ops = serde_json::to_value(&initial.lists["main"].ops).unwrap();
            assert_eq!(initial_ops[0]["room_ids"], json!([targets[2]]));
            if mode == "multiple" {
                assert_eq!(initial_ops[1]["room_ids"], json!([targets[4]]));
            }
            let cursor = data::curr_sn().await.unwrap();
            assert_eq!(
                initial
                    .pos
                    .parse::<crate::event::SyncPosition>()
                    .unwrap()
                    .event_sn,
                cursor + 1
            );

            // A pre-upgrade cache may have recorded a response that was lost.
            // Its offered windows are not proof that this client received them.
            update_connection(&user, &device, &body.conn_id, |cached| {
                cached.list_windows = initial
                    .lists
                    .iter()
                    .map(|(id, list)| (id.clone(), window_from_sync_ops(&list.ops)))
                    .collect();
                cached.pending_list_windows.clear();
                cached.list_window_acknowledgements = false;
            })
            .await;
            let (known, _, legacy_windows) =
                update_sync_request_with_cache(user.clone(), device.clone(), &mut body).await;
            assert!(
                legacy_windows.is_empty(),
                "legacy windows must not delay the replay"
            );
            initial = sync_events(&user, &device, cursor + 1, &body, &known)
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(&initial.lists["main"].ops).unwrap(),
                initial_ops,
                "legacy offered windows need a replay before acknowledgement"
            );

            // A later poll reaches another instance. The newly visible invitation
            // lies outside every requested range, but can displace old entries.
            CONNECTIONS
                .lock()
                .unwrap()
                .remove(&connection_key(&user, &device, &body.conn_id));
            early.record_returned(&[pending.as_ref()]).await.unwrap();
            assert_eq!(data::curr_sn().await.unwrap(), cursor);
            let known = update_sync_request_with_cache(user.clone(), device.clone(), &mut body)
                .await
                .0;
            let changed = sync_events(
                &user,
                &device,
                initial.pos.parse::<crate::event::SyncPosition>().unwrap(),
                &body,
                &known,
            )
            .await
            .unwrap();
            assert_eq!(
                changed
                    .pos
                    .parse::<crate::event::SyncPosition>()
                    .unwrap()
                    .event_sn,
                cursor + 1
            );
            assert_eq!(changed.lists["main"].count, targets.len());
            let changed_ops = serde_json::to_value(&changed.lists["main"].ops).unwrap();
            if mode == "after" {
                assert!(
                    changed.lists["main"].ops.is_empty(),
                    "unchanged ranges stay idle"
                );
                assert!(changed.rooms.is_empty());
            } else {
                assert_eq!(changed_ops[0]["range"], json!([1, 1]));
                assert_eq!(
                    changed_ops[0]["room_ids"],
                    json!([targets[1]]),
                    "{mode}: refresh the displaced room even though the new invite is outside the range"
                );
                if mode == "multiple" {
                    assert_eq!(changed_ops[1]["range"], json!([3, 3]));
                    assert_eq!(changed_ops[1]["room_ids"], json!([targets[3]]));
                }
            }
            assert!(!changed.rooms.contains_key(pending));
            let devices = room_users::table
                .inner_join(
                    room_invite_admissions::table
                        .on(room_invite_admissions::room_user_id.eq(room_users::id)),
                )
                .filter(room_users::user_id.eq(&user))
                .filter(room_users::room_id.eq(pending))
                .select(room_invite_admissions::delivered_devices)
                .first::<serde_json::Value>(&mut crate::data::db())
                .await
                .unwrap();
            assert_eq!(devices["EARLY"], json!(early.until_sn));
            assert!(
                devices.get(device.as_str()).is_none(),
                "an unselected invite stays unrecorded"
            );
            let known = update_sync_request_with_cache(user.clone(), device.clone(), &mut body)
                .await
                .0;
            CONNECTIONS
                .lock()
                .unwrap()
                .remove(&connection_key(&user, &device, &body.conn_id));
            let replay = sync_events(
                &user,
                &device,
                initial.pos.parse::<crate::event::SyncPosition>().unwrap(),
                &body,
                &known,
            )
            .await
            .unwrap();
            assert_eq!(
                serde_json::to_value(&replay.lists["main"].ops).unwrap(),
                changed_ops,
                "{mode}: an unacknowledged list refresh must replay across instances"
            );
            let repeated = sync_events(
                &user,
                &device,
                changed.pos.parse::<crate::event::SyncPosition>().unwrap(),
                &body,
                &known,
            )
            .await
            .unwrap();
            assert!(
                repeated.lists["main"].ops.is_empty(),
                "{mode}: refresh only once"
            );
            assert!(repeated.rooms.is_empty());
            assert_eq!(
                repeated
                    .pos
                    .parse::<crate::event::SyncPosition>()
                    .unwrap()
                    .event_sn,
                cursor + 1
            );
            assert_eq!(data::curr_sn().await.unwrap(), cursor);
        }
    }

    #[cfg(feature = "unstable-msc4494")]
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_sliding_sync_delivers_late_invite_at_an_idle_cursor() {
        use serde_json::json;

        use super::*;

        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(json!({
                "server_name": "dynamic.example", "db": {"url": "unused-test-config"}
            }))
            .unwrap()
        });
        let inviter: OwnedUserId = "@sliding_idle_sender:example.org".try_into().unwrap();
        let device: OwnedDeviceId = "IDLE".into();
        for mode in [
            "range",
            "default",
            "subscription",
            "joined",
            "outside",
            "empty",
        ] {
            let recipient: OwnedUserId = format!("@sliding_idle_{mode}:dynamic.example")
                .try_into()
                .unwrap();
            let mut targets = Vec::new();
            for i in 0..3 {
                let room = rid(&format!("!sliding_idle_{mode}_{i}:example.org"));
                diesel::insert_into(rooms::table)
                    .values(data::room::NewDbRoom {
                        id: room.clone(),
                        version: "11".into(),
                        is_public: false,
                        min_depth: 0,
                        has_auth_chain_index: false,
                        created_at: UnixMillis::now(),
                    })
                    .execute(&mut crate::data::db())
                    .await
                    .unwrap();
                diesel::insert_into(room_users::table)
                    .values(data::room::NewDbRoomUser {
                        event_id: format!("$sliding_idle_{mode}_{i}:example.org")
                            .try_into()
                            .unwrap(),
                        event_sn: data::next_sn().await.unwrap(),
                        room_id: room.clone(),
                        room_server_id: None,
                        user_id: recipient.clone(),
                        user_server_id: recipient.server_name().to_owned(),
                        sender_id: inviter.clone(),
                        membership: "invite".into(),
                        forgotten: false,
                        display_name: None,
                        avatar_url: None,
                        state_data: Some(json!([])),
                        created_at: UnixMillis::now(),
                    })
                    .execute(&mut crate::data::db())
                    .await
                    .unwrap();
                targets.push(room);
            }
            data::user::set_data(
                &recipient,
                None,
                "m.invite_permission_config",
                json!({"default_action": "allow"}),
            )
            .await
            .unwrap();
            let early = crate::membership::invited_rooms_for_sync(
                &recipient,
                0,
                "EARLY".into(),
                data::curr_sn().await.unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(early.rooms.len(), 3);
            data::user::set_data(
                &recipient,
                None,
                "m.invite_permission_config",
                json!({"default_action": "uk.timedout.msc4494.deny_public"}),
            )
            .await
            .unwrap();
            let body: SyncEventsReqBody = serde_json::from_value(match mode {
                "range" => json!({"lists": {"main": {"timeline_limit": 0, "ranges": [[1, 1]], "filters": {"is_invite": true}}}}),
                "default" => json!({"lists": {"main": {"timeline_limit": 0, "filters": {"is_invite": true}}}}),
                "subscription" => json!({"room_subscriptions": {targets[0].as_str(): {"timeline_limit": 0}}}),
                "joined" => json!({"lists": {"main": {"timeline_limit": 0, "ranges": [[0, 10]], "filters": {"is_invite": false}}}}),
                "outside" => json!({"lists": {"main": {"timeline_limit": 0, "ranges": [[3, 3]], "filters": {"is_invite": true}}}}),
                "empty" => json!({}),
                _ => unreachable!(),
            }).unwrap();
            let hidden = sync_events(&recipient, &device, 0, &body, &KnownRooms::new())
                .await
                .unwrap();
            assert!(hidden.rooms.is_empty(), "{mode}: initially ineligible");
            let idle_sn = data::curr_sn().await.unwrap();
            assert_eq!(
                hidden
                    .pos
                    .parse::<crate::event::SyncPosition>()
                    .unwrap()
                    .event_sn,
                idle_sn + 1
            );

            // Another device finishes its earlier response after this client has
            // reached the idle token. Admission does not allocate a stream position.
            early
                .record_returned(&targets.iter().map(AsRef::as_ref).collect::<Vec<_>>())
                .await
                .unwrap();
            assert_eq!(data::curr_sn().await.unwrap(), idle_sn);
            let recovered =
                sync_events(&recipient, &device, idle_sn + 1, &body, &KnownRooms::new())
                    .await
                    .unwrap();
            let expected: BTreeSet<_> = match mode {
                "range" => [targets[1].clone()].into(),
                "default" => targets.iter().cloned().collect(),
                "subscription" => [targets[0].clone()].into(),
                _ => BTreeSet::new(),
            };
            assert_eq!(
                recovered.rooms.keys().cloned().collect::<BTreeSet<_>>(),
                expected,
                "{mode}: idle delivery must respect selection"
            );
            assert!(
                recovered
                    .rooms
                    .values()
                    .all(|room| room.invite_state.is_some())
            );
            assert_eq!(
                recovered.is_empty_for_long_poll(),
                expected.is_empty(),
                "{mode}: selected invitations must return without waiting"
            );
            assert_eq!(
                recovered
                    .pos
                    .parse::<crate::event::SyncPosition>()
                    .unwrap()
                    .event_sn,
                idle_sn + 1
            );
            assert_eq!(data::curr_sn().await.unwrap(), idle_sn);
            let delivered = room_users::table
                .inner_join(
                    room_invite_admissions::table
                        .on(room_invite_admissions::room_user_id.eq(room_users::id)),
                )
                .filter(room_users::user_id.eq(&recipient))
                .select((
                    room_users::room_id,
                    room_invite_admissions::delivered_devices,
                ))
                .load::<(OwnedRoomId, serde_json::Value)>(&mut crate::data::db())
                .await
                .unwrap();
            assert_eq!(delivered.len(), 3);
            for (room, devices) in delivered {
                assert_eq!(devices["EARLY"], json!(early.until_sn));
                assert_eq!(
                    devices.get("IDLE"),
                    expected.contains(&room).then_some(&json!(idle_sn)),
                    "{mode}: record only the invitations actually returned"
                );
            }

            // Other invitations can remain pending outside this request's selection.
            // They must not force another full response or restamp this delivery.
            let retry = sync_events(&recipient, &device, idle_sn + 1, &body, &KnownRooms::new())
                .await
                .unwrap();
            assert_eq!(
                retry.rooms.keys().cloned().collect::<BTreeSet<_>>(),
                expected,
                "{mode}: same-token retry must replay selected invitations"
            );
            if mode == "range" {
                // Confirming a later, disjoint response must not acknowledge
                // this range's earlier response by treating batch IDs as a watermark.
                let subscription: SyncEventsReqBody = serde_json::from_value(json!({
                    "room_subscriptions": {targets[0].as_str(): {"timeline_limit": 0}}
                }))
                .unwrap();
                let later = sync_events(
                    &recipient,
                    &device,
                    idle_sn + 1,
                    &subscription,
                    &KnownRooms::new(),
                )
                .await
                .unwrap();
                let after_later_ack = sync_events(
                    &recipient,
                    &device,
                    later.pos.parse::<crate::event::SyncPosition>().unwrap(),
                    &body,
                    &KnownRooms::new(),
                )
                .await
                .unwrap();
                assert!(
                    after_later_ack.rooms.contains_key(&targets[1]),
                    "an acknowledged disjoint response cannot hide an unconfirmed invite"
                );
            }
            let repeated = sync_events(
                &recipient,
                &device,
                recovered.pos.parse::<crate::event::SyncPosition>().unwrap(),
                &body,
                &KnownRooms::new(),
            )
            .await
            .unwrap();
            assert!(
                repeated.rooms.is_empty(),
                "{mode}: no repeated idle delivery"
            );
            assert!(repeated.lists.values().all(|list| list.ops.is_empty()));
            assert_eq!(
                repeated
                    .pos
                    .parse::<crate::event::SyncPosition>()
                    .unwrap()
                    .event_sn,
                idle_sn + 1
            );
            assert_eq!(data::curr_sn().await.unwrap(), idle_sn);
            for (list_id, list) in &recovered.lists {
                assert_eq!(repeated.lists[list_id].count, list.count);
            }
        }
    }

    #[cfg(feature = "unstable-msc4494")]
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_sliding_sync_admits_only_returned_invites() {
        use serde_json::json;

        use super::*;

        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(json!({
                "server_name": "dynamic.example", "db": {"url": "unused-test-config"}
            }))
            .unwrap()
        });
        let inviter: OwnedUserId = "@sliding_admission_sender:example.org".try_into().unwrap();
        let device: OwnedDeviceId = "ADMISSION".into();
        for mode in [
            "joined",
            "range",
            "subscription",
            "idle",
            "outside",
            "empty",
            "stale",
        ] {
            let recipient: OwnedUserId = format!("@sliding_admission_{mode}:dynamic.example")
                .try_into()
                .unwrap();
            let mut targets = Vec::new();
            for i in 0..3 {
                let room = rid(&format!("!sliding_admission_{mode}_{i}:example.org"));
                diesel::insert_into(rooms::table)
                    .values(data::room::NewDbRoom {
                        id: room.clone(),
                        version: "11".into(),
                        is_public: false,
                        min_depth: 0,
                        has_auth_chain_index: false,
                        created_at: UnixMillis::now(),
                    })
                    .execute(&mut crate::data::db())
                    .await
                    .unwrap();
                diesel::insert_into(room_users::table)
                    .values(data::room::NewDbRoomUser {
                        event_id: format!("$sliding_admission_{mode}_{i}:example.org")
                            .try_into()
                            .unwrap(),
                        event_sn: data::next_sn().await.unwrap(),
                        room_id: room.clone(),
                        room_server_id: None,
                        user_id: recipient.clone(),
                        user_server_id: recipient.server_name().to_owned(),
                        sender_id: inviter.clone(),
                        membership: "invite".into(),
                        forgotten: false,
                        display_name: None,
                        avatar_url: None,
                        state_data: Some(json!([])),
                        created_at: UnixMillis::now(),
                    })
                    .execute(&mut crate::data::db())
                    .await
                    .unwrap();
                targets.push(room);
            }
            data::user::set_data(
                &recipient,
                None,
                "m.invite_permission_config",
                json!({"default_action": "allow"}),
            )
            .await
            .unwrap();
            let body: SyncEventsReqBody = serde_json::from_value(match mode {
                "joined" => json!({"lists": {"main": {"timeline_limit": 0, "ranges": [[0, 10]], "filters": {"is_invite": false}}}}),
                "range" => json!({"lists": {"main": {"timeline_limit": 0, "ranges": [[1, 1]], "filters": {"is_invite": true}}}}),
                "subscription" => json!({"room_subscriptions": {targets[0].as_str(): {"timeline_limit": 0}}}),
                "outside" => json!({"lists": {"main": {"timeline_limit": 0, "ranges": [[3, 3]], "filters": {"is_invite": true}}}}),
                "empty" | "stale" => json!({}),
                "idle" => json!({"lists": {"main": {"timeline_limit": 0, "ranges": [[0, 10]], "filters": {"is_invite": true}}}}),
                _ => unreachable!(),
            }).unwrap();
            let since = if mode == "idle" {
                data::curr_sn().await.unwrap() + 1
            } else {
                0
            };
            let response = sync_events(&recipient, &device, since, &body, &KnownRooms::new())
                .await
                .unwrap();
            let returned: BTreeSet<_> = response
                .rooms
                .iter()
                .filter(|(_, room)| room.invite_state.is_some())
                .map(|(id, _)| id.clone())
                .collect();
            let expected_count = if mode == "idle" {
                3
            } else {
                usize::from(matches!(mode, "range" | "subscription"))
            };
            assert_eq!(returned.len(), expected_count, "{mode}");
            if mode == "stale" {
                // Preparing an invite must not authorize its replacement while rendering.
                let snapshot = crate::membership::invited_rooms_for_sync(
                    &recipient,
                    0,
                    "TEST".into(),
                    data::curr_sn().await.unwrap(),
                )
                .await
                .unwrap();
                let mut replacement = room_users::table
                    .filter(room_users::user_id.eq(&recipient))
                    .filter(room_users::room_id.eq(&targets[0]))
                    .first::<data::room::DbRoomUser>(&mut crate::data::db())
                    .await
                    .unwrap();
                diesel::delete(room_users::table.find(replacement.id))
                    .execute(&mut crate::data::db())
                    .await
                    .unwrap();
                replacement.id = diesel::dsl::sql::<diesel::sql_types::BigInt>(
                    "SELECT nextval(pg_get_serial_sequence('room_users', 'id'))",
                )
                .get_result(&mut crate::data::db())
                .await
                .unwrap();
                replacement.event_sn = data::next_sn().await.unwrap();
                diesel::insert_into(room_users::table)
                    .values(replacement)
                    .execute(&mut crate::data::db())
                    .await
                    .unwrap();
                snapshot
                    .record_returned(&[targets[0].as_ref()])
                    .await
                    .unwrap();
            }
            let admitted: BTreeSet<_> = room_users::table
                .inner_join(
                    room_invite_admissions::table
                        .on(room_invite_admissions::room_user_id.eq(room_users::id)),
                )
                .filter(room_users::user_id.eq(&recipient))
                .select(room_users::room_id)
                .load::<OwnedRoomId>(&mut crate::data::db())
                .await
                .unwrap()
                .into_iter()
                .collect();
            assert_eq!(
                admitted, returned,
                "only invitations returned in {mode} may be admitted"
            );
            data::user::set_data(
                &recipient,
                None,
                "m.invite_permission_config",
                json!({"default_action": "uk.timedout.msc4494.deny_public"}),
            )
            .await
            .unwrap();
            let invite_list: SyncEventsReqBody = serde_json::from_value(json!({
                "lists": {"main": {"timeline_limit": 0, "ranges": [[0, 10]], "filters": {"is_invite": true}}}
            })).unwrap();
            let restricted = sync_events(&recipient, &device, 0, &invite_list, &KnownRooms::new())
                .await
                .unwrap();
            let visible: BTreeSet<_> = restricted.rooms.keys().cloned().collect();
            assert_eq!(
                visible, returned,
                "unseen invitations must stay hidden after enabling deny_public ({mode})"
            );
        }
    }

    #[cfg(feature = "unstable-msc4494")]
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_invite_snapshot_keeps_state_and_identity_together() {
        use serde_json::json;

        use super::*;
        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(json!({
                "server_name": "dynamic.example", "db": {"url": "unused-test-config"}
            }))
            .unwrap()
        });
        let recipient: OwnedUserId = "@snapshot_identity:dynamic.example".try_into().unwrap();
        let inviter: OwnedUserId = "@snapshot_old:example.org".try_into().unwrap();
        let room = rid("!snapshot_identity:example.org");
        diesel::insert_into(rooms::table)
            .values(data::room::NewDbRoom {
                id: room.clone(),
                version: "11".into(),
                is_public: false,
                min_depth: 0,
                has_auth_chain_index: false,
                created_at: UnixMillis::now(),
            })
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        diesel::insert_into(room_users::table).values(data::room::NewDbRoomUser {
            event_id: "$snapshot_old:example.org".try_into().unwrap(),
            event_sn: data::next_sn().await.unwrap(), room_id: room.clone(), room_server_id: None,
            user_id: recipient.clone(), user_server_id: recipient.server_name().to_owned(),
            sender_id: inviter.clone(), membership: "invite".into(), forgotten: false,
            display_name: None, avatar_url: None,
            state_data: Some(json!([{"type": "m.room.name", "state_key": "", "sender": inviter, "content": {"name": "old"}}])),
            created_at: UnixMillis::now(),
        }).execute(&mut crate::data::db()).await.unwrap();
        let reserved_sn = data::next_sn().await.unwrap();
        let snapshot = crate::membership::invited_rooms_for_sync(
            &recipient,
            0,
            "TEST".into(),
            data::curr_sn().await.unwrap(),
        )
        .await
        .unwrap();
        let read = data::user::invite_sync_inventory(&recipient, 0, reserved_sn, None, None)
            .await
            .unwrap();
        assert_eq!(
            read.invites[0].event_id.as_str(),
            "$snapshot_old:example.org"
        );
        assert_eq!(
            serde_json::to_value(&read.invites[0].state).unwrap(),
            serde_json::to_value(&snapshot.rooms[&room]).unwrap()
        );
        let old_state = snapshot.rooms[&room].clone();
        let mut replacement = room_users::table
            .filter(room_users::user_id.eq(&recipient))
            .filter(room_users::room_id.eq(&room))
            .first::<data::room::DbRoomUser>(&mut crate::data::db())
            .await
            .unwrap();
        let old_id = replacement.id;
        diesel::delete(room_users::table.find(old_id))
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        replacement.id = diesel::dsl::sql::<diesel::sql_types::BigInt>(
            "SELECT nextval(pg_get_serial_sequence('room_users', 'id'))",
        )
        .get_result(&mut crate::data::db())
        .await
        .unwrap();
        replacement.event_id = "$snapshot_new:example.org".try_into().unwrap();
        replacement.event_sn = reserved_sn;
        replacement.sender_id = "@snapshot_new:example.org".try_into().unwrap();
        replacement.state_data = Some(
            json!([{"type": "m.room.name", "state_key": "", "sender": replacement.sender_id, "content": {"name": "new"}}]),
        );
        diesel::insert_into(room_users::table)
            .values(replacement)
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        let body: SyncEventsReqBody = serde_json::from_value(json!({})).unwrap();
        let device: OwnedDeviceId = "SNAPSHOT".into();
        let mut response = SyncEventsResBody::new((snapshot.until_sn + 1).to_string());
        response.rooms = process_rooms(
            SyncInfo {
                sender_id: &recipient,
                device_id: &device,
                since_sn: 0,
                req_body: &body,
            },
            &snapshot,
            &HashSet::new(),
            &BTreeSet::new(),
            &[(room.clone(), TodoRoom::new(BTreeSet::new(), 0, 0))].into(),
            &KnownRooms::new(),
            &mut response,
            #[cfg(feature = "unstable-msc4480")]
            &sticky::Offer::default(),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(
            serde_json::to_value(response.rooms[&room].invite_state.as_ref().unwrap()).unwrap(),
            serde_json::to_value(&old_state).unwrap(),
            "rendering must use the same invite event as the admission snapshot"
        );
        record_returned_invites(&snapshot, &response).await.unwrap();
        assert!(
            room_invite_admissions::table
                .select(room_invite_admissions::room_user_id)
                .filter(room_invite_admissions::room_user_id.eq(old_id))
                .load::<i64>(&mut crate::data::db())
                .await
                .unwrap()
                .is_empty()
        );
        // An allowed invitation committed behind a client's cursor still needs first delivery.
        data::next_sn().await.unwrap();
        let late = crate::membership::invited_rooms_for_sync(
            &recipient,
            reserved_sn + 1,
            "TEST".into(),
            data::curr_sn().await.unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            late.rooms.len(),
            1,
            "unseen allowed invitations must not be lost behind the event cursor"
        );
        assert_ne!(
            serde_json::to_value(&late.rooms[&room]).unwrap(),
            serde_json::to_value(&old_state).unwrap()
        );
        data::user::set_data(
            &recipient,
            None,
            "m.invite_permission_config",
            json!({"default_action": "uk.timedout.msc4494.deny_public"}),
        )
        .await
        .unwrap();
        assert!(
            crate::membership::invited_rooms_for_sync(
                &recipient,
                0,
                "TEST".into(),
                data::curr_sn().await.unwrap()
            )
            .await
            .unwrap()
            .rooms
            .is_empty(),
            "rendering an old invite must not admit its unrelated replacement"
        );
    }

    #[test]
    fn a_connection_is_reloaded_whenever_its_version_differs_from_the_database() {
        use super::connection_needs_reload;

        assert!(!connection_needs_reload(None, None));
        assert!(!connection_needs_reload(Some(7), Some(7)));
        // Another instance wrote the row since this copy was loaded.
        assert!(connection_needs_reload(Some(7), Some(9)));
        // Another instance created the row this process has never seen.
        assert!(connection_needs_reload(None, Some(3)));
        // Another instance deleted (expired) the row.
        assert!(connection_needs_reload(Some(7), None));
    }

    #[test]
    fn the_connection_version_is_not_part_of_the_cached_blob() {
        let cached = super::SlidingSyncCache {
            db_version: Some(42),
            ..Default::default()
        };
        let json = serde_json::to_value(&cached).unwrap();
        assert!(json.get("db_version").is_none());
        let restored: super::SlidingSyncCache = serde_json::from_value(json).unwrap();
        assert_eq!(restored.db_version, None);
    }

    #[cfg(feature = "unstable-msc4262")]
    #[test]
    fn only_a_token_at_or_after_a_pending_delivery_needs_an_acknowledgement_write() {
        use super::profile_acknowledgement_due;

        let mut cached = SlidingSyncCache::default();
        assert!(!profile_acknowledgement_due(&cached, 100));
        cached.pending_profile_users.insert(
            10,
            PendingProfileUsers {
                added: [UserId::parse("@bob:example.org").unwrap().to_owned()].into(),
                removed: BTreeSet::new(),
            },
        );
        assert!(!profile_acknowledgement_due(&cached, 9));
        assert!(profile_acknowledgement_due(&cached, 10));
        cached.pending_profile_users.clear();
        cached
            .pending_profile_rooms
            .insert(20, [rid("!a:example.org")].into());
        assert!(!profile_acknowledgement_due(&cached, 19));
        assert!(profile_acknowledgement_due(&cached, 25));
    }

    /// Two instances serving one connection, simulated by swapping this process's
    /// in-memory copy: instance B only ever sees the database, instance A keeps its
    /// stale copy until it notices the newer version.
    #[cfg(feature = "unstable-msc4262")]
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_a_stale_instance_reloads_instead_of_overwriting_a_newer_connection() {
        use std::sync::Arc;

        use super::{
            CONNECTIONS, Connection, acknowledge_profile_delivery, connection_key,
            load_or_create_connection, read_connection, read_connection_version,
            record_profile_updates_sent, refresh_connection, tracked_profile_users,
            update_connection,
        };
        use crate::core::identifiers::OwnedDeviceId;

        crate::test_database::init();
        let user = UserId::parse("@occ:example.org").unwrap().to_owned();
        let device: OwnedDeviceId = "OCCDEVICE".into();
        let conn_id = Some("occ".to_owned());
        let key = connection_key(&user, &device, &conn_id);
        let bob = UserId::parse("@bob:example.org").unwrap().to_owned();

        // Instance A sends bob's profile in the response carrying token 10.
        record_profile_updates_sent(
            &user,
            &device,
            &conn_id,
            &None,
            10,
            BTreeSet::new(),
            [bob.clone()].into(),
            BTreeSet::new(),
        )
        .await;
        let instance_a: Arc<Connection> = CONNECTIONS.lock().unwrap().remove(&key).unwrap();
        assert!(instance_a.lock().unwrap().profile_users.is_empty());

        // The client's next request, carrying token 10, lands on instance B.
        acknowledge_profile_delivery(&user, &device, &conn_id, 10).await;
        let acknowledged = read_connection(&key).await.unwrap().unwrap();
        assert_eq!(acknowledged.profile_users, [bob.clone()].into());

        // The request after that lands on A again, which must not answer from its copy.
        CONNECTIONS
            .lock()
            .unwrap()
            .insert(key.clone(), Arc::clone(&instance_a));
        refresh_connection(&user, &device, &conn_id).await;
        let acknowledged_version = read_connection_version(&key).await.unwrap();
        assert_eq!(instance_a.lock().unwrap().db_version, acknowledged_version);
        let tracked = tracked_profile_users(&user, &device, &conn_id).await;
        assert_eq!(tracked, [bob.clone()].into());
        // Bob no longer shares a room with the user, so this response carries his `null`.
        assert_eq!(
            super::profiles::departed_users(&tracked, &BTreeSet::new(), &user),
            [bob.clone()].into()
        );

        // B writes again while A, without refreshing, writes from its now-stale copy.
        let instance_a = CONNECTIONS.lock().unwrap().remove(&key).unwrap();
        update_connection(&user, &device, &conn_id, |cached| {
            cached.list_counts.insert("from_b".to_owned(), 1);
        })
        .await;
        let newer = read_connection_version(&key).await.unwrap();
        CONNECTIONS
            .lock()
            .unwrap()
            .insert(key.clone(), Arc::clone(&instance_a));
        assert_ne!(instance_a.lock().unwrap().db_version, newer);
        update_connection(&user, &device, &conn_id, |cached| {
            cached.list_counts.insert("from_a".to_owned(), 2);
        })
        .await;

        // A's write was rebased onto B's row rather than replacing it.
        let stored = read_connection(&key).await.unwrap().unwrap();
        assert_eq!(stored.list_counts.get("from_b"), Some(&1));
        assert_eq!(stored.list_counts.get("from_a"), Some(&2));
        assert_eq!(stored.profile_users, [bob.clone()].into());
        assert_ne!(stored.db_version, newer);
        let current = load_or_create_connection(&user, &device, &conn_id).await;
        assert_eq!(current.lock().unwrap().db_version, stored.db_version);
        assert_eq!(current.lock().unwrap().list_counts, stored.list_counts);
    }

    #[cfg(feature = "unstable-msc4262")]
    #[test]
    fn profile_delivery_is_accepted_only_through_the_returned_token() {
        let room_a = rid("!a:example.org");
        let room_b = rid("!b:example.org");
        let stale_room = rid("!stale:example.org");
        let alice = UserId::parse("@alice:example.org").unwrap().to_owned();
        let bob = UserId::parse("@bob:example.org").unwrap().to_owned();
        let stale_user = UserId::parse("@stale:example.org").unwrap().to_owned();
        let mut cached = SlidingSyncCache::default();
        cached
            .pending_profile_rooms
            .insert(10, [room_a.clone()].into());
        cached
            .pending_profile_rooms
            .insert(20, [room_b.clone()].into());
        cached.pending_profile_users.insert(
            10,
            PendingProfileUsers {
                added: [alice.clone(), bob.clone()].into(),
                removed: BTreeSet::new(),
            },
        );
        cached.pending_profile_users.insert(
            20,
            PendingProfileUsers {
                added: BTreeSet::new(),
                removed: [bob.clone()].into(),
            },
        );

        assert!(!acknowledge_profile_updates(&mut cached, 9));
        assert!(cached.profile_rooms.is_empty());
        assert!(cached.profile_users.is_empty());

        assert!(acknowledge_profile_updates(&mut cached, 10));
        assert_eq!(cached.profile_rooms, [room_a.clone()].into());
        assert_eq!(cached.profile_users, [alice.clone(), bob.clone()].into());
        assert!(cached.pending_profile_rooms.contains_key(&20));

        cached
            .pending_profile_rooms
            .insert(15, [stale_room.clone()].into());
        cached.pending_profile_users.insert(
            15,
            PendingProfileUsers {
                added: [stale_user.clone()].into(),
                removed: BTreeSet::new(),
            },
        );

        assert!(acknowledge_profile_updates(&mut cached, 20));
        assert_eq!(cached.profile_rooms, [room_a, room_b].into());
        assert_eq!(cached.profile_users, [alice].into());
        assert!(!cached.profile_rooms.contains(&stale_room));
        assert!(!cached.profile_users.contains(&stale_user));
        assert!(cached.pending_profile_rooms.is_empty());
        assert!(cached.pending_profile_users.is_empty());
    }

    #[cfg(feature = "unstable-msc4559")]
    #[test]
    fn presence_acknowledgement_keeps_a_newer_queued_state() {
        let alice = UserId::parse("@alice:example.org").unwrap().to_owned();
        let bob = UserId::parse("@bob:example.org").unwrap().to_owned();
        let mut cached = SlidingSyncCache {
            presence_queue: BTreeMap::from([(alice.clone(), 10), (bob.clone(), 30)]),
            ..Default::default()
        };
        cached.pending_presence_users.insert(
            "batch-a".to_owned(),
            PendingPresenceUsers {
                sent: BTreeMap::from([(alice.clone(), 10), (bob.clone(), 20)]),
                initial: BTreeSet::from([alice.clone(), bob.clone()]),
                removed: BTreeSet::new(),
            },
        );

        assert!(!acknowledge_presence_updates(&mut cached, "other-batch"));
        assert!(cached.presence_users.is_empty());

        assert!(acknowledge_presence_updates(&mut cached, "batch-a"));
        assert_eq!(
            cached.presence_users,
            BTreeSet::from([alice.clone(), bob.clone()])
        );
        assert!(!cached.presence_queue.contains_key(&alice));
        assert_eq!(cached.presence_queue.get(&bob), Some(&30));
    }

    #[cfg(feature = "unstable-msc4559")]
    #[test]
    fn presence_acknowledgement_makes_a_returning_user_initial_again() {
        let alice = UserId::parse("@alice:example.org").unwrap().to_owned();
        let mut cached = SlidingSyncCache {
            presence_users: BTreeSet::from([alice.clone()]),
            ..Default::default()
        };
        cached.pending_presence_users.insert(
            "departure".to_owned(),
            PendingPresenceUsers {
                removed: BTreeSet::from([alice.clone()]),
                ..Default::default()
            },
        );

        assert!(acknowledge_presence_updates(&mut cached, "departure"));
        assert!(cached.presence_users.is_empty());

        cached.pending_presence_users.insert(
            "return".to_owned(),
            PendingPresenceUsers {
                sent: BTreeMap::from([(alice.clone(), 0)]),
                initial: BTreeSet::from([alice.clone()]),
                removed: BTreeSet::new(),
            },
        );
        assert!(acknowledge_presence_updates(&mut cached, "return"));
        assert_eq!(cached.presence_users, BTreeSet::from([alice]));
    }

    #[cfg(feature = "unstable-msc4559")]
    #[test]
    fn an_input_token_cannot_acknowledge_a_new_batch_at_the_same_event_position() {
        let alice = UserId::parse("@alice:example.org").unwrap().to_owned();
        let bob = UserId::parse("@bob:example.org").unwrap().to_owned();
        let mut cached = SlidingSyncCache {
            presence_users: BTreeSet::from([alice]),
            ..Default::default()
        };
        cached.pending_presence_users.insert(
            "new-response".to_owned(),
            PendingPresenceUsers {
                sent: BTreeMap::from([(bob.clone(), 0)]),
                initial: BTreeSet::from([bob.clone()]),
                removed: BTreeSet::new(),
            },
        );

        // A second sync calculation in the same long-poll request still carries the
        // client's old token; it cannot acknowledge the response that is being prepared.
        assert!(!acknowledge_presence_updates(&mut cached, "input-response"));
        assert!(!cached.presence_users.contains(&bob));
        assert!(cached.pending_presence_users.contains_key("new-response"));

        assert!(acknowledge_presence_updates(&mut cached, "new-response"));
        assert!(cached.presence_users.contains(&bob));
    }

    #[cfg(feature = "unstable-msc4262")]
    #[test]
    fn enabling_profiles_or_changing_fields_requires_a_new_snapshot() {
        let disabled = ProfilesConfig {
            enabled: Some(false),
            ..Default::default()
        };
        let enabled = ProfilesConfig {
            enabled: Some(true),
            ..Default::default()
        };
        assert!(profile_snapshot_config_changed(&disabled, &enabled));
        assert!(!profile_snapshot_config_changed(&enabled, &enabled));

        let filtered = ProfilesConfig {
            enabled: Some(true),
            fields: Some(vec![crate::core::profile::ProfileFieldName::DisplayName]),
            ..Default::default()
        };
        assert!(profile_snapshot_config_changed(&enabled, &filtered));
    }

    #[cfg(feature = "unstable-msc4262")]
    #[test]
    fn profile_fields_are_sticky_until_explicitly_replaced() {
        use crate::core::profile::ProfileFieldName;

        let cached = ProfilesConfig {
            enabled: Some(true),
            fields: Some(vec![ProfileFieldName::DisplayName]),
            ..Default::default()
        };
        let mut omitted = ProfilesConfig::default();
        apply_sticky_profiles_config(&mut omitted, &cached);
        assert_eq!(omitted, cached);

        let mut replaced = ProfilesConfig {
            fields: Some(vec![ProfileFieldName::AvatarUrl]),
            ..Default::default()
        };
        apply_sticky_profiles_config(&mut replaced, &cached);
        assert_eq!(replaced.enabled, Some(true));
        assert_eq!(replaced.fields, Some(vec![ProfileFieldName::AvatarUrl]));
    }

    /// Default filter pipeline (no filters set) returns all rooms — this is
    /// what the typical `lists.all_rooms` config hits, and it's the count
    /// path exercised by the bug repro.
    #[tokio::test]
    async fn no_filters_returns_all_rooms() {
        let r1 = rid("!one:example.org");
        let r2 = rid("!two:example.org");
        let r3 = rid("!three:example.org");
        let joined = vec![r1.as_ref(), r2.as_ref()];
        let invited = vec![r3.as_ref()];
        let all: Vec<&RoomId> = joined
            .iter()
            .copied()
            .chain(invited.iter().copied())
            .collect();
        let dms = HashSet::new();

        let active = compute_active_rooms(&ReqList::default(), &invited, &joined, &all, &dms)
            .await
            .unwrap();

        assert_eq!(active.len(), 3);
    }

    /// `is_invite=true` selects only the invited subset — this is how an EX
    /// client renders the invite shelf, and `count` here drives whether the
    /// client knows there's an invite badge to show.
    #[tokio::test]
    async fn is_invite_true_returns_invited_only() {
        let joined1 = rid("!j1:example.org");
        let joined2 = rid("!j2:example.org");
        let invited1 = rid("!i1:example.org");
        let joined = vec![joined1.as_ref(), joined2.as_ref()];
        let invited = vec![invited1.as_ref()];
        let all: Vec<&RoomId> = joined
            .iter()
            .copied()
            .chain(invited.iter().copied())
            .collect();
        let dms = HashSet::new();

        let list = list_with(ReqListFilters {
            is_invite: Some(true),
            ..Default::default()
        });
        let active = compute_active_rooms(&list, &invited, &joined, &all, &dms)
            .await
            .unwrap();

        assert_eq!(active.len(), 1);
    }

    #[tokio::test]
    async fn is_invite_false_returns_joined_only() {
        let joined1 = rid("!j1:example.org");
        let joined2 = rid("!j2:example.org");
        let invited1 = rid("!i1:example.org");
        let joined = vec![joined1.as_ref(), joined2.as_ref()];
        let invited = vec![invited1.as_ref()];
        let all: Vec<&RoomId> = joined
            .iter()
            .copied()
            .chain(invited.iter().copied())
            .collect();
        let dms = HashSet::new();

        let list = list_with(ReqListFilters {
            is_invite: Some(false),
            ..Default::default()
        });
        let active = compute_active_rooms(&list, &invited, &joined, &all, &dms)
            .await
            .unwrap();

        assert_eq!(active.len(), 2);
    }

    /// `is_dm=true` retains only rooms that are tagged in `m.direct`.
    /// This filter doesn't touch the database, so we can exercise it in-process.
    #[tokio::test]
    async fn is_dm_true_keeps_dm_rooms_only() {
        let r_dm = rid("!dm:example.org");
        let r_other = rid("!other:example.org");
        let joined: Vec<&RoomId> = vec![r_dm.as_ref(), r_other.as_ref()];
        let invited: Vec<&RoomId> = Vec::new();
        let all: Vec<&RoomId> = joined.clone();
        let mut dms = HashSet::new();
        dms.insert(r_dm.clone());

        let list = list_with(ReqListFilters {
            is_dm: Some(true),
            ..Default::default()
        });
        let active = compute_active_rooms(&list, &invited, &joined, &all, &dms)
            .await
            .unwrap();

        assert_eq!(active.len(), 1);
        assert_eq!(active[0], &*r_dm);
    }

    #[tokio::test]
    async fn is_dm_false_excludes_dm_rooms() {
        let r_dm = rid("!dm:example.org");
        let r_other = rid("!other:example.org");
        let joined: Vec<&RoomId> = vec![r_dm.as_ref(), r_other.as_ref()];
        let invited: Vec<&RoomId> = Vec::new();
        let all: Vec<&RoomId> = joined.clone();
        let mut dms = HashSet::new();
        dms.insert(r_dm.clone());

        let list = list_with(ReqListFilters {
            is_dm: Some(false),
            ..Default::default()
        });
        let active = compute_active_rooms(&list, &invited, &joined, &all, &dms)
            .await
            .unwrap();

        assert_eq!(active.len(), 1);
        assert_eq!(active[0], &*r_other);
    }
}
