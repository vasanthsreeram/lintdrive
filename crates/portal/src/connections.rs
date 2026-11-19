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
                 approved_by TEXT,
                 account_id TEXT
             );
             CREATE TABLE IF NOT EXISTS devices (
                 id TEXT PRIMARY KEY NOT NULL,
                 token_hash TEXT UNIQUE NOT NULL,
                 label TEXT NOT NULL,
                 approved_by TEXT NOT NULL,
                 expires_at INTEGER NOT NULL,
                 account_id TEXT
             );
             CREATE TABLE IF NOT EXISTS browser_sessions (
                 token_hash TEXT PRIMARY KEY NOT NULL,
                 email TEXT NOT NULL,
                 workos_session_id TEXT NOT NULL,
                 expires_at INTEGER NOT NULL,
                 account_id TEXT
             );",
        )?;
        for table in ["pairings", "devices", "browser_sessions"] {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'account_id')",
                [table],
                |row| row.get(0),
            )?;
            if !exists {
                tx.execute(
                    &format!("ALTER TABLE {table} ADD COLUMN account_id TEXT"),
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
        let active: u32 = tx.query_row("SELECT count(*) FROM pairings", [], |row| row.get(0))?;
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
        let changed = self.0.lock().expect("connection registry mutex").execute(
            "UPDATE pairings SET approved_by = ?1, account_id = ?2 WHERE user_code = ?3
             AND expires_at > ?4 AND approved_by IS NULL",
            params![identity.email, identity.account_id, code, now()],
        )?;
        Ok(changed == 1)
    }

    pub fn exchange(&self, code: &str) -> rusqlite::Result<Exchange> {
        let mut db = self.0.lock().expect("connection registry mutex");
        let tx = db.transaction()?;
        let code_hash = hash(code);
        let now = now();
        let row: Option<(String, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT label, approved_by, account_id
                 FROM pairings WHERE device_hash = ?1 AND expires_at > ?2",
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
        tx.execute("DELETE FROM pairings WHERE device_hash = ?1", [code_hash])?;
        tx.execute("DELETE FROM devices WHERE expires_at <= ?1", [now])?;
        tx.execute(
            "INSERT INTO devices (id, token_hash, label, approved_by, expires_at, account_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                random_hex::<16>(),
                hash(&token),
                label,
                approver,
                now + SESSION_SECONDS,
                account_id
            ],
        )?;
        tx.commit()?;
        Ok(Exchange::Ready(token))
    }

    pub fn device_identity(&self, token: &str) -> rusqlite::Result<Option<Identity>> {
        self.0.lock().expect("connection registry mutex").query_row(
            "SELECT approved_by, account_id FROM devices WHERE token_hash = ?1 AND expires_at > ?2",
            params![hash(token), now()],
            |row| Ok(Identity { email: row.get(0)?, account_id: row.get(1)? }),
        ).optional()
    }

    pub fn list(&self, identity: &Identity) -> rusqlite::Result<Vec<Device>> {
        let db = self.0.lock().expect("connection registry mutex");
        let mut stmt = db.prepare(
            "SELECT id, label, approved_by, expires_at FROM devices WHERE expires_at > ?1
             AND account_id IS ?2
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
        Ok(self.0.lock().expect("connection registry mutex").execute(
            "DELETE FROM devices WHERE id = ?1 AND account_id IS ?2",
            params![id, identity.account_id],
        )? == 1)
    }

    pub fn disconnect(&self, token: &str) -> rusqlite::Result<()> {
        self.0
            .lock()
            .expect("connection registry mutex")
            .execute("DELETE FROM devices WHERE token_hash = ?1", [hash(token)])?;
        Ok(())
    }

    pub fn start_browser_session(
        &self,
        identity: &Identity,
        session_id: &str,
        expires_at: i64,
    ) -> rusqlite::Result<String> {
        let mut db = self.0.lock().expect("connection registry mutex");
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM browser_sessions WHERE expires_at <= ?1",
            [now()],
        )?;
        let token = random_hex::<32>();
        tx.execute(
            "INSERT INTO browser_sessions (token_hash, email, workos_session_id, expires_at, account_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![hash(&token), identity.email, session_id, expires_at, identity.account_id],
        )?;
        tx.commit()?;
        Ok(token)
    }

    pub fn browser_identity(&self, token: &str) -> rusqlite::Result<Option<Identity>> {
        self.0
            .lock()
            .expect("connection registry mutex")
            .query_row(
                "SELECT email, account_id FROM browser_sessions WHERE token_hash = ?1 AND expires_at > ?2",
                params![hash(token), now()],
                |row| Ok(Identity { email: row.get(0)?, account_id: row.get(1)? }),
            )
            .optional()
    }

    pub fn end_browser_session(&self, token: &str) -> rusqlite::Result<Option<String>> {
        self.0
            .lock()
            .expect("connection registry mutex")
            .query_row(
                "DELETE FROM browser_sessions WHERE token_hash = ?1 RETURNING workos_session_id",
                [hash(token)],
                |row| row.get(0),
            )
            .optional()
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
}
