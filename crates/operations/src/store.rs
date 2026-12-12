use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::{Result, fail};

pub struct Store {
    db: Connection,
    // Keep the file locked until after the connection closes. Never unlink a
    // locked inode: a competing process could then lock a different file.
    _owner: Option<File>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if !parent.exists() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = std::fs::DirBuilder::new();
                builder
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)
                    .map_err(|_| fail(503, "workflow_directory_unavailable"))?;
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(parent)
                .map_err(|_| fail(503, "workflow_directory_unavailable"))?;
        }
        let path = parent
            .canonicalize()
            .map_err(|_| fail(503, "workflow_directory_unavailable"))?
            .join(
                path.file_name()
                    .ok_or_else(|| fail(400, "invalid_database_path"))?,
            );
        // Do not let a symlink create a second lock name for the same database.
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(fail(409, "database_symlink_forbidden"));
        }
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        if std::fs::symlink_metadata(&lock_path).is_ok_and(|m| !m.is_file()) {
            return Err(fail(409, "workflow_database_in_use"));
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&lock_path)
            .map_err(|_| fail(409, "workflow_database_in_use"))?;
        file.try_lock()
            .map_err(|_| fail(409, "workflow_database_in_use"))?;
        // A nonempty marker may belong to a live legacy create_new writer.
        if file
            .metadata()
            .map_err(|_| fail(503, "workflow_lock_unavailable"))?
            .len()
            != 0
        {
            return Err(fail(409, "workflow_database_in_use"));
        }
        // Precreate a new database privately before SQLite can write secrets.
        if !path.exists() {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options
                .open(&path)
                .map_err(|_| fail(503, "workflow_database_unavailable"))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|_| fail(503, "workflow_database_unavailable"))?;
        }
        let db = Connection::open(&path)?;
        Self::initialize(db, Some(file))
    }

    pub fn memory() -> Result<Self> {
        Self::initialize(Connection::open_in_memory()?, None)
    }

    fn initialize(db: Connection, owner: Option<File>) -> Result<Self> {
        db.busy_timeout(Duration::from_secs(5))?;
        // A persistent cutover trigger calls this connection-local function.
        // Old Node/Rust binaries do not register it and cannot write through
        // the migrated database even after its process lock has been released.
        db.create_scalar_function(
            "palpo_rust_workflow_writer_v1",
            0,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
            |_| Ok(1i64),
        )?;
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS state(id INTEGER PRIMARY KEY CHECK(id=1),body TEXT NOT NULL);")?;
        let mut store = Self { db, _owner: owner };
        // Upgrade the state document, archived receipts and audit log atomically.
        // A v1 writer must never accept an ID whose receipt has been archived.
        let tx = store
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut state = Self::load(&tx)?;
        match state["version"].as_u64() {
            Some(1) => {
                tx.execute_batch(
                    "CREATE TABLE account_archive(id TEXT PRIMARY KEY NOT NULL, body TEXT NOT NULL);
                     CREATE TABLE account_audit(seq INTEGER PRIMARY KEY, body TEXT NOT NULL);",
                )?;
                state["version"] = json!(2);
                crate::accounts::migrate_failures(&mut state, crate::now_ms())?;
                Self::save(&tx, &mut state)?;
            }
            Some(2) => {
                tx.prepare("SELECT id, body FROM account_archive LIMIT 0")?;
                tx.prepare("SELECT seq, body FROM account_audit LIMIT 0")?;
            }
            _ => return Err(fail(503, "unsupported_workflow_database_version")),
        }
        tx.commit()?;
        Ok(store)
    }

    fn load(db: &Connection) -> Result<Value> {
        let body: Option<String> = db
            .query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0))
            .optional()?;
        match body {
            Some(body) => Self::decode(&body),
            None => Ok(json!({"version": 1, "audit": []})),
        }
    }

    fn decode(body: &str) -> Result<Value> {
        serde_json::from_str(body).map_err(|_| fail(503, "workflow_state_invalid"))
    }

    pub(crate) fn working_state(&self) -> Result<Value> {
        Self::load(&self.db)
    }

    /// Full logical snapshot for export and recovery. Normal worker passes and
    /// HTTP requests only need the working set or a single archived receipt.
    pub fn read(&self) -> Result<Value> {
        let mut state = self.working_state()?;
        let mut query = self.db.prepare("SELECT id, body FROM account_archive")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, String>(0)?;
            state["accountAccess"]["requests"][id] = Self::decode(&row.get::<_, String>(1)?)?;
        }
        let mut query = self
            .db
            .prepare("SELECT body FROM account_audit ORDER BY seq")?;
        let audit = state["audit"]
            .as_array_mut()
            .ok_or_else(|| fail(503, "workflow_state_invalid"))?;
        for row in query.query_map([], |row| row.get::<_, String>(0))? {
            audit.push(Self::decode(&row?)?);
        }
        Ok(state)
    }

    pub(crate) fn request(&self, id: &str) -> Result<Value> {
        if let Some(row) = Self::archived(&self.db, id)? {
            return Ok(row);
        }
        Ok(self.working_state()?["accountAccess"]["requests"][id].take())
    }

    pub(crate) fn archived(db: &Connection, id: &str) -> Result<Option<Value>> {
        db.query_row("SELECT body FROM account_archive WHERE id=?1", [id], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .as_deref()
        .map(Self::decode)
        .transpose()
    }

    pub(crate) fn page(
        &self,
        state: &Value,
        after: &str,
        limit: usize,
    ) -> Result<Vec<(String, Value)>> {
        let mut page = std::collections::BTreeMap::new();
        let mut query = self
            .db
            .prepare("SELECT id, body FROM account_archive WHERE id > ?1 ORDER BY id LIMIT ?2")?;
        let mut rows = query.query(params![after, limit])?;
        while let Some(row) = rows.next()? {
            page.insert(
                row.get::<_, String>(0)?,
                Self::decode(&row.get::<_, String>(1)?)?,
            );
        }
        for (id, row) in state["accountAccess"]["requests"]
            .as_object()
            .into_iter()
            .flatten()
        {
            if id.as_str() > after {
                page.insert(id.clone(), row.clone());
            }
        }
        Ok(page.into_iter().take(limit).collect())
    }

    fn save(tx: &rusqlite::Transaction<'_>, state: &mut Value) -> Result<()> {
        if state["version"] != 2 {
            return Err(fail(503, "unsupported_workflow_database_version"));
        }
        // Rows with outstanding result messages remain in the working set.
        if let Some(requests) = state
            .pointer_mut("/accountAccess/requests")
            .and_then(Value::as_object_mut)
        {
            let mut insert = tx.prepare("INSERT INTO account_archive(id,body) VALUES(?1,?2)")?;
            let mut finished = Vec::new();
            for (id, row) in requests.iter() {
                if crate::accounts::terminal(row)
                    && (!row["sourceEventId"].is_string()
                        || !row["resultEventId"].is_null()
                        || row["resultAbandonedAt"].is_u64())
                {
                    insert.execute(params![id, serde_json::to_string(row)?])?;
                    finished.push(id.clone());
                }
            }
            for id in finished {
                requests.remove(&id);
            }
        }
        let mut audit = tx.prepare("INSERT INTO account_audit(body) VALUES(?1)")?;
        for entry in state["audit"]
            .as_array_mut()
            .ok_or_else(|| fail(503, "workflow_state_invalid"))?
            .drain(..)
        {
            audit.execute([serde_json::to_string(&entry)?])?;
        }
        tx.execute("INSERT INTO state(id,body) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET body=excluded.body",
            params![serde_json::to_string(&state)?])?;
        Ok(())
    }

    /// Read the working set under BEGIN IMMEDIATE. The audit array is an
    /// append-only batch and archived requests are available via read(). The
    /// closure must not perform external I/O.
    pub fn transaction<T>(&mut self, operation: impl FnOnce(&mut Value) -> Result<T>) -> Result<T> {
        self.transaction_sql(|state, _| operation(state))
    }

    pub(crate) fn transaction_sql<T>(
        &mut self,
        operation: impl FnOnce(&mut Value, &rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut state = Self::load(&tx)?;
        if state["version"] != 2 {
            return Err(fail(503, "unsupported_workflow_database_version"));
        }
        let result = operation(&mut state, &tx)?;
        Self::save(&tx, &mut state)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn bind(&mut self, server: &str, origin: &str) -> Result<()> {
        self.transaction(|state| {
            let binding = json!({"serverName":server,"palpoOrigin":origin});
            if !state["serverBinding"].is_null() && state["serverBinding"] != binding {
                return Err(fail(409, "workflow_server_binding_mismatch"));
            }
            state["serverBinding"] = binding;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_lock_is_released_even_without_running_destructors() {
        const CHILD_PATH: &str = "PALPO_TEST_OPERATIONS_LOCK_CHILD";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            let _store = Store::open(Path::new(&path)).unwrap();
            std::process::exit(0);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owner.sqlite");
        let marker = dir.path().join("owner.sqlite.lock");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::owner_lock_is_released_even_without_running_destructors",
            ])
            .env(CHILD_PATH, &path)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(marker.exists());
        let store = Store::open(&path).unwrap();
        assert!(Store::open(&path).is_err());
        drop(store);
        std::fs::write(&marker, "legacy pid").unwrap();
        assert!(Store::open(&path).is_err());
    }

    #[test]
    fn failed_migration_rolls_back_archive_schema_and_legacy_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollback.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE state(id INTEGER PRIMARY KEY, body TEXT NOT NULL);
             CREATE TRIGGER refuse_update BEFORE UPDATE ON state
             BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )
        .unwrap();
        let legacy = json!({
            "version":1, "audit":[{"action":"initial"}],
            "accountAccess":{"requests":{"a":{"status":"expired"}}}
        });
        db.execute("INSERT INTO state VALUES(1, ?1)", [legacy.to_string()])
            .unwrap();
        drop(db);
        assert!(Store::open(&path).is_err());
        let db = Connection::open(&path).unwrap();
        assert_eq!(Store::load(&db).unwrap(), legacy);
        let created: usize = db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name IN ('account_archive', 'account_audit')",
            [], |row| row.get(0)
        ).unwrap();
        assert_eq!(created, 0);
        db.execute("DROP TRIGGER refuse_update", []).unwrap();
        drop(db);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.request("a").unwrap()["status"], "expired");
    }

    #[test]
    fn migrated_retries_do_not_reopen_exhausted_work() {
        let db = Connection::open_in_memory().unwrap();
        db.execute(
            "CREATE TABLE state(id INTEGER PRIMARY KEY, body TEXT NOT NULL)",
            [],
        )
        .unwrap();
        let legacy = json!({
            "version": 1, "audit": [], "accountAccess":{"requests":{
                "attempted":{"status":"registering","attempted":true,"retryCount":10,
                    "lastError":"palpo_unreachable","password":"secret","deviceId":"original"},
                "approved":{"status":"approved","retryCount":8,"password":"secret"},
                "failed_notice":{"status":"rejected","sourceEventId":"$a","retryCount":8,
                    "lastError":"palpo_unreachable"},
                "unsent":{"status":"expired","sourceEventId":"$b","retryCount":9}
            }}
        });
        db.execute("INSERT INTO state VALUES(1, ?1)", [legacy.to_string()])
            .unwrap();
        let store = Store::initialize(db, None).unwrap();
        let working = store.working_state().unwrap();
        let rows = &working["accountAccess"]["requests"];
        assert_eq!(rows["attempted"]["status"], "reconciling");
        assert_eq!(rows["attempted"]["deviceId"], "original");
        assert!(rows["attempted"]["password"].is_null());
        assert!(rows["attempted"]["retryCount"].is_null());
        assert_eq!(
            store.request("approved").unwrap()["status"],
            "registration_failed"
        );
        assert!(store.request("approved").unwrap()["password"].is_null());
        assert!(rows["failed_notice"].is_null());
        let archived = store.request("failed_notice").unwrap();
        assert!(archived["resultAbandonedAt"].is_u64());
        assert_eq!(archived["retryCount"], 8);
        assert_eq!(rows["unsent"]["status"], "expired");
        assert!(rows["unsent"]["retryCount"].is_null());
        assert_eq!(store.read().unwrap()["audit"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn v1_migration_preserves_receipts_audits_and_pending_result_messages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute(
            "CREATE TABLE state(id INTEGER PRIMARY KEY,body TEXT NOT NULL)",
            [],
        )
        .unwrap();
        let mut legacy = json!({
            "version":1, "audit":[{"action":"first"},{"action":"second"}],
            "accountAccess":{"cursor":"123", "requests":{
                "a":{"status":"rejected","sourceEventId":"$a","resultEventId":"$b","receiptHash":"kept"},
                "b":{"status":"registered","sourceEventId":"$c"},
                "c":{"status":"approved","attempted":true}
            }}
        });
        db.execute("INSERT INTO state VALUES(1, ?1)", [legacy.to_string()])
            .unwrap();
        drop(db);
        legacy["version"] = json!(2);
        for _ in 0..2 {
            let store = Store::open(&path).unwrap();
            let working = store.working_state().unwrap();
            assert_eq!(
                working["accountAccess"]["requests"]
                    .as_object()
                    .unwrap()
                    .len(),
                2
            );
            assert_eq!(working["audit"], json!([]));
            assert_eq!(store.request("a").unwrap()["receiptHash"], "kept");
            assert_eq!(store.read().unwrap(), legacy);
        }
    }

    #[test]
    fn account_store_preserves_unknown_state_and_existing_writer_fences() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("admin.sqlite");
        let mut store = Store::open(&path).unwrap();
        assert!(Store::open(&path).is_err());
        store
            .transaction(|state| {
                state["historicalExtension"] = json!({"requests":["retained"]});
                Ok(())
            })
            .unwrap();
        // Existing deployments may already have a connection-local writer
        // fence. Preserve it without importing or executing any business data.
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TRIGGER existing_writer_fence BEFORE UPDATE ON state
            WHEN palpo_rust_workflow_writer_v1() != 1
            BEGIN SELECT RAISE(ABORT,'Rust owns workflow writes'); END;",
        )
        .unwrap();
        assert!(old.execute("UPDATE state SET body=body", []).is_err());
        let checkpoint = store.read().unwrap();
        let refused: Result<()> = store.transaction(|state| {
            state["historicalExtension"] = Value::Null;
            Err(fail(409, "fixture_failure"))
        });
        assert!(refused.is_err());
        assert_eq!(store.read().unwrap(), checkpoint);
        drop(store);
        let mut reopened = Store::open(&path).unwrap();
        reopened
            .transaction(|state| {
                assert_eq!(*state, checkpoint);
                state["accountAccess"] = json!({"requests":{}});
                Ok(())
            })
            .unwrap();
        assert_eq!(
            reopened.read().unwrap()["historicalExtension"],
            checkpoint["historicalExtension"]
        );
    }
}
