//! Settings for the query and coordination pools on a single PostgreSQL database.

use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct DbConfig {
    /// Connection URL supplied by the caller.
    pub url: String,
    /// Maximum connections across both pools. Must be at least two.
    pub pool_size: u32,
    /// Reserved coordination connections. None derives the budget from pool_size.
    pub coordination_pool_size: Option<u32>,
    /// TCP user timeout in milliseconds.
    pub tcp_timeout: u64,
    /// Pool checkout timeout in milliseconds.
    pub connection_timeout: u64,
    /// PostgreSQL statement timeout in milliseconds.
    pub statement_timeout: u64,
    /// Require TLS for both pools.
    pub enforce_tls: bool,
}

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            pool_size: 24,
            coordination_pool_size: None,
            tcp_timeout: 10_000,
            connection_timeout: 30_000,
            statement_timeout: 30_000,
            enforce_tls: false,
        }
    }
}
