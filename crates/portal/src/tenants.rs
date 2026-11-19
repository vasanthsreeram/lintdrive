use std::{env, error::Error, io, sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use deadpool_postgres::{Manager, Pool, Runtime};
use futures_util::StreamExt;
use reqwest::redirect::Policy;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio_postgres::{Config, NoTls, Row};
use url::Url;

use crate::{
    ApiError, ApiResult,
    connections::random_hex,
    storage::{MAX_OBJECT_BYTES, expected_upload_size, valid_name},
};

const PERSONAL_STORE: &str = "personal";
const PAGE_SIZE: i64 = 100;
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const READ_TIMEOUT: Duration = Duration::from_secs(600);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct Tenants {
    db: Pool,
    objects: ObjectStore,
    uploads: Arc<Semaphore>,
    max_upload_bytes: u64,
}

#[derive(Clone)]
struct ObjectStore {
    http: reqwest::Client,
    bucket: Arc<Bucket>,
    credentials: Arc<Credentials>,
}

#[derive(Serialize)]
pub struct Quota {
    limit_bytes: i64,
    used_bytes: i64,
    reserved_bytes: i64,
    available_bytes: i64,
}

#[derive(Serialize)]
struct Object {
    name: String,
    size_bytes: i64,
}

#[derive(Serialize)]
pub struct ObjectPage {
    objects: Vec<Object>,
    next_after: Option<String>,
}

struct PendingUpload {
    db: Pool,
    blob_id: String,
    active: bool,
}

impl Drop for PendingUpload {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let db = self.db.clone();
        let blob_id = std::mem::take(&mut self.blob_id);
        tokio::spawn(async move {
            if let Ok(client) = db.get().await {
                // Keep the old deadline for physical cleanup. A canceled remote upload
                // can still reach the bucket after our request is gone.
                let _ = client
                    .execute(
                        "UPDATE lintdrive_objects SET state = 'deleting'
                         WHERE blob_id = $1 AND state = 'uploading'",
                        &[&blob_id],
                    )
                    .await;
            }
        });
    }
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "personal_storage_unavailable",
    )
}

fn quota_exceeded() -> ApiError {
    ApiError::new(StatusCode::INSUFFICIENT_STORAGE, "quota_exceeded")
}

fn object_not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "object_not_found")
}

fn checked_name(name: &str) -> ApiResult<()> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_object_name",
        ))
    }
}

pub fn personal_storage(store: &str) -> ApiResult<()> {
    if store == PERSONAL_STORE {
        Ok(())
    } else {
        Err(ApiError::new(StatusCode::NOT_FOUND, "unknown_storage"))
    }
}

pub fn store_list() -> serde_json::Value {
    serde_json::json!([{"id":PERSONAL_STORE,"name":"Personal drive","route":"Private storage"}])
}

fn value(key: &str) -> Result<String, Box<dyn Error>> {
    let value = env::var(key).map_err(|_| format!("Configure {key} for personal storage."))?;
    if value.is_empty() {
        return Err(format!("Configure {key} for personal storage.").into());
    }
    Ok(value)
}

#[cfg(unix)]
fn postgres_socket_config(socket: &str) -> Result<Config, Box<dyn Error>> {
    if !std::path::Path::new(socket).is_absolute() {
        return Err("The personal-storage database requires an absolute Unix socket path.".into());
    }
    let mut config = Config::new();
    config.host_path(socket);
    Ok(config)
}

#[cfg(not(unix))]
fn postgres_socket_config(_socket: &str) -> Result<Config, Box<dyn Error>> {
    Err(
        "LINTDRIVE_TENANT_PG_SOCKET requires a Unix portal host for peer-authenticated PostgreSQL."
            .into(),
    )
}

impl Tenants {
    #[cfg(test)]
    pub fn test_database(&self) -> &Pool {
        &self.db
    }

