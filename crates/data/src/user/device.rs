use diesel::prelude::*;
use diesel_async::AsyncPgConnection;
use horme::{OptionalExtension as _, RunQueryDsl};

use crate::core::client::device::Device;
use crate::core::events::AnyToDeviceEvent;
use crate::core::identifiers::*;
use crate::core::serde::{JsonValue, RawJson};
use crate::core::{MatrixError, Seqnum, UnixMillis};
use crate::schema::*;
use crate::user::{NewDbAccessToken, NewDbRefreshToken};
use crate::{DataError, DataResult, connect};

#[derive(Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = user_devices)]
pub struct DbUserDevice {
    pub id: i64,

    pub user_id: OwnedUserId,

    pub device_id: OwnedDeviceId,

    /// Public display name of the device.
    pub display_name: Option<String>,

    pub user_agent: Option<String>,

    pub is_hidden: bool,
    /// Most recently seen IP address of the session.
    pub last_seen_ip: Option<String>,

    /// Unix timestamp that the session was last active.
    pub last_seen_at: Option<UnixMillis>,
    pub created_at: UnixMillis,
}
#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = user_devices)]
pub struct NewDbUserDevice {
    pub user_id: OwnedUserId,

    pub device_id: OwnedDeviceId,

    /// Public display name of the device.
    pub display_name: Option<String>,

    pub user_agent: Option<String>,

    pub is_hidden: bool,
    /// Most recently seen IP address of the session.
    pub last_seen_ip: Option<String>,

    /// Unix timestamp that the session was last active.
    pub last_seen_at: Option<UnixMillis>,
    pub created_at: UnixMillis,
}

impl DbUserDevice {
    pub fn into_matrix_device(self) -> Device {
        let Self {
            device_id,
            display_name,
            last_seen_at,
            last_seen_ip,
            ..
        } = self;
        Device {
            device_id,
            display_name,
            last_seen_ip,
            last_seen_ts: last_seen_at,
        }
    }
}

#[derive(Identifiable, Queryable, Debug, Clone)]
#[diesel(table_name = device_inboxes)]
pub struct DbDeviceInbox {
    pub id: i64,

    pub user_id: OwnedUserId,
    pub device_id: OwnedDeviceId,
    pub json_data: JsonValue,
    pub occur_sn: i64,
    pub created_at: i64,
}
#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = device_inboxes)]
pub struct NewDbDeviceInbox {
    pub user_id: OwnedUserId,
    pub device_id: OwnedDeviceId,
    pub json_data: JsonValue,
    pub created_at: i64,
}

const INBOX_STREAM_LOCK_NAMESPACE: i64 = 1_346_456_656;
const INBOX_BATCH_STREAM_LOCK_NAMESPACE: i32 = 1_346_456_656;

/// Fence a large atomic delivery with one lock in the separate two-integer
/// advisory-key space. All shared-database instances must adopt the shared
/// fence below before enabling large batches during a coordinated upgrade.
pub async fn lock_inbox_batch_stream(conn: &mut AsyncPgConnection) -> horme::Result<()> {
    diesel::sql_query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind::<diesel::sql_types::Integer, _>(INBOX_BATCH_STREAM_LOCK_NAMESPACE)
        .bind::<diesel::sql_types::Integer, _>(0)
        .execute(conn)
        .await?;
    Ok(())
}

fn inbox_stream_lock_key(user_id: &UserId, device_id: &DeviceId) -> String {
    // Length-prefix the user ID so opaque device IDs cannot make two pairs produce the
    // same input string even if they contain punctuation used by Matrix identifiers.
    format!("{}:{user_id}{device_id}", user_id.as_str().len())
}

