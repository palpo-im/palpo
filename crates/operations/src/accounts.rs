//! Ordinary account signup approvals, with sealed passwords, receipt-based
//! status reads and registration-device proof after lost responses.
use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use palpo_core::{OwnedServerName as ServerName, OwnedUserId as MatrixUserId};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{Result, fail};

mod api;
mod worker;
pub(crate) use api::{Limits, router};
pub(crate) use worker::migrate_failures;
pub use worker::{start, tick};

impl crate::api::App {
    fn accounts_ready(&self) -> bool {
        self.accounts.is_some()
            && self
                .last_account_pass
                .lock()
                .unwrap()
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(60))
    }

    pub fn with_accounts(
        mut self: std::sync::Arc<Self>,
        config: Configuration,
    ) -> Result<std::sync::Arc<Self>> {
        let app = std::sync::Arc::get_mut(&mut self)
            .ok_or_else(|| fail(409, "account_configuration_locked"))?;
        app.store
            .get_mut()
            .transaction(|state| config.bind(state, app.matrix.server()))?;
        app.accounts = Some(config);
        Ok(self)
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Configuration {
    pub bot_mxid: MatrixUserId,
    pub bot_token: String,
    pub admin_token: String,
    pub approvers: Vec<MatrixUserId>,
    pub password_key: String,
    pub registration_token: String,
}
fn hash(bytes: impl AsRef<[u8]>) -> String {
    hex(&Sha256::digest(bytes))
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn bytes(value: &str) -> Result<Vec<u8>> {
    if !value.len().is_multiple_of(2)
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(fail(503, "invalid_account_secret"));
    }
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
            u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16)
                .map_err(|_| fail(503, "invalid_account_secret"))
        })
        .collect()
}
fn hex_id(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
impl Configuration {
    pub(crate) fn bind(&self, state: &mut Value, server: &ServerName) -> Result<()> {
        if !crate::matrix::valid_account_id(&self.bot_mxid)
            || self.bot_mxid.server_name() != server
            || !hex_id(&self.password_key, 64)
            || self.approvers.is_empty()
            || self.approvers.len() > 32
            || self.approvers.iter().any(|a| {
                !crate::matrix::valid_account_id(a)
                    || a == &self.bot_mxid
                    || a.server_name() != server
            })
            || [&self.bot_token, &self.admin_token, &self.registration_token]
                .iter()
                .any(|s| s.is_empty() || s.len() > 8192 || s.chars().any(char::is_control))
        {
            return Err(fail(400, "invalid_account_configuration"));
        }
        let mut approvers: Vec<&str> = self.approvers.iter().map(|a| a.as_str()).collect();
        approvers.sort();
        approvers.dedup();
        let binding = hash(serde_json::to_vec(&json!([
            self.bot_mxid,
            approvers,
            hash(&self.password_key)
        ]))?);
        if state["accountAccess"]["binding"]
            .as_str()
            .is_some_and(|b| b != binding)
        {
            return Err(fail(409, "account_binding_changed"));
        }
        if !state["accountAccess"].is_object() {
            state["accountAccess"] = json!({"requests":{},"cursor":null});
        }
        if !state["accountAccess"]["requests"].is_object() {
            return Err(fail(503, "invalid_account_state"));
        }
        state["accountAccess"]["binding"] = json!(binding);
        // A previous process's readiness cannot authorize new signups.
        state["accountAccess"]
            .as_object_mut()
            .unwrap()
            .remove("rustReady");
        Ok(())
    }
    fn seal(&self, password: &str, id: &str) -> Result<Value> {
        let key = bytes(&self.password_key)?;
        let cipher =
            Aes256Gcm::new_from_slice(&key).map_err(|_| fail(503, "invalid_account_secret"))?;
        let iv = rand::random::<[u8; 12]>();
        let encrypted = cipher
            .encrypt(
                &Nonce::from(iv),
                Payload {
                    msg: password.as_bytes(),
                    aad: id.as_bytes(),
                },
            )
            .map_err(|_| fail(503, "password_sealing_failed"))?;
        let (data, tag) = encrypted.split_at(encrypted.len() - 16);
        Ok(json!({"iv":hex(&iv),"data":hex(data),"tag":hex(tag)}))
    }
    fn unseal(&self, row: &Value) -> Result<String> {
        let id = row["id"]
            .as_str()
            .ok_or_else(|| fail(503, "invalid_account_state"))?;
        let read = |key: &str| -> Result<Vec<u8>> {
            bytes(
                row["password"][key]
                    .as_str()
                    .ok_or_else(|| fail(503, "invalid_account_secret"))?,
            )
        };
        let iv = read("iv")?;
        let mut data = read("data")?;
        let tag = read("tag")?;
        if iv.len() != 12 || tag.len() != 16 || data.len() > 1024 {
            return Err(fail(503, "invalid_account_secret"));
        }
        let nonce =
            Nonce::try_from(iv.as_slice()).map_err(|_| fail(503, "invalid_account_secret"))?;
        data.extend(tag);
        let key = bytes(&self.password_key)?;
        let cipher =
            Aes256Gcm::new_from_slice(&key).map_err(|_| fail(503, "invalid_account_secret"))?;
        let clear = cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &data,
                    aad: id.as_bytes(),
                },
            )
            .map_err(|_| fail(503, "password_unsealing_failed"))?;
        String::from_utf8(clear).map_err(|_| fail(503, "invalid_account_secret"))
    }
}
pub(crate) fn terminal(row: &Value) -> bool {
    matches!(
        row["status"].as_str(),
        Some(
            "registered"
                | "rejected"
                | "expired"
                | "name_unavailable"
                | "registration_failed"
                | "registration_unconfirmed"
        )
    )
}
fn view(row: &Value) -> Value {
    json!({"id":row["id"],"userId":row["userId"],"status":row["status"],"createdAt":row["createdAt"],"expiresAt":row["expiresAt"]})
}
fn finish(state: &mut Value, id: &str, status: &str, now: u64) -> Result<()> {
    let row = &mut state["accountAccess"]["requests"][id];
    let actor = row["decidedBy"]
        .as_str()
        .unwrap_or("account-worker")
        .to_owned();
    row["status"] = json!(status);
    row["finishedAt"] = json!(now);
    row.as_object_mut()
        .ok_or_else(|| fail(503, "invalid_account_state"))?
        .remove("password");
    row.as_object_mut().unwrap().remove("lastError");
    row.as_object_mut().unwrap().remove("retryCount");
    row.as_object_mut().unwrap().remove("nextAttemptAt");
    state["audit"].as_array_mut().ok_or_else(||fail(503,"invalid_account_state"))?.push(json!({"atMs":now,"actor":actor,"action":format!("account.{status}"),"target":id,"result":status}));
    Ok(())
}
fn expired(row: &Value, now: u64) -> bool {
    matches!(
        row["status"].as_str(),
        Some("pending" | "notification_pending" | "approved")
    ) && row["expiresAt"].as_u64().is_some_and(|n| n <= now)
}
fn expire(state: &mut Value, now: u64) -> Result<()> {
    // Even if room/credential checks keep failing, stop retaining registration
    // secrets after the request deadline. Unknown outcomes still require proof.
    if let Some(rows) = state
        .pointer_mut("/accountAccess/requests")
        .and_then(Value::as_object_mut)
    {
        for row in rows.values_mut() {
            if row["status"] == "registering" && row["expiresAt"].as_u64().is_some_and(|n| n <= now)
            {
                row["status"] = json!("reconciling");
                row.as_object_mut().unwrap().remove("password");
            }
        }
    }
    let ids: Vec<String> = state["accountAccess"]["requests"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, r)| expired(r, now))
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        finish(state, &id, "expired", now)?;
    }
    Ok(())
}
fn check_receipt(row: &Value, id: &str, key: &str) -> Result<()> {
    if !hex_id(id, 32)
        || !hex_id(key, 64)
        || row["receiptHash"]
            .as_str()
            .is_none_or(|stored| !bool::from(stored.as_bytes().ct_eq(hash(key).as_bytes())))
    {
        return Err(fail(404, "account_request_missing"));
    }
    Ok(())
}
fn submit(
    state: &mut Value,
    tx: &rusqlite::Transaction<'_>,
    config: &Configuration,
    input: Value,
    server: &ServerName,
    now: u64,
) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Input {
        id: String,
        receipt: String,
        username: String,
        password: String,
        display_name: String,
        reason: String,
    }
    let input: Input = serde_json::from_value(input)?;
    if !hex_id(&input.id, 32) || !hex_id(&input.receipt, 64) {
        return Err(fail(400, "invalid_request"));
    }
    let username = &input.username;
    if username.is_empty()
        || username.len() > 64
        || !username.as_bytes()[0].is_ascii_lowercase()
        || !username
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.=-".contains(&b))
    {
        return Err(fail(400, "invalid_username"));
    }
    if !(12..=256).contains(&input.password.chars().count()) {
        return Err(fail(400, "invalid_password"));
    }
    let name = input.display_name.trim();
    let reason = input.reason.trim();
    if name.is_empty()
        || name.chars().count() > 128
        || reason.is_empty()
        || reason.chars().count() > 1000
    {
        return Err(fail(400, "invalid_details"));
    }
    let fingerprint = hash(serde_json::to_vec(&json!([username, name, reason]))?);
    let archived = crate::store::Store::archived(tx, &input.id)?;
    let row = archived
        .as_ref()
        .unwrap_or(&state["accountAccess"]["requests"][&input.id]);
    if !row.is_null() {
        check_receipt(row, &input.id, &input.receipt)?;
        if row["fingerprint"] != fingerprint
            || !row["password"].is_null() && config.unseal(row)? != input.password
        {
            return Err(fail(409, "request_changed"));
        }
        return Ok(view(row));
    }
    // Only the worker transitions existing rows. A submission can run while
    // the worker is awaiting a notification or registration response.
    let rows = state["accountAccess"]["requests"]
        .as_object()
        .ok_or_else(|| fail(503, "invalid_account_state"))?;
    let user = format!("@{username}:{}", server.as_str());
    if rows.values().any(|r| r["userId"] == user && !terminal(r)) {
        return Err(fail(409, "username_pending"));
    }
    if rows.values().filter(|r| !terminal(r)).count() >= 200 {
        return Err(fail(429, "account_queue_full"));
    }
    let expires = now
        .checked_add(7 * 86400000)
        .ok_or_else(|| fail(400, "invalid_clock"))?;
    let digest = hash(serde_json::to_vec(
        &json!({"id":input.id,"userId":user,"displayName":name,"reason":reason,"expiresAt":expires}),
    )?);
    let row = json!({"id":input.id,"userId":user,"username":username,"displayName":name,"reason":reason,"fingerprint":fingerprint,
        "receiptHash":hash(input.receipt),"password":config.seal(&input.password,&input.id)?,"status":"notification_pending","createdAt":now,"expiresAt":expires,
        "deviceId":format!("PALPO_SIGNUP_{}",hex(&rand::random::<[u8;24]>())),"digest":digest});
    let result = view(&row);
    state["accountAccess"]["requests"][&input.id] = row;
    state["audit"].as_array_mut().ok_or_else(||fail(503,"invalid_account_state"))?.push(json!({"atMs":now,"actor":"applicant","action":"account.request","target":input.id,"result":"pending"}));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_approvals_erase_credentials_and_only_reconcile_attempts() {
        let mut state = json!({
            "accountAccess":{"requests":{
                "a":{"status":"approved","password":"sealed","expiresAt":100},
                "b":{"status":"registering","attempted":true,"password":"sealed","expiresAt":100}
            }},
            "audit":[]
        });
        expire(&mut state, 100).unwrap();
        let requests = &state["accountAccess"]["requests"];
        assert_eq!(requests["a"]["status"], "expired");
        assert_eq!(requests["b"]["status"], "reconciling");
        for id in ["a", "b"] {
            assert!(requests[id]["password"].is_null());
        }
    }

    #[test]
    fn readiness_depends_on_a_recent_success_in_this_process() {
        let config: Configuration = serde_json::from_value(json!({
            "botMxid":"@signup:example.test","botToken":"fixture-bot",
            "adminToken":"fixture-admin","approvers":["@admin:example.test"],
            "passwordKey":"12".repeat(32),"registrationToken":"fixture-registration"
        }))
        .unwrap();
        let matrix = crate::matrix::Matrix::new(
            "https://matrix.example.test",
            "example.test".to_owned().try_into().unwrap(),
        )
        .unwrap();
        let app = crate::api::App::new(
            matrix,
            crate::store::Store::memory().unwrap(),
            "https://operations.test",
            900_000,
        )
        .unwrap()
        .with_accounts(config)
        .unwrap();
        assert!(!app.accounts_ready());
        let now = std::time::Instant::now();
        *app.last_account_pass.lock().unwrap() = Some(now);
        assert!(app.accounts_ready());
        *app.last_account_pass.lock().unwrap() = Some(now - std::time::Duration::from_secs(61));
        assert!(!app.accounts_ready());
    }

    #[test]
    fn node_password_ciphertext_and_identity_binding_survive_cutover() {
        let config:Configuration=serde_json::from_value(json!({"botMxid":"@signup:example.test","botToken":"fixture-bot","adminToken":"fixture-admin","approvers":["@admin:example.test"],"passwordKey":"12".repeat(32),"registrationToken":"fixture-registration"})).unwrap();
        // Generated independently with Node 24 createCipheriv/createHash using
        // the production Node sealing and binding formats, not the Rust writer.
        let row = json!({"id":"a".repeat(32),"password":{"iv":"000102030405060708090a0b","data":"3b0a493bfbf5712ceed4842aafb1f7bcf6c12c82ed6a6052","tag":"0ceca4c73474222e7bb033248052beea"}});
        assert_eq!(config.unseal(&row).unwrap(), "Node migration password!");
        let sealed = config
            .seal("Rust upgrade password!", row["id"].as_str().unwrap())
            .unwrap();
        let roundtrip = json!({"id":row["id"],"password":sealed});
        assert_eq!(config.unseal(&roundtrip).unwrap(), "Rust upgrade password!");
        for len in [0, 11, 13] {
            let mut malformed = row.clone();
            malformed["password"]["iv"] = json!("00".repeat(len));
            assert_eq!(
                config.unseal(&malformed).unwrap_err().code,
                "invalid_account_secret"
            );
        }
        let mut wrong = row.clone();
        wrong["id"] = json!("b".repeat(32));
        assert_eq!(
            config.unseal(&wrong).unwrap_err().code,
            "password_unsealing_failed"
        );
        let mut state = json!({"accountAccess":{"binding":"066f474171f6170212773979f646e70087e0132ee2f4a55717792513ce1b4f42","requests":{"original":row},"cursor":"preserved-cursor"}});
        let server = "example.test".to_owned().try_into().unwrap();
        for invalid in ["@:example.test", "@has space:example.test"] {
            let mut malformed = config.clone();
            malformed.bot_mxid = invalid.try_into().unwrap();
            assert_eq!(
                malformed.bind(&mut state, &server).unwrap_err().code,
                "invalid_account_configuration"
            );
            let mut malformed = config.clone();
            malformed.approvers = vec![invalid.try_into().unwrap()];
            assert_eq!(
                malformed.bind(&mut state, &server).unwrap_err().code,
                "invalid_account_configuration"
            );
        }
        config.bind(&mut state, &server).unwrap();
        assert_eq!(state["accountAccess"]["cursor"], "preserved-cursor");
        assert_eq!(state["accountAccess"]["requests"]["original"], row);
        let mut changed = config.clone();
        changed.password_key = "34".repeat(32);
        assert_eq!(
            changed.bind(&mut state, &server).unwrap_err().code,
            "account_binding_changed"
        );
    }
}
