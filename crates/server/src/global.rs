use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, OnceLock, RwLock};
use std::time::Instant;

use diesel::prelude::*;
use hickory_resolver::Resolver as HickoryResolver;
use hickory_resolver::config::*;
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use horme::RunQueryDsl;
#[cfg(feature = "openapi")]
use salvo::oapi::ToSchema;
use serde::Serialize;
use tokio::sync::{Semaphore, broadcast};

use crate::appservice::DbRegistration;
use crate::core::appservice::Registration;
use crate::core::identifiers::*;
use crate::core::serde::Base64;
use crate::core::{Seqnum, UnixMillis};
use crate::data::schema::*;
use crate::data::user::{NewDbUser, NewDbUserDevice};
use crate::data::{connect, diesel_exists};
use crate::utils::{MutexMap, MutexMapGuard, SeqnumQueue, SeqnumQueueFuture, SeqnumQueueGuard};
use crate::{AppResult, SigningKeys};

pub const MXC_LENGTH: usize = 32;
pub const DEVICE_ID_LENGTH: usize = 10;
pub const TOKEN_LENGTH: usize = 32;
pub const SESSION_ID_LENGTH: usize = 32;
pub const AUTO_GEN_PASSWORD_LENGTH: usize = 15;
pub const RANDOM_USER_ID_LENGTH: usize = 10;

pub const DEFAULT_DISCOVERY_CACHE_CAPACITY: usize = 8192;

/// Bounded insertion-ordered map with $O(1)$ amortized lookup, insertion, and
/// FIFO eviction of the oldest unrefreshed entry once `capacity` is reached.
#[derive(Clone, Debug)]
pub struct BoundedCache<K, V> {
    map: HashMap<K, (V, u64)>,
    order: VecDeque<(K, u64)>,
    next_generation: u64,
    capacity: usize,
}

impl<K, V> Default for BoundedCache<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> BoundedCache<K, V> {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_DISCOVERY_CACHE_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            next_generation: 0,
            capacity,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

impl<K: Eq + Hash, V> BoundedCache<K, V> {
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.map.contains_key(key)
    }

    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.map.get(key).map(|(value, _)| value)
    }

    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let removed = self.map.remove(key).map(|(value, _)| value);
        self.maybe_compact_order();
        removed
    }

    fn maybe_compact_order(&mut self) {
        let compact_threshold = self.capacity.saturating_mul(2).max(16);
        if self.order.len() > compact_threshold {
            self.order.retain(|(key, generation)| {
                self.map
                    .get(key)
                    .is_some_and(|(_, current_gen)| current_gen == generation)
            });
        }
    }
}

impl<K: Clone + Eq + Hash, V> BoundedCache<K, V> {
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if self.capacity == 0 {
            return None;
        }
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        let previous = self
            .map
            .insert(key.clone(), (value, generation))
            .map(|(old, _)| old);
        self.order.push_back((key, generation));

        while self.map.len() > self.capacity {
            let Some((oldest_key, oldest_gen)) = self.order.pop_front() else {
                break;
            };
            let should_evict = self
                .map
                .get(&oldest_key)
                .is_some_and(|(_, current_gen)| *current_gen == oldest_gen);
            if should_evict {
                self.map.remove(&oldest_key);
            }
        }
        self.maybe_compact_order();
        previous
    }
}

pub type TlsNameMap = BoundedCache<String, (Vec<IpAddr>, u16)>;
type RateLimitState = (Instant, u32); // Time if last failed try, number of failed tries

pub type RoomMutexMap = MutexMap<OwnedRoomId, ()>;
pub type RoomMutexGuard = MutexMapGuard<OwnedRoomId, ()>;

pub type LazyRwLock<T> = LazyLock<RwLock<T>>;
pub static TLS_NAME_OVERRIDE: LazyLock<Arc<RwLock<TlsNameMap>>> = LazyLock::new(Default::default);
pub static BAD_EVENT_RATE_LIMITER: LazyRwLock<HashMap<OwnedEventId, RateLimitState>> =
    LazyLock::new(Default::default);
pub static BAD_SIGNATURE_RATE_LIMITER: LazyRwLock<HashMap<Vec<String>, RateLimitState>> =
    LazyLock::new(Default::default);
pub static BAD_QUERY_RATE_LIMITER: LazyRwLock<HashMap<OwnedServerName, RateLimitState>> =
    LazyLock::new(Default::default);
pub static SERVER_NAME_RATE_LIMITER: LazyRwLock<HashMap<OwnedServerName, Arc<Semaphore>>> =
    LazyLock::new(Default::default);
pub static ROOM_ID_FEDERATION_HANDLE_TIME: LazyRwLock<
    HashMap<OwnedRoomId, (OwnedEventId, Instant)>,
