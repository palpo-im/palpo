use std::iter::once;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Deref;
use std::path::Path;
use std::sync::{LazyLock, OnceLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use figment::Figment;
use figment::providers::{Env, Format, Json, Toml};
use figment::value::Value;
use ipaddress::IPAddress;
use kdl::{KdlDocument, KdlNode, KdlValue};
use serde_saphyr::figment::Yaml;

mod server;
pub use server::*;
mod admin;
pub use admin::*;
// mod appservice;
// pub use appservice::*;
mod jwt;
pub use jwt::*;
mod blurhash;
pub use blurhash::*;
// mod cache;
// pub use cache::*;
mod compression;
pub use compression::*;

mod delayed_event;
pub use delayed_event::*;
#[cfg(feature = "unstable-msc1763")]
mod retention;
#[cfg(feature = "unstable-msc1763")]
pub use retention::*;
// mod dns;
// pub use dns::*;
mod federation;
pub use federation::*;
mod http_client;
pub use http_client::*;
// mod ldap;
// pub use ldap::*;
mod logger;
pub use logger::*;
mod media;
pub use media::*;
mod storage;
pub use storage::*;
mod presence;
pub use presence::*;
mod proxy;
pub use proxy::*;
mod read_receipt;
pub use read_receipt::*;
mod turn;
pub use turn::*;
mod typing;
pub use typing::*;
mod url_preview;
pub use url_preview::*;
mod well_known;
pub use well_known::*;
mod rtc;
pub use rtc::*;
mod oidc;
pub use oidc::*;
mod delegated_auth;
pub use delegated_auth::*;
mod registration_email;
pub use registration_email::*;

use crate::core::client::discovery::capabilities::RoomVersionStability;
use crate::core::identifiers::*;
use crate::core::signatures::Ed25519KeyPair;
pub use crate::data::DbConfig;
use crate::{AppError, AppResult};

pub static CONFIG: OnceLock<ServerConfig> = OnceLock::new();

pub static STABLE_ROOM_VERSIONS: LazyLock<Vec<RoomVersionId>> = LazyLock::new(|| {
    vec![
        RoomVersionId::V6,
        RoomVersionId::V7,
        RoomVersionId::V8,
        RoomVersionId::V9,
        RoomVersionId::V10,
        RoomVersionId::V11,
        RoomVersionId::V12,
    ]
});
pub static UNSTABLE_ROOM_VERSIONS: LazyLock<Vec<RoomVersionId>> = LazyLock::new(|| {
    vec![
        RoomVersionId::V2,
        RoomVersionId::V3,
        RoomVersionId::V4,
        RoomVersionId::V5,
    ]
});

fn figment_from_path<P: AsRef<Path>>(path: P) -> Figment {
    let ext = path
        .as_ref()
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    match ext {
        "yaml" | "yml" => Figment::new().merge(Yaml::file(path)),
        "json" => Figment::new().merge(Json::file(path)),
        "toml" => Figment::new().merge(Toml::file(path)),
        "kdl" => {
            let content = std::fs::read_to_string(path.as_ref())
                .unwrap_or_else(|e| panic!("failed to read KDL config: {e}"));
            let doc: KdlDocument = content
                .parse()
                .unwrap_or_else(|e| panic!("failed to parse KDL config: {e}"));
            let json_value = kdl_doc_to_json(&doc);
            let json_str = serde_json::to_string(&json_value)
                .unwrap_or_else(|e| panic!("failed to convert KDL config to JSON: {e}"));
            Figment::new().merge(Json::string(&json_str))
        }
        _ => panic!("unsupported config file format: {ext}"),
    }
}

fn kdl_doc_to_json(doc: &KdlDocument) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for node in doc.nodes() {
        let name = node.name().to_string();
        let value = kdl_node_to_json(node);
        map.insert(name, value);
    }
    serde_json::Value::Object(map)
}

