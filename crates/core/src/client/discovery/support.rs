//! `GET /.well-known/matrix/support` ([spec])
//!
//! [spec]: https://spec.matrix.org/latest/client-server-api/#getwell-knownmatrixsupport
//!
//! Get server admin contact and support page of a homeserver's domain.
#[cfg(feature = "openapi")]
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

use crate::serde::StringEnum;
use crate::{OwnedUserId, PrivOwnedStr};

// const METADATA: Metadata = metadata! {
//     method: GET,
//     rate_limited: false,
//     authentication: None,
//     history: {
//         1.10 => "/.well-known/matrix/support",
//     }
// };

/// Response type for the `discover_support` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Debug)]
pub struct SupportResBody {
    /// Ways to contact the server administrator.
    ///
    /// At least one of `contacts` or `support_page` is required. If only `contacts` is set, it
    /// must contain at least one item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contacts: Vec<Contact>,

    /// The URL of a page to give users help specific to the homeserver, like extra
    /// login/registration steps.
    ///
    /// At least one of `contacts` or `support_page` is required.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub support_page: Option<String>,
}

impl SupportResBody {
    /// Creates a new `Response` with the given contacts.
    pub fn with_contacts(contacts: Vec<Contact>) -> Self {
        Self {
            contacts,
            support_page: None,
        }
    }

    /// Creates a new `Response` with the given support page.
    pub fn with_support_page(support_page: String) -> Self {
        Self {
            contacts: Vec::new(),
            support_page: Some(support_page),
        }
    }
}

/// A way to contact the server administrator.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Contact {
    /// An informal description of what the contact methods are used for.
    pub role: ContactRole,

    /// An email address to reach the administrator.
    ///
    /// At least one of `matrix_id` or `email_address` is required.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_address: Option<String>,

    /// A Matrix User ID representing the administrator.
    ///
    /// It could be an account registered on a different homeserver so the administrator can be
    /// contacted when the homeserver is down.
    ///
    /// At least one of `matrix_id` or `email_address` is required.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matrix_id: Option<OwnedUserId>,

    /// An optional URI leading to a PGP key that may be used to encrypt messages sent to the
    /// contact.
    ///
    /// This field uses the unstable prefix defined in [MSC4439].
    ///
    /// [MSC4439]: https://github.com/matrix-org/matrix-spec-proposals/pull/4439
    #[serde(
        rename = "dev.zirco.msc4439.pgp_key",
        skip_serializing_if = "Option::is_none"
    )]
    pub pgp_key: Option<String>,
}

impl Contact {
    /// Creates a new `Contact` with the given role and email address.
    pub fn with_email_address(role: ContactRole, email_address: String) -> Self {
        Self {
            role,
            email_address: Some(email_address),
            matrix_id: None,
            pgp_key: None,
        }
    }

    /// Creates a new `Contact` with the given role and Matrix User ID.
    pub fn with_matrix_id(role: ContactRole, matrix_id: OwnedUserId) -> Self {
        Self {
            role,
            email_address: None,
            matrix_id: Some(matrix_id),
            pgp_key: None,
        }
    }
}

/// An informal description of what the contact methods are used for.
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc/string_enum.md"))]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, StringEnum)]
#[palpo_enum(rename_all(prefix = "m.role.", rule = "snake_case"))]
#[non_exhaustive]
pub enum ContactRole {
    /// A catch-all role for any queries.
    Admin,

    /// A role intended for sensitive requests.
    Security,

    /// A role for moderation-related queries according to [MSC4121](https://github.com/matrix-org/matrix-spec-proposals/pull/4121).
    ///
    /// The future prefix for this if accepted will be `m.role.moderator`
    #[cfg(feature = "unstable-msc4121")]
    #[palpo_enum(
        rename = "support.feline.msc4121.role.moderator",
        alias = "m.role.moderator"
    )]
    Moderator,

    #[doc(hidden)]
    _Custom(PrivOwnedStr),
}

#[cfg(test)]
mod tests {
    use serde_json::{json, to_value as to_json_value};

    use super::{Contact, ContactRole, SupportResBody};

    #[test]
    fn support_contact_serializes_pgp_key() {
        let contact = Contact {
            role: ContactRole::Security,
            email_address: Some("security@example.com".to_owned()),
            matrix_id: None,
            pgp_key: Some("https://example.com/security.asc".to_owned()),
        };

        assert_eq!(
            to_json_value(SupportResBody::with_contacts(vec![contact])).unwrap(),
            json!({
                "contacts": [{
                    "role": "m.role.security",
                    "email_address": "security@example.com",
                    "dev.zirco.msc4439.pgp_key": "https://example.com/security.asc"
                }]
            })
        );
    }
}
