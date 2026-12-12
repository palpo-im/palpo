//! Common types for authentication.

#[cfg(feature = "openapi")]
use salvo::prelude::*;

use crate::PrivOwnedStr;
use crate::serde::StringEnum;

/// Access token types.
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc/string_enum.md"))]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, StringEnum)]
#[non_exhaustive]
pub enum TokenType {
    /// Bearer token type
    Bearer,

    #[doc(hidden)]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = String)))]
    _Custom(PrivOwnedStr),
}
