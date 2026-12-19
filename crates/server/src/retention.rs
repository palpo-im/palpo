//! Local MSC1763 content retention, with permanent expiry and preserved event graphs.
use std::collections::{HashMap, HashSet};

use std::sync::atomic::{AtomicU64, Ordering};

use diesel::prelude::*;
use horme::RunQueryDsl;
use serde_json::Value;

use crate::core::events::room::retention::RoomRetentionEventContent as Policy;
use crate::core::{EventId, OwnedEventId, OwnedRoomId, RoomId, UnixMillis};
use crate::data::schema::*;
use crate::{AppError, AppResult, MatrixError, config, room};

pub const EVENT_TYPE: &str = "org.matrix.msc1763.retention";

pub fn enabled() -> bool {
    config::CONFIG
        .get()
        .is_some_and(|conf| conf.retention.enable)
}

#[derive(QueryableByName)]
struct Flag {
    #[diesel(sql_type = diesel::sql_types::Bool)]
    value: bool,
}

#[derive(QueryableByName)]
struct Sanitized {
    #[diesel(sql_type = diesel::sql_types::Json)]
    value: Value,
}

pub async fn was_expired(event_id: &EventId) -> AppResult<bool> {
    if crate::data::DIESEL_POOL.get().is_none() {
        return Ok(false);
    }
    Ok(diesel::sql_query(
        "SELECT EXISTS(SELECT 1 FROM event_retention_expired WHERE event_id = $1) AS value",
    )
    .bind::<diesel::sql_types::Text, _>(event_id.as_str())
    .get_result::<Flag>(&mut crate::data::db())
    .await?
    .value)
}

pub fn effective_policy(
    room_id: &RoomId,
) -> futures_util::future::BoxFuture<'_, AppResult<Policy>> {
    Box::pin(effective_policy_inner(room_id))
}

async fn effective_policy_inner(room_id: &RoomId) -> AppResult<Policy> {
    let conf = &config::get().retention;
    if let Some(policy) = conf.policies.get(room_id.as_str()) {
        return Ok(policy.clone());
    }
    let room_policy = if let Some(frame) = room::get_current_frame_id(room_id).await? {
        match room::state::get_state_event_id(frame, &EVENT_TYPE.into(), "").await {
            Ok(event_id) => {
                let json = event_datas::table
                    .find(event_id)
                    .select(event_datas::json_data)
                    .first::<Value>(&mut crate::data::db())
                    .await?;
                // Invalid remote policy content must not compromise room operation.
                // Treat it as an explicit policy with no bounds, then apply server limits.
                Some(
                    serde_json::from_value(json.get("content").cloned().unwrap_or_default())
                        .unwrap_or_default(),
                )
            }
            Err(error) if error.is_not_found() => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    Ok(conf.effective(room_id, room_policy))
}

fn lifetime_elapsed(timestamp: u64, lifetime: u64, now: u64) -> bool {
    now.checked_sub(timestamp)
        .is_some_and(|age| age >= lifetime)
}

pub fn is_expired<'a>(
    event_id: &'a EventId,
    room_id: &'a RoomId,
    state_key: Option<&'a str>,
    timestamp: UnixMillis,
) -> futures_util::future::BoxFuture<'a, AppResult<bool>> {
    // Visibility checks also occur inside nested state/membership operations.
    Box::pin(is_expired_inner(event_id, room_id, state_key, timestamp))
}

async fn is_expired_inner(
    event_id: &EventId,
    room_id: &RoomId,
    state_key: Option<&str>,
    timestamp: UnixMillis,
) -> AppResult<bool> {
    if state_key.is_some() {
        return Ok(false);
    }
    if was_expired(event_id).await? {
        return Ok(true);
    }
    if !enabled() {
        return Ok(false);
    }
    let Some(lifetime) = effective_policy(room_id).await?.max_lifetime else {
        return Ok(false);
    };
    if !lifetime_elapsed(timestamp.get(), lifetime, UnixMillis::now().get()) {
        return Ok(false);
    }
    // Retain every live DAG tip, not just one branch's latest event.
    let terminal = diesel::select(diesel::dsl::exists(
        event_forward_extremities::table
            .filter(event_forward_extremities::room_id.eq(room_id))
            .filter(event_forward_extremities::event_id.eq(event_id)),
    ))
    .get_result::<bool>(&mut crate::data::db())
    .await?;
    Ok(!terminal)
}

/// Strip expired payloads before any shared PDU loader returns them. The marker and
/// database trigger make expiry permanent across backfill, restarts and policy changes.
pub fn sanitize_json<'a>(
    event_id: &'a EventId,
    room_id: &'a RoomId,
    json: &'a mut Value,
) -> futures_util::future::BoxFuture<'a, AppResult<()>> {
    // PDU reads sit inside deeply nested room/federation futures. Keep the
    // retention transaction off their stack, including on ordinary state reads.
    Box::pin(sanitize_json_inner(event_id, room_id, json))
}