    pub async fn from_env() -> Result<Option<Self>, Box<dyn Error>> {
        if env::var_os("LINTDRIVE_TENANT_PG_SOCKET").is_none() {
            return Ok(None);
        }
        let mut config = postgres_socket_config(&value("LINTDRIVE_TENANT_PG_SOCKET")?)?;
        let port = env::var("LINTDRIVE_TENANT_PG_PORT")
            .map_or_else(|_| Ok(5432), |port| port.parse::<u16>())?;
        config
            .port(port)
            .connect_timeout(Duration::from_secs(5))
            .user(&value("LINTDRIVE_TENANT_PG_USER")?)
            .dbname(&value("LINTDRIVE_TENANT_PG_DATABASE")?);
        let db = Pool::builder(Manager::new(config, NoTls))
            .max_size(8)
            .runtime(Runtime::Tokio1)
            .wait_timeout(Some(Duration::from_secs(5)))
            .build()?;
        let objects = ObjectStore::from_env()?;
        let max_upload_bytes = env::var("LINTDRIVE_TENANT_MAX_UPLOAD_BYTES")
            .map_or_else(|_| Ok(MAX_OBJECT_BYTES), |size| size.parse::<u64>())?;
        if !(1..=MAX_OBJECT_BYTES).contains(&max_upload_bytes) {
            return Err(
                "Personal storage maximum upload size must be between 1 and 512000000 bytes."
                    .into(),
            );
        }
        let tenant = Self::start(db, objects, max_upload_bytes).await?;
        Ok(Some(tenant))
    }