// Serialize one inbox's sequence allocation with its sync snapshots across every Palpo process.
// PostgreSQL sequences advance before the surrounding transaction commits, so readers must
// take the same database-backed lock before publishing a cursor based on `occur_sn_seq`.
/// Lock one device inbox while allocating or snapshotting its stream position.
///
/// Public for the server's combined `/sync` snapshot, which must hold this lock together
/// with locks for other users of the shared `occur_sn_seq` before publishing a token.
pub async fn lock_inbox_stream(
    conn: &mut AsyncPgConnection,
    user_id: &UserId,
    device_id: &DeviceId,
) -> horme::Result<()> {
    // Shared fencing retains ordinary inbox concurrency while excluding a
    // large atomic batch before the reader captures the global sequence.
    diesel::sql_query("SELECT pg_advisory_xact_lock_shared($1, $2)")
        .bind::<diesel::sql_types::Integer, _>(INBOX_BATCH_STREAM_LOCK_NAMESPACE)
        .bind::<diesel::sql_types::Integer, _>(0)
        .execute(conn)
        .await?;
    diesel::sql_query("SELECT pg_advisory_xact_lock(hashtextextended($1, $2))")
        .bind::<diesel::sql_types::Text, _>(inbox_stream_lock_key(user_id, device_id))
        .bind::<diesel::sql_types::BigInt, _>(INBOX_STREAM_LOCK_NAMESPACE)
        .execute(conn)
        .await?;
    Ok(())
}

/// Read the global stream position after every earlier write to this inbox is committed.
pub async fn curr_sn_after_inbox_writes(
    user_id: &UserId,
    device_id: &DeviceId,
) -> DataResult<Seqnum> {
    let curr_sn = connect()
        .transaction::<_, horme::Error, _>(async |conn| {
            lock_inbox_stream(conn, user_id, device_id).await?;
            diesel::dsl::sql::<diesel::sql_types::BigInt>("SELECT last_value FROM occur_sn_seq")
                .get_result::<Seqnum>(conn)
                .await
        })
        .await?;

    Ok(curr_sn)
}

fn new_device_metadata(
    user_id: &UserId,
    device_id: &DeviceId,
    initial_device_display_name: Option<String>,
    last_seen_ip: Option<String>,
) -> NewDbUserDevice {
    let now = UnixMillis::now();
    NewDbUserDevice {
        user_id: user_id.to_owned(),
        device_id: device_id.to_owned(),
        display_name: initial_device_display_name,
        user_agent: None,
        is_hidden: false,
        last_seen_ip,
        last_seen_at: Some(now),
        created_at: now,
    }
}

/// Inserts only device metadata after the caller authorizes Appservice creation.
/// No ordinary user credential is issued. `None` means the scoped row exists.
pub async fn insert_device_metadata_if_missing(
    user_id: &UserId,
    device_id: &DeviceId,
    initial_device_display_name: Option<String>,
    last_seen_ip: Option<String>,
) -> DataResult<Option<DbUserDevice>> {
    let device = diesel::insert_into(user_devices::table)
        .values(new_device_metadata(
            user_id,
            device_id,
            initial_device_display_name,
            last_seen_ip,
        ))
        .on_conflict((user_devices::user_id, user_devices::device_id))
        .do_nothing()
        .get_result(&mut crate::db())
        .await
        .optional()?;
    if device.is_some() {
        super::access_token::advance_auth_generation();
    }
    Ok(device)
}

pub async fn create_device(
    user_id: &UserId,
    device_id: &DeviceId,
    token: &str,
    initial_device_display_name: Option<String>,
    last_seen_ip: Option<String>,
) -> DataResult<DbUserDevice> {
    let device = connect()
        .transaction::<_, DataError, _>(async |conn| {
            let device = diesel::insert_into(user_devices::table)
                .values(new_device_metadata(
                    user_id,
                    device_id,
                    initial_device_display_name,
                    last_seen_ip,
                ))
                .get_result(conn)
                .await?;
            diesel::insert_into(user_access_tokens::table)
                .values(NewDbAccessToken::new(
                    user_id.to_owned(),
                    device_id.to_owned(),
                    token.to_owned(),
                    None,
                ))
                .execute(conn)
                .await?;
            Ok(device)
        })
        .await?;
    super::access_token::invalidate_user(user_id);
    Ok(device)
}

pub async fn get_device(user_id: &UserId, device_id: &DeviceId) -> DataResult<DbUserDevice> {
    user_devices::table
        .filter(user_devices::user_id.eq(user_id))
        .filter(user_devices::device_id.eq(device_id))
        .first::<DbUserDevice>(&mut crate::db())
        .await
        .map_err(Into::into)
}

#[derive(AsChangeset, Default, Debug)]
#[diesel(table_name = user_devices)]
struct DbUserDeviceChanges {
    display_name: Option<Option<String>>,
    user_agent: Option<Option<String>>,
    last_seen_ip: Option<Option<String>>,
    last_seen_at: Option<Option<UnixMillis>>,
}