async fn sanitize_json_inner(
    event_id: &EventId,
    room_id: &RoomId,
    json: &mut Value,
) -> AppResult<()> {
    if json.get("state_key").is_some() {
        return Ok(());
    }
    let timestamp = json
        .get("origin_server_ts")
        .and_then(Value::as_u64)
        .ok_or_else(|| AppError::internal("event has invalid timestamp"))?;
    if !is_expired(event_id, room_id, None, UnixMillis(timestamp)).await? {
        return Ok(());
    }
    if was_expired(event_id).await? {
        // Also scrub a snapshot read just before another node committed expiry.
        // Already-purged events need no repeated writes or index deletions.
        *json = diesel::sql_query("SELECT palpo_retention_scrub($1) AS value")
            .bind::<diesel::sql_types::Json, _>(&*json)
            .get_result::<Sanitized>(&mut crate::data::db())
            .await?
            .value;
        return Ok(());
    }
    let cutoff_ts = if enabled() {
        effective_policy(room_id)
            .await?
            .max_lifetime
            .and_then(|lifetime| UnixMillis::now().get().checked_sub(lifetime))
    } else {
        None
    };
    let mut conn = crate::data::db();
    *json = conn.transaction::<_, AppError, _>(async |conn| {
        // Writers and the content guard lock the same event row. A re-fetched
        // federation event cannot overwrite a committed expiry marker.
        diesel::sql_query("SELECT id FROM events WHERE id = $1 FOR UPDATE")
            .bind::<diesel::sql_types::Text,_>(event_id.as_str()).execute(conn).await?;
        let affected_thread_roots =
            crate::room::thread::collect_affected_thread_roots_with_conn(conn, room_id, event_id)
                .await?;
        diesel::sql_query("INSERT INTO event_retention_expired(event_id, expired_at) VALUES ($1,$2) ON CONFLICT DO NOTHING")
            .bind::<diesel::sql_types::Text,_>(event_id.as_str()).bind::<diesel::sql_types::BigInt,_>(UnixMillis::now().get() as i64).execute(conn).await?;
        // The BEFORE trigger removes payload and unsigned bundles while preserving
        // signatures, hashes, prev/auth references, and necessary redaction references.
        diesel::sql_query("UPDATE event_datas SET json_data = palpo_retention_scrub(json_data) WHERE event_id = $1")
            .bind::<diesel::sql_types::Text,_>(event_id.as_str()).execute(conn).await?;
        diesel::delete(event_searches::table.filter(event_searches::event_id.eq(event_id))).execute(conn).await?;
        diesel::delete(event_relations::table.filter(event_relations::event_id.eq(event_id).or(event_relations::child_id.eq(event_id)))).execute(conn).await?;
        // If `event_id` itself was a thread root whose replies were just detached,
        // drop its `threads` entry as well; if it was a reply, roll back or delete
        // its thread root's `threads` row and `unsigned.m.relations.m.thread` summary.
        diesel::delete(
            threads::table
                .filter(threads::room_id.eq(room_id))
                .filter(threads::event_id.eq(event_id)),
        )
        .execute(conn)
        .await?;
        crate::room::thread::refresh_thread_roots_after_expiry_with_conn(
            conn,
            room_id,
            event_id,
            affected_thread_roots,
            cutoff_ts,
        )
        .await?;
        diesel::delete(event_stickies::table.filter(event_stickies::event_id.eq(event_id))).execute(conn).await?;
        crate::room::push_action::remove_actions_for_event_with_conn(conn, room_id, event_id)
            .await?;
        diesel::update(delayed_events::table.filter(delayed_events::event_id.eq(event_id)))
            .set(delayed_events::content.eq(serde_json::json!({}))).execute(conn).await?;
        event_datas::table.find(event_id).select(event_datas::json_data).first::<Value>(conn).await.map_err(Into::into)
    }).await?;
    Ok(())
}

