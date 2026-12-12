use crate::{Error, parse_id};

pub fn validate(s: &str) -> Result<(), Error> {
    let colon_idx = parse_id(s, b'@')?;
    let localpart = &s[1..colon_idx];
    let _ = localpart_is_fully_conforming(localpart)?;

    Ok(())
}

/// Check whether the given user id localpart is valid and fully conforming
///
/// Returns an `Err` for invalid user ID localparts, `Ok(false)` for historical user ID localparts
/// and `Ok(true)` for fully conforming user ID localparts.
pub fn localpart_is_fully_conforming(localpart: &str) -> Result<bool, Error> {
    // See https://spec.matrix.org/latest/appendices/#user-identifiers
    let is_fully_conforming = !localpart.is_empty()
        && localpart.bytes().all(
            |b| matches!(b, b'0'..=b'9' | b'a'..=b'z' | b'-' | b'.' | b'=' | b'_' | b'/' | b'+'),
        );

    if !is_fully_conforming {
        crate::localpart_is_backwards_compatible(localpart)?;
    }
    Ok(is_fully_conforming)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_and_strict_checks_share_the_same_floor() {
        for invalid in ["a:b", "a\0b"] {
            assert_eq!(
                localpart_is_fully_conforming(invalid),
                Err(Error::InvalidCharacters)
            );
        }
        assert_eq!(validate("@a\0b:example.org"), Err(Error::InvalidCharacters));
        assert_eq!(localpart_is_fully_conforming("carl"), Ok(true));
        assert_eq!(localpart_is_fully_conforming("τ"), Ok(false));
        assert_eq!(validate("@τ:example.org"), Ok(()));
    }
}
