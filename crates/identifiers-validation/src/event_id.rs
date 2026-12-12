use crate::{Error, validate_delimited_id, validate_id};

pub fn validate(s: &str) -> Result<(), Error> {
    if s.contains(':') {
        validate_delimited_id(s, b'$')
    } else {
        validate_id(s, b'$')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_event_id_forms_obey_the_same_byte_limit() {
        for suffix in ["", ":example.org"] {
            let body = "x".repeat(crate::MAX_BYTES - 1 - suffix.len());
            assert_eq!(validate(&format!("${body}{suffix}")), Ok(()));
            assert_eq!(
                validate(&format!("${body}x{suffix}")),
                Err(Error::MaximumLengthExceeded)
            );
        }
    }
}