fn kdl_node_to_json(node: &KdlNode) -> serde_json::Value {
    let args: Vec<serde_json::Value> = node
        .entries()
        .iter()
        .filter(|e| e.name().is_none())
        .map(|e| kdl_value_to_json(e.value()))
        .collect();

    let props: Vec<(String, serde_json::Value)> = node
        .entries()
        .iter()
        .filter_map(|e| {
            e.name()
                .map(|n| (n.to_string(), kdl_value_to_json(e.value())))
        })
        .collect();

    if let Some(children) = node.children() {
        // An empty child block is the KDL representation of an explicitly
        // empty list. This is distinct from omitting the node, which allows
        // serde defaults to apply.
        if children.nodes().is_empty() && args.is_empty() && props.is_empty() {
            return serde_json::Value::Array(Vec::new());
        }

        // Check if all children are dash nodes (KDL array convention)
        let all_dashes = children.nodes().iter().all(|n| n.name().to_string() == "-");
        if all_dashes {
            let arr: Vec<serde_json::Value> =
                children.nodes().iter().map(kdl_node_to_json).collect();
            return serde_json::Value::Array(arr);
        }

        let mut obj = serde_json::Map::new();
        for (key, val) in props {
            obj.insert(key, val);
        }
        for child_node in children.nodes() {
            let child_name = child_node.name().to_string();
            obj.insert(child_name, kdl_node_to_json(child_node));
        }
        serde_json::Value::Object(obj)
    } else if !props.is_empty() {
        let mut obj = serde_json::Map::new();
        for (key, val) in props {
            obj.insert(key, val);
        }
        serde_json::Value::Object(obj)
    } else if args.len() == 1 {
        args.into_iter().next().unwrap()
    } else if args.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::Array(args)
    }
}

fn kdl_value_to_json(value: &KdlValue) -> serde_json::Value {
    if let Some(s) = value.as_string() {
        serde_json::Value::String(s.to_owned())
    } else if let Some(i) = value.as_integer() {
        if let Ok(n) = i64::try_from(i) {
            serde_json::Value::Number(n.into())
        } else if let Ok(n) = u64::try_from(i) {
            serde_json::Value::Number(n.into())
        } else {
            serde_json::Value::Number(
                serde_json::Number::from_f64(i as f64).unwrap_or_else(|| 0.into()),
            )
        }
    } else if let Some(f) = value.as_float() {
        serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null)
    } else if let Some(b) = value.as_bool() {
        serde_json::Value::Bool(b)
    } else {
        serde_json::Value::Null
    }
}

fn with_database_fallback(file: Figment, url: Option<String>) -> Figment {
    match url {
        Some(url) => file.join(figment::providers::Serialized::default("db.url", url)),
        None => file,
    }
}

pub fn init(config_path: impl AsRef<Path>) {
    let config_path = config_path.as_ref();
    if !config_path.exists() {
        panic!("config file not found: `{}`", config_path.display());
    }

    let file_conf = figment_from_path(config_path);
    let raw_conf = with_database_fallback(file_conf.clone(), std::env::var("PALPO_DB_URL").ok())
        .merge(Env::prefixed("PALPO_").global())
        .merge(Env::prefixed("PALPO_").split("__").global());
    let conf = match raw_conf.extract::<ServerConfig>() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("it looks like your config is invalid. The following error occurred: {e}");
            std::process::exit(1);
        }
    };
    let unknown_keys = match unknown_config_keys(&file_conf, &raw_conf) {
        Ok(keys) => keys,
        Err(e) => {
            eprintln!("failed to check for unknown configuration keys: {e}");
            std::process::exit(1);
        }
    };

    for key in unknown_keys {
        eprintln!(
            "WARNING: unknown configuration key `{key}` in `{}`; this key is ignored",
            config_path.display()
        );
    }

    // The CLI publishes configuration before resource preparation. Validate
    // egress policy here too, so rejected proxy settings publish no globals.
    validate_restricted_outbound_proxy(conf.proxy.as_ref())
        .expect("outbound proxy policy is not supported");
    CONFIG.set(conf).expect("config should be set once");
}

enum IgnoredPathSegment {
    Map(String),
    Seq(usize),
}