/// Apply retention before search LIMIT, counts and cursors, even before the sweeper runs.
pub async fn filter_search<'a>(
    mut query: event_searches::BoxedQuery<'a, diesel::pg::Pg>,
    room_ids: &[OwnedRoomId],
) -> AppResult<event_searches::BoxedQuery<'a, diesel::pg::Pg>> {
    query = query.filter(diesel::dsl::sql::<diesel::sql_types::Bool>(
        "NOT EXISTS (SELECT 1 FROM event_retention_expired AS expired WHERE expired.event_id = event_searches.event_id)",
    ));
    if enabled() {
        let now = UnixMillis::now().get();
        for room_id in room_ids {
            if let Some(lifetime) = effective_policy(room_id).await?.max_lifetime
                && let Some(cutoff) = now.checked_sub(lifetime)
            {
                let expired = events::table
                    .filter(events::room_id.eq(room_id.to_owned()))
                    .filter(events::state_key.is_null())
                    .filter(events::origin_server_ts.le(UnixMillis(cutoff)))
                    .filter(
                        events::id.ne_all(
                            event_forward_extremities::table
                                .select(event_forward_extremities::event_id),
                        ),
                    )
                    .select(events::id);
                query = query.filter(event_searches::event_id.ne_all(expired));
            }
        }
    }
    Ok(query)
}

pub fn validate_local(event_type: &str, state_key: Option<&str>, content: &str) -> AppResult<()> {
    if event_type != EVENT_TYPE {
        return Ok(());
    }
    if !enabled() {
        return Err(MatrixError::forbidden("Message retention is disabled", None).into());
    }
    if state_key != Some("") {
        return Err(MatrixError::invalid_param("Retention requires the empty state key").into());
    }
    serde_json::from_str::<Policy>(content)
        .map_err(|error| MatrixError::invalid_param(error.to_string()))?;
    Ok(())
}

static SWEEP_CANDIDATES: AtomicU64 = AtomicU64::new(0);
static FAILED_SWEEPS: AtomicU64 = AtomicU64::new(0);
static LAST_SUCCESS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn append_metrics(out: &mut String) {
    use std::fmt::Write;
    for (name, ty, value) in [
        ("candidates_total", "counter", &SWEEP_CANDIDATES),
        ("failures_total", "counter", &FAILED_SWEEPS),
        ("last_success_timestamp_seconds", "gauge", &LAST_SUCCESS),
    ] {
        let _ = writeln!(out, "# TYPE palpo_retention_sweep_{name} {ty}");
        let _ = writeln!(
            out,
            "palpo_retention_sweep_{name} {}",
            value.load(Ordering::Relaxed)
        );
    }
}

pub async fn sweep() -> AppResult<()> {
    if !enabled() {
        return Ok(());
    }
    let result = sweep_policies().await;
    if result.is_ok() {
        LAST_SUCCESS.store(UnixMillis::now().get() / 1000, Ordering::Relaxed);
    } else {
        FAILED_SWEEPS.fetch_add(1, Ordering::Relaxed);
    }
    result
}

#[derive(Debug, PartialEq)]
struct SweepGroup {
    cutoff: u64,
    rooms: Vec<String>,
    exclude: bool,
}

// Each room belongs to at most one scan. A short override must never
// widen the timestamp predicate for the default population.
fn sweep_groups(
    default: Option<u64>,
    overrides: HashMap<OwnedRoomId, Option<u64>>,
) -> Vec<SweepGroup> {
    let mut groups = std::collections::BTreeMap::<u64, Vec<String>>::new();
    let mut excluded = Vec::new();
    for (room, cutoff) in overrides {
        if cutoff == default {
            continue;
        }
        if default.is_some() {
            excluded.push(room.to_string());
        }
        if let Some(cutoff) = cutoff {
            groups.entry(cutoff).or_default().push(room.to_string());
        }
    }
    let mut scans = Vec::new();
    if let Some(cutoff) = default {
        scans.push(SweepGroup {
            cutoff,
            rooms: excluded,
            exclude: true,
        });
    }
    scans.extend(groups.into_iter().map(|(cutoff, rooms)| SweepGroup {
        cutoff,
        rooms,
        exclude: false,
    }));
    scans
}

async fn sweep_policies() -> AppResult<()> {
    let now = UnixMillis::now().get();
    let conf = &config::get().retention;
    let default_cutoff = conf
        .policies
        .get("*")
        .and_then(|policy| policy.max_lifetime)
        .and_then(|lifetime| now.checked_sub(lifetime));

    // Only rooms explicitly listed in `retention.policies` or holding an
    // `org.matrix.msc1763.retention` state event can diverge from `*`.
    let mut explicit_rooms: HashSet<OwnedRoomId> = conf
        .policies
        .keys()
        .filter(|key| key.as_str() != "*")
        .filter_map(|key| OwnedRoomId::try_from(key.as_str()).ok())
        .collect();
    let state_rooms: Vec<OwnedRoomId> = events::table
        .filter(events::ty.eq(EVENT_TYPE))
        .filter(events::state_key.eq(""))
        .select(events::room_id)
        .distinct()
        .load(&mut crate::data::db())
        .await?;
    explicit_rooms.extend(state_rooms);

    let mut explicit_cutoffs: HashMap<OwnedRoomId, Option<u64>> =
        HashMap::with_capacity(explicit_rooms.len());
    for room_id in explicit_rooms {
        let cutoff = effective_policy(&room_id)
            .await?
            .max_lifetime
            .and_then(|lifetime| now.checked_sub(lifetime));
        explicit_cutoffs.insert(room_id, cutoff);
    }

    let mut failed = false;
    for group in sweep_groups(default_cutoff, explicit_cutoffs) {
        failed |= sweep_group(group).await?;
    }
    if failed {
        return Err(AppError::internal(
            "One or more retention events could not be purged",
        ));
    }
    Ok(())
}