    async fn start(
        db: Pool,
        objects: ObjectStore,
        max_upload_bytes: u64,
    ) -> Result<Self, Box<dyn Error>> {
        objects.probe().await?;
        db.get()
            .await?
            .batch_execute(include_str!("tenants.sql"))
            .await?;
        let tenant = Self {
            db,
            objects,
            uploads: Arc::new(Semaphore::new(8)),
            max_upload_bytes,
        };
        let cleanup = tenant.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if cleanup.cleanup().await.is_err() {
                    eprintln!("Personal storage cleanup will retry.");
                }
            }
        });
        Ok(tenant)
    }

    pub fn max_upload_bytes(&self) -> u64 {
        self.max_upload_bytes
    }

    pub async fn provision(
        &self,
        client_id: &str,
        subject: &str,
        email: &str,
    ) -> ApiResult<String> {
        let mut hasher = Sha256::new();
        hasher.update(client_id.as_bytes());
        hasher.update([0]);
        hasher.update(subject.as_bytes());
        let id = format!("{:x}", hasher.finalize());
        self.db
            .get()
            .await
            .map_err(|_| unavailable())?
            .execute(
                "INSERT INTO lintdrive_accounts (id, email) VALUES ($1, $2)
             ON CONFLICT (id) DO UPDATE SET email = excluded.email
             WHERE lintdrive_accounts.email IS DISTINCT FROM excluded.email",
                &[&id, &email],
            )
            .await
            .map_err(|_| unavailable())?;
        Ok(id)
    }

    pub async fn quota(&self, id: &str) -> ApiResult<Quota> {
        let row = self
            .db
            .get()
            .await
            .map_err(|_| unavailable())?
            .query_opt(
                "SELECT a.quota_bytes,
                    COALESCE(SUM(o.size_bytes) FILTER (WHERE o.state = 'ready'), 0)::bigint,
                    COALESCE(SUM(o.size_bytes) FILTER (WHERE o.state = 'uploading'
                                                AND o.expires_at > now()), 0)::bigint
             FROM lintdrive_accounts a LEFT JOIN lintdrive_objects o ON o.account_id = a.id
             WHERE a.id = $1 GROUP BY a.id",
                &[&id],
            )
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        Ok(quota_row(&row))
    }

    pub async fn list(&self, id: &str, after: &str) -> ApiResult<ObjectPage> {
        if !after.is_empty() {
            checked_name(after)?;
        }
        let mut objects = self
            .db
            .get()
            .await
            .map_err(|_| unavailable())?
            .query(
                "SELECT name, size_bytes FROM lintdrive_objects
             WHERE account_id = $1 AND state = 'ready' AND name COLLATE \"C\" > $2
             ORDER BY name COLLATE \"C\" LIMIT $3",
                &[&id, &after, &(PAGE_SIZE + 1)],
            )
            .await
            .map_err(|_| unavailable())?
            .into_iter()
            .map(|row| Object {
                name: row.get(0),
                size_bytes: row.get(1),
            })
            .collect::<Vec<_>>();
        let next_after = if objects.len() > PAGE_SIZE as usize {
            objects.pop();
            objects.last().map(|object| object.name.clone())
        } else {
            None
        };
        Ok(ObjectPage {
            objects,
            next_after,
        })
    }

    pub async fn get(&self, id: &str, name: &str) -> ApiResult<Response> {
        checked_name(name)?;
        let row = self
            .db
            .get()
            .await
            .map_err(|_| unavailable())?
            .query_opt(
                "SELECT blob_id, size_bytes FROM lintdrive_objects
             WHERE account_id = $1 AND name = $2 AND state = 'ready'",
                &[&id, &name],
            )
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(object_not_found)?;
        let blob_id: String = row.get(0);
        let size: i64 = row.get(1);
        let response = self.objects.get(&object_key(id, &blob_id)).await?;
        if response.content_length() != Some(size as u64) {
            return Err(unavailable());
        }
        let headers = [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ];
        Ok((
            headers,
            Body::from_stream(
                response
                    .bytes_stream()
                    .map(|chunk| chunk.map_err(|_| io::Error::other("Could not stream object"))),
            ),
        )
            .into_response())
    }

    async fn reserve(&self, id: &str, name: &str, bytes: i64) -> ApiResult<PendingUpload> {
        let mut client = self.db.get().await.map_err(|_| unavailable())?;
        let tx = client.transaction().await.map_err(|_| unavailable())?;
        // Serialize reservations for one account while allowing other accounts to proceed.
        let limit: i64 = tx
            .query_opt(
                "SELECT quota_bytes FROM lintdrive_accounts WHERE id = $1 FOR UPDATE",
                &[&id],
            )
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?
            .get(0);
        let row = tx
            .query_one(
                "SELECT COALESCE(SUM(size_bytes), 0)::bigint, COUNT(*) FILTER (WHERE name = $2)
             FROM lintdrive_objects WHERE account_id = $1 AND
             (state = 'ready' OR (state = 'uploading' AND expires_at > now()))",
                &[&id, &name],
            )
            .await
            .map_err(|_| unavailable())?;
        let occupied: i64 = row.get(0);
        if row.get::<_, i64>(1) != 0 {
            return Err(ApiError::new(StatusCode::CONFLICT, "object_exists"));
        }
        if bytes > limit.saturating_sub(occupied) {
            return Err(quota_exceeded());
        }
        let blob_id = random_hex::<32>();
        let inserted = tx.execute(
            "INSERT INTO lintdrive_objects (account_id, name, blob_id, size_bytes, state, expires_at)
             VALUES ($1, $2, $3, $4, 'uploading', now() + INTERVAL '15 minutes')
             ON CONFLICT DO NOTHING",
            &[&id, &name, &blob_id, &bytes],
        ).await.map_err(|_| unavailable())?;
        if inserted != 1 {
            return Err(ApiError::new(StatusCode::CONFLICT, "object_exists"));
        }
        tx.commit().await.map_err(|_| unavailable())?;
        Ok(PendingUpload {
            db: self.db.clone(),
            blob_id,
            active: true,
        })
    }

    pub async fn put(
        &self,
        id: &str,
        name: &str,
        headers: &HeaderMap,
        body: Body,
    ) -> ApiResult<StatusCode> {
        checked_name(name)?;
        let size = expected_upload_size(headers)?;
        if size > self.max_upload_bytes {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "object_too_large",
            ));
        }
        let _permit = self
            .uploads
            .try_acquire()
            .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "uploads_busy"))?;
        let mut pending = self.reserve(id, name, size as i64).await?;
        self.objects
            .put(&object_key(id, &pending.blob_id), size, body)
            .await?;
        let updated = self
            .db
            .get()
            .await
            .map_err(|_| unavailable())?
            .execute(
                "UPDATE lintdrive_objects SET state = 'ready', expires_at = NULL
             WHERE blob_id = $1 AND state = 'uploading' AND expires_at > now()",
                &[&pending.blob_id],
            )
            .await
            .map_err(|_| unavailable())?;
        if updated != 1 {
            return Err(unavailable());
        }
        pending.active = false;
        Ok(StatusCode::CREATED)
    }

    pub async fn delete(&self, id: &str, name: &str) -> ApiResult<StatusCode> {
        checked_name(name)?;
        let updated = self
            .db
            .get()
            .await
            .map_err(|_| unavailable())?
            .execute(
                "UPDATE lintdrive_objects SET state = 'deleting', expires_at = now()
             WHERE account_id = $1 AND name = $2 AND state = 'ready'",
                &[&id, &name],
            )
            .await
            .map_err(|_| unavailable())?;
        if updated != 1 {
            return Err(object_not_found());
        }
        Ok(StatusCode::NO_CONTENT)
    }

    pub(super) async fn cleanup(&self) -> ApiResult<()> {
        let client = self.db.get().await.map_err(|_| unavailable())?;
        // An expired upload cannot be published. Claim due rows and delay the next
        // attempt before contacting R2, allowing another sweep to retry a crash.
        let rows = client.query(
            "WITH due AS (
               SELECT blob_id FROM lintdrive_objects
               WHERE state <> 'ready' AND expires_at <= now()
               ORDER BY expires_at LIMIT 32 FOR UPDATE SKIP LOCKED
             )
             UPDATE lintdrive_objects o SET state = 'deleting', expires_at = now() + INTERVAL '2 minutes'
             FROM due WHERE o.blob_id = due.blob_id RETURNING o.account_id, o.blob_id",
            &[],
        ).await.map_err(|_| unavailable())?;
        drop(client);
        let mut failures = false;
        for row in rows {
            let id: String = row.get(0);
            let blob_id: String = row.get(1);
            if self
                .objects
                .delete(&object_key(&id, &blob_id))
                .await
                .is_ok()
            {
                self.db
                    .get()
                    .await
                    .map_err(|_| unavailable())?
                    .execute(
                        "DELETE FROM lintdrive_objects WHERE blob_id = $1 AND state = 'deleting'",
                        &[&blob_id],
                    )
                    .await
                    .map_err(|_| unavailable())?;
            } else {
                failures = true;
            }
        }
        if failures { Err(unavailable()) } else { Ok(()) }
    }
}

