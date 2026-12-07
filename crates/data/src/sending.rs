use std::fmt::Debug;

use diesel::prelude::*;
use diesel::sql_types::{BigInt, Integer, Nullable, Text};
use diesel_async::AsyncPgConnection;
use horme::{OptionalExtension as _, RunQueryDsl};

use crate::DataResult;
use crate::core::UnixMillis;
use crate::core::identifiers::*;
pub use crate::core::sending::*;
use crate::schema::*;

mod selection;
pub use selection::*;

/// Maximum retry backoff window (24 hours in milliseconds).
pub const MAX_RETRY_BACKOFF_MS: i64 = 86_400_000;

/// Quadratic retry backoff in milliseconds (`30s * tries^2`, capped at 24h).
pub fn retry_backoff_ms(tries: u32) -> i64 {
    let clamped = i64::from(tries.min(54));
    (30_000_i64 * clamped * clamped).min(MAX_RETRY_BACKOFF_MS)
}

/// Selector identifying which active outgoing-request rows a retry-state or
/// lease operation applies to. Mirrors the variants of `OutgoingKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutgoingDestination<'a> {
    Normal(&'a ServerName),
    Appservice(&'a str),
    Push {
        user_id: &'a UserId,
        pushkey: &'a str,
    },
}

impl<'a> OutgoingDestination<'a> {
    pub fn kind_name(&self) -> &'static str {
        match self {
            OutgoingDestination::Normal(_) => "normal",
            OutgoingDestination::Appservice(_) => "appservice",
            OutgoingDestination::Push { .. } => "push",
        }
    }

    /// Canonical collision-free destination key shared across instances.
    ///
    /// Matches the SQL expression:
    /// `CASE kind WHEN 'normal' THEN 'normal:' || server_id
    ///            WHEN 'appservice' THEN 'appservice:' || appservice_id
    ///            WHEN 'push' THEN 'push:' || octet_length(user_id)::text || ':' || user_id || ':'
    /// || pushkey END`
    pub fn destination_key(&self) -> String {
        match self {
            OutgoingDestination::Normal(server_name) => format!("normal:{}", server_name.as_str()),
            OutgoingDestination::Appservice(id) => format!("appservice:{id}"),
            OutgoingDestination::Push { user_id, pushkey } => {
                let uid = user_id.as_str();
                format!("push:{}:{uid}:{pushkey}", uid.len())
            }
        }
    }

    fn filter_parts(
        &self,
    ) -> (
        &'static str,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
    ) {
        match *self {
            OutgoingDestination::Normal(server) => {
                ("normal", Some(server.as_str()), None, None, None)
            }
            OutgoingDestination::Appservice(id) => ("appservice", None, Some(id), None, None),
            OutgoingDestination::Push { user_id, pushkey } => {
                ("push", None, None, Some(user_id.as_str()), Some(pushkey))
            }
        }
    }
}

#[derive(Identifiable, Queryable, Insertable, Debug, Clone)]
#[diesel(table_name = outgoing_requests)]
pub struct DbOutgoingRequest {
    pub id: i64,
    pub kind: String,
    pub appservice_id: Option<String>,
    pub user_id: Option<OwnedUserId>,
    pub pushkey: Option<String>,
    pub server_id: Option<OwnedServerName>,
    pub pdu_id: Option<OwnedEventId>,
    pub edu_json: Option<Vec<u8>>,
    pub state: String,
    pub data: Option<Vec<u8>>,
    pub retry_count: i32,
    pub last_failed_at: Option<i64>,
    pub enqueued_at: Option<i64>,
}

#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = outgoing_requests)]
// Nullable destination/payload columns have no non-NULL database defaults.
// Bind NULL explicitly so mixed-destination batches share one insert shape.
#[diesel(treat_none_as_default_value = false)]
pub struct NewDbOutgoingRequest {
    pub kind: String,
    pub appservice_id: Option<String>,
    pub user_id: Option<OwnedUserId>,
    pub pushkey: Option<String>,
    pub server_id: Option<OwnedServerName>,
    pub pdu_id: Option<OwnedEventId>,
    pub edu_json: Option<Vec<u8>>,
}