async fn sweep_group(group: SweepGroup) -> AppResult<bool> {
    let mut failed = false;
    let sql_max_cutoff = UnixMillis(group.cutoff.min(i64::MAX as u64));
    let mut cursor = i64::MIN;
    loop {
        let mut query = events::table
            .filter(events::state_key.is_null())
            .filter(events::sn.gt(cursor))
            .filter(events::origin_server_ts.le(sql_max_cutoff))
            .filter(diesel::dsl::sql::<diesel::sql_types::Bool>(
                "NOT EXISTS (SELECT 1 FROM event_retention_expired WHERE event_retention_expired.event_id = events.id)",
            ))
            .filter(diesel::dsl::sql::<diesel::sql_types::Bool>(
                "NOT EXISTS (SELECT 1 FROM event_forward_extremities WHERE event_forward_extremities.room_id = events.room_id AND event_forward_extremities.event_id = events.id)",
            ))
            .into_boxed();
        if !group.exclude {
            query = query.filter(events::room_id.eq_any(&group.rooms));
        } else if !group.rooms.is_empty() {
            query = query.filter(diesel::dsl::not(events::room_id.eq_any(&group.rooms)));
        }

        let batch = query
            .order(events::sn.asc())
            .limit(200)
            .select((events::id, events::room_id, events::sn))
            .load::<(OwnedEventId, OwnedRoomId, i64)>(&mut crate::data::db())
            .await?;
        let Some(last) = batch.last() else {
            break;
        };
        cursor = last.2;
        SWEEP_CANDIDATES.fetch_add(batch.len() as u64, Ordering::Relaxed);
        let eligible_ids: Vec<_> = batch.iter().map(|(id, _, _)| id).collect();
        let mut payloads: HashMap<OwnedEventId, Value> = event_datas::table
            .filter(event_datas::event_id.eq_any(&eligible_ids))
            .select((event_datas::event_id, event_datas::json_data))
            .load::<(OwnedEventId, Value)>(&mut crate::data::db())
            .await?
            .into_iter()
            .collect();
        for (event_id, room_id, _) in batch {
            if let Some(mut json) = payloads.remove(&event_id)
                && let Err(error) = sanitize_json(&event_id, &room_id, &mut json).await
            {
                failed = true;
                tracing::error!(?error, %event_id, "message retention could not purge event; will retry");
            }
        }
        tokio::task::yield_now().await;
    }
    Ok(failed)
}

pub fn start() {
    tokio::spawn(async {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if let Err(error) = sweep().await {
                tracing::error!(?error, "message retention sweep failed; will retry");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retention_short_override_does_not_expand_default_scan() {
        let room = |name: &str| OwnedRoomId::try_from(format!("!{name}:example.org")).unwrap();
        let overrides = HashMap::from([
            (room("short"), Some(99)),
            (room("other"), Some(99)),
            (room("off"), None),
            (room("default"), Some(10)),
        ]);
        let scans = sweep_groups(Some(10), overrides.clone());
        assert_eq!(scans.len(), 2);
        assert!(scans[0].exclude);
        assert_eq!(scans[0].cutoff, 10);
        assert_eq!(scans[0].rooms.len(), 3);
        assert!(scans[0].rooms.contains(&room("off").to_string()));
        assert!(!scans[1].exclude);
        assert_eq!(scans[1].cutoff, 99);
        assert_eq!(scans[1].rooms.len(), 2);
        assert!(
            sweep_groups(None, overrides)
                .iter()
                .all(|g| !g.exclude && !g.rooms.contains(&room("off").to_string()))
        );
    }

    #[test]
    fn retention_expiry_boundaries_and_future_timestamps() {
        assert!(!lifetime_elapsed(1000, 100, 1099));
        assert!(lifetime_elapsed(1000, 100, 1100));
        assert!(lifetime_elapsed(1000, 0, 1000));
        assert!(!lifetime_elapsed(1000, 0, 999));
        assert!(!lifetime_elapsed(u64::MAX - 1, 100, u64::MAX));
    }
}

#[cfg(test)]
#[path = "retention_tests.rs"]
mod retention_http_tests;