> = LazyLock::new(Default::default);
pub static APPSERVICE_IN_ROOM_CACHE: LazyRwLock<HashMap<OwnedRoomId, HashMap<String, bool>>> =
    LazyRwLock::new(Default::default);
pub static ROTATE: LazyLock<RotationHandler> = LazyLock::new(Default::default);
pub static SHUTDOWN: AtomicBool = AtomicBool::new(false);
pub static SEQNUM_QUEUE: LazyLock<SeqnumQueue> = LazyLock::new(Default::default);

/// Handles "rotation" of long-polling requests. "Rotation" in this context is similar to "rotation"
/// of log files and the like.
///
/// This is utilized to have sync workers return early and release read locks on the database.
pub struct RotationHandler(broadcast::Sender<()>, broadcast::Receiver<()>);

#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Clone, Copy, Debug)]
pub struct EmptyObject {}

impl RotationHandler {
    pub fn new() -> Self {
        let (s, r) = broadcast::channel(1);
        Self(s, r)
    }

    pub fn watch(&self) -> impl Future<Output = ()> {
        let mut r = self.0.subscribe();

        async move {
            let _ = r.recv().await;
        }
    }

    pub fn fire(&self) {
        let _ = self.0.send(());
    }
}

impl Default for RotationHandler {
    fn default() -> Self {
        Self::new()
    }
}

pub fn queue_seqnum(sn: Seqnum) -> SeqnumQueueGuard {
    SEQNUM_QUEUE.push(sn)
}

pub fn seqnum_reach(sn: Seqnum) -> SeqnumQueueFuture {
    SEQNUM_QUEUE.reach(sn)
}

pub fn dns_resolver() -> &'static HickoryResolver<TokioRuntimeProvider> {
    static DNS_RESOLVER: OnceLock<HickoryResolver<TokioRuntimeProvider>> = OnceLock::new();
    DNS_RESOLVER.get_or_init(|| {
        HickoryResolver::builder_with_config(
            ResolverConfig::default(),
            TokioRuntimeProvider::default(),
        )
        .build()
        .expect("failed to build DNS resolver")
    })
}

static APPSERVICES: tokio::sync::OnceCell<Vec<Registration>> = tokio::sync::OnceCell::const_new();

pub async fn appservices() -> &'static Vec<Registration> {
    try_appservices()
        .await
        .expect("App Services initialization failed")
}

pub async fn try_appservices() -> AppResult<&'static Vec<Registration>> {
    APPSERVICES
        .get_or_try_init(|| prepare_appservices(crate::config::get(), None))
        .await
}

pub(crate) fn install_appservices(registrations: Vec<Registration>) -> AppResult<()> {
    APPSERVICES
        .set(registrations)
        .map_err(|_| crate::AppError::internal("App Services are already initialized"))
}