fn ignored_path_segments(path: &serde_ignored::Path<'_>) -> Vec<IgnoredPathSegment> {
    fn collect(path: &serde_ignored::Path<'_>, segments: &mut Vec<IgnoredPathSegment>) {
        match path {
            serde_ignored::Path::Root => {}
            serde_ignored::Path::Seq { parent, index } => {
                collect(parent, segments);
                segments.push(IgnoredPathSegment::Seq(*index));
            }
            serde_ignored::Path::Map { parent, key } => {
                collect(parent, segments);
                segments.push(IgnoredPathSegment::Map(key.clone()));
            }
            serde_ignored::Path::Some { parent }
            | serde_ignored::Path::NewtypeStruct { parent }
            | serde_ignored::Path::NewtypeVariant { parent } => collect(parent, segments),
        }
    }

    let mut segments = Vec::new();
    collect(path, &mut segments);
    segments
}

fn value_contains_path(value: &Value, path: &[IgnoredPathSegment]) -> bool {
    path.iter()
        .try_fold(value, |value, segment| match segment {
            IgnoredPathSegment::Map(key) => value.as_dict()?.get(key),
            IgnoredPathSegment::Seq(index) => value.as_array()?.get(*index),
        })
        .is_some()
}

fn display_ignored_path(path: &[IgnoredPathSegment]) -> String {
    let mut display = String::new();
    for segment in path {
        if !display.is_empty() {
            display.push('.');
        }
        match segment {
            IgnoredPathSegment::Map(key) => display.push_str(key),
            IgnoredPathSegment::Seq(index) => display.push_str(&index.to_string()),
        }
    }
    display
}

fn unknown_config_keys(file_conf: &Figment, merged_conf: &Figment) -> figment::Result<Vec<String>> {
    let file_value = file_conf.extract::<Value>()?;
    let merged_value = merged_conf.extract::<Value>()?;
    let mut ignored_paths = Vec::new();
    let _: ServerConfig = serde_ignored::deserialize(&merged_value, |path| {
        let segments = ignored_path_segments(&path);
        if value_contains_path(&file_value, &segments) {
            ignored_paths.push(display_ignored_path(&segments));
        }
    })?;

    ignored_paths.sort_unstable();
    ignored_paths.dedup();
    Ok(ignored_paths)
}

pub fn reload(_path: impl AsRef<Path>) -> AppResult<()> {
    Err(AppError::public(
        "configuration reload is not implemented yet.",
    ))
}

pub fn get() -> &'static ServerConfig {
    CONFIG.get().unwrap()
}

pub static SERVER_USER_ID: OnceLock<OwnedUserId> = OnceLock::new();
pub fn server_user_id() -> &'static UserId {
    SERVER_USER_ID.get_or_init(|| {
        format!("@palpo:{}", get().server_name)
            .try_into()
            .expect("invalid server user ID")
    })
}

pub async fn server_user() -> crate::data::user::DbUser {
    crate::data::user::get_user(server_user_id())
        .await
        .expect("server user should exist in the database")
}

pub fn server_name() -> &'static ServerName {
    get().server_name.deref()
}

static ADMIN_ALIAS: OnceLock<OwnedRoomAliasId> = OnceLock::new();
pub fn admin_alias() -> &'static RoomAliasId {
    ADMIN_ALIAS.get_or_init(|| {
        let alias = format!("#admins:{}", get().server_name);
        alias
            .try_into()
            .expect("admin alias should be a valid room alias")
    })
}

pub fn appservice_registration_dir() -> Option<&'static str> {
    get().appservice_registration_dir.as_deref()
}

static KEYPAIR: OnceLock<Ed25519KeyPair> = OnceLock::new();

pub(crate) fn prepare_configured_keypair(keypair: &KeypairConfig) -> AppResult<Ed25519KeyPair> {
    let bytes = STANDARD
        .decode(&keypair.document)
        .map_err(|_| AppError::internal("server keypair is invalid base64"))?;
    Ed25519KeyPair::from_der(&bytes, keypair.version.clone())
        .map_err(|error| AppError::internal(format!("invalid server Ed25519 keypair: {error}")))
}