pub struct DeviceUpdate {
    pub display_name: Option<Option<String>>,
    pub user_agent: Option<Option<String>>,
    pub last_seen_ip: Option<Option<String>>,
    pub last_seen_at: Option<Option<UnixMillis>>,
}

impl From<DeviceUpdate> for DbUserDeviceChanges {
    fn from(value: DeviceUpdate) -> Self {
        Self {
            display_name: value.display_name,
            user_agent: value.user_agent,
            last_seen_ip: value.last_seen_ip,
            last_seen_at: value.last_seen_at,
        }
    }
}

pub async fn update_device(
    user_id: &UserId,
    device_id: &DeviceId,
    update: DeviceUpdate,
) -> DataResult<DbUserDevice> {
    let changes: DbUserDeviceChanges = update.into();
    diesel::update(
        user_devices::table
            .filter(user_devices::user_id.eq(user_id))
            .filter(user_devices::device_id.eq(device_id)),
    )
    .set(changes)
    .get_result::<DbUserDevice>(&mut crate::db())
    .await
    .map_err(Into::into)
}

/// Updates the exact owner's device, preserving the name when omitted.
pub async fn update_device_metadata_if_present(
    user_id: &UserId,
    device_id: &DeviceId,
    display_name: Option<&str>,
    remote_ip: &str,
) -> DataResult<Option<DbUserDevice>> {
    let changes = DeviceUpdate {
        display_name: display_name.map(|name| Some(name.to_owned())),
        last_seen_ip: Some(Some(remote_ip.to_owned())),
        last_seen_at: Some(Some(UnixMillis::now())),
        user_agent: None,
    };
    match update_device(user_id, device_id, changes).await {
        Ok(device) => Ok(Some(device)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error),
    }
}

pub async fn get_devices(user_id: &UserId) -> DataResult<Vec<DbUserDevice>> {
    user_devices::table
        .filter(user_devices::user_id.eq(user_id))
        .load::<DbUserDevice>(&mut crate::db())
        .await
        .map_err(Into::into)
}

pub async fn is_device_exists(user_id: &UserId, device_id: &DeviceId) -> DataResult<bool> {
    let query = user_devices::table
        .filter(user_devices::user_id.eq(user_id))
        .filter(user_devices::device_id.eq(device_id));
    diesel_exists!(query, &mut crate::db()).map_err(Into::into)
}

pub async fn remove_device(user_id: &UserId, device_id: &DeviceId) -> DataResult<()> {
    // Evict both before revocation and after commit/rollback.
    super::access_token::invalidate_user(user_id);
    let result = connect()
        .transaction::<_, DataError, _>(async |conn| {
            remove_device_on_connection(conn, user_id, device_id).await
        })
        .await;
    super::access_token::invalidate_user(user_id);
    result
}

