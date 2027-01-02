use std::str::FromStr;

use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;

use crate::config::JwtConfig;
use crate::{AppError, AppResult, MatrixError};

#[derive(Debug, Deserialize)]
pub struct JwtClaims {
    pub sub: String,
}

pub fn validate_jwt_token(config: &JwtConfig, token: &str) -> AppResult<JwtClaims> {
    // The "JWT signature validation disabled" banner is emitted once on startup
    // by ServerConfig::check(); we don't re-warn per request here.

    let verifier = init_jwt_verifier(config)?;
    let validator = init_jwt_validator(config)?;
    jsonwebtoken::decode::<JwtClaims>(token, &verifier, &validator)
        .map(|decoded| (decoded.header, decoded.claims))
        .inspect(|(head, claim)| debug!(?head, ?claim, "JWT token decoded"))
        .map_err(|e| MatrixError::not_found(format!("invalid JWT token: {e}")).into())
        .map(|(_, claims)| claims)
}

fn init_jwt_verifier(config: &JwtConfig) -> AppResult<DecodingKey> {
    let secret = &config.secret;
    let format = config.format.as_str();

    Ok(match format {
        "HMAC" => DecodingKey::from_secret(secret.as_bytes())
            .map_err(|_| AppError::public("jwt HMAC secret must not be empty"))?,

        "HMACB64" | "B64HMAC" => DecodingKey::from_base64_secret(secret.as_str())
            .map_err(|_| AppError::public("jwt secret must be a non-empty base64-encoded key"))?,

        "ECDSA" => DecodingKey::from_ec_pem(secret.as_bytes())
            .map_err(|_e| AppError::public("jwt key is not valid PEM"))?,

        _ => return Err(AppError::public("jwt secret format is not supported")),
    })
}

fn init_jwt_validator(config: &JwtConfig) -> AppResult<Validation> {
    let alg = config.algorithm.as_str();
    let alg = Algorithm::from_str(alg)
        .map_err(|_e| AppError::public("jwt algorithm is not recognized or configured"))?;

    let mut validator = Validation::new(alg);
    let mut required_spec_claims: Vec<_> = ["sub"].into();

    validator.validate_exp = config.validate_exp;
    if config.require_exp {
        required_spec_claims.push("exp");
    }

    validator.validate_nbf = config.validate_nbf;
    if config.require_nbf {
        required_spec_claims.push("nbf");
    }

    if !config.audience.is_empty() {
        required_spec_claims.push("aud");
        validator.set_audience(&config.audience);
    }

    if !config.issuer.is_empty() {
        required_spec_claims.push("iss");
        validator.set_issuer(&config.issuer);
    }

    validator.set_required_spec_claims(&required_spec_claims);
    debug!(?validator, "JWT configured");

    Ok(validator)
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde::Serialize;

    use super::{init_jwt_verifier, validate_jwt_token};
    use crate::config::JwtConfig;

    #[derive(Serialize)]
    struct ExpiredClaims {
        sub: String,
        exp: u64,
    }

    #[test]
    fn jwt_verifier_rejects_empty_hmac_keys() {
        for format in ["HMAC", "HMACB64", "B64HMAC"] {
            let config = JwtConfig {
                format: format.to_owned(),
                ..Default::default()
            };
            assert!(init_jwt_verifier(&config).is_err(), "{format}");
        }
    }

    #[test]
    fn validate_jwt_token_rejects_expired_token() {
        let exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("current time should be after unix epoch")
            .as_secs()
            .saturating_sub(3600);

        let token = encode(
            &Header::default(),
            &ExpiredClaims {
                sub: "alice".to_owned(),
                exp,
            },
            &EncodingKey::from_secret(b"test-secret").expect("valid HMAC test key"),
        )
        .expect("JWT token should be encoded");

        let config = JwtConfig {
            secret: "test-secret".to_owned(),
            format: "HMAC".to_owned(),
            algorithm: "HS256".to_owned(),
            validate_exp: true,
            require_exp: true,
            ..Default::default()
        };

        let result = validate_jwt_token(&config, &token);

        assert!(result.is_err(), "expired token must be rejected");
    }
}