pub(crate) fn prepare_keypair(conf: &ServerConfig) -> AppResult<Ed25519KeyPair> {
    if let Some(keypair) = &conf.keypair {
        prepare_configured_keypair(keypair)
    } else {
        let bytes = Ed25519KeyPair::generate().map_err(|error| {
            AppError::internal(format!("failed to generate server keypair: {error}"))
        })?;
        Ed25519KeyPair::from_der(&bytes, crate::utils::random_string(8))
            .map_err(|error| AppError::internal(format!("invalid server Ed25519 keypair: {error}")))
    }
}

/// Resolve the server Ed25519 keypair:
/// - If `[keypair]` is explicitly configured in `ServerConfig`, validate and return it directly.
/// - Otherwise, when PostgreSQL is initialized (or a `PreparedDatabase` is supplied), atomically
///   insert a generated candidate into `server_local_keypairs` with `ON CONFLICT DO NOTHING` and
///   select back the winning `(version, document)` row so restarts and concurrent active-active
///   instances deterministically converge on the exact same server signing identity.
/// - Falls back to in-memory `prepare_keypair` only when no database pool is initialized.
pub(crate) async fn load_or_persist_keypair(conf: &ServerConfig) -> AppResult<Ed25519KeyPair> {
    load_or_persist_keypair_with_db(conf, None).await
}

pub(crate) async fn load_or_persist_keypair_with_db(
    conf: &ServerConfig,
    database: Option<&crate::data::PreparedDatabase>,
) -> AppResult<Ed25519KeyPair> {
    use diesel::sql_types::{BigInt, Text};
    use horme::RunQueryDsl;

    if let Some(configured) = &conf.keypair {
        return prepare_configured_keypair(configured);
    }

    let maybe_conn = database
        .map(crate::data::PreparedDatabase::connect)
        .or_else(|| crate::data::DIESEL_POOL.get().map(|pool| pool.db()));
    let Some(mut conn) = maybe_conn else {
        return prepare_keypair(conf);
    };

    #[derive(diesel::QueryableByName)]
    struct StoredLocalKeypair {
        #[diesel(sql_type = Text)]
        version: String,
        #[diesel(sql_type = Text)]
        document: String,
    }

    let candidate_der = Ed25519KeyPair::generate().map_err(|error| {
        AppError::internal(format!("failed to generate server keypair: {error}"))
    })?;
    let candidate_version = crate::utils::random_string(8);
    let candidate_document = STANDARD.encode(&candidate_der);
    let created_at = crate::core::UnixMillis::now().get() as i64;
    let server_id = conf.server_name.as_str();

    diesel::sql_query(
        "INSERT INTO server_local_keypairs (server_id, version, document, created_at) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (server_id) DO NOTHING",
    )
    .bind::<Text, _>(server_id)
    .bind::<Text, _>(&candidate_version)
    .bind::<Text, _>(&candidate_document)
    .bind::<BigInt, _>(created_at)
    .execute(&mut conn)
    .await?;

    let stored = diesel::sql_query(
        "SELECT version, document FROM server_local_keypairs WHERE server_id = $1",
    )
    .bind::<Text, _>(server_id)
    .get_result::<StoredLocalKeypair>(&mut conn)
    .await?;

    let der_bytes = STANDARD
        .decode(&stored.document)
        .map_err(|_| AppError::internal("persisted server keypair is invalid base64"))?;
    Ed25519KeyPair::from_der(&der_bytes, stored.version).map_err(|error| {
        AppError::internal(format!("invalid persisted server Ed25519 keypair: {error}"))
    })
}

pub(crate) fn install_keypair(keypair: Ed25519KeyPair) -> AppResult<()> {
    KEYPAIR
        .set(keypair)
        .map_err(|_| AppError::internal("server keypair is already initialized"))
}

