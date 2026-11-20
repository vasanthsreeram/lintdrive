use std::{env, error::Error, io, sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use deadpool_postgres::{Manager, Pool, Runtime};
use futures_util::StreamExt;
use reqwest::redirect::Policy;
use rusty_s3::{
    Bucket, Credentials, S3Action, UrlStyle,
    actions::{CreateMultipartUpload, ListParts, PartsContent},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio_postgres::{Config, NoTls, Row};
use url::Url;

use crate::{
    ApiError, ApiResult,
    connections::random_hex,
    drive::{base_name, valid_path},
    storage::{MAX_OBJECT_BYTES, expected_upload_size},
};

const PERSONAL_STORE: &str = "personal";
const PAGE_SIZE: i64 = 100;
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const READ_TIMEOUT: Duration = Duration::from_secs(600);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
const PROXIED_UPLOAD_LIFETIME: Duration = Duration::from_secs(15 * 60);
/// A direct upload holds its reservation this long past the client's last renewal.
const DIRECT_UPLOAD_LIFETIME: Duration = Duration::from_secs(60 * 60);
/// Part links outlive any renewed reservation, which bounds one upload to a day.
const DIRECT_LINK_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
/// R2 requires equal parts of at least 5 MiB, except for the last one.
const DIRECT_PART_BYTES: u64 = 64 * 1024 * 1024;
/// One page of a parts listing, so a completed upload is always checked in full.
const DIRECT_MAX_PARTS: u64 = 1000;
/// Direct uploads one account may have in progress at once.
const DIRECT_UPLOADS_PER_ACCOUNT: i64 = 16;

#[derive(Clone)]
pub struct Tenants {
    db: Pool,
    objects: ObjectStore,
    uploads: Arc<Semaphore>,
    max_upload_bytes: u64,
    direct: Option<Direct>,
}

/// Limits for files a client sends straight to the bucket in parts.
#[derive(Clone, Copy)]
struct Direct {
    max_file_bytes: u64,
    part_bytes: u64,
}

#[derive(Clone)]
struct ObjectStore {
    http: reqwest::Client,
    bucket: Arc<Bucket>,
    credentials: Arc<Credentials>,
}

#[derive(Deserialize)]
pub struct UploadRequest {
    name: String,
    size_bytes: u64,
}

/// What a client needs to send a file straight to the bucket: one link per part,
/// in order, each accepting exactly its share of the declared size.
#[derive(Serialize)]
pub struct DirectUpload {
    id: String,
    part_bytes: u64,
    parts: Vec<String>,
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

fn upload_not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "upload_not_found")
}

fn object_not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "object_not_found")
}

