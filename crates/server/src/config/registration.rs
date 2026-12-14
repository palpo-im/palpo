use serde::Deserialize;

/// An optional ceiling on self-registration. Omission preserves legacy channel settings.
#[derive(Clone, Copy, Debug, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RegistrationMode {
    Open,
    Closed,
}

/// Effective registration rules shared by public routes and admin diagnostics.
/// No token, secret or identifying information is exposed by this snapshot.
#[derive(Clone, Copy, Debug, Default)]
pub struct RegistrationPolicy {
    pub mode: Option<RegistrationMode>,
    pub delegated: bool,
    pub local: bool,
    pub token: bool,
    pub email: bool,
    pub guest: bool,
    pub jwt: bool,
    pub oidc: bool,
}

impl RegistrationPolicy {
    pub fn closed(self) -> bool {
        self.mode == Some(RegistrationMode::Closed)
    }

    pub fn local_enabled(self) -> bool {
        !self.closed() && !self.delegated && (self.local || self.token)
    }

    pub fn guest_enabled(self) -> bool {
        self.local_enabled() && self.guest && !self.token && !self.email
    }

    pub fn jwt_enabled(self) -> bool {
        !self.closed() && self.jwt
    }

    pub fn oidc_enabled(self) -> bool {
        !self.closed() && self.oidc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_blocks_all_self_service_channels() {
        let policy = RegistrationPolicy {
            mode: Some(RegistrationMode::Closed),
            local: true,
            guest: true,
            jwt: true,
            oidc: true,
            ..Default::default()
        };
        assert!(!policy.local_enabled());
        assert!(!policy.guest_enabled());
        assert!(!policy.jwt_enabled());
        assert!(!policy.oidc_enabled());
        assert!(
            !RegistrationPolicy {
                token: true,
                ..policy
            }
            .local_enabled()
        );
    }

    #[test]
    fn legacy_and_open_respect_channel_settings() {
        for mode in [None, Some(RegistrationMode::Open)] {
            let mut policy = RegistrationPolicy {
                mode,
                guest: true,
                ..Default::default()
            };
            assert!(!policy.local_enabled());
            assert!(!policy.oidc_enabled());
            assert!(!policy.jwt_enabled());
            policy.token = true;
            assert!(policy.local_enabled());
            assert!(!policy.guest_enabled());
            policy.token = false;
            policy.local = true;
            assert!(policy.guest_enabled());
            policy.email = true;
            assert!(!policy.guest_enabled());
            policy.delegated = true;
            assert!(!policy.local_enabled());
        }
    }

    #[test]
    fn mode_is_strict_and_lowercase() {
        assert_eq!(
            serde_json::from_str::<RegistrationMode>(r#""closed""#).unwrap(),
            RegistrationMode::Closed
        );
        assert_eq!(
            serde_json::from_str::<RegistrationMode>(r#""open""#).unwrap(),
            RegistrationMode::Open
        );
        assert!(serde_json::from_str::<RegistrationMode>(r#""typo""#).is_err());
    }
}
