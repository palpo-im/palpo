use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use diesel_async::{AsyncConnection, SimpleAsyncConnection};
use futures_util::StreamExt;
use horme::RunQueryDsl;
use tokio::sync::Notify;

use crate::AppResult;
use crate::core::Seqnum;
use crate::core::identifiers::*;

const SYNC_WAKEUP_CHANNEL: &str = "palpo_sync_wakeup";
const HEALTHY_FALLBACK_INTERVAL: Duration = Duration::from_secs(20);
const UNHEALTHY_FALLBACK_INTERVAL: Duration = Duration::from_secs(3);
const DEFAULT_MAX_WATCH_DURATION: Duration = Duration::from_secs(30);
/// Coalesce bursts of PostgreSQL `NOTIFY` events into a single local wakeup so
/// concurrent writes across active rooms do not trigger a per-write thundering
/// herd of `load_watch_snapshot` queries.
const WAKEUP_COALESCE_WINDOW: Duration = Duration::from_millis(50);
/// Initial cooldown applied after a spurious wakeup (a `NOTIFY` from an unrelated
/// room or user) so idle `/sync` long-pollers do not hammer the query pool on
/// every unrelated server-wide write.
const SPURIOUS_WAKEUP_COOLDOWN_INITIAL: Duration = Duration::from_millis(200);
/// Upper bound for exponential backoff across consecutive spurious wakeups.
const SPURIOUS_WAKEUP_COOLDOWN_MAX: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WakeupState {
    general: u64,
    profile: u64,
}

impl WakeupState {
    fn has_relevant_change(self, previous: Self, profile_updates: bool) -> bool {
        self.general != previous.general || (profile_updates && self.profile != previous.profile)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WakeupScope {
    General,
    ProfileOnly,
}

impl WakeupScope {
    fn from_payload(payload: &str) -> Self {
        if payload == "user_profile_changes" {
            Self::ProfileOnly
        } else {
            Self::General
        }
    }

    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::ProfileOnly, Self::ProfileOnly) => Self::ProfileOnly,
            _ => Self::General,
        }
    }
}

fn next_spurious_cooldown(current: Option<Duration>) -> Duration {
    match current {
        None => SPURIOUS_WAKEUP_COOLDOWN_INITIAL,
        Some(prev) => prev.saturating_mul(2).min(SPURIOUS_WAKEUP_COOLDOWN_MAX),
    }
}

static LISTENER_STARTED: AtomicBool = AtomicBool::new(false);
static LISTENER_HEALTHY: AtomicBool = AtomicBool::new(false);
static WAKEUP_TX: LazyLock<tokio::sync::watch::Sender<WakeupState>> = LazyLock::new(|| {
    let (tx, _rx) = tokio::sync::watch::channel(WakeupState::default());
    tx
});

// One permit per long poll coalesces concurrent writes across its rooms. Holding
// the subscription removes every index entry on timeout, cancellation or return.
type Subscribers = HashMap<String, HashMap<usize, (Arc<Notify>, bool)>>;
// Acquire at most one shard for one key. The post-registration snapshot
// catches changes that raced registration on a different shard.
fn subscribers(key: &str) -> &'static Mutex<Subscribers> {
    static HASH: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    static SHARDS: LazyLock<[Mutex<Subscribers>; 64]> =
        LazyLock::new(|| std::array::from_fn(|_| Mutex::default()));
    &SHARDS[HASH.hash_one(key) as usize % SHARDS.len()]
}

struct Subscription<'a> {
    notify: Arc<Notify>,
    user: &'a UserId,
    rooms: &'a [String],
}

impl<'a> Subscription<'a> {
    fn new(user: &'a UserId, rooms: &'a [String], profiles: bool) -> Self {
        let subscription = Self {
            notify: Arc::new(Notify::new()),
            user,
            rooms,
        };
        for key in subscription.keys() {
            let mut index = subscribers(key).lock().unwrap();
            index.entry(key.to_owned()).or_default().insert(
                Arc::as_ptr(&subscription.notify) as usize,
                (subscription.notify.clone(), profiles),
            );
        }
        subscription
    }

    fn keys(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.user.as_str()).chain(self.rooms.iter().map(String::as_str))
    }
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        for key in self.keys() {
            let mut index = subscribers(key).lock().unwrap();
            if let Some(waiters) = index.get_mut(key) {
                waiters.remove(&(Arc::as_ptr(&self.notify) as usize));
                if waiters.is_empty() {
                    index.remove(key);
                }
            }
        }
    }
}

pub(crate) fn notify_scope(id: &str) {
    let profile_id = id.strip_prefix("profile:");
    let key = profile_id.unwrap_or(id);
    let waiting = {
        let index = subscribers(key).lock().unwrap();
        let Some(waiters) = index.get(key) else {
            return;
        };
        waiters
            .values()
            .filter(|(_, profiles)| profile_id.is_none() || *profiles)
            .map(|(notify, _)| Arc::clone(notify))
            .collect::<Vec<_>>()
    };
    // Wakers may synchronously cancel the subscription and lock its shard.
    for notify in waiting {
        notify.notify_one();
    }
}

fn notify_scoped_wakeup(scope: WakeupScope) {
    WAKEUP_TX.send_modify(|state| match scope {
        WakeupScope::General => state.general = state.general.wrapping_add(1),
        WakeupScope::ProfileOnly => state.profile = state.profile.wrapping_add(1),
    });
}

/// Trigger an immediate local wakeup for all active `/sync` long-poll waiters.
pub(crate) fn notify_local_wakeup() {
    notify_scoped_wakeup(WakeupScope::General);
}

pub(crate) fn is_listener_healthy() -> bool {
    LISTENER_HEALTHY.load(Ordering::Acquire)
}

/// Process-local auth caches are usable only while remote invalidations arrive.
pub(crate) fn auth_cache_ready() -> bool {
    ensure_listener_started();
    is_listener_healthy()
}

fn subscribe_wakeup() -> tokio::sync::watch::Receiver<WakeupState> {
    let mut rx = WAKEUP_TX.subscribe();
    rx.borrow_and_update();
    rx
}

fn listener_database_url() -> Option<String> {
    if let Some(conf) = crate::config::CONFIG.get() {
        let db_conf = &conf.db;
        if !db_conf.url.is_empty()
            && let Ok(url) = crate::data::connection_url(db_conf, &db_conf.url)
        {
            return Some(url);
        }
    }
    if let Ok(url) = std::env::var("PALPO_TEST_DATABASE_URL")
        && !url.is_empty()
    {
        let db_conf = crate::data::DbConfig {
            url: url.clone(),
            pool_size: 2,
            connection_timeout: 5_000,
            statement_timeout: 5_000,
            ..Default::default()
        };
        if let Ok(parsed) = crate::data::connection_url(&db_conf, &url) {
            return Some(parsed);
        }
    }
    None
}