/// A personal file's name is its full path in the drive.
fn checked_name(name: &str) -> ApiResult<()> {
    if valid_path(name) {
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

    pub(crate) fn pool(&self) -> &Pool {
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
        let direct = match env::var("LINTDRIVE_TENANT_MAX_FILE_BYTES") {
            Ok(size) => {
                let max_file_bytes = size.parse::<u64>()?;
                if !(1..=DIRECT_PART_BYTES * DIRECT_MAX_PARTS).contains(&max_file_bytes) {
                    return Err(
                        "Personal storage maximum file size must be between 1 and 67108864000 bytes."
                            .into(),
                    );
                }
                Some(Direct {
                    max_file_bytes,
                    part_bytes: DIRECT_PART_BYTES,
                })
            }
            Err(_) => None,
        };
        let tenant = Self::start(db, objects, max_upload_bytes, direct).await?;
        Ok(Some(tenant))
    }

    async fn start(
        db: Pool,
        objects: ObjectStore,
        max_upload_bytes: u64,
        direct: Option<Direct>,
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
            direct,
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

    /// The largest file one request through the portal may carry.
    pub fn max_upload_bytes(&self) -> u64 {
        self.max_upload_bytes
    }

    /// The largest file an account may store, by either upload route.
    pub fn max_file_bytes(&self) -> u64 {
        self.direct.map_or(self.max_upload_bytes, |direct| {
            direct.max_file_bytes.max(self.max_upload_bytes)
        })
    }

    /// The bucket origin browsers send parts to, when direct uploads are on.
    pub fn direct_upload_origin(&self) -> Option<String> {
        self.direct.map(|_| {
            self.objects
                .bucket
                .base_url()
                .origin()
                .ascii_serialization()
        })
    }

    /// Personal storage on a local Postgres socket and an S3-compatible store,
    /// for checking the drive without the hosted database or bucket.
    #[cfg(test)]
    pub async fn local_check(
        socket: &str,
        database: &str,
        endpoint: Url,
        bucket: String,
        credentials: Credentials,
        max_upload_bytes: u64,
    ) -> Result<Self, Box<dyn Error>> {
        let mut config = postgres_socket_config(socket)?;
        config.user("lintdrive").dbname(database);
        let db = Pool::builder(Manager::new(config, NoTls))
            .max_size(8)
            .runtime(Runtime::Tokio1)
            .build()?;
        let objects = ObjectStore::new(endpoint, bucket, credentials)?;
        objects.create_bucket().await?;
        Self::start(db, objects, max_upload_bytes, None).await
    }

    #[cfg(test)]
    pub fn with_direct_uploads(mut self, max_file_bytes: u64, part_bytes: u64) -> Self {
        self.direct = Some(Direct {
            max_file_bytes,
            part_bytes,
        });
        self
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
            (header::CONTENT_DISPOSITION, attachment(base_name(name))),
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

    async fn reserve(
        &self,
        id: &str,
        name: &str,
        bytes: i64,
        part_bytes: Option<i64>,
    ) -> ApiResult<PendingUpload> {
        let lifetime = if part_bytes.is_some() {
            DIRECT_UPLOAD_LIFETIME
        } else {
            PROXIED_UPLOAD_LIFETIME
        }
        .as_secs_f64();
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
        // No request keeps a direct upload alive, so a new upload of the same name
        // replaces one the client walked away from.
        tx.execute(
            "UPDATE lintdrive_objects SET state = 'deleting', expires_at = now()
             WHERE account_id = $1 AND name = $2 AND state = 'uploading'
               AND part_bytes IS NOT NULL",
            &[&id, &name],
        )
        .await
        .map_err(|_| unavailable())?;
        let row = tx
            .query_one(
                "SELECT COALESCE(SUM(size_bytes), 0)::bigint, COUNT(*) FILTER (WHERE name = $2),
                    COUNT(*) FILTER (WHERE state = 'uploading' AND part_bytes IS NOT NULL)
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
        if part_bytes.is_some() && row.get::<_, i64>(2) >= DIRECT_UPLOADS_PER_ACCOUNT {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_uploads",
            ));
        }
        if bytes > limit.saturating_sub(occupied) {
            return Err(quota_exceeded());
        }
        let blob_id = random_hex::<32>();
        let inserted = tx
            .execute(
                "INSERT INTO lintdrive_objects
               (account_id, name, blob_id, size_bytes, state, expires_at, part_bytes)
             VALUES ($1, $2, $3, $4, 'uploading', now() + make_interval(secs => $5), $6)
             ON CONFLICT DO NOTHING",
                &[&id, &name, &blob_id, &bytes, &lifetime, &part_bytes],
            )
            .await
            .map_err(|_| unavailable())?;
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
        let mut pending = self.reserve(id, name, size as i64, None).await?;
        self.objects
            .put(&object_key(id, &pending.blob_id), size, body)
            .await?;
        let updated = self
            .db
            .get()
            .await
            .map_err(|_| unavailable())?
            .execute(
                "UPDATE lintdrive_objects SET state = 'ready', expires_at = NULL, updated_at = now()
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

    /// Reserves the declared size against the account's quota, then hands out one
    /// link per part. Nothing is stored unless the reservation succeeds.
    pub async fn start_upload(&self, id: &str, request: &UploadRequest) -> ApiResult<DirectUpload> {
        let direct = self.direct.ok_or(ApiError::new(
            StatusCode::NOT_FOUND,
            "direct_upload_unavailable",
        ))?;
        checked_name(&request.name)?;
        let size = request.size_bytes;
        if size == 0 {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "empty_upload"));
        }
        if size > direct.max_file_bytes {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "object_too_large",
            ));
        }
        let mut pending = self
            .reserve(
                id,
                &request.name,
                size as i64,
                Some(direct.part_bytes as i64),
            )
            .await?;
        let key = object_key(id, &pending.blob_id);
        let upload_id = self.objects.create_upload(&key).await?;
        let recorded = self
            .db
            .get()
            .await
            .map_err(|_| unavailable())?
            .execute(
                "UPDATE lintdrive_objects SET upload_id = $2
                 WHERE blob_id = $1 AND state = 'uploading'",
                &[&pending.blob_id, &upload_id],
            )
            .await;
        if !matches!(recorded, Ok(1)) {
            // The row never learned its upload, so cleanup could not abort it.
            let _ = self.objects.abort_upload(&key, &upload_id).await;
            return Err(unavailable());
        }
        pending.active = false;
        let parts = part_sizes(size, direct.part_bytes)
            .zip(1_u16..)
            .map(|(bytes, number)| self.objects.part_url(&key, &upload_id, number, bytes))
            .collect();
        Ok(DirectUpload {
            id: pending.blob_id.clone(),
            part_bytes: direct.part_bytes,
            parts,
        })
    }

    /// Publishes a direct upload only if the bucket holds exactly the bytes that
    /// were reserved. Anything else is discarded.
    pub async fn complete_upload(&self, id: &str, upload: &str) -> ApiResult<StatusCode> {
        let row = self
            .db
            .get()
            .await
            .map_err(|_| unavailable())?
            .query_opt(
                "SELECT size_bytes, part_bytes, upload_id FROM lintdrive_objects
                 WHERE account_id = $1 AND blob_id = $2 AND state = 'uploading'
                   AND expires_at > now() AND upload_id IS NOT NULL",
                &[&id, &upload],
            )
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(upload_not_found)?;
        let size = row.get::<_, i64>(0) as u64;
        let part_bytes = row.get::<_, i64>(1) as u64;
        let upload_id: String = row.get(2);
        let key = object_key(id, upload);
        // A missing listing means an earlier attempt already assembled the object.
        if let Some(parts) = self.objects.parts(&key, &upload_id).await? {
            if !parts
                .iter()
                .map(|part| (part.number, part.size))
                .eq(part_sizes(size, part_bytes)
                    .zip(1_u16..)
                    .map(|(bytes, number)| (number, bytes)))
            {
                self.discard(upload).await?;
                return Err(ApiError::new(StatusCode::BAD_REQUEST, "upload_mismatch"));
            }
            self.objects
                .complete_upload(
                    &key,
                    &upload_id,
                    parts.iter().map(|part| part.etag.as_str()),
                )
                .await?;
        }
        if self.objects.size(&key).await? != Some(size) {
            self.discard(upload).await?;
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "upload_mismatch"));
        }
        let updated = self
            .db
            .get()
            .await
            .map_err(|_| unavailable())?
            .execute(
                "UPDATE lintdrive_objects SET state = 'ready', expires_at = NULL, updated_at = now()
                 WHERE blob_id = $1 AND state = 'uploading' AND expires_at > now()",
                &[&upload],
            )
            .await
            .map_err(|_| unavailable())?;
        if updated != 1 {
            // The upload was canceled meanwhile and cleanup may already have run.
            let _ = self.objects.delete(&key).await;
            return Err(upload_not_found());
        }
        Ok(StatusCode::CREATED)
    }

    /// Extends the reservation of an upload whose client is still sending.
    pub async fn renew_upload(&self, id: &str, upload: &str) -> ApiResult<StatusCode> {
        let updated = self
            .db
            .get()
            .await
            .map_err(|_| unavailable())?
            .execute(
                "UPDATE lintdrive_objects SET expires_at = now() + make_interval(secs => $3)
                 WHERE account_id = $1 AND blob_id = $2 AND state = 'uploading'
                   AND part_bytes IS NOT NULL AND expires_at > now()",
                &[&id, &upload, &DIRECT_UPLOAD_LIFETIME.as_secs_f64()],
            )
            .await
            .map_err(|_| unavailable())?;
        if updated != 1 {
            return Err(upload_not_found());
        }
        Ok(StatusCode::NO_CONTENT)
    }

    pub async fn abort_upload(&self, id: &str, upload: &str) -> ApiResult<StatusCode> {
        let updated = self
            .db
            .get()
            .await
            .map_err(|_| unavailable())?
            .execute(
                "UPDATE lintdrive_objects SET state = 'deleting', expires_at = now()
                 WHERE account_id = $1 AND blob_id = $2 AND state = 'uploading'
                   AND part_bytes IS NOT NULL",
                &[&id, &upload],
            )
            .await
            .map_err(|_| unavailable())?;
        if updated != 1 {
            return Err(upload_not_found());
        }
        Ok(StatusCode::NO_CONTENT)
    }

    async fn discard(&self, upload: &str) -> ApiResult<()> {
        self.db
            .get()
            .await
            .map_err(|_| unavailable())?
            .execute(
                "UPDATE lintdrive_objects SET state = 'deleting', expires_at = now()
                 WHERE blob_id = $1 AND state = 'uploading'",
                &[&upload],
            )
            .await
            .map_err(|_| unavailable())?;
        Ok(())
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
             FROM due WHERE o.blob_id = due.blob_id
             RETURNING o.account_id, o.blob_id, o.upload_id",
            &[],
        ).await.map_err(|_| unavailable())?;
        drop(client);
        let mut failures = false;
        for row in rows {
            let id: String = row.get(0);
            let blob_id: String = row.get(1);
            let upload_id: Option<String> = row.get(2);
            let key = object_key(&id, &blob_id);
            let aborted = match &upload_id {
                Some(upload_id) => self.objects.abort_upload(&key, upload_id).await.is_ok(),
                None => true,
            };
            if aborted && self.objects.delete(&key).await.is_ok() {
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

/// A download header naming the file. Browsers that read `filename*` get
/// the exact name; older ones get it with anything outside ASCII replaced.
fn attachment(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

fn object_key(id: &str, blob: &str) -> String {
    format!("personal/{id}/{blob}")
}

/// The size of each part of a direct upload, in order.
fn part_sizes(size: u64, part_bytes: u64) -> impl Iterator<Item = u64> {
    (0..size.div_ceil(part_bytes)).map(move |index| part_bytes.min(size - index * part_bytes))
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

    #[cfg(test)]
    async fn create_bucket(&self) -> Result<(), Box<dyn Error>> {
        let url = self
            .bucket
            .create_bucket(&self.credentials)
            .sign(CLEANUP_TIMEOUT);
        let status = self.http.put(url).send().await?.status();
        // A bucket left by an earlier run answers 409.
        if !status.is_success() && status != StatusCode::CONFLICT {
            return Err(format!("Could not create the local bucket: {status}").into());
        }
        Ok(())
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

    async fn create_upload(&self, key: &str) -> ApiResult<String> {
        let url = self
            .bucket
            .create_multipart_upload(Some(&self.credentials), key)
            .sign(CLEANUP_TIMEOUT);
        let body = self
            .http
            .post(url)
            .timeout(CLEANUP_TIMEOUT)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| unavailable())?
            .text()
            .await
            .map_err(|_| unavailable())?;
        Ok(CreateMultipartUpload::parse_response(&body)
            .map_err(|_| unavailable())?
            .upload_id()
            .to_owned())
    }

    /// A link that accepts one part of exactly `bytes` bytes. The length is part
    /// of the signature, so the bucket refuses a body of any other size.
    fn part_url(&self, key: &str, upload_id: &str, number: u16, bytes: u64) -> String {
        let mut part = self
            .bucket
            .upload_part(Some(&self.credentials), key, number, upload_id);
        part.headers_mut()
            .insert("content-length", bytes.to_string());
        part.sign(DIRECT_LINK_LIFETIME).into()
    }

    /// The parts the bucket holds for an upload, or `None` once it is gone.
    async fn parts(&self, key: &str, upload_id: &str) -> ApiResult<Option<Vec<PartsContent>>> {
        let mut list = self
            .bucket
            .list_parts(Some(&self.credentials), key, upload_id);
        list.set_max_parts(DIRECT_MAX_PARTS as u16);
        let response = self
            .http
            .get(list.sign(CLEANUP_TIMEOUT))
            .timeout(CLEANUP_TIMEOUT)
            .send()
            .await
            .map_err(|_| unavailable())?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let body = response
            .error_for_status()
            .map_err(|_| unavailable())?
            .text()
            .await
            .map_err(|_| unavailable())?;
        let listed = ListParts::parse_response(&body).map_err(|_| unavailable())?;
        // The parser keeps a continuation marker only for a truncated listing.
        if listed.next_part_number_marker.is_some() {
            return Err(unavailable());
        }
        Ok(Some(listed.parts))
    }

    async fn complete_upload<'a>(
        &'a self,
        key: &'a str,
        upload_id: &'a str,
        etags: impl Iterator<Item = &'a str>,
    ) -> ApiResult<()> {
        let action =
            self.bucket
                .complete_multipart_upload(Some(&self.credentials), key, upload_id, etags);
        let url = action.sign(CLEANUP_TIMEOUT);
        // The bucket can answer 200 and still report a failure in the body, so the
        // caller confirms the assembled object's size instead of trusting this reply.
        self.http
            .post(url)
            .timeout(UPLOAD_TIMEOUT)
            .header(header::CONTENT_TYPE, "application/xml")
            .body(action.body())
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| unavailable())?;
        Ok(())
    }

    async fn abort_upload(&self, key: &str, upload_id: &str) -> ApiResult<()> {
        let url = self
            .bucket
            .abort_multipart_upload(Some(&self.credentials), key, upload_id)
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

    async fn size(&self, key: &str) -> ApiResult<Option<u64>> {
        let url = self
            .bucket
            .head_object(Some(&self.credentials), key)
            .sign(CLEANUP_TIMEOUT);
        let response = self
            .http
            .head(url)
            .timeout(CLEANUP_TIMEOUT)
            .send()
            .await
            .map_err(|_| unavailable())?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = response.error_for_status().map_err(|_| unavailable())?;
        Ok(response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok()))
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
    use super::{part_sizes, postgres_socket_config};

    #[test]
    fn direct_upload_parts_cover_the_declared_size_exactly() {
        let sizes = |size, part| part_sizes(size, part).collect::<Vec<_>>();
        assert_eq!(sizes(1, 8), [1]);
        assert_eq!(sizes(8, 8), [8]);
        assert_eq!(sizes(9, 8), [8, 1]);
        assert_eq!(sizes(24, 8), [8, 8, 8]);
        assert_eq!(sizes(10_000_000_000, 64 << 20).len(), 150);
        assert_eq!(
            sizes(10_000_000_000, 64 << 20).iter().sum::<u64>(),
            10_000_000_000
        );
    }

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
