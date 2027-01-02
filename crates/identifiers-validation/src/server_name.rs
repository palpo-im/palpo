use crate::error::Error;

pub fn validate(server_name: &str) -> Result<(), Error> {
    use std::net::Ipv6Addr;

    // A server name is at most a 255-byte hostname, a colon, and a 5-digit port.
    // https://spec.matrix.org/v1.19/appendices/#server-name
    if server_name.is_empty() || server_name.len() > 261 {
        return Err(Error::InvalidServerName);
    }

    let end_of_host = if server_name.starts_with('[') {
        let end_of_ipv6 = match server_name.find(']') {
            Some(idx) => idx,
            None => return Err(Error::InvalidServerName),
        };

        if server_name[1..end_of_ipv6].parse::<Ipv6Addr>().is_err() {
            return Err(Error::InvalidServerName);
        }

        end_of_ipv6 + 1
    } else {
        #[allow(clippy::unnecessary_lazy_evaluations)]
        let end_of_host = server_name.find(':').unwrap_or_else(|| server_name.len());
        let host = &server_name[..end_of_host];

        if host.starts_with('.')
            || host.contains("..")
            || host
                .bytes()
                .any(|byte| !(byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.'))
        {
            return Err(Error::InvalidServerName);
        }

        end_of_host
    };

    if !(1..=255).contains(&end_of_host) {
        return Err(Error::InvalidServerName);
    }

    let suffix = &server_name[end_of_host..];
    if !suffix.is_empty() {
        let port = suffix.strip_prefix(':').ok_or(Error::InvalidServerName)?;
        if !(1..=5).contains(&port.len())
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return Err(Error::InvalidServerName);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate;
    use crate::error::Error;

    #[test]
    fn enforces_server_name_length_bound() {
        for suffix in ["", ":1", ":65535"] {
            assert!(validate(&format!("{}{suffix}", "a".repeat(255))).is_ok());
            assert!(validate(&format!("{}{suffix}", "a".repeat(256))).is_err());
        }
        assert_eq!(validate(&"a".repeat(262)), Err(Error::InvalidServerName));
    }

    #[test]
    fn ports_require_one_to_five_ascii_digits_in_range() {
        for host in ["example.org", "[::1]"] {
            for port in ["", "+80", "000001", "65536", "１２"] {
                assert_eq!(
                    validate(&format!("{host}:{port}")),
                    Err(Error::InvalidServerName)
                );
            }
            assert!(validate(&format!("{host}:00080")).is_ok());
        }
    }

    #[test]
    fn accepts_ip_addresses_and_regular_hosts() {
        for name in ["example.org", "example.org:8448", "127.0.0.1", "[::1]:8448"] {
            assert!(validate(name).is_ok(), "{name}");
        }
        for invalid in [".", "..", ".example.org", "a..b.org", "..:8448"] {
            assert_eq!(
                validate(invalid),
                Err(Error::InvalidServerName),
                "{invalid}"
            );
        }
    }
}
