//! one true function for returning the application version with the necessary
//! PALPO_VERSION_EXTRA env variables used if specified
//!
//! Set the environment variable `PALPO_VERSION_EXTRA` to any UTF-8 string
//! to include it in parenthesis after the SemVer version. A common value are
//! git commit hashes.

use std::sync::OnceLock;

static BRANDING: &str = "Palpo";
static SEMANTIC: &str = env!("CARGO_PKG_VERSION");
static VERSION: OnceLock<String> = OnceLock::new();
static USER_AGENT: OnceLock<String> = OnceLock::new();

#[inline]
#[must_use]
pub fn name() -> &'static str {
    BRANDING
}

#[inline]
pub fn version() -> &'static str {
    VERSION.get_or_init(|| format_version(SEMANTIC, option_env!("PALPO_VERSION_EXTRA")))
}

fn format_version(version: &str, extra: Option<&str>) -> String {
    match extra {
        Some(extra) if !extra.is_empty() => format!("{version} ({extra})"),
        _ => version.to_owned(),
    }
}

#[inline]
pub fn user_agent() -> &'static str {
    USER_AGENT.get_or_init(|| format!("{BRANDING}/{SEMANTIC}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_version_is_independent_of_git_history() {
        for extra in [None, Some("")] {
            assert_eq!(format_version("1.2.3-rc1", extra), "1.2.3-rc1");
        }
        assert_eq!(
            format_version("1.2.3-rc1", Some("abcd")),
            "1.2.3-rc1 (abcd)"
        );
        assert_eq!(user_agent(), concat!("Palpo/", env!("CARGO_PKG_VERSION")));
    }
}