/// Returns this server's keypair, prepared during startup.
pub fn keypair() -> &'static Ed25519KeyPair {
    KEYPAIR.get_or_init(|| {
        prepare_keypair(get()).expect("server keypair should be prepared at startup")
    })
}

/// Extract an embedded IPv4 address from IPv6 transition/translation prefixes
/// so custom IPv4-only `ip_range_denylist` rules cannot be bypassed via
/// IPv4-mapped (`::ffff:0:0/96`), SIIT (`::ffff:0:0:0/96`), NAT64
/// (`64:ff9b::/96`, `64:ff9b:1::/48`), 6to4 (`2002::/16`), or deprecated
/// IPv4-compatible (`::w.x.y.z`, excluding `::` and `::1`) addresses.
pub(crate) fn embedded_ipv4_from_ipv6(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4);
    }
    match v6.segments() {
        // RFC 2765 SIIT IPv4-translated: ::ffff:0:w.x.y.z/96
        [0, 0, 0, 0, 0xffff, 0, hi, lo]
        // RFC 6052 NAT64 well-known prefix: 64:ff9b::w.x.y.z/96
        | [0x0064, 0xff9b, 0, 0, 0, 0, hi, lo]
        // RFC 8215 NAT64 local-use prefix (/96 form): 64:ff9b:1::w.x.y.z
        | [0x0064, 0xff9b, 0x0001, 0, 0, 0, hi, lo]
        // RFC 3056 6to4: 2002:wwxx:yyzz::/48
        | [0x2002, hi, lo, _, _, _, _, _] => {
            Some(Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)))
        }
        // RFC 6052 Section 2.2 /48 embedding under RFC 8215 64:ff9b:1::/48
        [0x0064, 0xff9b, 0x0001, s3, s4, s5, _, _] if (s4 & 0xff00) == 0 => {
            let lo = ((s4 & 0x00ff) << 8) | ((s5 & 0xff00) >> 8);
            Some(Ipv4Addr::from((u32::from(s3) << 16) | u32::from(lo)))
        }
        // Deprecated RFC 4291 IPv4-compatible ::w.x.y.z, excluding :: and ::1
        [0, 0, 0, 0, 0, 0, hi, lo] if (hi, lo) != (0, 0) && (hi, lo) != (0, 1) => {
            Some(Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)))
        }
        _ => None,
    }
}

fn ipv4_matches_cidr(ip: Ipv4Addr, cidr: &IPAddress) -> bool {
    if !cidr.is_ipv4() {
        return false;
    }
    let prefix = cidr.prefix.num;
    if prefix == 0 {
        return true;
    }
    if prefix > 32 {
        // Fail closed on malformed prefix length.
        return true;
    }
    let bytes = cidr.host_address.to_bytes_be();
    if bytes.len() > 4 {
        return true;
    }
    let mut buf = [0_u8; 4];
    buf[4 - bytes.len()..].copy_from_slice(&bytes);
    let mask = u32::MAX << (32 - prefix);
    (u32::from(ip) & mask) == (u32::from_be_bytes(buf) & mask)
}

fn ipv6_matches_cidr(ip: Ipv6Addr, cidr: &IPAddress) -> bool {
    if !cidr.is_ipv6() {
        return false;
    }
    let prefix = cidr.prefix.num;
    if prefix == 0 {
        return true;
    }
    if prefix > 128 {
        // Fail closed on malformed prefix length.
        return true;
    }
    let bytes = cidr.host_address.to_bytes_be();
    if bytes.len() > 16 {
        return true;
    }
    let mut buf = [0_u8; 16];
    buf[16 - bytes.len()..].copy_from_slice(&bytes);
    let mask = u128::MAX << (128 - prefix);
    (u128::from(ip) & mask) == (u128::from_be_bytes(buf) & mask)
}

