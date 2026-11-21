use std::{
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

const CODE_SECONDS: i64 = 300;
const SESSION_SECONDS: i64 = 86_400;

pub struct Connections(Mutex<Connection>);

pub struct Identity {
    pub email: String,
    pub account_id: Option<String>,
}

impl Identity {
    pub fn operator(email: String) -> Self {
        Self {
            email,
            account_id: None,
        }
    }
}

#[derive(Serialize)]
pub struct Pairing {
    pub device_code: String,
    pub user_code: String,
    pub expires_in: i64,
    pub interval: u64,
}

#[derive(Serialize)]
pub struct Device {
    pub id: String,
    pub label: String,
    pub approved_by: String,
    pub expires_at: i64,
}

pub enum Exchange {
    Invalid,
    Pending,
    Ready(String),
}

impl Connections {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let mut db = Connection::open(path)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS pairings (
                 device_hash TEXT PRIMARY KEY NOT NULL,
                 user_code TEXT UNIQUE NOT NULL,
                 label TEXT NOT NULL,
                 expires_at INTEGER NOT NULL,
                 approved_by TEXT
             );
             CREATE TABLE IF NOT EXISTS devices (
                 id TEXT PRIMARY KEY NOT NULL,
                 token_hash TEXT UNIQUE NOT NULL,
                 label TEXT NOT NULL,
                 approved_by TEXT NOT NULL,
                 expires_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS browser_sessions (
                 token_hash TEXT PRIMARY KEY NOT NULL,
                 email TEXT NOT NULL,
                 workos_session_id TEXT NOT NULL,
                 expires_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS personal_pairings (
                 device_hash TEXT PRIMARY KEY NOT NULL,
                 label TEXT NOT NULL,
                 expires_at INTEGER NOT NULL,
                 approved_by TEXT NOT NULL,
                 account_id TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS personal_devices (
                 id TEXT PRIMARY KEY NOT NULL,
                 token_hash TEXT UNIQUE NOT NULL,
                 label TEXT NOT NULL,
                 approved_by TEXT NOT NULL,
                 expires_at INTEGER NOT NULL,
                 account_id TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS personal_browser_sessions (
                 token_hash TEXT PRIMARY KEY NOT NULL,
                 email TEXT NOT NULL,
                 workos_session_id TEXT NOT NULL,
                 expires_at INTEGER NOT NULL,
                 account_id TEXT NOT NULL
             );",
        )?;
        // Preserve operator records in their original tables so rollback cannot
        // read a personal token as an operator token. Move the staging layout if present.
        for (table, fields) in [
            (
                "pairings",
                "device_hash, label, expires_at, approved_by, account_id",
            ),
            (
                "devices",
                "id, token_hash, label, approved_by, expires_at, account_id",
            ),
            (
                "browser_sessions",
                "token_hash, email, workos_session_id, expires_at, account_id",
            ),
        ] {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'account_id')",
                [table],
                |row| row.get(0),
            )?;
            if exists {
                tx.execute(
                    &format!("INSERT INTO personal_{table} ({fields}) +                              SELECT {fields} FROM {table} WHERE account_id IS NOT NULL"),
                    [],
                )?;
                tx.execute(
                    &format!("DELETE FROM {table} WHERE account_id IS NOT NULL"),
                    [],
                )?;
            }
        }
        tx.commit()?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        Ok(Self(Mutex::new(db)))
    }

    pub fn start(&self, label: &str) -> rusqlite::Result<Option<Pairing>> {
        let mut db = self.0.lock().expect("connection registry mutex");
        let tx = db.transaction()?;
        let now = now();
        tx.execute("DELETE FROM pairings WHERE expires_at <= ?1", [now])?;
        tx.execute(
            "DELETE FROM personal_pairings WHERE expires_at <= ?1",
            [now],
        )?;
        let active: u32 = tx.query_row(
            "SELECT (SELECT count(*) FROM pairings) + (SELECT count(*) FROM personal_pairings)",
            [],
            |row| row.get(0),
        )?;
        if active >= 64 {
            return Ok(None);
        }

        let device_code = random_hex::<32>();
        let raw = random_hex::<4>().to_ascii_uppercase();
        let user_code = format!("{}-{}", &raw[..4], &raw[4..]);
        tx.execute(
            "INSERT INTO pairings (device_hash, user_code, label, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![hash(&device_code), user_code, label, now + CODE_SECONDS],
        )?;
        tx.commit()?;
        Ok(Some(Pairing {
            device_code,
            user_code,
            expires_in: CODE_SECONDS,
            interval: 3,
        }))
    }

    pub fn review(&self, code: &str) -> rusqlite::Result<Option<String>> {
        self.0
            .lock()
            .expect("connection registry mutex")
            .query_row(
                "SELECT label FROM pairings WHERE user_code = ?1 AND expires_at > ?2
                 AND approved_by IS NULL",
                params![code, now()],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn approve(&self, code: &str, identity: &Identity) -> rusqlite::Result<bool> {
        let mut db = self.0.lock().expect("connection registry mutex");
        if let Some(account_id) = &identity.account_id {
            let tx = db.transaction()?;
            let changed = tx.execute(
                "INSERT INTO personal_pairings (device_hash, label, expires_at, approved_by, account_id)
                 SELECT device_hash, label, expires_at, ?1, ?2 FROM pairings
                 WHERE user_code = ?3 AND expires_at > ?4 AND approved_by IS NULL",
                params![identity.email, account_id, code, now()],
            )?;
            if changed == 1 {
                tx.execute("DELETE FROM pairings WHERE user_code = ?1", [code])?;
            }
            tx.commit()?;
            Ok(changed == 1)
        } else {
            Ok(db.execute(
                "UPDATE pairings SET approved_by = ?1 WHERE user_code = ?2
                 AND expires_at > ?3 AND approved_by IS NULL",
                params![identity.email, code, now()],
            )? == 1)
        }
    }

    pub fn exchange(&self, code: &str) -> rusqlite::Result<Exchange> {
        let mut db = self.0.lock().expect("connection registry mutex");
        let tx = db.transaction()?;
        let code_hash = hash(code);
        let now = now();
        let row: Option<(String, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT label, approved_by, NULL FROM pairings
                 WHERE device_hash = ?1 AND expires_at > ?2
                 UNION ALL
                 SELECT label, approved_by, account_id FROM personal_pairings
                 WHERE device_hash = ?1 AND expires_at > ?2",
                params![code_hash, now],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (label, approver, account_id) = match row {
            None => return Ok(Exchange::Invalid),
            Some((_, None, _)) => return Ok(Exchange::Pending),
            Some((label, Some(approver), account_id)) => (label, approver, account_id),
        };

        let token = random_hex::<32>();
        let id = random_hex::<16>();
        let token_hash = hash(&token);
        let expires_at = now + SESSION_SECONDS;
        if let Some(account_id) = account_id {
            tx.execute(
                "DELETE FROM personal_pairings WHERE device_hash = ?1",
                [code_hash],
            )?;
            tx.execute("DELETE FROM personal_devices WHERE expires_at <= ?1", [now])?;
            tx.execute(
                "INSERT INTO personal_devices (id, token_hash, label, approved_by, expires_at, account_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![id, token_hash, label, approver, expires_at, account_id],
            )?;
        } else {
            tx.execute("DELETE FROM pairings WHERE device_hash = ?1", [code_hash])?;
            tx.execute("DELETE FROM devices WHERE expires_at <= ?1", [now])?;
            tx.execute(
                "INSERT INTO devices (id, token_hash, label, approved_by, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, token_hash, label, approver, expires_at],
            )?;
        }
        tx.commit()?;
        Ok(Exchange::Ready(token))
    }

    pub fn device_identity(&self, token: &str) -> rusqlite::Result<Option<Identity>> {
        self.0.lock().expect("connection registry mutex").query_row(
            "SELECT approved_by, NULL FROM devices WHERE token_hash = ?1 AND expires_at > ?2
             UNION ALL
             SELECT approved_by, account_id FROM personal_devices WHERE token_hash = ?1 AND expires_at > ?2",
            params![hash(token), now()],
            |row| Ok(Identity { email: row.get(0)?, account_id: row.get(1)? }),
        ).optional()
    }

    pub fn list(&self, identity: &Identity) -> rusqlite::Result<Vec<Device>> {
        let db = self.0.lock().expect("connection registry mutex");
        let mut stmt = db.prepare(
            "SELECT id, label, approved_by, expires_at FROM devices WHERE expires_at > ?1 AND ?2 IS NULL
             UNION ALL
             SELECT id, label, approved_by, expires_at FROM personal_devices
             WHERE expires_at > ?1 AND account_id = ?2
             ORDER BY expires_at DESC, label",
        )?;
        stmt.query_map(params![now(), identity.account_id], |row| {
            Ok(Device {
                id: row.get(0)?,
                label: row.get(1)?,
                approved_by: row.get(2)?,
                expires_at: row.get(3)?,
            })
        })?
        .collect()
    }

    pub fn revoke(&self, id: &str, identity: &Identity) -> rusqlite::Result<bool> {
        let db = self.0.lock().expect("connection registry mutex");
        let changed = if let Some(account_id) = &identity.account_id {
            db.execute(
                "DELETE FROM personal_devices WHERE id = ?1 AND account_id = ?2",
                params![id, account_id],
            )?
        } else {
            db.execute("DELETE FROM devices WHERE id = ?1", [id])?
        };
        Ok(changed == 1)
    }

    pub fn disconnect(&self, token: &str) -> rusqlite::Result<()> {
        let mut db = self.0.lock().expect("connection registry mutex");
        let tx = db.transaction()?;
        let token_hash = hash(token);
        tx.execute(
            "DELETE FROM personal_devices WHERE token_hash = ?1",
            [&token_hash],
        )?;
        tx.execute("DELETE FROM devices WHERE token_hash = ?1", [&token_hash])?;
        tx.commit()
    }

    pub fn start_browser_session(
        &self,
        identity: &Identity,
        session_id: &str,
        expires_at: i64,
    ) -> rusqlite::Result<String> {
        let mut db = self.0.lock().expect("connection registry mutex");
        let tx = db.transaction()?;
        let token = random_hex::<32>();
        let token_hash = hash(&token);
        if let Some(account_id) = &identity.account_id {
            tx.execute(
                "DELETE FROM personal_browser_sessions WHERE expires_at <= ?1",
                [now()],
            )?;
            tx.execute(
                "INSERT INTO personal_browser_sessions (token_hash, email, workos_session_id, expires_at, account_id)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![token_hash, identity.email, session_id, expires_at, account_id],
            )?;
        } else {
            tx.execute(
                "DELETE FROM browser_sessions WHERE expires_at <= ?1",
                [now()],
            )?;
            tx.execute(
                "INSERT INTO browser_sessions (token_hash, email, workos_session_id, expires_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![token_hash, identity.email, session_id, expires_at],
            )?;
        }
        tx.commit()?;
        Ok(token)
    }

    pub fn browser_identity(&self, token: &str) -> rusqlite::Result<Option<Identity>> {
        self.0
            .lock()
            .expect("connection registry mutex")
            .query_row(
                "SELECT email, NULL FROM browser_sessions WHERE token_hash = ?1 AND expires_at > ?2
                 UNION ALL
                 SELECT email, account_id FROM personal_browser_sessions
                 WHERE token_hash = ?1 AND expires_at > ?2",
                params![hash(token), now()],
                |row| {
                    Ok(Identity {
                        email: row.get(0)?,
                        account_id: row.get(1)?,
                    })
                },
            )
            .optional()
    }

    pub fn end_browser_session(&self, token: &str) -> rusqlite::Result<Option<String>> {
        let db = self.0.lock().expect("connection registry mutex");
        let token_hash = hash(token);
        let personal = db.query_row(
            "DELETE FROM personal_browser_sessions WHERE token_hash = ?1 RETURNING workos_session_id",
            [&token_hash], |row| row.get(0),
        ).optional()?;
        if personal.is_some() {
            Ok(personal)
        } else {
            db.query_row(
                "DELETE FROM browser_sessions WHERE token_hash = ?1 RETURNING workos_session_id",
                [&token_hash],
                |row| row.get(0),
            )
            .optional()
        }
    }
}

#[cfg(test)]
impl Connections {
    /// Moves a device session's expiry into the past.
    pub fn expire_for_test(&self, token: &str) {
        let db = self.0.lock().unwrap();
        for table in ["devices", "personal_devices"] {
            db.execute(
                &format!("UPDATE {table} SET expires_at = ?1 WHERE token_hash = ?2"),
                params![now() - 1, hash(token)],
            )
            .unwrap();
        }
    }
}

pub(crate) fn random_hex<const N: usize>() -> String
where
    rand::distr::StandardUniform: rand::distr::Distribution<[u8; N]>,
{
    rand::random::<[u8; N]>()
        .iter()
        .map(|value| format!("{value:02x}"))
        .collect()
}

fn hash(value: &str) -> String {
    format!("{:x}", Sha256::digest(value))
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before Unix epoch")
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn migration_preserves_legacy_operator_device_scope() {
        let file = tempfile::NamedTempFile::new().unwrap();
        {
            let db = Connection::open(file.path()).unwrap();
            db.execute_batch(
                "CREATE TABLE devices (
                   id text PRIMARY KEY, token_hash text NOT NULL, label text NOT NULL,
                   approved_by text NOT NULL, expires_at integer NOT NULL
                );",
            )
            .unwrap();
            db.execute(
                "INSERT INTO devices VALUES ('existing', ?1, 'Old device', 'owner@example.test', ?2)",
                params![hash("old-device-token"), now() + 3600],
            )
            .unwrap();
        }
        let registry = Connections::open(file.path()).unwrap();
        let owner = registry
            .device_identity("old-device-token")
            .unwrap()
            .unwrap();
        assert_eq!(owner.email, "owner@example.test");
        assert!(owner.account_id.is_none());
        assert_eq!(registry.list(&owner).unwrap().len(), 1);
        let personal = Identity {
            email: "member@example.test".into(),
            account_id: Some("member-tenant".into()),
        };
        assert!(registry.list(&personal).unwrap().is_empty());
        assert!(!registry.revoke("existing", &personal).unwrap());
        assert!(registry.revoke("existing", &owner).unwrap());
    }

    #[tokio::test]
    #[ignore = "requires a copy of the production portal executable that predates personal storage"]
    async fn rollback_binary_cannot_use_personal_credentials() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let registry = Connections::open(file.path()).unwrap();
        let personal = Identity {
            email: "personal@example.test".into(),
            account_id: Some("fixture-account".into()),
        };
        let operator = Identity::operator("owner@example.test".into());
        let (personal_token, owner_token) =
            (pair(&registry, &personal), pair(&registry, &operator));
        let pending = registry
            .start("Unexchanged personal pairing")
            .unwrap()
            .unwrap();
        assert!(registry.approve(&pending.user_code, &personal).unwrap());
        drop(registry);

        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let origin = format!("http://{port}");
        let old_binary = std::env::var_os("LINTDRIVE_TEST_LEGACY_BINARY").unwrap();
        let child = std::process::Command::new(old_binary)
            .env_clear()
            .env("LINTDRIVE_LOCAL_PREVIEW", "1")
            .env("LINTDRIVE_PORTAL_BIND", port.to_string())
            .env("LINTDRIVE_CONNECTION_DB", file.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let _legacy = LegacyProcess(child);
        let http = reqwest::Client::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(response) = http.get(format!("{origin}/healthz")).send().await
                    && response.status().is_success()
                {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        let stores = format!("{origin}/api/storage");
        assert_eq!(
            http.get(&stores)
                .bearer_auth(personal_token)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::UNAUTHORIZED,
        );
        assert_eq!(
            http.get(&stores)
                .bearer_auth(owner_token)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK,
        );
        assert_eq!(
            http.post(format!("{origin}/api/device/token"))
                .json(&json!({"device_code": pending.device_code}))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::BAD_REQUEST,
        );
    }

    fn pair(registry: &Connections, identity: &Identity) -> String {
        let pairing = registry.start("Device").unwrap().unwrap();
        assert!(registry.approve(&pairing.user_code, identity).unwrap());
        let Exchange::Ready(token) = registry.exchange(&pairing.device_code).unwrap() else {
            panic!("Pairing did not produce a device token");
        };
        token
    }

    struct LegacyProcess(std::process::Child);

    impl Drop for LegacyProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