#[derive(Identifiable, Queryable, Selectable, Insertable, Debug, Clone, PartialEq, Eq)]
#[diesel(table_name = outgoing_destination_leases)]
#[diesel(primary_key(destination_key))]
pub struct DbOutgoingDestinationLease {
    pub destination_key: String,
    pub owner_id: String,
    pub lease_token: String,
    pub lease_until: i64,
    pub retry_count: i32,
    pub last_failed_at: Option<i64>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestinationLease {
    pub destination_key: String,
    pub owner_id: String,
    pub lease_token: String,
    pub lease_until: i64,
    pub retry_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseAcquisition {
    Acquired(DestinationLease),
    Blocked { retry_after_ms: u64 },
}

#[derive(QueryableByName)]
struct AcquiredLeaseRow {
    #[diesel(sql_type = BigInt)]
    lease_until: i64,
    #[diesel(sql_type = Integer)]
    retry_count: i32,
}

#[derive(QueryableByName)]
struct RemainingWaitRow {
    #[diesel(sql_type = BigInt)]
    remaining_ms: i64,
}

#[derive(QueryableByName)]
struct NowRow {
    #[diesel(sql_type = BigInt)]
    now_ms: i64,
}

/// Atomically acquire an exclusive lease for `dest` if no active lease is held
/// and any persisted exponential backoff window has elapsed.
pub async fn try_acquire_destination_lease(
    dest: OutgoingDestination<'_>,
    owner_id: &str,
    lease_ttl_ms: i64,
) -> DataResult<LeaseAcquisition> {
    let destination_key = dest.destination_key();
    let lease_token = uuid::Uuid::new_v4().to_string();
    let ttl_ms = lease_ttl_ms.max(1);
    let (kind, server_id, appservice_id, user_id, pushkey) = dest.filter_parts();

    for attempt in 0..2 {
        let acquired = diesel::sql_query(
            "WITH clock AS ( \
                 SELECT (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint AS now_ms \
             ), \
             pending_backoff AS ( \
                 SELECT \
                     COALESCE(MAX(retry_count), 0)::integer AS req_retry_count, \
                     MAX(last_failed_at) AS req_last_failed_at \
                 FROM outgoing_requests \
                 WHERE state = 'pending' \
                   AND kind = $5 \
                   AND ( \
                       ($5 = 'normal' AND server_id = $6) \
                       OR ($5 = 'appservice' AND appservice_id = $7) \
                       OR ($5 = 'push' AND user_id = $8 AND pushkey = $9) \
                   ) \
             ) \
             INSERT INTO outgoing_destination_leases ( \
                 destination_key, \
                 owner_id, \
                 lease_token, \
                 lease_until, \
                 retry_count, \
                 last_failed_at, \
                 updated_at \
             ) \
             SELECT \
                 $1, \
                 $2, \
                 $3, \
                 clock.now_ms + $4, \
                 pb.req_retry_count, \
                 pb.req_last_failed_at, \
                 clock.now_ms \
             FROM clock, pending_backoff pb \
             WHERE pb.req_last_failed_at IS NULL \
                OR pb.req_last_failed_at + LEAST( \
                       86400000::bigint, \
                       30000::bigint \
                           * LEAST(GREATEST(pb.req_retry_count, 0), 54)::bigint \
                           * LEAST(GREATEST(pb.req_retry_count, 0), 54)::bigint \
                   ) <= clock.now_ms \
             ON CONFLICT (destination_key) DO UPDATE SET \
                 owner_id = EXCLUDED.owner_id, \
                 lease_token = EXCLUDED.lease_token, \
                 lease_until = EXCLUDED.lease_until, \
                 retry_count = GREATEST(outgoing_destination_leases.retry_count, EXCLUDED.retry_count), \
                 last_failed_at = GREATEST(outgoing_destination_leases.last_failed_at, EXCLUDED.last_failed_at), \
                 updated_at = EXCLUDED.updated_at \
             WHERE outgoing_destination_leases.lease_until <= (SELECT now_ms FROM clock) \
               AND ( \
                   outgoing_destination_leases.last_failed_at IS NULL \
                   OR outgoing_destination_leases.last_failed_at + LEAST( \
                          86400000::bigint, \
                          30000::bigint \
                              * LEAST(GREATEST(outgoing_destination_leases.retry_count, 0), 54)::bigint \
                              * LEAST(GREATEST(outgoing_destination_leases.retry_count, 0), 54)::bigint \
                      ) <= (SELECT now_ms FROM clock) \
               ) \
               AND ( \
                   EXCLUDED.last_failed_at IS NULL \
                   OR EXCLUDED.last_failed_at + LEAST( \
                          86400000::bigint, \
                          30000::bigint \
                              * LEAST(GREATEST(EXCLUDED.retry_count, 0), 54)::bigint \
                              * LEAST(GREATEST(EXCLUDED.retry_count, 0), 54)::bigint \
                      ) <= (SELECT now_ms FROM clock) \
               ) \
             RETURNING lease_until, retry_count",
        )
        .bind::<Text, _>(&destination_key)
        .bind::<Text, _>(owner_id)
        .bind::<Text, _>(&lease_token)
        .bind::<BigInt, _>(ttl_ms)
        .bind::<Text, _>(kind)
        .bind::<Nullable<Text>, _>(server_id)
        .bind::<Nullable<Text>, _>(appservice_id)
        .bind::<Nullable<Text>, _>(user_id)
        .bind::<Nullable<Text>, _>(pushkey)
        .get_result::<AcquiredLeaseRow>(&mut crate::db())
        .await
        .optional()?;

        if let Some(row) = acquired {
            return Ok(LeaseAcquisition::Acquired(DestinationLease {
                destination_key,
                owner_id: owner_id.to_owned(),
                lease_token,
                lease_until: row.lease_until,
                retry_count: row.retry_count.max(0) as u32,
            }));
        }

        let wait = diesel::sql_query(
            "WITH clock AS ( \
                 SELECT (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint AS now_ms \
             ), \
             pending_backoff AS ( \
                 SELECT \
                     COALESCE(MAX(retry_count), 0)::integer AS req_retry_count, \
                     MAX(last_failed_at) AS req_last_failed_at \
                 FROM outgoing_requests \
                 WHERE state = 'pending' \
                   AND kind = $2 \
                   AND ( \
                       ($2 = 'normal' AND server_id = $3) \
                       OR ($2 = 'appservice' AND appservice_id = $4) \
                       OR ($2 = 'push' AND user_id = $5 AND pushkey = $6) \
                   ) \
             ) \
             SELECT GREATEST( \
                 0::bigint, \
                 COALESCE(l.lease_until - c.now_ms, 0::bigint), \
                 CASE \
                     WHEN l.last_failed_at IS NOT NULL THEN \
                         (l.last_failed_at + LEAST( \
                             86400000::bigint, \
                             30000::bigint \
                                 * LEAST(GREATEST(l.retry_count, 0), 54)::bigint \
                                 * LEAST(GREATEST(l.retry_count, 0), 54)::bigint \
                         )) - c.now_ms \
                     ELSE 0::bigint \
                 END, \
                 CASE \
                     WHEN pb.req_last_failed_at IS NOT NULL THEN \
                         (pb.req_last_failed_at + LEAST( \
                             86400000::bigint, \
                             30000::bigint \
                                 * LEAST(GREATEST(pb.req_retry_count, 0), 54)::bigint \
                                 * LEAST(GREATEST(pb.req_retry_count, 0), 54)::bigint \
                         )) - c.now_ms \
                     ELSE 0::bigint \
                 END \
             )::bigint AS remaining_ms \
             FROM clock c \
             CROSS JOIN pending_backoff pb \
             LEFT JOIN outgoing_destination_leases l ON l.destination_key = $1",
        )
        .bind::<Text, _>(&destination_key)
        .bind::<Text, _>(kind)
        .bind::<Nullable<Text>, _>(server_id)
        .bind::<Nullable<Text>, _>(appservice_id)
        .bind::<Nullable<Text>, _>(user_id)
        .bind::<Nullable<Text>, _>(pushkey)
        .get_result::<RemainingWaitRow>(&mut crate::db())
        .await?;

        if wait.remaining_ms <= 0 && attempt == 0 {
            continue;
        }
        return Ok(LeaseAcquisition::Blocked {
            retry_after_ms: wait.remaining_ms.max(25) as u64,
        });
    }

    Ok(LeaseAcquisition::Blocked { retry_after_ms: 25 })
}

/// Extend an active destination lease using CAS on `lease_token`.
///
/// Uses the reserved coordination pool so query-pool saturation cannot starve
/// active outbound HTTP heartbeats. Never resurrects an already-expired lease.
pub async fn renew_destination_lease(
    lease: &DestinationLease,
    lease_ttl_ms: i64,
) -> DataResult<bool> {
    let ttl_ms = lease_ttl_ms.max(1);
    let updated = diesel::sql_query(
        "UPDATE outgoing_destination_leases \
         SET lease_until = (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint + $3, \
             updated_at = (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint \
         WHERE destination_key = $1 \
           AND lease_token = $2 \
           AND lease_until > (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint",
    )
    .bind::<Text, _>(&lease.destination_key)
    .bind::<Text, _>(&lease.lease_token)
    .bind::<BigInt, _>(ttl_ms)
    .execute(&mut crate::coordination_connect())
    .await?;
    Ok(updated == 1)
}

/// Release all active destination leases held by `owner_id` when that owner's
/// single supervisor loop restarts after an in-process failure or cancellation.
///
/// Leases held by any other `owner_id` (other instances or processes) are
/// untouched, and persisted `retry_count` / `last_failed_at` values are preserved.
pub async fn release_owner_destination_leases(owner_id: &str) -> DataResult<()> {
    diesel::sql_query(
        "UPDATE outgoing_destination_leases \
         SET lease_until = 0, \
             updated_at = (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint \
         WHERE owner_id = $1 \
           AND lease_until > 0",
    )
    .bind::<Text, _>(owner_id)
    .execute(&mut crate::db())
    .await?;
    Ok(())
}

/// Release an active destination lease after an idle probe without altering
/// persisted retry history.
pub async fn release_destination_lease(lease: &DestinationLease) -> DataResult<bool> {
    let updated = diesel::sql_query(
        "UPDATE outgoing_destination_leases \
         SET lease_until = 0, \
             updated_at = (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint \
         WHERE destination_key = $1 \
           AND lease_token = $2",
    )
    .bind::<Text, _>(&lease.destination_key)
    .bind::<Text, _>(&lease.lease_token)
    .execute(&mut crate::db())
    .await?;
    Ok(updated == 1)
}

/// Verify inside an existing transaction that `lease` is still actively owned.
pub async fn verify_destination_lease_in_tx(
    conn: &mut AsyncPgConnection,
    lease: &DestinationLease,
) -> DataResult<bool> {
    let matched = diesel::sql_query(
        "SELECT 1 \
         FROM outgoing_destination_leases \
         WHERE destination_key = $1 \
           AND lease_token = $2 \
           AND lease_until > (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint \
         FOR UPDATE",
    )
    .bind::<Text, _>(&lease.destination_key)
    .bind::<Text, _>(&lease.lease_token)
    .execute(conn)
    .await?;
    Ok(matched == 1)
}

/// Check whether `lease` is still actively owned before dispatching outbound I/O.
pub async fn is_destination_lease_active(lease: &DestinationLease) -> DataResult<bool> {
    let matched = diesel::sql_query(
        "SELECT 1 \
         FROM outgoing_destination_leases \
         WHERE destination_key = $1 \
           AND lease_token = $2 \
           AND lease_until > (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint",
    )
    .bind::<Text, _>(&lease.destination_key)
    .bind::<Text, _>(&lease.lease_token)
    .execute(&mut crate::db())
    .await?;
    Ok(matched == 1)
}

/// Atomically verify lease ownership, release the lease, and reset destination
/// retry backoff inside the delivery acknowledgement transaction.
pub async fn complete_destination_lease_in_tx(
    conn: &mut AsyncPgConnection,
    lease: &DestinationLease,
) -> DataResult<bool> {
    let updated = diesel::sql_query(
        "UPDATE outgoing_destination_leases \
         SET lease_until = 0, \
             retry_count = 0, \
             last_failed_at = NULL, \
             updated_at = (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint \
         WHERE destination_key = $1 \
           AND lease_token = $2 \
           AND lease_until > (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint",
    )
    .bind::<Text, _>(&lease.destination_key)
    .bind::<Text, _>(&lease.lease_token)
    .execute(conn)
    .await?;
    Ok(updated == 1)
}

/// Fetch the current lease/backoff row for a destination, if any.
pub async fn get_destination_lease(
    dest: OutgoingDestination<'_>,
) -> DataResult<Option<DbOutgoingDestinationLease>> {
    let key = dest.destination_key();
    outgoing_destination_leases::table
        .find(key)
        .select(DbOutgoingDestinationLease::as_select())
        .first(&mut crate::db())
        .await
        .optional()
        .map_err(Into::into)
}

/// Last sequence number whose EDUs were successfully delivered to `server`,
/// if a transaction containing EDUs has ever completed for it.
pub async fn get_edu_cursor(server: &ServerName) -> DataResult<Option<i64>> {
    outgoing_edu_cursors::table
        .filter(outgoing_edu_cursors::server_id.eq(server))
        .select(outgoing_edu_cursors::edu_sn)
        .first::<i64>(&mut crate::db())
        .await
        .optional()
        .map_err(Into::into)
}

/// Creates the first delivered-EDU cursor without changing an existing one.
///
/// Selective-presence wakeups use this to anchor a new destination immediately before
/// the presence row that caused the wakeup. A later successful transaction remains the
/// only operation allowed to advance an established cursor.
pub async fn initialize_edu_cursor(server: &ServerName, edu_sn: i64) -> DataResult<()> {
    let now = UnixMillis::now().get() as i64;
    diesel::insert_into(outgoing_edu_cursors::table)
        .values((
            outgoing_edu_cursors::server_id.eq(server),
            outgoing_edu_cursors::edu_sn.eq(edu_sn),
            outgoing_edu_cursors::updated_at.eq(now),
        ))
        .on_conflict(outgoing_edu_cursors::server_id)
        .do_nothing()
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

/// Record that EDUs up to `edu_sn` have been delivered to `server`. The
/// cursor never moves backwards, so concurrent instances cannot rewind each
/// other and cause duplicate selection windows.
pub async fn advance_edu_cursor(server: &ServerName, edu_sn: i64) -> DataResult<()> {
    let now = UnixMillis::now().get() as i64;
    diesel::insert_into(outgoing_edu_cursors::table)
        .values((
            outgoing_edu_cursors::server_id.eq(server),
            outgoing_edu_cursors::edu_sn.eq(edu_sn),
            outgoing_edu_cursors::updated_at.eq(now),
        ))
        .on_conflict(outgoing_edu_cursors::server_id)
        .do_update()
        .set((
            outgoing_edu_cursors::edu_sn.eq(diesel::dsl::sql::<diesel::sql_types::BigInt>(
                "GREATEST(outgoing_edu_cursors.edu_sn, excluded.edu_sn)",
            )),
            outgoing_edu_cursors::updated_at.eq(now),
        ))
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

/// Get all known federation destinations
pub async fn get_all_destinations() -> DataResult<Vec<OwnedServerName>> {
    let servers: Vec<OwnedServerName> = outgoing_requests::table
        .filter(outgoing_requests::server_id.is_not_null())
        .select(outgoing_requests::server_id)
        .distinct()
        .load::<Option<OwnedServerName>>(&mut crate::db())
        .await?
        .into_iter()
        .flatten()
        .collect();
    Ok(servers)
}

/// Check if a destination is known
pub async fn is_destination_known(server: &ServerName) -> DataResult<bool> {
    let query = outgoing_requests::table.filter(outgoing_requests::server_id.eq(server));
    Ok(diesel_exists!(query, &mut crate::db())?)
}

/// Get rooms shared with a destination
pub async fn get_destination_rooms(server: &ServerName) -> DataResult<Vec<OwnedRoomId>> {
    use crate::schema::room_joined_servers;
    let rooms: Vec<OwnedRoomId> = room_joined_servers::table
        .filter(room_joined_servers::server_id.eq(server))
        .select(room_joined_servers::room_id)
        .load(&mut crate::db())
        .await?;
    Ok(rooms)
}

/// Monotonically persist retry state (`GREATEST(existing_retry_count, prior_tries) + 1`)
/// for a destination and release `lease` if still owned by `lease.lease_token`.
///
/// Returns `Ok(None)` if `lease` was provided and another worker has already
/// preempted `lease.lease_token`, preventing stale workers from clobbering a
/// newer owner's state.
pub async fn persist_leased_retry_state(
    dest: OutgoingDestination<'_>,
    lease: Option<&DestinationLease>,
    prior_tries: u32,
) -> DataResult<Option<u32>> {
    let destination_key = dest.destination_key();
    crate::connect()
        .transaction::<_, crate::DataError, _>(async |conn| {
            let now_ms = diesel::sql_query(
                "SELECT (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint AS now_ms",
            )
            .get_result::<NowRow>(conn)
            .await?
            .now_ms;

            let existing_lease = outgoing_destination_leases::table
                .find(&destination_key)
                .for_update()
                .select(DbOutgoingDestinationLease::as_select())
                .first::<DbOutgoingDestinationLease>(conn)
                .await
                .optional()?;

            if let (Some(held), Some(row)) = (lease, &existing_lease)
                && row.lease_token != held.lease_token
            {
                return Ok(None);
            }

            let max_pending_retry: Option<i32> = match dest {
                OutgoingDestination::Normal(server_name) => {
                    outgoing_requests::table
                        .filter(outgoing_requests::kind.eq("normal"))
                        .filter(outgoing_requests::server_id.eq(server_name))
                        .filter(outgoing_requests::state.eq("pending"))
                        .select(diesel::dsl::max(outgoing_requests::retry_count))
                        .first(conn)
                        .await?
                }
                OutgoingDestination::Appservice(id) => {
                    outgoing_requests::table
                        .filter(outgoing_requests::kind.eq("appservice"))
                        .filter(outgoing_requests::appservice_id.eq(id))
                        .filter(outgoing_requests::state.eq("pending"))
                        .select(diesel::dsl::max(outgoing_requests::retry_count))
                        .first(conn)
                        .await?
                }
                OutgoingDestination::Push { user_id, pushkey } => {
                    outgoing_requests::table
                        .filter(outgoing_requests::kind.eq("push"))
                        .filter(outgoing_requests::user_id.eq(user_id))
                        .filter(outgoing_requests::pushkey.eq(pushkey))
                        .filter(outgoing_requests::state.eq("pending"))
                        .select(diesel::dsl::max(outgoing_requests::retry_count))
                        .first(conn)
                        .await?
                }
            };

            let lease_retries = existing_lease
                .as_ref()
                .map_or(0_u32, |row| row.retry_count.max(0) as u32);
            let req_retries = max_pending_retry.map_or(0_u32, |r| r.max(0) as u32);
            let next_tries = lease_retries
                .max(req_retries)
                .max(prior_tries)
                .saturating_add(1)
                .min(i32::MAX as u32);
            let next_i32 = next_tries as i32;

            let owner_id = lease
                .map(|l| l.owner_id.as_str())
                .or_else(|| existing_lease.as_ref().map(|r| r.owner_id.as_str()))
                .unwrap_or("retry-persist");
            let token = lease
                .map(|l| l.lease_token.clone())
                .or_else(|| existing_lease.as_ref().map(|r| r.lease_token.clone()))
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

            diesel::insert_into(outgoing_destination_leases::table)
                .values(DbOutgoingDestinationLease {
                    destination_key: destination_key.clone(),
                    owner_id: owner_id.to_owned(),
                    lease_token: token,
                    lease_until: 0,
                    retry_count: next_i32,
                    last_failed_at: Some(now_ms),
                    updated_at: now_ms,
                })
                .on_conflict(outgoing_destination_leases::destination_key)
                .do_update()
                .set((
                    outgoing_destination_leases::lease_until.eq(0_i64),
                    outgoing_destination_leases::retry_count.eq(next_i32),
                    outgoing_destination_leases::last_failed_at.eq(Some(now_ms)),
                    outgoing_destination_leases::updated_at.eq(now_ms),
                ))
                .execute(conn)
                .await?;

            match dest {
                OutgoingDestination::Normal(server_name) => {
                    diesel::update(
                        outgoing_requests::table
                            .filter(outgoing_requests::kind.eq("normal"))
                            .filter(outgoing_requests::server_id.eq(server_name))
                            .filter(outgoing_requests::state.eq("pending")),
                    )
                    .set((
                        outgoing_requests::retry_count.eq(next_i32),
                        outgoing_requests::last_failed_at.eq(Some(now_ms)),
                    ))
                    .execute(conn)
                    .await?;
                }
                OutgoingDestination::Appservice(id) => {
                    diesel::update(
                        outgoing_requests::table
                            .filter(outgoing_requests::kind.eq("appservice"))
                            .filter(outgoing_requests::appservice_id.eq(id))
                            .filter(outgoing_requests::state.eq("pending")),
                    )
                    .set((
                        outgoing_requests::retry_count.eq(next_i32),
                        outgoing_requests::last_failed_at.eq(Some(now_ms)),
                    ))
                    .execute(conn)
                    .await?;
                }
                OutgoingDestination::Push { user_id, pushkey } => {
                    diesel::update(
                        outgoing_requests::table
                            .filter(outgoing_requests::kind.eq("push"))
                            .filter(outgoing_requests::user_id.eq(user_id))
                            .filter(outgoing_requests::pushkey.eq(pushkey))
                            .filter(outgoing_requests::state.eq("pending")),
                    )
                    .set((
                        outgoing_requests::retry_count.eq(next_i32),
                        outgoing_requests::last_failed_at.eq(Some(now_ms)),
                    ))
                    .execute(conn)
                    .await?;
                }
            }

            Ok(Some(next_tries))
        })
        .await
}

/// Persist retry state monotonically for the active outgoing requests and
/// destination lease so all instances respect the same backoff window.
pub async fn persist_retry_state(
    dest: OutgoingDestination<'_>,
    prior_tries: u32,
) -> DataResult<u32> {
    Ok(persist_leased_retry_state(dest, None, prior_tries)
        .await?
        .unwrap_or_else(|| prior_tries.saturating_add(1)))
}

/// Reset retry timings for any `OutgoingDestination` across both
/// `outgoing_destination_leases` and `outgoing_requests`.
pub async fn reset_outgoing_destination_retry(dest: OutgoingDestination<'_>) -> DataResult<()> {
    let destination_key = dest.destination_key();
    crate::connect()
        .transaction::<_, crate::DataError, _>(async |conn| {
            let now_ms = diesel::sql_query(
                "SELECT (floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint AS now_ms",
            )
            .get_result::<NowRow>(conn)
            .await?
            .now_ms;

            diesel::update(outgoing_destination_leases::table.find(&destination_key))
                .set((
                    outgoing_destination_leases::retry_count.eq(0),
                    outgoing_destination_leases::last_failed_at.eq(None::<i64>),
                    outgoing_destination_leases::updated_at.eq(now_ms),
                ))
                .execute(conn)
                .await?;

            match dest {
                OutgoingDestination::Normal(server) => {
                    diesel::update(
                        outgoing_requests::table
                            .filter(outgoing_requests::kind.eq("normal"))
                            .filter(outgoing_requests::server_id.eq(server.as_str())),
                    )
                    .set((
                        outgoing_requests::retry_count.eq(0),
                        outgoing_requests::last_failed_at.eq(None::<i64>),
                    ))
                    .execute(conn)
                    .await?;
                }
                OutgoingDestination::Appservice(id) => {
                    diesel::update(
                        outgoing_requests::table
                            .filter(outgoing_requests::kind.eq("appservice"))
                            .filter(outgoing_requests::appservice_id.eq(id)),
                    )
                    .set((
                        outgoing_requests::retry_count.eq(0),
                        outgoing_requests::last_failed_at.eq(None::<i64>),
                    ))
                    .execute(conn)
                    .await?;
                }
                OutgoingDestination::Push { user_id, pushkey } => {
                    diesel::update(
                        outgoing_requests::table
                            .filter(outgoing_requests::kind.eq("push"))
                            .filter(outgoing_requests::user_id.eq(user_id.as_str()))
                            .filter(outgoing_requests::pushkey.eq(pushkey)),
                    )
                    .set((
                        outgoing_requests::retry_count.eq(0),
                        outgoing_requests::last_failed_at.eq(None::<i64>),
                    ))
                    .execute(conn)
                    .await?;
                }
            }

            Ok(())
        })
        .await
}

/// Reset retry timings for a federation destination.
pub async fn reset_destination_retry(server: &ServerName) -> DataResult<()> {
    reset_outgoing_destination_retry(OutgoingDestination::Normal(server)).await
}