fn ipaddress_to_std_ip(ip: &IPAddress) -> Option<IpAddr> {
    if ip.is_ipv4() {
        let bytes = ip.host_address.to_bytes_be();
        if bytes.len() > 4 {
            return None;
        }
        let mut buf = [0_u8; 4];
        buf[4 - bytes.len()..].copy_from_slice(&bytes);
        Some(IpAddr::V4(Ipv4Addr::from(buf)))
    } else if ip.is_ipv6() {
        let bytes = ip.host_address.to_bytes_be();
        if bytes.len() > 16 {
            return None;
        }
        let mut buf = [0_u8; 16];
        buf[16 - bytes.len()..].copy_from_slice(&bytes);
        Some(IpAddr::V6(Ipv6Addr::from(buf)))
    } else {
        None
    }
}

/// Single source-of-truth outbound IP check against a parsed CIDR denylist.
///
/// - Preserves explicit empty denylist opt-out (`[]` allows all IPs).
/// - Fails closed on any unrecognized CIDR family.
/// - For IPv6 addresses that embed an IPv4 target (IPv4-mapped, NAT64, 6to4, SIIT,
///   IPv4-compatible), checks BOTH the IPv6 address AND the extracted IPv4 address against `cidrs`;
///   if either matches, the address is denied.
pub fn ip_is_allowed_by_cidrs(ip: IpAddr, cidrs: &[IPAddress]) -> bool {
    if cidrs.is_empty() {
        return true;
    }
    if cidrs.iter().any(|cidr| !cidr.is_ipv4() && !cidr.is_ipv6()) {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => !cidrs.iter().any(|cidr| ipv4_matches_cidr(v4, cidr)),
        IpAddr::V6(v6) => {
            if cidrs.iter().any(|cidr| ipv6_matches_cidr(v6, cidr)) {
                return false;
            }
            if let Some(v4) = embedded_ipv4_from_ipv6(v6)
                && cidrs.iter().any(|cidr| ipv4_matches_cidr(v4, cidr))
            {
                return false;
            }
            true
        }
    }
}

pub fn parse_cidr_range_denylist(cidrs: &[String]) -> Result<Vec<IPAddress>, String> {
    cidrs
        .iter()
        .map(IPAddress::parse)
        .inspect(|cidr| trace!("Denied CIDR range: {cidr:?}"))
        .collect()
}

pub fn valid_cidr_range(ip: &IPAddress) -> bool {
    let denied = cidr_range_denylist();
    if denied.is_empty() {
        return true;
    }
    ipaddress_to_std_ip(ip).is_some_and(|std_ip| ip_is_allowed_by_cidrs(std_ip, denied))
}

pub fn cidr_range_denylist() -> &'static [IPAddress] {
    static CIDR_RANGE_DENYLIST: OnceLock<Vec<IPAddress>> = OnceLock::new();
    CIDR_RANGE_DENYLIST.get_or_init(|| {
        let conf = get();
        parse_cidr_range_denylist(&conf.ip_range_denylist).expect("invalid CIDR range in config")
    })
}

pub fn jwt_decoding_key() -> Option<&'static jsonwebtoken::DecodingKey> {
    static JWT_DECODING_KEY: OnceLock<Option<jsonwebtoken::DecodingKey>> = OnceLock::new();
    JWT_DECODING_KEY
        .get_or_init(|| {
            get()
                .jwt
                .as_ref()
                .and_then(|jwt| jsonwebtoken::DecodingKey::from_secret(jwt.secret.as_bytes()).ok())
        })
        .as_ref()
}

pub fn supported_room_versions() -> Vec<RoomVersionId> {
    let mut room_versions: Vec<RoomVersionId> = vec![];
    room_versions.extend(STABLE_ROOM_VERSIONS.clone());
    if get().allow_unstable_room_versions {
        room_versions.extend(UNSTABLE_ROOM_VERSIONS.clone());
    };
    room_versions
}

pub fn supports_room_version(room_version: &RoomVersionId) -> bool {
    supported_room_versions().contains(room_version)
}

pub type RoomVersion = (RoomVersionId, RoomVersionStability);
pub fn available_room_versions() -> impl Iterator<Item = RoomVersion> {
    let unstable_room_versions = UNSTABLE_ROOM_VERSIONS
        .iter()
        .cloned()
        .zip(once(RoomVersionStability::Unstable).cycle());

    STABLE_ROOM_VERSIONS
        .iter()
        .cloned()
        .zip(once(RoomVersionStability::Stable).cycle())
        .chain(unstable_room_versions)
}

