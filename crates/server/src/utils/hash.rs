use std::fmt::Write;
use std::path::Path;
use std::sync::LazyLock;

use chksum::{SHA2_256, sha2_256};
use fast32::base32::CROCKFORD;

pub use crate::data::user::{
    SECRET_TOKEN_HASH_PREFIX, hash_secret_token, secret_token_lookup_candidates,
};

#[derive(Debug)]
pub struct Checksum(Vec<u8>);
impl Checksum {
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_ref()
    }
    pub fn to_base32_crockford(&self) -> String {
        CROCKFORD.encode(self.as_bytes())
    }
    pub fn to_hex_uppercase(&self) -> String {
        let mut result = String::with_capacity(self.0.len() * 2);
        for b in &self.0 {
            write!(result, "{b:02X}").unwrap();
        }
        result
    }
}
pub fn base32_crockford(data: &[u8]) -> String {
    CROCKFORD.encode(data)
}

pub fn hash_file_sha2_256(file: impl AsRef<Path>) -> Result<Checksum, std::io::Error> {
    let digest = sha2_256::chksum(file.as_ref()).unwrap();
    Ok(Checksum(digest.as_bytes().to_vec()))
}
pub fn hash_data_sha2_256(data: &[u8]) -> Result<Checksum, std::io::Error> {
    let digest = sha2_256::chksum(data).unwrap();
    Ok(Checksum(digest.as_bytes().to_vec()))
}

// https://docs.rs/crate/checksums/0.6.0/source/src/hashing/mod.rs
pub fn hash_string(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(result, "{b:02X}").unwrap();
    }
    result
}

pub const ARGON2_MEM_COST_KIB: u32 = 19_456;
pub const ARGON2_TIME_COST: u32 = 2;
pub const ARGON2_LANES: u32 = 1;

static DUMMY_PASSWORD_HASH: LazyLock<String> = LazyLock::new(|| {
    let secret = super::random_string(32);
    hash_password(&secret).expect("dummy password hash computation cannot fail")
});

/// Calculate a new Argon2id hash for the given password using OWASP parameters
/// (`m=19456,t=2,p=1`).
pub fn hash_password(password: &str) -> Result<String, argon2::Error> {
    let hashing_conf = argon2::Config {
        variant: argon2::Variant::Argon2id,
        mem_cost: ARGON2_MEM_COST_KIB,
        time_cost: ARGON2_TIME_COST,
        lanes: ARGON2_LANES,
        ..Default::default()
    };

    let salt = super::random_string(32);
    argon2::hash_encoded(password.as_bytes(), salt.as_bytes(), &hashing_conf)
}

/// Hash a password without blocking an async worker or enqueueing unbounded blocking jobs.
pub async fn hash_password_async(password: &str) -> crate::AppResult<String> {
    let password = password.to_owned();
    super::cpu::run(move || Ok(hash_password(&password)?)).await
}

/// Spend a full Argon2id verification on the bounded CPU pool against a precomputed
/// dummy hash so failed lookups for nonexistent users cannot act as a fast timing oracle.
pub async fn verify_dummy_password(password: &str) {
    let dummy_hash = DUMMY_PASSWORD_HASH.clone();
    let password = password.to_owned();
    let _ = super::cpu::run(move || {
        Ok(argon2::verify_encoded(&dummy_hash, password.as_bytes()).unwrap_or(false))
    })
    .await;
}

#[tracing::instrument(skip(keys))]
pub fn hash_keys<'a, T, I>(keys: I) -> Vec<u8>
where
    I: Iterator<Item = T> + 'a,
    T: AsRef<[u8]> + 'a,
{
    let mut hash = SHA2_256::new();
    for key in keys {
        hash.update(key.as_ref());
    }
    hash.digest().as_bytes().to_vec()
}

#[cfg(test)]
mod cpu_hash_tests {
    #[tokio::test]
    async fn offloaded_password_hash_retains_verification_semantics() {
        let hash = super::hash_password_async("q22-correct-password")
            .await
            .unwrap();
        assert!(argon2::verify_encoded(&hash, b"q22-correct-password").unwrap());
        assert!(!argon2::verify_encoded(&hash, b"q22-wrong-password").unwrap());
    }
}
