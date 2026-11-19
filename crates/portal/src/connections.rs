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
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS pairings (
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
             );",
        )?;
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

    pub fn approve(&self, code: &str, identity: &str) -> rusqlite::Result<bool> {
        let changed = self.0.lock().expect("connection registry mutex").execute(
            "UPDATE pairings SET approved_by = ?1 WHERE user_code = ?2
             AND expires_at > ?3 AND approved_by IS NULL",
            params![identity, code, now()],
        )?;
        Ok(changed == 1)
    }

    pub fn exchange(&self, code: &str) -> rusqlite::Result<Exchange> {
        let mut db = self.0.lock().expect("connection registry mutex");
        let tx = db.transaction()?;
        let code_hash = hash(code);
        let now = now();
        let row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT label, approved_by FROM pairings WHERE device_hash = ?1 AND expires_at > ?2",
                params![code_hash, now],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (label, approver) = match row {
            None => return Ok(Exchange::Invalid),
            Some((_, None)) => return Ok(Exchange::Pending),
            Some((label, Some(approver))) => (label, approver),
        };

        let token = random_hex::<32>();
        tx.execute("DELETE FROM pairings WHERE device_hash = ?1", [code_hash])?;
        tx.execute("DELETE FROM devices WHERE expires_at <= ?1", [now])?;
        tx.execute(
            "INSERT INTO devices (id, token_hash, label, approved_by, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                random_hex::<16>(),
                hash(&token),
                label,
                approver,
                now + SESSION_SECONDS
            ],
        )?;
        tx.commit()?;
        Ok(Exchange::Ready(token))
    }

    pub fn valid(&self, token: &str) -> rusqlite::Result<bool> {
        self.0.lock().expect("connection registry mutex").query_row(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE token_hash = ?1 AND expires_at > ?2)",
            params![hash(token), now()],
            |row| row.get(0),
        )
    }

    pub fn list(&self) -> rusqlite::Result<Vec<Device>> {
        let db = self.0.lock().expect("connection registry mutex");
        let mut stmt = db.prepare(
            "SELECT id, label, approved_by, expires_at FROM devices WHERE expires_at > ?1
             ORDER BY expires_at DESC, label",
        )?;
        stmt.query_map([now()], |row| {
            Ok(Device {
                id: row.get(0)?,
                label: row.get(1)?,
                approved_by: row.get(2)?,
                expires_at: row.get(3)?,
            })
        })?
        .collect()
    }

    pub fn revoke(&self, id: &str) -> rusqlite::Result<bool> {
        Ok(self
            .0
            .lock()
            .expect("connection registry mutex")
            .execute("DELETE FROM devices WHERE id = ?1", [id])?
            == 1)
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
        email: &str,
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
            "INSERT INTO browser_sessions (token_hash, email, workos_session_id, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![hash(&token), email, session_id, expires_at],
        )?;
        tx.commit()?;
        Ok(token)
    }

    pub fn browser_identity(&self, token: &str) -> rusqlite::Result<Option<String>> {
        self.0
            .lock()
            .expect("connection registry mutex")
            .query_row(
                "SELECT email FROM browser_sessions WHERE token_hash = ?1 AND expires_at > ?2",
                params![hash(token), now()],
                |row| row.get(0),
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