#[inline]
fn supported_stability(stability: &RoomVersionStability) -> bool {
    get().allow_unstable_room_versions || *stability == RoomVersionStability::Stable
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use figment::Figment;
    use figment::providers::{Format, Json, Serialized, Toml};
    use kdl::KdlDocument;
    use serde_json::json;

    use super::{ServerConfig, figment_from_path, kdl_doc_to_json, unknown_config_keys};

    fn unknown_toml_keys(toml: &str) -> Vec<String> {
        let file_conf = Figment::new().merge(Toml::string(toml));
        unknown_config_keys(&file_conf, &file_conf).expect("config should deserialize")
    }

    #[test]
    fn database_defaults_and_fallback_are_shared_with_the_pool() {
        let parse = |source: &str, fallback: Option<&str>| {
            let file = Figment::new().merge(Toml::string(source));
            let merged = super::with_database_fallback(file.clone(), fallback.map(str::to_owned));
            assert!(unknown_config_keys(&file, &merged).unwrap().is_empty());
            merged.extract::<ServerConfig>().unwrap().db
        };
        let defaults = crate::data::DbConfig::default();
        assert_eq!(parse("server_name = 'example.org'", None), defaults);
        assert_eq!(
            parse("[db]\npool_size = 24", Some("fallback")).url,
            "fallback"
        );
        let configured = parse(
            "[db]\nurl = 'explicit'\npool_size = 9\ncoordination_pool_size = 3",
            Some("fallback"),
        );
        assert_eq!(
            configured,
            crate::data::DbConfig {
                url: "explicit".to_owned(),
                pool_size: 9,
                coordination_pool_size: Some(3),
                ..defaults
            }
        );
        let round_trip: crate::data::DbConfig =
            serde_json::from_value(serde_json::to_value(&configured).unwrap()).unwrap();
        assert_eq!(round_trip, configured);
    }

    #[test]
    fn documented_http_client_section_sets_the_timeout() {
        let reference = super::HttpClientConfig::CONFIG_EXAMPLE;
        assert!(reference.contains("# [http_client]"));
        let file = Figment::new().merge(Toml::string(
            "server_name = 'example.org'\n[http_client]\nwell_known_timeout = 321",
        ));
        assert!(unknown_config_keys(&file, &file).unwrap().is_empty());
        assert_eq!(
            file.extract::<ServerConfig>()
                .unwrap()
                .http_client
                .well_known_timeout,
            321
        );
    }

    #[test]
    fn yaml_config_preserves_types_and_unknown_key_detection() {
        for extension in ["yaml", "yml"] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(format!("config.{extension}"));
            std::fs::write(
                &path,
                "server_name: example.test\nallow_registration: false\nip_range_denylist: []\nalow_registration: true\n",
            )
            .unwrap();
            let file = figment_from_path(&path);
            let config = file.extract::<ServerConfig>().unwrap();
            assert!(!config.allow_registration);
            assert!(config.ip_range_denylist.is_empty());
            assert_eq!(
                unknown_config_keys(&file, &file).unwrap(),
                ["alow_registration"]
            );

            std::fs::write(&path, "server_name: [unterminated").unwrap();
            assert!(figment_from_path(&path).extract::<ServerConfig>().is_err());
        }
    }

    #[test]
    fn yaml_appservice_registration_preserves_namespaces() {
        use serde_saphyr::figment::Yaml;

        let registration = Figment::from(Yaml::string(
            "id: bridge\nurl: null\nas_token: fixture-as\nhs_token: fixture-hs\nsender_localpart: bridge\nrate_limited: false\nnamespaces:\n  users:\n    - exclusive: true\n      regex: '@bridge_.*:example.test'\n  aliases: []\n  rooms: []\n",
        ))
        .extract::<crate::core::appservice::Registration>()
        .unwrap();
        assert_eq!(registration.id, "bridge");
        assert_eq!(registration.url, None);
        assert_eq!(registration.rate_limited, Some(false));
        assert!(registration.namespaces.users[0].exclusive);
        assert_eq!(
            registration.namespaces.users[0].regex,
            "@bridge_.*:example.test"
        );
    }

    #[test]
    fn empty_kdl_block_is_an_explicit_empty_list() {
        let doc: KdlDocument = "ip_range_denylist {\n}"
            .parse()
            .expect("empty KDL list should parse");

        assert_eq!(kdl_doc_to_json(&doc), json!({ "ip_range_denylist": [] }));
    }

    #[test]
    fn complement_toml_preserves_empty_denylist_opt_out() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/complement/palpo.toml");
        let config = figment_from_path(path)
            .extract::<ServerConfig>()
            .expect("Complement TOML should deserialize");

        assert!(config.ip_range_denylist.is_empty());
    }

    #[test]
    fn detects_unknown_top_level_key() {
        assert_eq!(
            unknown_toml_keys("alow_registration = false"),
            ["alow_registration"]
        );
    }

    #[test]
    fn detects_unknown_kdl_key() {
        let doc: KdlDocument = "alow_registration #false"
            .parse()
            .expect("KDL config should parse");
        let json = serde_json::to_string(&kdl_doc_to_json(&doc))
            .expect("KDL config should convert to JSON");
        let file_conf = Figment::new().merge(Json::string(&json));

        assert_eq!(
            unknown_config_keys(&file_conf, &file_conf).expect("config should deserialize"),
            ["alow_registration"]
        );
    }

    #[test]
    fn detects_unknown_key_inside_known_section() {
        assert_eq!(
            unknown_toml_keys("[logger]\nunknown_level = 'debug'"),
            ["logger.unknown_level"]
        );
    }

    #[test]
    fn detects_unknown_key_inside_array() {
        assert_eq!(
            unknown_toml_keys("[[listeners]]\naddres = '127.0.0.1:8008'"),
            ["listeners.0.addres"]
        );
    }

    #[test]
    fn detects_unknown_key_inside_optional_section() {
        assert_eq!(
            unknown_toml_keys(
                "[[listeners]]\n[listeners.tls]\ncert = 'cert.pem'\nkey = 'key.pem'\ndual_protcol = true"
            ),
            ["listeners.0.tls.dual_protcol"]
        );
    }

    #[test]
    fn detects_misnested_key() {
        let keys = unknown_toml_keys(
            "[rc_message]\nper_second = 10.0\nburst = 50\nip_range_denylist = []",
        );

        assert_eq!(keys, ["rc_message.ip_range_denylist"]);
    }

    #[test]
    fn does_not_flag_env_only_key() {
        let file_conf = Figment::new().merge(Toml::string("allow_registration = false"));
        let merged_conf = file_conf
            .clone()
            .merge(Serialized::default("env_only_key", true));

        assert!(
            unknown_config_keys(&file_conf, &merged_conf)
                .expect("config should deserialize")
                .is_empty()
        );
    }

    #[test]
    fn does_not_flag_overlay_only_key_inside_array() {
        let file_conf = Figment::new().merge(Toml::string("allow_registration = false"));
        let merged_conf = file_conf
            .clone()
            .merge(Toml::string("[[listeners]]\naddres = '127.0.0.1:8008'"));

        assert!(
            unknown_config_keys(&file_conf, &merged_conf)
                .expect("config should deserialize")
                .is_empty()
        );
    }

    #[test]
    fn permits_free_form_map_keys() {
        let keys = unknown_toml_keys(
            r#"
                [oidc]
                enable = true

                [oidc.providers.example]
                issuer = "https://issuer.example"
                client_id = "client"
                client_secret = "secret"
                redirect_uri = "https://palpo.example/callback"

                [oidc.providers.example.additional_params]
                prompt = "login"
            "#,
        );

        assert!(keys.is_empty());
    }
}