pub(crate) async fn prepare_appservices(
    conf: &crate::config::ServerConfig,
    database: Option<&crate::data::PreparedDatabase>,
) -> AppResult<Vec<Registration>> {
    use figment::Figment;
    use figment::providers::{Format, Toml};
    use serde_saphyr::figment::Yaml;
    let mut appservices = vec![];
    let Some(registration_dir) = conf.appservice_registration_dir.as_deref() else {
        return Ok(appservices);
    };
    tracing::info!("Appservice registration dir: {}", registration_dir);
    let mut exist_ids = HashSet::new();
    let Ok(entries) = std::fs::read_dir(registration_dir) else {
        return Ok(appservices);
    };

    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();

        if path.is_dir() {
            continue;
        }
        let Some(ext) = path.extension() else {
            continue;
        };
        let registration = match ext.to_str() {
            Some("yaml") | Some("yml") => match Figment::new()
                .merge(Yaml::file(&path))
                .extract::<Registration>()
            {
                Ok(registration) => registration,
                Err(e) => {
                    tracing::error!(
                        "It looks like your config `{}` is invalid. Error occurred: {e}",
                        path.display()
                    );
                    continue;
                }
            },
            Some("toml") => match Figment::new()
                .merge(Toml::file(&path))
                .extract::<Registration>()
            {
                Ok(registration) => registration,
                Err(e) => {
                    tracing::error!(
                        "It looks like your config `{}` is invalid. Error occurred: {e}",
                        path.display()
                    );
                    continue;
                }
            },
            _ => {
                continue;
            }
        };

        if exist_ids.contains(&registration.id) {
            tracing::error!("Duplicate appservice registration id: {}", registration.id);
            continue;
        }
        exist_ids.insert(registration.id.clone());
        appservices.push(registration.clone());

        // Ensure the appservice registration is in the database so that
        // event forwarding (via appservice::all()) can find it.
        let db_registration: DbRegistration = registration.clone().into();
        let user_id = OwnedUserId::try_from(format!(
            "@{}:{}",
            registration.sender_localpart, conf.server_name
        ))?;
        let mut conn = match database {
            Some(database) => database.connect(),
            None => connect(),
        };
        diesel::insert_into(appservice_registrations::table)
            .values(&db_registration)
            .on_conflict(appservice_registrations::id)
            .do_update()
            .set((
                appservice_registrations::url.eq(&db_registration.url),
                appservice_registrations::as_token.eq(&db_registration.as_token),
                appservice_registrations::hs_token.eq(&db_registration.hs_token),
                appservice_registrations::sender_localpart.eq(&db_registration.sender_localpart),
                appservice_registrations::namespaces.eq(&db_registration.namespaces),
                appservice_registrations::rate_limited.eq(&db_registration.rate_limited),
                appservice_registrations::protocols.eq(&db_registration.protocols),
                appservice_registrations::receive_ephemeral.eq(&db_registration.receive_ephemeral),
                appservice_registrations::device_management.eq(&db_registration.device_management),
            ))
            .execute(&mut conn)
            .await?;
        crate::data::appservice::invalidate_registrations();
        if !diesel_exists!(users::table.filter(users::id.eq(&user_id)), &mut conn)? {
            diesel::insert_into(users::table)
                .values(NewDbUser {
                    id: user_id.to_owned(),
                    ty: None,
                    is_admin: false,
                    is_guest: false,
                    is_local: true,
                    localpart: user_id.localpart().to_owned(),
                    server_name: user_id.server_name().to_owned(),
                    appservice_id: Some(registration.id.clone()),
                    created_at: UnixMillis::now(),
                })
                .execute(&mut conn)
                .await?;
        }

        if !diesel_exists!(
            user_devices::table.filter(user_devices::user_id.eq(&user_id)),
            &mut conn
        )? {
            diesel::insert_into(user_devices::table)
                .values(NewDbUserDevice {
                    user_id,
                    device_id: OwnedDeviceId::from("_"),
                    display_name: Some("[Default]".to_string()),
                    user_agent: None,
                    is_hidden: true,
                    last_seen_ip: None,
                    last_seen_at: None,
                    created_at: UnixMillis::now(),
                })
                .execute(&mut conn)
                .await?;
        }
    }
    Ok(appservices)
}

/// Filters the key map of multiple servers down to keys that should be accepted given the expiry
/// time, room version, and timestamp of the paramters
pub fn filter_keys_server_map(
    keys: BTreeMap<String, SigningKeys>,
    timestamp: UnixMillis,
    room_version: &RoomVersionId,
) -> BTreeMap<String, BTreeMap<String, Base64>> {
    keys.into_iter()
        .filter_map(|(server, keys)| {
            filter_keys_single_server(keys, timestamp, room_version).map(|keys| (server, keys))
        })
        .collect()
}

/// Filters the keys of a single server down to keys that should be accepted given the expiry time,
/// room version, and timestamp of the paramters
pub fn filter_keys_single_server(
    keys: SigningKeys,
    timestamp: UnixMillis,
    room_version: &RoomVersionId,
) -> Option<BTreeMap<String, Base64>> {
    if keys.valid_until_ts > timestamp
        // valid_until_ts MUST be ignored in room versions 1, 2, 3, and 4.
        // https://spec.matrix.org/v1.10/server-server-api/#get_matrixkeyv2server
        || matches!(room_version, RoomVersionId::V1
                    | RoomVersionId::V2
                    | RoomVersionId::V4
                    | RoomVersionId::V3)
    {
        // Given that either the room version allows stale keys, or the valid_until_ts is
        // in the future, all verify_keys are valid
        let mut map: BTreeMap<_, _> = keys
            .verify_keys
            .into_iter()
            .map(|(id, key)| (id, key.key))
            .collect();

        map.extend(keys.old_verify_keys.into_iter().filter_map(|(id, key)| {
            // Even on old room versions, we don't allow old keys if they are expired
            if key.expired_ts > timestamp {
                Some((id, key.key))
            } else {
                None
            }
        }));

        Some(map)
    } else {
        None
    }
}

pub fn shutdown() {
    SHUTDOWN.store(true, std::sync::atomic::Ordering::Relaxed);
    // On shutdown
    info!(target: "shutdown-sync", "received shutdown notification, notifying sync helpers...");
    ROTATE.fire();
}

pub fn get_servers_from_users(users: &[OwnedUserId]) -> Vec<OwnedServerName> {
    let mut servers = HashSet::new();
    for user in users {
        let server_name = user.server_name().to_owned();
        servers.insert(server_name);
    }
    servers.into_iter().collect()
}

pub fn palpo_user(server_name: &ServerName) -> OwnedUserId {
    UserId::parse_with_server_name("palpo", server_name).expect("@palpo:server_name is valid")
}
