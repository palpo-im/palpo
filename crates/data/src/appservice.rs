use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use serde::{Deserialize, Serialize};

use crate::DataResult;
use crate::core::appservice::Registration;
use crate::core::serde::JsonValue;
use crate::schema::*;

static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn registration_generation() -> u64 {
    AtomicU64::load(&GENERATION, Ordering::Acquire)
}

pub fn invalidate_registrations() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

#[derive(Identifiable, Queryable, Insertable, Serialize, Deserialize, Clone)]
#[diesel(table_name = appservice_registrations)]
pub struct DbRegistration {
    /// A unique, user - defined ID of the application service which will never change.
    pub id: String,

    /// The URL for the application service.
    ///
    /// Optionally set to `null` if no traffic is required.
    pub url: Option<String>,

    /// A unique token for application services to use to authenticate requests to HomeServers.
    pub as_token: String,

    /// A unique token for HomeServers to use to authenticate requests to application services.
    pub hs_token: String,

    /// The localpart of the user associated with the application service.
    pub sender_localpart: String,

    /// A list of users, aliases and rooms namespaces that the application service controls.
    pub namespaces: JsonValue,

    /// Whether requests from masqueraded users are rate-limited.
    ///
    /// The sender is excluded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limited: Option<bool>,

    /// The external protocols which the application service provides (e.g. IRC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocols: Option<JsonValue>,

    /// Whether the application service wants to receive ephemeral data.
    ///
    /// Defaults to `false`.
    pub receive_ephemeral: bool,

    /// Whether the application service wants to do device management, as part of MSC4190.
    ///
    /// Defaults to `false`
    #[serde(default, rename = "io.element.msc4190")]
    pub device_management: bool,

    /// Whether this appservice is administratively disabled.
    ///
    /// Disabled appservices are loaded but not returned by the enabled list, so
    /// they neither receive events nor authenticate requests.
    #[serde(default)]
    pub disabled: bool,
}

// Custom Debug implementation to prevent leaking as_token and hs_token
impl fmt::Debug for DbRegistration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbRegistration")
            .field("id", &self.id)
            .field("url", &self.url)
            .field("as_token", &"[REDACTED]")
            .field("hs_token", &"[REDACTED]")
            .field("sender_localpart", &self.sender_localpart)
            .field("namespaces", &self.namespaces)
            .field("rate_limited", &self.rate_limited)
            .field("protocols", &self.protocols)
            .field("receive_ephemeral", &self.receive_ephemeral)
            .field("device_management", &self.device_management)
            .field("disabled", &self.disabled)
            .finish()
    }
}

impl From<Registration> for DbRegistration {
    fn from(value: Registration) -> Self {
        let Registration {
            id,
            url,
            as_token,
            hs_token,
            sender_localpart,
            namespaces,
            rate_limited,
            protocols,
            receive_ephemeral,
            device_management,
        } = value;
        Self {
            id,
            url,
            as_token,
            hs_token,
            sender_localpart,
            namespaces: serde_json::to_value(namespaces).unwrap_or_default(),
            rate_limited,
            protocols: protocols
                .map(|protocols| serde_json::to_value(protocols).unwrap_or_default()),
            receive_ephemeral,
            device_management,
            disabled: false,
        }
    }
}
impl TryFrom<DbRegistration> for Registration {
    type Error = serde_json::Error;

    fn try_from(value: DbRegistration) -> Result<Self, Self::Error> {
        let DbRegistration {
            id,
            url,
            as_token,
            hs_token,
            sender_localpart,
            namespaces,
            rate_limited,
            protocols,
            receive_ephemeral,
            device_management,
            disabled: _,
        } = value;
        let protocols = if let Some(protocols) = protocols {
            serde_json::from_value(protocols)?
        } else {
            None
        };
        Ok(Self {
            id,
            url,
            as_token,
            hs_token,
            sender_localpart,
            namespaces: serde_json::from_value(namespaces)?,
            rate_limited,
            protocols,
            receive_ephemeral,
            device_management,
        })
    }
}

/// Insert a new appservice registration, hashing `as_token` at rest while
/// preserving `hs_token` intact for outbound homeserver-to-appservice requests.
pub async fn insert_registration(registration: &DbRegistration) -> DataResult<()> {
    let mut to_store = registration.clone();
    if !to_store
        .as_token
        .starts_with(crate::user::SECRET_TOKEN_HASH_PREFIX)
    {
        to_store.as_token = crate::user::hash_secret_token(&to_store.as_token);
    }
    diesel::insert_into(appservice_registrations::table)
        .values(&to_store)
        .execute(&mut crate::db())
        .await?;
    invalidate_registrations();
    Ok(())
}

/// Delete an appservice registration by id.
pub async fn delete_registration(id: &str) -> DataResult<()> {
    diesel::delete(appservice_registrations::table.find(id))
        .execute(&mut crate::db())
        .await?;
    invalidate_registrations();
    Ok(())
}

/// Set the `disabled` flag on an appservice. Returns true if a row was updated.
pub async fn set_disabled(id: &str, disabled: bool) -> DataResult<bool> {
    let affected = diesel::update(appservice_registrations::table.find(id))
        .set(appservice_registrations::disabled.eq(disabled))
        .execute(&mut crate::db())
        .await?;
    if affected > 0 {
        invalidate_registrations();
    }
    Ok(affected > 0)
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateUrlResult {
    Updated,
    NotFound,
    Mismatch,
}

/// Change only the URL when it still equals the caller's exact observed value.
/// The row lock keeps missing/mismatch detection consistent with concurrent
/// updates or deletion, and the SQL predicate also enforces the comparison.
pub async fn update_url_if_unchanged(
    id: &str,
    expected_url: Option<&str>,
    url: &str,
) -> DataResult<UpdateUrlResult> {
    let mut conn = crate::db();
    let result = conn
        .transaction::<_, crate::DataError, _>(async |conn| {
            let existing = appservice_registrations::table
                .find(id)
                .select(appservice_registrations::url)
                .for_update()
                .first::<Option<String>>(conn)
                .await
                .optional()?;
            let Some(current_url) = existing else {
                return Ok(UpdateUrlResult::NotFound);
            };
            if current_url.as_deref() != expected_url {
                return Ok(UpdateUrlResult::Mismatch);
            }
            diesel::update(
                appservice_registrations::table
                    .find(id)
                    .filter(appservice_registrations::url.is_not_distinct_from(expected_url)),
            )
            .set(appservice_registrations::url.eq(url))
            .execute(conn)
            .await?;
            Ok(UpdateUrlResult::Updated)
        })
        .await?;
    if result == UpdateUrlResult::Updated {
        invalidate_registrations();
    }
    Ok(result)
}

/// Load every registration, including administratively disabled ones.
pub async fn all_registrations() -> DataResult<Vec<DbRegistration>> {
    appservice_registrations::table
        .load::<DbRegistration>(&mut crate::db())
        .await
        .map_err(Into::into)
}

/// Load only enabled (not administratively disabled) registrations.
pub async fn enabled_registrations() -> DataResult<Vec<DbRegistration>> {
    appservice_registrations::table
        .filter(appservice_registrations::disabled.eq(false))
        .load::<DbRegistration>(&mut crate::db())
        .await
        .map_err(Into::into)
}

/// Fetch a single registration by id.
pub async fn find_registration(id: &str) -> DataResult<Option<DbRegistration>> {
    appservice_registrations::table
        .find(id)
        .first::<DbRegistration>(&mut crate::db())
        .await
        .optional()
        .map_err(Into::into)
}
