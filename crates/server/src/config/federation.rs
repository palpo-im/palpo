use serde::Deserialize;

use super::WildCardedDomain;
use crate::core::ServerName;
use crate::core::serde::default_true;
use crate::macros::config_example;

#[config_example(section = "federation")]
#[derive(Clone, Debug, Deserialize)]
pub struct FederationConfig {
    /// Controls whether federation is allowed or not. It is not recommended to
    /// disable this after the fact due to potential federation breakage.
    #[serde(default = "default_true")]
    pub enable: bool,

    /// Allows federation requests to be made to itself
    ///
    /// This isn't intended and is very likely a bug if federation requests are
    /// being sent to yourself. This currently mainly exists for development
    /// purposes.
    #[serde(default)]
    pub allow_loopback: bool,

    /// Allow federating device display names to remote homeservers over
    /// `/_matrix/federation/v1/user/keys/query` and `/user/devices/{userId}`.
    /// Enabled by default for Matrix specification interoperability; set to
    /// `false` to withhold local device display names from remote servers.
    #[serde(default = "default_true")]
    pub allow_device_name: bool,

    /// Config option to allow or disallow incoming federation requests that
    /// obtain the profiles of our local users from
    /// `/_matrix/federation/v1/query/profile`
    ///
    /// Increases privacy of your local user's such as display names, but some
    /// remote users may get a false "this user does not exist" error when they
    /// try to invite you to a DM or room. Also can protect against profile
    /// spiders.
    ///
    /// This is inherently false if `allow_federation` is disabled
    #[serde(default = "default_true")]
    pub allow_inbound_profile_lookup: bool,

    /// Allowlist of servers permitted to federate. If set, only servers
    /// matching these patterns can communicate. Supports wildcards: `*.example.com`.
    /// When `None`, all servers are allowed (subject to `denied_servers`).
    #[serde(default)]
    pub allowed_servers: Option<Vec<WildCardedDomain>>,

    /// Denylist of servers blocked from federation. Takes precedence over
    /// `allowed_servers`. Supports wildcards: `*.evil.com`.
    #[serde(default)]
    pub denied_servers: Vec<WildCardedDomain>,
}

impl FederationConfig {
    /// Check if a remote server is allowed to federate with this server.
    /// Denied servers are checked first (deny takes precedence), then
    /// allowed servers (if configured).
    pub fn is_server_allowed(&self, server: &ServerName) -> bool {
        if !self.enable {
            return false;
        }
        let host = server.host();
        // Deny list takes precedence
        if self.denied_servers.iter().any(|d| d.matches(host)) {
            return false;
        }
        // If allow list is set, server must match at least one pattern
        if let Some(ref allowed) = self.allowed_servers {
            return allowed.iter().any(|a| a.matches(host));
        }
        true
    }
}

impl Default for FederationConfig {
    fn default() -> Self {
        Self {
            enable: true,
            allow_loopback: false,
            allow_device_name: true,
            allow_inbound_profile_lookup: true,
            allowed_servers: None,
            denied_servers: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_allow_and_deny_normalize_case_and_trailing_dots() {
        let cfg = FederationConfig {
            denied_servers: vec![
                "evil.example".parse().unwrap(),
                "*.bad.example.".parse().unwrap(),
            ],
            allowed_servers: Some(vec!["*.good.example".parse().unwrap()]),
            ..FederationConfig::default()
        };

        assert!(!cfg.is_server_allowed(&ServerName::parse("EVIL.EXAMPLE:8448").unwrap()));
        assert!(!cfg.is_server_allowed(&ServerName::parse("evil.example.").unwrap()));
        assert!(!cfg.is_server_allowed(&ServerName::parse("Sub.BAD.Example").unwrap()));
        assert!(cfg.is_server_allowed(&ServerName::parse("Peer.GOOD.Example.:8448").unwrap()));
    }
}
