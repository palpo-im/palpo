//! Admin build metadata. Cargo tracks changes to the included manifests.

use std::sync::OnceLock;

use cargo_toml::{DepsSet, Manifest};

use crate::AppResult;

const WORKSPACE_MANIFEST: &str = include_str!("../../../../Cargo.toml");
const SERVER_MANIFEST: &str = include_str!("../../Cargo.toml");

static FEATURES: OnceLock<Vec<String>> = OnceLock::new();

/// Processed list of dependencies. This is generated from the data captured in
/// the MANIFEST.
static DEPENDENCIES: OnceLock<DepsSet> = OnceLock::new();

#[must_use]
pub fn dependencies_names() -> Vec<&'static str> {
    dependencies().keys().map(String::as_str).collect()
}

pub fn dependencies() -> &'static DepsSet {
    DEPENDENCIES.get_or_init(|| {
        init_dependencies().unwrap_or_else(|e| panic!("Failed to initialize dependencies: {e}"))
    })
}

/// Available server features use the same scope as the enabled rustc flags.
pub fn features() -> &'static Vec<String> {
    FEATURES.get_or_init(|| {
        let manifest = Manifest::from_str(SERVER_MANIFEST).expect("valid server Cargo.toml");
        manifest.features.into_keys().collect()
    })
}

fn init_dependencies() -> AppResult<DepsSet> {
    let manifest = Manifest::from_str(WORKSPACE_MANIFEST)?;
    let deps_set = manifest
        .workspace
        .as_ref()
        .expect("manifest has workspace section")
        .dependencies
        .clone();

    Ok(deps_set)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_server_features_and_workspace_dependencies() {
        assert!(features().iter().any(|feature| feature == "sync-v4"));
        assert!(dependencies().contains_key("palpo-core"));
    }
}
