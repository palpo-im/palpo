use regex::RegexSet;
use serde::Deserialize;

use super::RateLimitConfig;
use crate::core::serde::default_true;
use crate::macros::config_example;

#[config_example(filename = "palpo-example.toml", section = "media")]
#[derive(Clone, Debug, Deserialize)]
pub struct MediaConfig {
    /// Enable the legacy unauthenticated Matrix media repository endpoints.
    /// These endpoints consist of:
    /// - /_matrix/media/*/config
    /// - /_matrix/media/*/upload
    /// - /_matrix/media/*/preview_url
    /// - /_matrix/media/*/download/*
    /// - /_matrix/media/*/thumbnail/*
    ///
    /// The authenticated equivalent endpoints are always enabled.
    ///
    /// Defaults to true for now, but this is highly subject to change, likely
    /// in the next release.
    #[serde(default = "default_true")]
    pub allow_legacy: bool,

    /// Withhold the outbound-fetching legacy `preview_url` endpoint. When
    /// enabled, download, thumbnail, config, create, and upload stay available
    /// (upload is the only media upload path on this server); only the legacy
    /// `preview_url` endpoint is not mounted.
    #[serde(default = "default_true")]
    pub freeze_legacy: bool,

    /// Maximum number of bytes accepted when fetching a thumbnail from a
    /// remote homeserver. Both authenticated and legacy thumbnail responses
    /// are subject to this streamed hard limit.
    ///
    /// default: 20000000
    #[serde(default = "default_max_remote_thumbnail_size")]
    pub max_remote_thumbnail_size: usize,

    /// Maximum number of bytes accepted when fetching remote media content
    /// from a remote homeserver via federation. The entire response is
    /// buffered when the remote server returns a multipart response. Ordinary
    /// streamed responses are also counted and terminated at this budget. Defaults to 100 MiB.
    ///
    /// default: 104857600
    #[serde(default = "default_max_remote_media_size")]
    pub max_remote_media_size: usize,

    /// Maximum active remote content downloads, including bodies streaming to clients.
    /// Excess requests receive M_LIMIT_EXCEEDED. default: 16
    #[serde(default = "default_max_concurrent_remote_downloads")]
    pub max_concurrent_remote_downloads: usize,

    /// Allow unauthenticated legacy `/_matrix/media/*/{download,thumbnail}` endpoints to
    /// fetch media that is not yet cached locally from remote homeservers. Even when
    /// enabled, unauthenticated remote fetches are never persisted to local storage or
    /// database tables.
    ///
    /// default: true
    #[serde(default = "default_true")]
    pub allow_unauthenticated_remote_fetch: bool,

    /// Require a remote homeserver to share at least one joined room with this homeserver
    /// before an unauthenticated legacy `/_matrix/media/*/{download,thumbnail}` request may
    /// fetch uncached media from it over federation.
    ///
    /// default: false
    #[serde(default)]
    pub require_known_server_for_legacy_remote: bool,

    /// Maximum number of bytes accepted per unauthenticated legacy remote media or
    /// thumbnail fetch. Defaults to 10 MiB.
    ///
    /// default: 10485760
    #[serde(default = "default_max_unauthenticated_remote_fetch_size")]
    pub max_unauthenticated_remote_fetch_size: usize,

    /// Maximum active unauthenticated legacy remote downloads/thumbnails, preventing
    /// anonymous legacy requests from exhausting `max_concurrent_remote_downloads`.
    ///
    /// default: 4
    #[serde(default = "default_max_concurrent_unauthenticated_remote_downloads")]
    pub max_concurrent_unauthenticated_remote_downloads: usize,

    /// Dedicated per-IP / IPv6 `/64` rate limit for unauthenticated legacy remote media
    /// and thumbnail fetches that miss the local cache.
    ///
    /// default: { per_second = 2.0, burst = 20 }
    #[serde(default = "default_rc_legacy_remote_media")]
    pub rc_legacy_remote_media: RateLimitConfig,

    /// Check consistency of the media directory at startup:
    /// 1. When `media_compat_file_link` is enabled, this check will upgrade media when switching
    ///    back and forth between Conduit and palpo. Both options must be enabled to handle this.
    /// 2. When media is deleted from the directory, this check will also delete its database
    ///    entry.
    ///
    /// If none of these checks apply to your use cases, and your media
    /// directory is significantly large setting this to false may reduce
    /// startup time.
    #[serde(default = "default_true")]
    pub startup_check: bool,

    /// Enable backward-compatibility with Conduit's media directory by creating
    /// symlinks of media.
    ///
    /// This option is only necessary if you plan on using Conduit again.
    /// Otherwise setting this to false reduces filesystem clutter and overhead
    /// for managing these symlinks in the directory. This is now disabled by
    /// default. You may still return to upstream Conduit but you have to run
    /// palpo at least once with this set to true and allow the
    /// media_startup_check to take place before shutting down to return to
    /// Conduit.
    #[serde(default)]
    pub compat_file_link: bool,

    /// Prune missing media from the database as part of the media startup
    /// checks.
    ///
    /// This means if you delete files from the media directory the
    /// corresponding entries will be removed from the database. This is
    /// disabled by default because if the media directory is accidentally moved
    /// or inaccessible, the metadata entries in the database will be lost with
    /// sadness.
    #[serde(default)]
    pub prune_missing: bool,

    /// Vector list of regex patterns of server names that palpo will refuse
    /// to download remote media from.
    ///
    /// example: ["badserver\.tld$", "badphrase", "19dollarfortnitecards"]
    ///
    /// default: []
    #[serde(default, with = "serde_regex")]
    pub prevent_downloads_from: RegexSet,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            allow_legacy: true,
            freeze_legacy: true,
            max_remote_thumbnail_size: default_max_remote_thumbnail_size(),
            max_remote_media_size: default_max_remote_media_size(),
            max_concurrent_remote_downloads: default_max_concurrent_remote_downloads(),
            allow_unauthenticated_remote_fetch: true,
            require_known_server_for_legacy_remote: false,
            max_unauthenticated_remote_fetch_size: default_max_unauthenticated_remote_fetch_size(),
            max_concurrent_unauthenticated_remote_downloads:
                default_max_concurrent_unauthenticated_remote_downloads(),
            rc_legacy_remote_media: default_rc_legacy_remote_media(),
            startup_check: true,
            compat_file_link: false,
            prune_missing: false,
            prevent_downloads_from: Default::default(),
        }
    }
}

fn default_max_remote_thumbnail_size() -> usize {
    20_000_000
}

fn default_max_remote_media_size() -> usize {
    104_857_600
}

fn default_max_concurrent_remote_downloads() -> usize {
    16
}

fn default_max_unauthenticated_remote_fetch_size() -> usize {
    10 * 1024 * 1024
}

fn default_max_concurrent_unauthenticated_remote_downloads() -> usize {
    4
}

fn default_rc_legacy_remote_media() -> RateLimitConfig {
    RateLimitConfig {
        per_second: 2.0,
        burst: 20,
    }
}