fn quota_row(row: &Row) -> Quota {
    let limit_bytes = row.get::<_, i64>(0);
    let used_bytes = row.get::<_, i64>(1);
    let reserved_bytes = row.get::<_, i64>(2);
    Quota {
        limit_bytes,
        used_bytes,
        reserved_bytes,
        available_bytes: limit_bytes
            .saturating_sub(used_bytes)
            .saturating_sub(reserved_bytes)
            .max(0),
    }
}

fn object_key(id: &str, blob: &str) -> String {
    format!("personal/{id}/{blob}")
}

impl ObjectStore {
    fn from_env() -> Result<Self, Box<dyn Error>> {
        let endpoint = Url::parse(&value("LINTDRIVE_TENANT_R2_ENDPOINT")?)?;
        let host = endpoint.host_str().unwrap_or_default();
        let account = host
            .strip_suffix(".r2.cloudflarestorage.com")
            .unwrap_or_default();
        if endpoint.scheme() != "https"
            || account.len() != 32
            || !account.bytes().all(|byte| byte.is_ascii_hexdigit())
            || endpoint.as_str().trim_end_matches('/') != endpoint.origin().ascii_serialization()
        {
            return Err("Use the bare HTTPS endpoint of the Cloudflare R2 account.".into());
        }
        let name = value("LINTDRIVE_TENANT_R2_BUCKET")?;
        if !(3..=63).contains(&name.len())
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || name.starts_with('-')
            || name.ends_with('-')
        {
            return Err("Invalid private R2 bucket name.".into());
        }
        Self::new(
            endpoint,
            name,
            Credentials::new(value("AWS_ACCESS_KEY_ID")?, value("AWS_SECRET_ACCESS_KEY")?),
        )
    }