async fn remove_device_on_connection(
    conn: &mut AsyncPgConnection,
    user_id: &UserId,
    device_id: &DeviceId,
) -> DataResult<()> {
    let count = diesel::delete(
        user_devices::table
            .filter(user_devices::user_id.eq(user_id))
            .filter(user_devices::device_id.eq(device_id)),
    )
    .execute(conn)
    .await?;
    if count == 0 {
        if diesel_exists!(
            user_devices::table.filter(user_devices::device_id.eq(device_id)),
            conn
        )? {
            return Err(MatrixError::forbidden("Device not owned by user.", None).into());
        } else {
            return Err(MatrixError::not_found("Device not found.").into());
        }
    }

    diesel::delete(
        user_access_tokens::table
            .filter(user_access_tokens::user_id.eq(user_id))
            .filter(user_access_tokens::device_id.eq(device_id)),
    )
    .execute(conn)
    .await?;
    diesel::delete(
        user_refresh_tokens::table
            .filter(user_refresh_tokens::user_id.eq(user_id))
            .filter(user_refresh_tokens::device_id.eq(device_id)),
    )
    .execute(conn)
    .await?;
    super::key::delete_device_key_material_on_connection(conn, user_id, device_id).await?;
    diesel::delete(
        device_inboxes::table
            .filter(device_inboxes::user_id.eq(user_id))
            .filter(device_inboxes::device_id.eq(device_id)),
    )
    .execute(conn)
    .await?;
    diesel::delete(
        user_pushers::table
            .filter(user_pushers::user_id.eq(user_id))
            .filter(user_pushers::device_id.eq(device_id)),
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Revoke the complete target set before any best-effort queue wakeup can fail.
/// Local device-list markers and federation deletion EDUs are durable in the same
/// transaction, so a lost wakeup or restart cannot lose the deletion intent.
pub async fn remove_other_devices(
    user_id: &UserId,
    keep_device: &DeviceId,
    joined_rooms: &[OwnedRoomId],
    remote_servers: &[OwnedServerName],
) -> DataResult<Vec<OwnedDeviceId>> {
    remove_devices_matching(
        user_id,
        DeviceSelection::Except(keep_device),
        joined_rooms,
        remote_servers,
    )
    .await
}

pub enum DeviceSelection<'a> {
    /// Preserve ownership and missing-device errors for client and single-device requests.
    Required(&'a [OwnedDeviceId]),
    /// Administrative reconciliation tolerates devices that are already gone.
    Existing(&'a [OwnedDeviceId]),
    Except(&'a DeviceId),
}

/// Revoke the selected devices and publish their deletion markers as a single change.
pub async fn remove_devices_matching(
    user_id: &UserId,
    selection: DeviceSelection<'_>,
    joined_rooms: &[OwnedRoomId],
    remote_servers: &[OwnedServerName],
) -> DataResult<Vec<OwnedDeviceId>> {
    super::access_token::invalidate_user(user_id);
    let result = connect()
        .transaction::<_, DataError, _>(async |conn| {
            super::key::lock_key_change_user(conn, user_id).await?;
            let device_ids = match selection {
                DeviceSelection::Required(selected) => {
                    // The scoped DELETE below checks each owner inside this transaction.
                    // Visit each ID once in a stable order, including missing IDs.
                    let mut ids = selected.to_vec();
                    ids.sort_unstable();
                    ids.dedup();
                    ids
                }
                DeviceSelection::Existing(selected) => {
                    user_devices::table
                        .filter(user_devices::user_id.eq(user_id))
                        .filter(user_devices::device_id.eq_any(selected))
                        .order_by(user_devices::device_id.asc())
                        .select(user_devices::device_id)
                        .for_update()
                        .load::<OwnedDeviceId>(conn)
                        .await?
                }
                DeviceSelection::Except(keep_device) => {
                    user_devices::table
                        .filter(user_devices::user_id.eq(user_id))
                        .filter(user_devices::device_id.ne(keep_device))
                        .order_by(user_devices::device_id.asc())
                        .select(user_devices::device_id)
                        .for_update()
                        .load::<OwnedDeviceId>(conn)
                        .await?
                }
            };
            for device_id in &device_ids {
                remove_device_on_connection(conn, user_id, device_id).await?;
            }
            if device_ids.is_empty() {
                return Ok(device_ids);
            }
            super::key::lock_key_change_stream(conn).await?;
            let changed_at = UnixMillis::now();
            let occur_sn =
                diesel::dsl::sql::<diesel::sql_types::BigInt>("SELECT nextval('occur_sn_seq')")
                    .get_result::<i64>(conn)
                    .await?;
            for room in joined_rooms.iter().map(Some).chain(std::iter::once(None)) {
                let mut previous = e2e_key_changes::table
                    .filter(e2e_key_changes::user_id.eq(user_id))
                    .into_boxed();
                previous = match room {
                    Some(room) => previous.filter(e2e_key_changes::room_id.eq(room)),
                    None => previous.filter(e2e_key_changes::room_id.is_null()),
                };
                let ids = previous
                    .select(e2e_key_changes::id)
                    .load::<i64>(conn)
                    .await?;
                diesel::delete(e2e_key_changes::table.filter(e2e_key_changes::id.eq_any(ids)))
                    .execute(conn)
                    .await?;
                diesel::insert_into(e2e_key_changes::table)
                    .values(super::NewDbKeyChange {
                        user_id: user_id.to_owned(),
                        room_id: room.cloned(),
                        occur_sn,
                        changed_at,
                    })
                    .execute(conn)
                    .await?;
            }
            for device_id in &device_ids {
                let stream_id =
                    diesel::dsl::sql::<diesel::sql_types::BigInt>("SELECT nextval('occur_sn_seq')")
                        .get_result::<i64>(conn)
                        .await?;
                diesel::insert_into(device_streams::table)
                    .values((
                        device_streams::id.eq(stream_id),
                        device_streams::user_id.eq(user_id),
                        device_streams::device_id.eq(device_id),
                    ))
                    .execute(conn)
                    .await?;
                let mut update = crate::core::device::DeviceListUpdateContent::new(
                    user_id.to_owned(),
                    device_id.clone(),
                    stream_id as u64,
                );
                update.deleted = Some(true);
                let edu = crate::core::federation::transaction::Edu::DeviceListUpdate(update);
                let bytes = serde_json::to_vec(&edu)?;
                for server in remote_servers {
                    diesel::insert_into(outgoing_requests::table)
                        .values(crate::sending::NewDbOutgoingRequest {
                            kind: "normal".into(),
                            appservice_id: None,
                            user_id: None,
                            pushkey: None,
                            server_id: Some(server.clone()),
                            pdu_id: None,
                            edu_json: Some(bytes.clone()),
                        })
                        .execute(conn)
                        .await?;
                }
            }
            Ok(device_ids)
        })
        .await;
    super::access_token::invalidate_user(user_id);
    result
}

pub async fn set_refresh_token(
    user_id: &UserId,
    device_id: &DeviceId,
    token: &str,
    expires_at: u64,
    ultimate_session_expires_at: u64,
) -> DataResult<i64> {
    connect()
        .transaction::<_, DataError, _>(async |conn| {
            replace_refresh_token_on(
                conn,
                user_id,
                device_id,
                token,
                expires_at,
                ultimate_session_expires_at,
            )
            .await
        })
        .await
}

async fn replace_refresh_token_on(
    conn: &mut AsyncPgConnection,
    user_id: &UserId,
    device_id: &DeviceId,
    token: &str,
    expires_at: u64,
    ultimate_session_expires_at: u64,
) -> DataResult<i64> {
    delete_refresh_tokens_on(conn, user_id, device_id).await?;
    Ok(diesel::insert_into(user_refresh_tokens::table)
        .values(NewDbRefreshToken::new(
            user_id.to_owned(),
            device_id.to_owned(),
            token.to_owned(),
            expires_at as i64,
            ultimate_session_expires_at as i64,
        ))
        .returning(user_refresh_tokens::id)
        .get_result(conn)
        .await?)
}

/// Lifetimes are in milliseconds, measured once the login has acquired its locks.
pub struct LoginRefresh<'a> {
    pub token: &'a str,
    pub access_token_ttl: u64,
    pub refresh_token_ttl: u64,
    pub session_ttl: u64,
}

/// Issue a complete local session, preserving the metadata of an existing device.
/// Returns the access token deadline, or None for a non-refreshable session.
pub async fn issue_session(
    user_id: &UserId,
    device_id: &DeviceId,
    token: &str,
    initial_device_display_name: Option<String>,
    last_seen_ip: Option<String>,
    refresh: Option<LoginRefresh<'_>>,
) -> DataResult<Option<UnixMillis>> {
    use diesel::upsert::excluded;

    let result = connect()
        .transaction::<_, DataError, _>(async |conn| {
            // Match refresh rotation: account, device, refresh token, access token.
            users::table
                .find(user_id)
                .for_update()
                .first::<super::DbUser>(conn)
                .await
                .optional()?
                .ok_or_else(|| MatrixError::forbidden("User not found.", None))?
                .ensure_account_usable()?;
            let inserted = diesel::insert_into(user_devices::table)
                .values(new_device_metadata(
                    user_id,
                    device_id,
                    initial_device_display_name,
                    last_seen_ip,
                ))
                .on_conflict((user_devices::user_id, user_devices::device_id))
                .do_nothing()
                .execute(conn)
                .await?;
            if inserted == 0 {
                user_devices::table
                    .filter(user_devices::user_id.eq(user_id))
                    .filter(user_devices::device_id.eq(device_id))
                    .select(user_devices::id)
                    .for_update()
                    .first::<i64>(conn)
                    .await?;
            }

            super::access_token::invalidate_user(user_id);
            let (refresh_id, expires_at) = if let Some(refresh) = refresh {
                let now = UnixMillis::now().get();
                let limit = now.saturating_add(refresh.session_ttl).min(i64::MAX as u64);
                let refresh_id = replace_refresh_token_on(
                    conn,
                    user_id,
                    device_id,
                    refresh.token,
                    now.saturating_add(refresh.refresh_token_ttl).min(limit),
                    limit,
                )
                .await?;
                let expiry = UnixMillis(now.saturating_add(refresh.access_token_ttl).min(limit));
                (Some(refresh_id), Some(expiry))
            } else {
                delete_refresh_tokens_on(conn, user_id, device_id).await?;
                (None, None)
            };
            let mut access = NewDbAccessToken::new(
                user_id.to_owned(),
                device_id.to_owned(),
                token.to_owned(),
                refresh_id,
            );
            access.expires_at = expires_at;
            diesel::insert_into(user_access_tokens::table)
                .values(access)
                .on_conflict((user_access_tokens::user_id, user_access_tokens::device_id))
                .do_update()
                .set((
                    user_access_tokens::token.eq(excluded(user_access_tokens::token)),
                    user_access_tokens::refresh_token_id.eq(refresh_id),
                    user_access_tokens::expires_at.eq(expires_at),
                    user_access_tokens::created_at.eq(excluded(user_access_tokens::created_at)),
                    user_access_tokens::is_used.eq(false),
                    user_access_tokens::last_validated.eq(None::<UnixMillis>),
                    user_access_tokens::puppets_user_id.eq(None::<OwnedUserId>),
                ))
                .execute(conn)
                .await?;
            Ok(expires_at)
        })
        .await;
    // Evict any old credentials cached while the transaction was in progress.
    super::access_token::invalidate_user(user_id);
    result
}

/// Delegated logins retire both local credentials, even for an external-only device.
pub async fn clear_local_session(user_id: &UserId, device_id: &DeviceId) -> DataResult<()> {
    let result = connect()
        .transaction::<_, DataError, _>(async |conn| {
            users::table
                .find(user_id)
                .select(users::id)
                .for_update()
                .first::<OwnedUserId>(conn)
                .await
                .optional()?;
            super::access_token::invalidate_user(user_id);
            diesel::delete(
                user_access_tokens::table
                    .filter(user_access_tokens::user_id.eq(user_id))
                    .filter(user_access_tokens::device_id.eq(device_id)),
            )
            .execute(conn)
            .await?;
            delete_refresh_tokens_on(conn, user_id, device_id).await
        })
        .await;
    super::access_token::invalidate_user(user_id);
    result
}

async fn delete_refresh_tokens_on(
    conn: &mut AsyncPgConnection,
    user_id: &UserId,
    device_id: &DeviceId,
) -> DataResult<()> {
    diesel::delete(
        user_refresh_tokens::table
            .filter(user_refresh_tokens::user_id.eq(user_id))
            .filter(user_refresh_tokens::device_id.eq(device_id)),
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Bound the shared sync window at the last message actually included in this batch.
/// Every stream in the response must use this boundary, so echoing next_batch cannot
/// acknowledge or skip an inbox message omitted by the count limit.
pub async fn sync_to_device_until(
    user_id: &UserId,
    device_id: &DeviceId,
    since_sn: Seqnum,
    until_sn: Seqnum,
    limit: usize,
    max_bytes: usize,
) -> DataResult<Seqnum> {
    if limit == 0 {
        return Err(DataError::public("to-device batch limit must be positive"));
    }
    #[derive(diesel::QueryableByName)]
    struct Boundary {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        until_sn: Seqnum,
    }
    // Compute the prefix in PostgreSQL without loading limit + 1 complete JSON
    // payloads into the process. A backlog of large messages must not amplify a
    // small response into hundreds of MiB of intermediate allocations. Stored JSON's
    // text encoding can retain spaces, so its UTF-8 byte length budgets the
    // compact JSON written by our inbox producers conservatively. Only the first over-budget
    // event is exempt, to guarantee progress.
    let boundary = diesel::sql_query(
        "WITH RECURSIVE batch(n,last_sn,bytes) AS (
            SELECT 0::bigint,$4::bigint,2::bigint
            UNION ALL
            SELECT b.n+1,i.occur_sn,b.bytes+octet_length(i.json_data::text)::bigint+CASE WHEN b.n>0 THEN 1 ELSE 0 END
            FROM batch b CROSS JOIN LATERAL (
                SELECT d.occur_sn,d.json_data
                FROM device_inboxes d
                WHERE d.user_id=$1 AND d.device_id=$2 AND d.occur_sn>=$3 AND d.occur_sn<=$4
                    AND (b.n=0 OR d.occur_sn>b.last_sn)
                ORDER BY d.occur_sn LIMIT 1
            ) i
            WHERE b.n<$5 AND (b.n=0 OR b.bytes+octet_length(i.json_data::text)::bigint+1<=$6)
        ), last AS (SELECT * FROM batch ORDER BY n DESC LIMIT 1)
        SELECT CASE WHEN last.n>0 AND EXISTS (
            SELECT 1 FROM device_inboxes d WHERE d.user_id=$1 AND d.device_id=$2
                AND d.occur_sn>last.last_sn AND d.occur_sn<=$4
        ) THEN last.last_sn ELSE $4 END AS until_sn FROM last",
    )
    .bind::<diesel::sql_types::Text, _>(user_id.as_str())
    .bind::<diesel::sql_types::Text, _>(device_id.as_str())
    .bind::<diesel::sql_types::BigInt, _>(since_sn)
    .bind::<diesel::sql_types::BigInt, _>(until_sn)
    .bind::<diesel::sql_types::BigInt, _>(i64::try_from(limit).unwrap_or(i64::MAX))
    .bind::<diesel::sql_types::BigInt, _>(i64::try_from(max_bytes).unwrap_or(i64::MAX))
    .get_result::<Boundary>(&mut crate::db())
    .await?;
    Ok(boundary.until_sn)
}

pub async fn get_to_device_events(
    user_id: &UserId,
    device_id: &DeviceId,
    since_sn: Option<Seqnum>,
    until_sn: Option<Seqnum>,
) -> DataResult<Vec<RawJson<AnyToDeviceEvent>>> {
    let mut query = device_inboxes::table
        .filter(device_inboxes::user_id.eq(user_id))
        .filter(device_inboxes::device_id.eq(device_id))
        .into_boxed();
    if let Some(since_sn) = since_sn {
        query = query.filter(device_inboxes::occur_sn.ge(since_sn));
    }
    if let Some(until_sn) = until_sn {
        query = query.filter(device_inboxes::occur_sn.lt(until_sn));
    }

    query
        .order(device_inboxes::occur_sn.asc())
        .load::<DbDeviceInbox>(&mut crate::db())
        .await?
        .into_iter()
        .map(|event| {
            serde_json::from_value(event.json_data.clone())
                .map_err(|_| DataError::public("Invalid JSON in device inbox"))
        })
        .collect::<DataResult<Vec<_>>>()
}

/// Reads a device's to-device messages in stream order, starting after `since_sn`.
///
/// Returns each message with its stream position so the caller can hand the client a
/// resume token. Unlike `/sync`, reading does not consume: MSC3814 requires that a
/// dehydrated device's messages survive being read, so that an interrupted rehydration can
/// be restarted by another device.
pub async fn to_device_events_from(
    user_id: &UserId,
    device_id: &DeviceId,
    since_sn: Option<Seqnum>,
    limit: usize,
) -> DataResult<(Vec<(Seqnum, RawJson<AnyToDeviceEvent>)>, bool)> {
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut rows = connect()
        .transaction::<_, horme::Error, _>(async |conn| {
            lock_inbox_stream(conn, user_id, device_id).await?;

            let mut query = device_inboxes::table
                .filter(device_inboxes::user_id.eq(user_id))
                .filter(device_inboxes::device_id.eq(device_id))
                .into_boxed();
            if let Some(since_sn) = since_sn {
                query = query.filter(device_inboxes::occur_sn.gt(since_sn));
            }

            query
                .order(device_inboxes::occur_sn.asc())
                .limit(fetch_limit)
                .load::<DbDeviceInbox>(conn)
                .await
        })
        .await?;
    let has_more = rows.len() > limit;
    rows.truncate(limit);

    let events = rows
        .into_iter()
        .map(|event| {
            serde_json::from_value(event.json_data)
                .map(|json| (event.occur_sn, json))
                .map_err(|_| DataError::public("Invalid JSON in device inbox"))
        })
        .collect::<DataResult<Vec<_>>>()?;

    Ok((events, has_more))
}

pub async fn add_to_device_event(
    sender: &UserId,
    target_user_id: &UserId,
    target_device_id: &DeviceId,
    event_type: &str,
    content: serde_json::Value,
) -> DataResult<()> {
    let mut json = serde_json::Map::new();
    json.insert("type".to_owned(), event_type.to_owned().into());
    json.insert("sender".to_owned(), sender.to_string().into());
    json.insert("content".to_owned(), content);

    let json_data = serde_json::to_value(&json)?;

    connect()
        .transaction::<_, horme::Error, _>(async |conn| {
            lock_inbox_stream(conn, target_user_id, target_device_id).await?;
            diesel::insert_into(device_inboxes::table)
                .values(NewDbDeviceInbox {
                    user_id: target_user_id.to_owned(),
                    device_id: target_device_id.to_owned(),
                    json_data,
                    created_at: UnixMillis::now().get() as i64,
                })
                .execute(conn)
                .await
        })
        .await?;

    Ok(())
}

pub async fn remove_to_device_events(
    user_id: &UserId,
    device_id: &DeviceId,
    until_sn: Seqnum,
) -> DataResult<()> {
    diesel::delete(
        device_inboxes::table
            .filter(device_inboxes::user_id.eq(user_id))
            .filter(device_inboxes::device_id.eq(device_id))
            .filter(device_inboxes::occur_sn.le(until_sn)),
    )
    .execute(&mut crate::db())
    .await?;
    Ok(())
}

pub async fn remove_all_to_device_events(user_id: &UserId, device_id: &DeviceId) -> DataResult<()> {
    diesel::delete(
        device_inboxes::table
            .filter(device_inboxes::user_id.eq(user_id))
            .filter(device_inboxes::device_id.eq(device_id)),
    )
    .execute(&mut crate::db())
    .await?;
    Ok(())
}

/// Remove an abandoned dehydrated inbox unless that ID belongs to a live device.
///
/// The table lock makes the existence check and purge atomic with every path that inserts a
/// `user_devices` row, including callers that do not use `create_device`.
pub async fn remove_to_device_events_unless_live(
    user_id: &UserId,
    device_id: &DeviceId,
) -> DataResult<()> {
    connect()
        .transaction::<_, horme::Error, _>(async |conn| {
            lock_inbox_stream(conn, user_id, device_id).await?;
            diesel::sql_query("LOCK TABLE user_devices IN SHARE ROW EXCLUSIVE MODE")
                .execute(conn)
                .await?;

            let is_live = diesel::select(diesel::dsl::exists(
                user_devices::table
                    .filter(user_devices::user_id.eq(user_id))
                    .filter(user_devices::device_id.eq(device_id)),
            ))
            .get_result::<bool>(conn)
            .await?;

            if !is_live {
                diesel::delete(
                    device_inboxes::table
                        .filter(device_inboxes::user_id.eq(user_id))
                        .filter(device_inboxes::device_id.eq(device_id)),
                )
                .execute(conn)
                .await?;
            }

            Ok(())
        })
        .await?;

    Ok(())
}

pub async fn remove_all_user_to_device_events(user_id: &UserId) -> DataResult<()> {
    diesel::delete(device_inboxes::table.filter(device_inboxes::user_id.eq(user_id)))
        .execute(&mut crate::db())
        .await?;
    Ok(())
}

#[cfg(test)]
mod inbox_stream_lock_tests {
    use super::inbox_stream_lock_key;
    use crate::core::{OwnedDeviceId, owned_user_id};

    #[test]
    fn lock_keys_are_scoped_to_the_exact_inbox() {
        let user = owned_user_id!("@alice:example.org");
        let other_user = owned_user_id!("@bob:example.org");
        let device = OwnedDeviceId::from("DEVICE");
        let other_device = OwnedDeviceId::from("OTHER");

        let key = inbox_stream_lock_key(&user, &device);
        assert_eq!(key, inbox_stream_lock_key(&user, &device));
        assert_ne!(key, inbox_stream_lock_key(&user, &other_device));
        assert_ne!(key, inbox_stream_lock_key(&other_user, &device));
    }
}