pub(crate) fn ensure_listener_started() {
    if crate::SHUTDOWN.load(Ordering::Acquire) || crate::data::DIESEL_POOL.get().is_none() {
        return;
    }
    if LISTENER_STARTED.load(Ordering::Acquire) {
        return;
    }
    let Some(db_url) = listener_database_url() else {
        return;
    };
    if LISTENER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        tokio::spawn(run_wakeup_listener(db_url));
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ListenerExit {
    Shutdown,
    Reconnect,
}

async fn drive_wakeup_stream<S, T, E, P, F>(
    mut stream: S,
    coalesce_window: Duration,
    mut scope_of: P,
    mut on_wakeup: F,
) -> ListenerExit
where
    S: futures_util::Stream<Item = Result<T, E>> + Unpin,
    E: std::fmt::Display,
    P: FnMut(&T) -> WakeupScope,
    F: FnMut(WakeupScope),
{
    let mut pending: Option<(tokio::time::Instant, WakeupScope)> = None;

    loop {
        if crate::SHUTDOWN.load(Ordering::Acquire) {
            return ListenerExit::Shutdown;
        }

        if let Some((deadline, pending_scope)) = pending {
            tokio::select! {
                _ = crate::ROTATE.watch() => {
                    if crate::SHUTDOWN.load(Ordering::Acquire) {
                        return ListenerExit::Shutdown;
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    pending = None;
                    on_wakeup(pending_scope);
                }
                item = stream.next() => {
                    match item {
                        Some(Ok(notification)) => {
                            // Additional notifications within the bounded coalesce window are
                            // absorbed into the pending wakeup so latency stays <= coalesce_window.
                            let merged = pending_scope.merge(scope_of(&notification));
                            pending = Some((deadline, merged));
                        }
                        Some(Err(error)) => {
                            on_wakeup(pending_scope);
                            tracing::warn!(
                                %error,
                                "PostgreSQL sync wakeup listener stream error; reconnecting"
                            );
                            return ListenerExit::Reconnect;
                        }
                        None => {
                            on_wakeup(pending_scope);
                            tracing::warn!(
                                "PostgreSQL sync wakeup listener connection closed; reconnecting"
                            );
                            return ListenerExit::Reconnect;
                        }
                    }
                }
            }
        } else {
            tokio::select! {
                _ = crate::ROTATE.watch() => {
                    if crate::SHUTDOWN.load(Ordering::Acquire) {
                        return ListenerExit::Shutdown;
                    }
                }
                item = stream.next() => {
                    match item {
                        Some(Ok(notification)) => {
                            let scope = scope_of(&notification);
                            if coalesce_window.is_zero() {
                                on_wakeup(scope);
                            } else {
                                pending =
                                    Some((tokio::time::Instant::now() + coalesce_window, scope));
                            }
                        }
                        Some(Err(error)) => {
                            tracing::warn!(
                                %error,
                                "PostgreSQL sync wakeup listener stream error; reconnecting"
                            );
                            return ListenerExit::Reconnect;
                        }
                        None => {
                            tracing::warn!(
                                "PostgreSQL sync wakeup listener connection closed; reconnecting"
                            );
                            return ListenerExit::Reconnect;
                        }
                    }
                }
            }
        }
    }
}

async fn run_wakeup_listener(db_url: String) {
    let listen_sql = format!("LISTEN {SYNC_WAKEUP_CHANNEL}; LISTEN palpo_auth_change");
    let mut backoff = Duration::from_millis(200);

    while !crate::SHUTDOWN.load(Ordering::Acquire) {
        match diesel_async::AsyncPgConnection::establish(&db_url).await {
            Ok(mut conn) => {
                if let Err(error) = conn.batch_execute(&listen_sql).await {
                    LISTENER_HEALTHY.store(false, Ordering::Release);
                    tracing::warn!(%error, "failed to LISTEN on PostgreSQL sync wakeup channel");
                } else {
                    backoff = Duration::from_millis(200);
                    crate::data::appservice::invalidate_registrations();
                    crate::data::user::advance_auth_generation();
                    LISTENER_HEALTHY.store(true, Ordering::Release);
                    // Catch up any commits that landed before LISTEN became active.
                    notify_local_wakeup();

                    let notifications = conn.notifications_stream().filter_map(|item| {
                        let item = match item {
                            Ok(n) if n.channel == "palpo_auth_change" => {
                                if n.payload == "appservice_registrations" {
                                    crate::data::appservice::invalidate_registrations();
                                } else {
                                    crate::data::user::advance_auth_generation();
                                }
                                None
                            }
                            Ok(n)
                                if n.payload.starts_with(['!', '@'])
                                    || n.payload.starts_with("profile:") =>
                            {
                                notify_scope(&n.payload);
                                None
                            }
                            item => Some(item),
                        };
                        std::future::ready(item)
                    });
                    let stream = std::pin::pin!(notifications);
                    let exit = drive_wakeup_stream(
                        stream,
                        WAKEUP_COALESCE_WINDOW,
                        |notification| WakeupScope::from_payload(&notification.payload),
                        notify_scoped_wakeup,
                    )
                    .await;
                    LISTENER_HEALTHY.store(false, Ordering::Release);
                    if exit == ListenerExit::Shutdown {
                        return;
                    }
                }
            }
            Err(error) => {
                LISTENER_HEALTHY.store(false, Ordering::Release);
                tracing::warn!(
                    %error,
                    "failed to connect PostgreSQL sync wakeup listener; retrying"
                );
            }
        }

        if crate::SHUTDOWN.load(Ordering::Acquire) {
            LISTENER_HEALTHY.store(false, Ordering::Release);
            return;
        }
        tokio::select! {
            _ = crate::ROTATE.watch() => {
                if crate::SHUTDOWN.load(Ordering::Acquire) {
                    LISTENER_HEALTHY.store(false, Ordering::Release);
                    return;
                }
            }
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
    LISTENER_HEALTHY.store(false, Ordering::Release);
}

#[derive(Debug, diesel::QueryableByName)]
pub(crate) struct WatchSnapshot {
    #[diesel(sql_type = diesel::sql_types::Array<diesel::sql_types::Text>)]
    watched_rooms: Vec<String>,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    typing_sn: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    receipt_sn: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    presence_sn: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    inbox_id: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    key_change_sn: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    otk_count: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    otk_max_id: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    fallback_unused_count: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    fallback_max_id: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    peek_count: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    peek_max_id: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    membership_id: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    invite_admitted_sn: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    event_sn: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    sticky_sn: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    account_data_sn: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    notification_cursor_sn: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    profile_sn: i64,
}

impl WatchSnapshot {
    fn has_updates_since(&self, previous: &Self) -> bool {
        self.watched_rooms != previous.watched_rooms
            || self.typing_sn > previous.typing_sn
            || self.receipt_sn > previous.receipt_sn
            || self.presence_sn > previous.presence_sn
            || self.inbox_id > previous.inbox_id
            || self.key_change_sn > previous.key_change_sn
            || self.otk_count != previous.otk_count
            || self.otk_max_id != previous.otk_max_id
            || self.fallback_unused_count != previous.fallback_unused_count
            || self.fallback_max_id != previous.fallback_max_id
            || self.peek_count != previous.peek_count
            || self.peek_max_id != previous.peek_max_id
            || self.membership_id > previous.membership_id
            || self.invite_admitted_sn > previous.invite_admitted_sn
            || self.event_sn > previous.event_sn
            || self.sticky_sn > previous.sticky_sn
            || self.account_data_sn > previous.account_data_sn
            || self.notification_cursor_sn > previous.notification_cursor_sn
            || self.profile_sn > previous.profile_sn
    }
}

pub(crate) async fn load_watch_snapshot(
    user_id: &UserId,
    device_id: &DeviceId,
    profiles: bool,
) -> AppResult<WatchSnapshot> {
    // One statement gives all streams a consistent snapshot instead of issuing
    // sequential round trips for each idle device on every poll. Read just the
    // newest publication per watched room via event_points_room_live_publication.
    // Aggregating the whole join visits every historical publication on each wake.
    diesel::sql_query(
        "WITH joined_rooms AS (
            SELECT room_id FROM (
                SELECT DISTINCT ON (room_id) room_id, membership FROM room_users
                WHERE user_id = $1 ORDER BY room_id, id DESC
            ) AS memberships WHERE membership = 'join'
        ), peeked_rooms AS (
            SELECT room_id FROM user_peeks WHERE user_id = $1 AND device_id = $2
        ), watched_rooms AS (
            SELECT room_id FROM joined_rooms
            UNION
            SELECT room_id FROM peeked_rooms
        ), shared_users AS (
            SELECT user_id FROM (
                SELECT DISTINCT ON (user_id, room_id) user_id, membership
                FROM room_users WHERE room_id IN (SELECT room_id FROM joined_rooms)
                ORDER BY user_id, room_id, id DESC
            ) AS members WHERE membership = 'join'
        )
        SELECT
          ARRAY(SELECT room_id FROM watched_rooms ORDER BY room_id) AS watched_rooms,
          COALESCE((SELECT MAX(sn) FROM event_receipts WHERE room_id IN (SELECT room_id FROM joined_rooms) AND (ty <> 'm.read.private' OR user_id = $1)), 0) AS receipt_sn,
          COALESCE((SELECT MAX(occur_sn) FROM user_presences WHERE user_id = $1 OR user_id IN (SELECT user_id FROM shared_users)), 0) AS presence_sn,
          COALESCE((SELECT MAX(occur_sn) FROM room_typings WHERE room_id IN (SELECT room_id FROM joined_rooms)), 0) AS typing_sn,
          COALESCE((SELECT MAX(id) FROM device_inboxes WHERE user_id = $1 AND device_id = $2), 0) AS inbox_id,
          COALESCE((SELECT MAX(occur_sn) FROM e2e_key_change_history WHERE user_id = $1 OR user_id IN (SELECT user_id FROM shared_users)), 0) AS key_change_sn,
          (SELECT COUNT(*) FROM e2e_one_time_keys WHERE user_id = $1 AND device_id = $2) AS otk_count,
          COALESCE((SELECT MAX(id) FROM e2e_one_time_keys WHERE user_id = $1 AND device_id = $2), 0) AS otk_max_id,
          (SELECT COUNT(*) FROM e2e_fallback_keys WHERE user_id = $1 AND device_id = $2 AND used_at IS NULL) AS fallback_unused_count,
          COALESCE((SELECT MAX(id) FROM e2e_fallback_keys WHERE user_id = $1 AND device_id = $2), 0) AS fallback_max_id,
          (SELECT COUNT(*) FROM user_peeks WHERE user_id = $1 AND device_id = $2) AS peek_count,
          COALESCE((SELECT MAX(id) FROM user_peeks WHERE user_id = $1 AND device_id = $2), 0) AS peek_max_id,
          COALESCE((SELECT MAX(id) FROM room_users WHERE user_id = $1 OR room_id IN (SELECT room_id FROM watched_rooms)), 0) AS membership_id,
          COALESCE((SELECT MAX(a.admitted_sn) FROM room_invite_admissions a INNER JOIN room_users ru ON ru.id = a.room_user_id WHERE ru.user_id = $1), 0) AS invite_admitted_sn,
          COALESCE((
            SELECT MAX(tip.live_published_sn)
            FROM watched_rooms r
            CROSS JOIN LATERAL (
                SELECT live_published_sn FROM event_points
                WHERE room_id = r.room_id AND live_published_sn IS NOT NULL
                ORDER BY live_published_sn DESC LIMIT 1
            ) AS tip
          ), 0) AS event_sn,
          COALESCE((SELECT MAX(deliver_sn) FROM event_stickies WHERE deliver_sn IS NOT NULL AND room_id IN (SELECT room_id FROM watched_rooms)), 0) AS sticky_sn,
          COALESCE((SELECT MAX(occur_sn) FROM user_datas WHERE user_id = $1), 0) AS account_data_sn,
          COALESCE((SELECT MAX(sn) FROM event_receipts_notification_cursors WHERE user_id = $1), 0) AS notification_cursor_sn,
          CASE WHEN $3 THEN COALESCE((
            SELECT MAX(occur_sn) FROM user_profile_changes WHERE user_id = $1 OR user_id IN (SELECT user_id FROM shared_users)
          ), 0) ELSE 0 END AS profile_sn",
    )
    .bind::<diesel::sql_types::Text, _>(user_id.as_str())
    .bind::<diesel::sql_types::Text, _>(device_id.as_str())
    .bind::<diesel::sql_types::Bool, _>(profiles)
    .get_result(&mut crate::data::db()).await.map_err(Into::into)
}

#[cfg(test)]
pub(crate) async fn live_position_for_test(
    user_id: &UserId,
    device_id: &DeviceId,
) -> AppResult<i64> {
    Ok(load_watch_snapshot(user_id, device_id, false)
        .await?
        .event_sn)
}

fn profile_change_is_ready(
    profile_updates: bool,
    profile_after_sn: Option<Seqnum>,
    latest_change_sn: Seqnum,
) -> bool {
    profile_updates && profile_after_sn.is_some_and(|after_sn| latest_change_sn >= after_sn)
}

/// The baseline must be captured before reading the response, so a write during
/// response construction cannot disappear into a newly registered watch.
pub(crate) async fn watch_from(
    user_id: &UserId,
    device_id: &DeviceId,
    profile_updates: bool,
    profile_after_sn: Option<Seqnum>,
    baseline: WatchSnapshot,
) -> AppResult<bool> {
    watch_from_ref(
        user_id,
        device_id,
        profile_updates,
        profile_after_sn,
        &baseline,
    )
    .await
}

async fn watch_from_ref(
    user_id: &UserId,
    device_id: &DeviceId,
    profile_updates: bool,
    profile_after_sn: Option<Seqnum>,
    baseline: &WatchSnapshot,
) -> AppResult<bool> {
    if profile_change_is_ready(profile_updates, profile_after_sn, baseline.profile_sn) {
        return Ok(true);
    }
    if crate::SHUTDOWN.load(Ordering::Acquire) {
        return Ok(false);
    }

    ensure_listener_started();
    let mut wakeup_rx = subscribe_wakeup();
    let scoped = Subscription::new(user_id, &baseline.watched_rooms, profile_updates);
    let deadline = tokio::time::Instant::now() + DEFAULT_MAX_WATCH_DURATION;
    let mut woken_by_notify = false;
    let mut scoped_recheck_at = None;
    let mut last_scoped_check = None;
    let mut spurious_cooldown: Option<Duration> = None;

    loop {
        if crate::SHUTDOWN.load(Ordering::Acquire) {
            return Ok(false);
        }
        // Leave the first scoped signal immediate. If its snapshot was unchanged,
        // coalesce subsequent signals for at most one short window. Never reset
        // the timer on another write, so a hot room cannot starve this waiter.
        if let Some(when) = scoped_recheck_at.take() {
            if when > tokio::time::Instant::now() {
                tokio::select! {
                    _ = crate::ROTATE.watch() => return Ok(false),
                    _ = tokio::time::sleep_until(when) => {}
                }
            }
            last_scoped_check = Some(tokio::time::Instant::now());
        }
        // Mark the current wakeup generation as seen BEFORE querying the snapshot so a
        // NOTIFY arriving concurrently with load_watch_snapshot resolves wakeup_rx.changed()
        // immediately instead of waiting for the fallback sleep.
        let seen_state = *wakeup_rx.borrow_and_update();

        if load_watch_snapshot(user_id, device_id, profile_updates)
            .await?
            .has_updates_since(baseline)
        {
            return Ok(true);
        }

        let mut now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(false);
        }

        let next_scoped_check =
            last_scoped_check.map_or(now, |last| (last + WAKEUP_COALESCE_WINDOW).min(deadline));
        if woken_by_notify {
            woken_by_notify = false;
            let delay = next_spurious_cooldown(spurious_cooldown);
            spurious_cooldown = Some(delay);
            let cooldown = delay.min(deadline - now);
            tokio::select! {
                _ = crate::ROTATE.watch() => return Ok(false),
                _ = scoped.notify.notified() => {
                    scoped_recheck_at = Some(next_scoped_check);
                    continue;
                },
                _ = tokio::time::sleep(cooldown) => {
                    if crate::SHUTDOWN.load(Ordering::Acquire) {
                        return Ok(false);
                    }
                }
            }
            now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(false);
            }
        }

        let fallback_interval = if is_listener_healthy() {
            HEALTHY_FALLBACK_INTERVAL
        } else {
            UNHEALTHY_FALLBACK_INTERVAL
        };
        let sleep_deadline = (now + fallback_interval).min(deadline);

        loop {
            let current_now = tokio::time::Instant::now();
            if current_now >= sleep_deadline {
                spurious_cooldown = None;
                break;
            }
            tokio::select! {
                _ = crate::ROTATE.watch() => return Ok(false),
                _ = scoped.notify.notified() => {
                    scoped_recheck_at = Some(next_scoped_check);
                    break;
                },
                changed = wakeup_rx.changed() => {
                    if crate::SHUTDOWN.load(Ordering::Acquire) || changed.is_err() {
                        return Ok(false);
                    }
                    let latest = *wakeup_rx.borrow_and_update();
                    if latest.has_relevant_change(seen_state, profile_updates) {
                        woken_by_notify = true;
                        break;
                    }
                }
                _ = tokio::time::sleep_until(sleep_deadline) => {
                    if crate::SHUTDOWN.load(Ordering::Acquire) {
                        return Ok(false);
                    }
                    spurious_cooldown = None;
                    break;
                }
            }
        }
    }
}

/// Wait up to `duration` for any sync stream update since `baseline`.
/// Performs a final lightweight snapshot probe if `duration` expires mid-sleep
/// (unless shutting down), so updates arriving in the last poll interval are
/// never missed while genuinely idle timeouts skip re-running the sync pipeline.
pub(crate) async fn wait_for_updates(
    duration: Duration,
    user_id: &UserId,
    device_id: &DeviceId,
    profile_updates: bool,
    profile_after_sn: Option<Seqnum>,
    baseline: &WatchSnapshot,
) -> AppResult<bool> {
    if duration.is_zero() {
        return Ok(false);
    }
    match tokio::time::timeout(
        duration,
        watch_from_ref(
            user_id,
            device_id,
            profile_updates,
            profile_after_sn,
            baseline,
        ),
    )
    .await
    {
        Ok(res) => res,
        Err(_) if crate::SHUTDOWN.load(std::sync::atomic::Ordering::Acquire) => Ok(false),
        Err(_) => load_watch_snapshot(user_id, device_id, profile_updates)
            .await
            .map(|snap| snap.has_updates_since(baseline)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::{
        ListenerExit, SPURIOUS_WAKEUP_COOLDOWN_INITIAL, SPURIOUS_WAKEUP_COOLDOWN_MAX, WakeupScope,
        WakeupState, drive_wakeup_stream, next_spurious_cooldown, profile_change_is_ready,
    };

    #[test]
    fn profile_changes_at_or_after_the_response_token_are_already_ready() {
        assert!(profile_change_is_ready(true, Some(10), 10));
        assert!(profile_change_is_ready(true, Some(10), 11));
        assert!(!profile_change_is_ready(true, Some(10), 9));
        assert!(!profile_change_is_ready(false, Some(10), 11));
        assert!(!profile_change_is_ready(true, None, 11));
    }

    #[test]
    fn unrelated_room_writes_leave_waiter_asleep_and_relevant_writes_signal_immediately() {
        use futures_util::FutureExt;
        let user = crate::core::UserId::parse("@scoped:test").unwrap();
        let rooms = ["!joined:test".to_owned(), "!peeked:test".to_owned()];
        let waiter = super::Subscription::new(&user, &rooms, false);
        let profiles = super::Subscription::new(&user, &rooms, true);
        super::notify_scope("profile:!joined:test");
        assert!(profiles.notify.notified().now_or_never().is_some());
        assert!(waiter.notify.notified().now_or_never().is_none());
        for _ in 0..10 {
            super::notify_scope("!unrelated:test");
            assert!(waiter.notify.notified().now_or_never().is_none());
        }
        for id in [rooms[0].as_str(), rooms[1].as_str(), user.as_str()] {
            super::notify_scope(id);
            assert!(waiter.notify.notified().now_or_never().is_some());
        }
    }

    #[test]
    fn scoped_notification_releases_index_before_wake_and_drop() {
        use std::task::{Context, Poll, Wake, Waker};
        struct CheckLock;
        const ROOM: &str = "!fanout-regression:test";
        impl Wake for CheckLock {
            fn wake(self: Arc<Self>) {
                // A wake may call arbitrary code on the notifying thread.
                let start = std::time::Instant::now();
                while super::subscribers(ROOM).try_lock().is_err() {
                    assert!(start.elapsed() < Duration::from_secs(1));
                    std::thread::yield_now();
                }
            }
        }
        let user = crate::core::UserId::parse("@fanout-regression:test").unwrap();
        let rooms = [ROOM.to_owned()];
        {
            let waiter = super::Subscription::new(&user, &rooms, false);
            let waker = Waker::from(Arc::new(CheckLock));
            let mut context = Context::from_waker(&waker);
            let mut signal = std::pin::pin!(waiter.notify.notified());
            assert_eq!(signal.as_mut().poll(&mut context), Poll::Pending);
            super::notify_scope(ROOM);
            assert_eq!(signal.as_mut().poll(&mut context), Poll::Ready(()));
        }
        for key in [ROOM, user.as_str()] {
            assert!(!super::subscribers(key).lock().unwrap().contains_key(key));
        }
    }

    #[test]
    fn spurious_cooldown_backs_off_exponentially_to_cap() {
        let mut current = None;
        let expected = [
            SPURIOUS_WAKEUP_COOLDOWN_INITIAL,
            Duration::from_millis(400),
            Duration::from_millis(800),
            Duration::from_millis(1600),
            SPURIOUS_WAKEUP_COOLDOWN_MAX,
            SPURIOUS_WAKEUP_COOLDOWN_MAX,
        ];
        for want in expected {
            let next = next_spurious_cooldown(current);
            assert_eq!(next, want);
            current = Some(next);
        }
    }

    #[test]
    fn profile_only_wakeup_is_ignored_when_profiles_not_watched() {
        let base = WakeupState {
            general: 3,
            profile: 7,
        };
        let profile_only = WakeupState {
            general: 3,
            profile: 8,
        };
        let general = WakeupState {
            general: 4,
            profile: 7,
        };
        assert!(!profile_only.has_relevant_change(base, false));
        assert!(profile_only.has_relevant_change(base, true));
        assert!(general.has_relevant_change(base, false));
        assert!(general.has_relevant_change(base, true));
    }

    #[tokio::test]
    async fn wakeup_stream_coalesces_burst_and_merges_scopes() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Result<&'static str, &str>>();
        let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
        let wakeups = Arc::new(Mutex::new(Vec::new()));
        let wakeups_for_task = Arc::clone(&wakeups);

        let handle = tokio::spawn(async move {
            drive_wakeup_stream(
                stream,
                Duration::from_millis(40),
                |payload| WakeupScope::from_payload(payload),
                move |scope| {
                    wakeups_for_task.lock().unwrap().push(scope);
                },
            )
            .await
        });

        // Burst of profile-only notifications coalesces into one ProfileOnly wakeup.
        for _ in 0..10 {
            tx.send(Ok("user_profile_changes")).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert_eq!(*wakeups.lock().unwrap(), vec![WakeupScope::ProfileOnly]);

        // Mixed burst upgrades ProfileOnly to General within the same window.
        tx.send(Ok("user_profile_changes")).unwrap();
        tx.send(Ok("room_typings")).unwrap();
        tx.send(Ok("event_points")).unwrap();
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert_eq!(
            *wakeups.lock().unwrap(),
            vec![WakeupScope::ProfileOnly, WakeupScope::General]
        );

        // Closing the stream while idle exits cleanly for reconnect without extra wakeup.
        drop(tx);
        assert_eq!(handle.await.unwrap(), ListenerExit::Reconnect);
        assert_eq!(wakeups.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn wakeup_stream_flushes_pending_notification_on_disconnect() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Result<&'static str, &str>>();
        let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
        let wakeups = Arc::new(Mutex::new(Vec::new()));
        let wakeups_for_task = Arc::clone(&wakeups);

        let handle = tokio::spawn(async move {
            drive_wakeup_stream(
                stream,
                Duration::from_secs(5),
                |payload| WakeupScope::from_payload(payload),
                move |scope| {
                    wakeups_for_task.lock().unwrap().push(scope);
                },
            )
            .await
        });

        tx.send(Ok("event_points")).unwrap();
        drop(tx);
        assert_eq!(handle.await.unwrap(), ListenerExit::Reconnect);
        assert_eq!(
            *wakeups.lock().unwrap(),
            vec![WakeupScope::General],
            "pending coalesced notification must flush before reconnect"
        );
    }
}

#[cfg(test)]
mod database_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_watch_snapshot_covers_streams_without_unrelated_wakeups() {
        crate::test_database::init();
        let user: OwnedUserId = "@watch:example.org".try_into().unwrap();
        let device: &DeviceId = "WATCH".into();
        diesel::sql_query("INSERT INTO room_users (event_id,event_sn,room_id,user_id,user_server_id,sender_id,membership,created_at) VALUES ('$watch-member',1,'!watch:example.org','@watch:example.org','example.org','@watch:example.org','join',0),('$watch-peer',2,'!watch:example.org','@peer:example.org','example.org','@peer:example.org','join',0)")
            .execute(&mut crate::data::db()).await.unwrap();
        let mut previous = load_watch_snapshot(&user, device, true).await.unwrap();
        assert!(!previous.has_updates_since(&previous));
        // A different device's inbox and an unrelated profile are irrelevant.
        diesel::sql_query("INSERT INTO device_inboxes(user_id,device_id,json_data,created_at) VALUES ('@watch:example.org','OTHER','{}',0)")
            .execute(&mut crate::data::db()).await.unwrap();
        diesel::sql_query("INSERT INTO user_profile_changes(occur_sn,user_id,field,value,removed) VALUES (900,'@stranger:example.org','displayname','\"unrelated\"',false)")
            .execute(&mut crate::data::db()).await.unwrap();
        assert!(
            !load_watch_snapshot(&user, device, true)
                .await
                .unwrap()
                .has_updates_since(&previous)
        );
        for sql in [
            "INSERT INTO device_inboxes(user_id,device_id,json_data,created_at) VALUES ('@watch:example.org','WATCH','{}',0)",
            "INSERT INTO room_typings(room_id,user_id,timeout_at,occur_sn) VALUES ('!watch:example.org','@peer:example.org',999999,20)",
            "INSERT INTO e2e_key_changes(user_id,occur_sn,changed_at) VALUES ('@watch:example.org',30,0)",
            "INSERT INTO event_points(event_id,event_sn,room_id,frame_id,live_published_sn,live_published_frame_id) VALUES ('$watch-event',40,'!watch:example.org',1,40,1)",
            "INSERT INTO user_datas(user_id,data_type,json_data,is_deleted,occur_sn,created_at) VALUES ('@watch:example.org','m.push_rules','{}',false,50,0)",
            "INSERT INTO user_profile_changes(occur_sn,user_id,field,value,removed) VALUES (60,'@watch:example.org','displayname','\"self\"',false)",
            "INSERT INTO user_profile_changes(occur_sn,user_id,field,value,removed) VALUES (70,'@peer:example.org','displayname','\"shared\"',false)",
            "INSERT INTO room_users(event_id,event_sn,room_id,user_id,user_server_id,sender_id,membership,created_at) VALUES ('$watch-new',80,'!new:example.org','@watch:example.org','example.org','@watch:example.org','join',0)",
        ] {
            diesel::sql_query(sql)
                .execute(&mut crate::data::db())
                .await
                .unwrap();
            let current = load_watch_snapshot(&user, device, true).await.unwrap();
            assert!(
                current.has_updates_since(&previous),
                "did not observe {sql}"
            );
            previous = current;
        }
        assert_eq!(previous.profile_sn, 70);
        assert_eq!(previous.event_sn, 40);
        // The global tip can belong to either room. A newer event identity
        // does not imply a newer publication.
        diesel::sql_query("INSERT INTO event_points(event_id,event_sn,room_id,frame_id,live_published_sn,live_published_frame_id) VALUES ('$watch-old',99,'!watch:example.org',1,12,1),('$watch-newer',41,'!new:example.org',1,90,1)")
            .execute(&mut crate::data::db()).await.unwrap();
        previous = load_watch_snapshot(&user, device, true).await.unwrap();
        assert_eq!(previous.event_sn, 90);
        assert_eq!(
            load_watch_snapshot(&user, device, false)
                .await
                .unwrap()
                .profile_sn,
            0
        );
        // Events in other rooms and events not yet promoted to the timeline do not wake.
        diesel::sql_query("INSERT INTO event_points(event_id,event_sn,room_id,frame_id,live_published_sn,live_published_frame_id) VALUES ('$watch-outside',1000,'!outside:example.org',1,1000,1),('$watch-outlier',1001,'!watch:example.org',NULL,NULL,NULL),('$watch-cached',1002,'!watch:example.org',1,NULL,NULL)")
            .execute(&mut crate::data::db()).await.unwrap();
        assert!(
            !load_watch_snapshot(&user, device, true)
                .await
                .unwrap()
                .has_updates_since(&previous)
        );
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
    async fn review_watch_receipts_presence_and_pre_response_baseline() {
        crate::test_database::init();
        let user: &UserId = "@watch:example.org".try_into().unwrap();
        let device: &DeviceId = "D".into();
        diesel::sql_query("INSERT INTO room_users(event_id,event_sn,room_id,user_id,user_server_id,sender_id,membership,created_at) VALUES ('$watch',1,'!watch:example.org','@watch:example.org','example.org','@watch:example.org','join',0),('$peer',2,'!watch:example.org','@peer:example.org','example.org','@peer:example.org','join',0)")
            .execute(&mut crate::data::db()).await.unwrap();
        let before = load_watch_snapshot(user, device, false).await.unwrap();
        // A receipt committed after the response starts and before watch registration.
        diesel::sql_query("INSERT INTO event_receipts(sn,ty,room_id,user_id,event_id,event_sn,json_data,receipt_at) VALUES (3,'m.read','!watch:example.org','@peer:example.org','$read',2,'{}',0)")
            .execute(&mut crate::data::db()).await.unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_secs(1),
                watch_from(user, device, false, None, before),
            )
            .await
            .unwrap()
            .unwrap()
        );
        let before = load_watch_snapshot(user, device, false).await.unwrap();
        diesel::sql_query("INSERT INTO user_presences(user_id,occur_sn,updated_at) VALUES ('@peer:example.org',4,4)")
            .execute(&mut crate::data::db()).await.unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_secs(1),
                watch_from(user, device, false, None, before),
            )
            .await
            .unwrap()
            .unwrap()
        );
        let before = load_watch_snapshot(user, device, false).await.unwrap();
        diesel::sql_query("INSERT INTO user_presences(user_id,occur_sn,updated_at) VALUES ('@stranger:example.org',999,999)")
            .execute(&mut crate::data::db()).await.unwrap();
        assert!(
            !load_watch_snapshot(user, device, false)
                .await
                .unwrap()
                .has_updates_since(&before)
        );
    }
}