    fn new(endpoint: Url, name: String, credentials: Credentials) -> Result<Self, Box<dyn Error>> {
        let bucket = Bucket::new(endpoint, UrlStyle::Path, name, "auto")?;
        Ok(Self {
            http: reqwest::Client::builder()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .build()?,
            bucket: Arc::new(bucket),
            credentials: Arc::new(credentials),
        })
    }

    async fn probe(&self) -> Result<(), &'static str> {
        let url = self
            .bucket
            .head_bucket(Some(&self.credentials))
            .sign(CLEANUP_TIMEOUT);
        let response = self
            .http
            .head(url)
            .timeout(CLEANUP_TIMEOUT)
            .send()
            .await
            .map_err(|_| "Could not verify the private R2 bucket.")?;
        if !response.status().is_success() {
            return Err(
                "The personal-storage runtime could not authenticate to its private R2 bucket.",
            );
        }
        Ok(())
    }

    async fn get(&self, key: &str) -> ApiResult<reqwest::Response> {
        let url = self
            .bucket
            .get_object(Some(&self.credentials), key)
            .sign(READ_TIMEOUT);
        self.http
            .get(url)
            .timeout(READ_TIMEOUT)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| unavailable())
    }

    async fn put(&self, key: &str, expected: u64, body: Body) -> ApiResult<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        let count = Arc::new(AtomicU64::new(0));
        let received = count.clone();
        let stream = body.into_data_stream().map(move |chunk| {
            let chunk = chunk.map_err(|_| io::Error::other("Incomplete upload"))?;
            if received.fetch_add(chunk.len() as u64, Ordering::Relaxed) + chunk.len() as u64
                > expected
            {
                return Err(io::Error::other("Upload exceeded its declared length"));
            }
            Ok(chunk)
        });
        let url = self
            .bucket
            .put_object(Some(&self.credentials), key)
            .sign(UPLOAD_TIMEOUT);
        let response = self
            .http
            .put(url)
            .timeout(UPLOAD_TIMEOUT)
            .header(header::CONTENT_LENGTH, expected)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await;
        if count.load(Ordering::Relaxed) != expected {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "incorrect_content_length",
            ));
        }
        let response = response.map_err(|_| unavailable())?;
        if !response.status().is_success() {
            return Err(unavailable());
        }
        Ok(())
    }

    async fn delete(&self, key: &str) -> ApiResult<()> {
        let url = self
            .bucket
            .delete_object(Some(&self.credentials), key)
            .sign(CLEANUP_TIMEOUT);
        let response = self
            .http
            .delete(url)
            .timeout(CLEANUP_TIMEOUT)
            .send()
            .await
            .map_err(|_| unavailable())?;
        if response.status().is_success() || response.status() == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(unavailable())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::postgres_socket_config;

    #[cfg(unix)]
    #[test]
    fn personal_database_uses_only_a_unix_socket() {
        use std::path::Path;
        use tokio_postgres::config::Host;

        assert!(postgres_socket_config("localhost").is_err());
        let config = postgres_socket_config("/var/run/postgresql").unwrap();
        assert!(
            matches!(config.get_hosts(), [Host::Unix(path)] if path == Path::new("/var/run/postgresql"))
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn personal_database_reports_its_unix_host_requirement() {
        let error = postgres_socket_config(r"C:\postgresql").unwrap_err();
        assert!(error.to_string().contains("requires a Unix portal host"));
    }
}