#[cfg(test)]
mod shutdown_and_index_review_tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use salvo::prelude::*;
    use salvo::test::{RequestBuilder, ResponseExt, TestClient};
    use serde_json::{Value, json};

    use super::*;
    use crate::core::UnixMillis;

    async fn authed_json(builder: RequestBuilder, service: &Service) -> Value {
        let router = service.router();
        let mut response = tokio::spawn(async move { builder.send(router).await })
            .await
            .unwrap();
        let body = response.take_json::<Value>().await.unwrap();
        assert_eq!(response.status_code, Some(StatusCode::OK), "{body}");
        body
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
    async fn review_sql_spy_tracks_replacement_connections() {
        crate::test_database::init();
        let spy = crate::test_database::sql_spy::SqlSpy::install().await;
        let mut held = Vec::new();
        for _ in 0..crate::data::status().max_size {
            held.push(crate::data::checkout().await.unwrap());
        }
        // Leave exactly one slot available and force a new physical connection.
        drop(crate::data::PgPooledConnection::take(held.pop().unwrap()));
        let mut replacement = crate::data::checkout().await.unwrap();
        diesel_async::RunQueryDsl::execute(
            diesel::sql_query("SELECT 42 AS replacement_probe"),
            &mut *replacement,
        )
        .await
        .unwrap();
        drop(replacement);
        drop(held);
        assert_eq!(
            spy.snapshot()
                .iter()
                .filter(|q| q.contains("replacement_probe"))
                .count(),
            1
        );
        spy.assert_coverage().await;
        spy.uninstall().await;
    }

    #[test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL; run alone"]
    fn review_sync_timeout_rotate_sn_indexes_and_incremental_state_diff() {
        std::thread::Builder::new()
            .name("pr4-review-test".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .thread_stack_size(16 * 1024 * 1024)
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(run());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    async fn run() {
        crate::test_database::init();
        crate::config::CONFIG
            .set(
                serde_json::from_value(json!({
                    "server_name": "pr4.example",
                    "db": { "url": "unused-test-config" },
                    "auto_join_rooms": []
                }))
                .unwrap(),
            )
            .unwrap();

        // 1. Verify leading sn / event_sn btree indexes exist in pg_indexes.
        #[derive(diesel::QueryableByName)]
        struct IndexRow {
            #[diesel(sql_type = diesel::sql_types::Text)]
            indexname: String,
        }
        let rows: Vec<IndexRow> = diesel::sql_query(
            "SELECT indexname FROM pg_indexes
             WHERE schemaname = 'public'
               AND indexname IN (
                 'event_points_event_sn_idx',
                 'events_sn_idx',
                 'event_datas_event_sn_idx'
               )",
        )
        .load(&mut crate::data::db())
        .await
        .unwrap();
        let found: BTreeSet<String> = rows.into_iter().map(|r| r.indexname).collect();
        for expected in [
            "event_points_event_sn_idx",
            "events_sn_idx",
            "event_datas_event_sn_idx",
        ] {
            assert!(
                found.contains(expected),
                "missing expected index {expected} in pg_indexes: {found:?}"
            );
        }

        // 2. Verify ensure_event_sn handles concurrent races and existing rows without NotFound.
        let race_room: OwnedRoomId = "!race:pr4.example".try_into().unwrap();
        let race_event: OwnedEventId = "$race-event:pr4.example".try_into().unwrap();
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let barrier = std::sync::Arc::clone(&barrier);
            let room = race_room.clone();
            let event = race_event.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                crate::event::ensure_event_sn(&room, &event).await.unwrap()
            }));
        }
        let mut sns = BTreeSet::new();
        let mut guards = Vec::new();
        for handle in handles {
            let (sn, guard) = handle.await.unwrap();
            sns.insert(sn);
            if let Some(guard) = guard {
                guards.push(guard);
            }
        }
        assert_eq!(sns.len(), 1, "all racing callers must observe the same sn");
        assert_eq!(
            guards.len(),
            1,
            "only the winning INSERT should own the SeqnumQueueGuard"
        );
        let winning_sn = *sns.iter().next().unwrap();
        drop(guards);

        let (idempotent_sn, idempotent_guard) =
            crate::event::ensure_event_sn(&race_room, &race_event)
                .await
                .unwrap();
        assert_eq!(idempotent_sn, winning_sn);
        assert!(idempotent_guard.is_none());

        // 3. Set up users & room to verify incremental sync_v3 CompressedState diff and timeout
        //    skip.
        for name in ["alice", "bob"] {
            let user = UserId::parse(format!("@{name}:pr4.example")).unwrap();
            crate::data::user::create_user(&crate::data::user::NewDbUser {
                id: user.clone(),
                ty: None,
                is_admin: false,
                is_guest: false,
                is_local: true,
                localpart: name.into(),
                server_name: user.server_name().to_owned(),
                appservice_id: None,
                created_at: UnixMillis::now(),
            })
            .await
            .unwrap();
            crate::data::user::device::create_device(
                &user,
                &OwnedDeviceId::from("D"),
                name,
                None,
                None,
            )
            .await
            .unwrap();
        }

        let service = Service::new(crate::routing::root());
        let created = authed_json(
            TestClient::post("http://localhost/_matrix/client/v3/createRoom")
                .add_header("Authorization", "Bearer alice", true)
                .json(&json!({
                    "room_version": "11",
                    "preset": "public_chat",
                    "name": "Initial Room Name"
                })),
            &service,
        )
        .await;
        let room: OwnedRoomId = created["room_id"].as_str().unwrap().try_into().unwrap();
        authed_json(
            TestClient::post(format!("http://localhost/_matrix/client/v3/join/{room}"))
                .add_header("Authorization", "Bearer bob", true)
                .json(&json!({})),
            &service,
        )
        .await;
        authed_json(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{room}/send/m.room.message/txn-warmup"
            ))
            .add_header("Authorization", "Bearer bob", true)
            .json(&json!({ "msgtype": "m.text", "body": "warmup" })),
            &service,
        )
        .await;
        for idx in 0..20 {
            authed_json(
                TestClient::put(format!(
                    "http://localhost/_matrix/client/v3/rooms/{room}/state/org.example.custom/k{idx}"
                ))
                .add_header("Authorization", "Bearer alice", true)
                .json(&json!({ "idx": idx })),
                &service,
            )
            .await;
        }

        let filter = serde_json::to_string(&json!({
            "room": {
                "timeline": { "limit": 1 }
            }
        }))
        .unwrap();

        let initial_sync = authed_json(
            TestClient::get("http://localhost/_matrix/client/v3/sync")
                .query("filter", &filter)
                .add_header("Authorization", "Bearer alice", true),
            &service,
        )
        .await;
        let since = initial_sync["next_batch"].as_str().unwrap().to_owned();

        // Update room topic (state change) followed by a message so topic is in state.events
        // when timeline.limit = 1.
        let topic_res = authed_json(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{room}/state/m.room.topic/"
            ))
            .add_header("Authorization", "Bearer alice", true)
            .json(&json!({ "topic": "Updated Topic" })),
            &service,
        )
        .await;
        let topic_event_id = topic_res["event_id"].as_str().unwrap().to_owned();

        let msg_res = authed_json(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{room}/send/m.room.message/txn-pr4"
            ))
            .add_header("Authorization", "Bearer bob", true)
            .json(&json!({ "msgtype": "m.text", "body": "after topic" })),
            &service,
        )
        .await;
        let msg_event_id = msg_res["event_id"].as_str().unwrap().to_owned();

        crate::event::EVENT_ID_BY_SN_CACHE.clear();
        let spy = crate::test_database::sql_spy::SqlSpy::install().await;
        let inc_sync = authed_json(
            TestClient::get("http://localhost/_matrix/client/v3/sync")
                .query("since", &since)
                .query("filter", &filter)
                .add_header("Authorization", "Bearer alice", true),
            &service,
        )
        .await;
        let state_diff_queries = spy.snapshot();
        let joined_room = &inc_sync["rooms"]["join"][room.as_str()];
        let timeline_events = joined_room["timeline"]["events"].as_array().unwrap();
        assert_eq!(timeline_events.len(), 1);
        assert_eq!(timeline_events[0]["event_id"], msg_event_id);

        let state_events = joined_room["state"]["events"].as_array().unwrap();
        assert_eq!(
            state_events.len(),
            1,
            "incremental state diff must emit only the changed topic event: {state_events:?}"
        );
        assert_eq!(state_events[0]["event_id"], topic_event_id);

        // CompressedEvent::split queries event_points by event_sn. The room holds 28+ state
        // entries (including 20 unchanged org.example.custom/k0..k19 keys), which previously
        // caused >= 56 split() queries across current + since frames. With in-memory
        // CompressedState diffing, all 20 unchanged custom entries are skipped with 0 SQL
        // lookups, keeping total split() calls across timeline/visibility/diff strictly <= 12.
        let split_lookups = state_diff_queries
            .iter()
            .filter(|q| {
                q.contains("SELECT \"event_points\".\"event_id\" FROM \"event_points\"")
                    && q.contains("\"event_points\".\"event_sn\"")
            })
            .count();
        assert!(
            (1..=12).contains(&split_lookups),
            "unchanged state entries must not trigger get_event_id_by_sn lookups, got {split_lookups}"
        );

        // 4. Verify idle long-poll timeout does NOT execute sync_events a second time.
        let idle_since = inc_sync["next_batch"].as_str().unwrap().to_owned();
        spy.reset();
        let timeout_sync = authed_json(
            TestClient::get("http://localhost/_matrix/client/v3/sync")
                .query("since", &idle_since)
                .query("timeout", "50")
                .add_header("Authorization", "Bearer alice", true),
            &service,
        )
        .await;
        assert!(
            timeout_sync["rooms"]["join"]
                .as_object()
                .is_none_or(|m| m.is_empty())
        );
        let otk_queries = spy
            .snapshot()
            .iter()
            .filter(|q| q.contains("\"e2e_one_time_keys\".\"algorithm\""))
            .count();
        assert_eq!(
            otk_queries, 1,
            "idle long-poll timeout must not re-run sync_events (expected 1 OTK algorithm query, got {otk_queries})"
        );
        spy.assert_coverage().await;
        spy.uninstall().await;

        // 4b. Verify peer key changes and OTK/fallback claims during a long-poll DO wake/refresh
        //     sync instead of returning a stale pre-wait response.
        authed_json(
            TestClient::put(format!(
                "http://localhost/_matrix/client/v3/rooms/{room}/state/m.room.encryption/"
            ))
            .add_header("Authorization", "Bearer alice", true)
            .json(&json!({ "algorithm": "m.megolm.v1.aes-sha2" })),
            &service,
        )
        .await;
        authed_json(
            TestClient::post("http://localhost/_matrix/client/v3/keys/upload")
                .add_header("Authorization", "Bearer alice", true)
                .json(&json!({
                    "one_time_keys": { "signed_curve25519:otk1": { "key": "b3RrMQ", "signatures": {} } },
                    "fallback_keys": { "signed_curve25519:fb1": { "key": "ZmIx", "fallback": true, "signatures": {} } }
                })),
            &service,
        )
        .await;
        let seeded_sync = authed_json(
            TestClient::get("http://localhost/_matrix/client/v3/sync")
                .query("since", &idle_since)
                .add_header("Authorization", "Bearer alice", true),
            &service,
        )
        .await;
        assert_eq!(
            seeded_sync["device_one_time_keys_count"]["signed_curve25519"],
            1
        );
        assert_eq!(
            seeded_sync["device_unused_fallback_key_types"],
            json!(["signed_curve25519"])
        );
        let mut key_since = seeded_sync["next_batch"].as_str().unwrap().to_owned();

        // Each mutation can wake sync independently. A response to the first
        // claim need not include the later fallback claim or peer upload.
        for step in 0..3 {
            let update = if step < 2 {
                TestClient::post("http://localhost/_matrix/client/v3/keys/claim")
                    .add_header("Authorization", "Bearer bob", true)
                    .json(&json!({
                        "one_time_keys": { "@alice:pr4.example": { "D": "signed_curve25519" } }
                    }))
            } else {
                TestClient::post("http://localhost/_matrix/client/v3/keys/upload")
                    .add_header("Authorization", "Bearer bob", true)
                    .json(&json!({
                        "device_keys": {
                            "user_id": "@bob:pr4.example",
                            "device_id": "D",
                            "algorithms": ["m.olm.v1.curve25519-aes-sha2"],
                            "keys": {},
                            "signatures": {}
                        }
                    }))
            };
            let service_update = Service::new(crate::routing::root());
            let update_during_poll = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                authed_json(update, &service_update).await;
            });
            let refreshed_sync = authed_json(
                TestClient::get("http://localhost/_matrix/client/v3/sync")
                    .query("since", &key_since)
                    .query("timeout", "5000")
                    .add_header("Authorization", "Bearer alice", true),
                &service,
            )
            .await;
            update_during_poll.await.unwrap();
            assert!(
                refreshed_sync["device_one_time_keys_count"]
                    .as_object()
                    .is_none_or(|m| m.is_empty()),
                "claimed OTK during long-poll must refresh sync response: {refreshed_sync}"
            );
            assert_eq!(
                refreshed_sync["device_unused_fallback_key_types"],
                if step == 0 {
                    json!(["signed_curve25519"])
                } else {
                    json!([])
                },
                "fallback usage must match the completed claim: {refreshed_sync}"
            );
            if step == 2 {
                assert!(
                    refreshed_sync["device_lists"]["changed"]
                        .as_array()
                        .is_some_and(|arr| arr.iter().any(|u| u == "@bob:pr4.example")),
                    "peer device key change during long-poll must refresh sync response: {refreshed_sync}"
                );
            }
            key_since = refreshed_sync["next_batch"].as_str().unwrap().to_owned();
        }

        // 4c. Verify events arriving in a world-readable peeked room (where alice is NOT a
        //     member) during an idle long-poll refresh sync and deliver `rooms.peek`.
        let peek_room_res = authed_json(
            TestClient::post("http://localhost/_matrix/client/v3/createRoom")
                .add_header("Authorization", "Bearer bob", true)
                .json(&json!({
                    "preset": "public_chat",
                    "initial_state": [{
                        "type": "m.room.history_visibility",
                        "state_key": "",
                        "content": { "history_visibility": "world_readable" }
                    }]
                })),
            &service,
        )
        .await;
        let peek_room: OwnedRoomId = peek_room_res["room_id"]
            .as_str()
            .unwrap()
            .try_into()
            .unwrap();
        let alice_uid = UserId::parse("@alice:pr4.example").unwrap();
        crate::data::room::peek::add_user_peek(&alice_uid, "D".into(), &peek_room)
            .await
            .unwrap();
        let peek_baseline_sync = authed_json(
            TestClient::get("http://localhost/_matrix/client/v3/sync")
                .query("since", &key_since)
                .add_header("Authorization", "Bearer alice", true),
            &service,
        )
        .await;
        let peek_since = peek_baseline_sync["next_batch"]
            .as_str()
            .unwrap()
            .to_owned();
        let peek_room_bg = peek_room.clone();
        let service_peek = Service::new(crate::routing::root());
        let send_in_peeked = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let sent = authed_json(
                TestClient::put(format!(
                    "http://localhost/_matrix/client/v3/rooms/{peek_room_bg}/send/m.room.message/txn-peek-1"
                ))
                .add_header("Authorization", "Bearer bob", true)
                .json(&json!({ "msgtype": "m.text", "body": "live peek event" })),
                &service_peek,
            )
            .await;
            sent["event_id"].as_str().unwrap().to_owned()
        });
        let peek_poll_sync = authed_json(
            TestClient::get("http://localhost/_matrix/client/v3/sync")
                .query("since", &peek_since)
                // Allow the background send to commit on a busy runner, as
                // for the key updates above. The event must wake this poll.
                .query("timeout", "5000")
                .add_header("Authorization", "Bearer alice", true),
            &service,
        )
        .await;
        let peek_event_id = send_in_peeked.await.unwrap();
        let peek_rooms_obj = peek_poll_sync["rooms"]
            .get("peek")
            .or_else(|| peek_poll_sync["rooms"].get("org.matrix.msc2753.peek"))
            .expect("sync response must contain peeked rooms map");
        assert!(
            peek_rooms_obj[peek_room.as_str()]["timeline"]["events"]
                .as_array()
                .is_some_and(|evs| evs.iter().any(|ev| ev["event_id"] == peek_event_id)),
            "event in peeked world-readable room during long-poll must refresh sync: {peek_poll_sync}"
        );

        // 5. Verify graceful shutdown: /ready -> 200 before shutdown, then
        //    trigger_graceful_shutdown
        // transitions /ready -> 503 (shutting_down: true), wakes watch_from with Ok(false),
        // wakes in-flight long-poll /sync immediately, and stops Salvo Server cleanly.
        crate::sending::guard::init().start();
        crate::readiness::mark_startup_complete();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !crate::sending::guard::is_ready() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let mut ready_before = TestClient::get("http://localhost/ready")
            .send(&service)
            .await;
        assert_eq!(ready_before.status_code, Some(StatusCode::OK));
        let ready_before_json = ready_before.take_json::<Value>().await.unwrap();
        assert_eq!(ready_before_json["ready"], true);
        assert_eq!(ready_before_json["shutting_down"], false);

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let server = Server::new(acceptor);
        let handle = server.handle();
        let server_service = Service::new(crate::routing::root());
        let server_task = tokio::spawn(async move {
            server.serve(server_service).await;
        });

        let pre_shutdown_sync = authed_json(
            TestClient::get("http://localhost/_matrix/client/v3/sync")
                .query("since", peek_poll_sync["next_batch"].as_str().unwrap())
                .add_header("Authorization", "Bearer alice", true),
            &service,
        )
        .await;
        let sync_since = pre_shutdown_sync["next_batch"].as_str().unwrap().to_owned();

        let alice = UserId::parse("@alice:pr4.example").unwrap();
        let baseline = load_watch_snapshot(&alice, "D".into(), false)
            .await
            .unwrap();
        let watch_task =
            tokio::spawn(
                async move { watch_from(&alice, "D".into(), false, None, baseline).await },
            );

        let router = service.router();
        let inflight_sync = tokio::spawn(async move {
            TestClient::get("http://localhost/_matrix/client/v3/sync")
                .query("since", &sync_since)
                .query("timeout", "30000")
                .add_header("Authorization", "Bearer alice", true)
                .send(router)
                .await
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!watch_task.is_finished());
        assert!(!inflight_sync.is_finished());

        crate::trigger_graceful_shutdown(
            &handle,
            Duration::from_millis(crate::config::get().client_shutdown_timeout),
        );

        let watch_res = tokio::time::timeout(Duration::from_secs(2), watch_task)
            .await
            .expect("ROTATE on shutdown must wake watch_from immediately")
            .unwrap()
            .unwrap();
        assert!(
            !watch_res,
            "watch_from woken by ROTATE must return Ok(false)"
        );

        let sync_res = tokio::time::timeout(Duration::from_secs(2), inflight_sync)
            .await
            .expect("in-flight 30s /sync must return immediately on shutdown")
            .unwrap();
        assert_eq!(sync_res.status_code, Some(StatusCode::OK));

        let mut ready_after = TestClient::get("http://localhost/ready")
            .send(&service)
            .await;
        assert_eq!(
            ready_after.status_code,
            Some(StatusCode::SERVICE_UNAVAILABLE)
        );
        let ready_after_json = ready_after.take_json::<Value>().await.unwrap();
        assert_eq!(ready_after_json["ready"], false);
        assert_eq!(ready_after_json["shutting_down"], true);

        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("Salvo Server must exit promptly after stop_graceful")
            .unwrap();
    }
}

#[cfg(test)]
mod listen_notify_review_tests;
