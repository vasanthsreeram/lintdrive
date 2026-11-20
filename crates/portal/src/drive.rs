//! The file browser of a personal drive: folders, listing, search, rename,
//! move and delete.
//!
//! Folders are not stored objects. A file's name is its full path, with `/`
//! between folders, so `a/b/c.txt` sits in folder `b` inside folder `a`. A
//! folder exists while something lives under it. An empty folder someone made,
//! or one whose last file was moved or deleted, is kept in `lintdrive_folders`.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use deadpool_postgres::Transaction;
use serde::{Deserialize, Serialize};
use tokio_postgres::error::SqlState;

use crate::{
    ApiError, ApiResult, Portal, PortalState, check_origin, personal_account, tenant_storage,
};

#[cfg(test)]
#[path = "drive_tests.rs"]
mod tests;

/// The longest path, in bytes.
pub const MAX_PATH_BYTES: usize = 1024;
/// The longest file or folder name, in bytes.
const MAX_SEGMENT_BYTES: usize = 255;
/// The deepest nesting of folders.
const MAX_DEPTH: usize = 32;
const PAGE_SIZE: i64 = 500;
const SEARCH_LIMIT: i64 = 100;
const RECENT_LIMIT: i64 = 50;

pub fn routes() -> Router<Arc<Portal>> {
    Router::new()
        .route("/manage/api/drive", get(list))
        .route("/manage/api/drive/search", get(search))
        .route("/manage/api/drive/recent", get(recent))
        .route("/manage/api/drive/folders", post(create_folder))
        .route("/manage/api/drive/move", post(move_item))
        .route("/manage/api/drive/delete", post(delete_item))
}

/// One file or folder name: no separators, controls or characters that
/// Windows or macOS refuse, and not a name a desktop could not create.
fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= MAX_SEGMENT_BYTES
        && segment != "."
        && segment != ".."
        && !segment.starts_with(' ')
        && !segment.ends_with(' ')
        && !segment.ends_with('.')
        && !segment.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        && ![
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ]
        .contains(
            &segment
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_ascii_uppercase()
                .as_str(),
        )
}

/// A file or folder path in a personal drive: names joined by `/`.
pub fn valid_path(path: &str) -> bool {
    path.len() <= MAX_PATH_BYTES
        && path.split('/').count() <= MAX_DEPTH
        && path.split('/').all(valid_segment)
}

/// The last name in a path.
pub fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn parent(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(parent, _)| parent)
}

fn invalid_path() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_object_name")
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "personal_storage_unavailable",
    )
}

fn checked(path: &str) -> ApiResult<()> {
    if valid_path(path) {
        Ok(())
    } else {
        Err(invalid_path())
    }
}

/// The prefix every path inside `folder` starts with, and its length in
/// characters plus one, which is where Postgres's `substr` finds the rest.
fn prefix(folder: &str) -> ApiResult<(String, i32)> {
    if folder.is_empty() {
        return Ok((String::new(), 1));
    }
    checked(folder)?;
    let prefix = format!("{folder}/");
    let start = prefix.chars().count() as i32 + 1;
    Ok((prefix, start))
}

#[derive(Serialize)]
struct Folder {
    path: String,
    name: String,
    /// Files anywhere inside the folder, and their total size.
    files: i64,
    size_bytes: i64,
    modified_at: Option<i64>,
}

#[derive(Serialize)]
struct File {
    path: String,
    name: String,
    size_bytes: i64,
    modified_at: i64,
}

#[derive(Serialize)]
struct Listing {
    folder: String,
    folders: Vec<Folder>,
    files: Vec<File>,
    next_after: Option<String>,
}

fn file(row: &tokio_postgres::Row) -> File {
    let path: String = row.get(0);
    File {
        name: base_name(&path).to_owned(),
        path,
        size_bytes: row.get(1),
        modified_at: row.get(2),
    }
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    folder: String,
    #[serde(default)]
    after: String,
}

async fn account(portal: &Portal, headers: &HeaderMap) -> ApiResult<String> {
    personal_account(portal, headers).await
}

async fn list(
    State(portal): PortalState,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Listing>> {
    let id = account(&portal, &headers).await?;
    let (prefix, start) = prefix(&query.folder)?;
    let client = tenant_storage(&portal)?
        .pool()
        .get()
        .await
        .map_err(|_| unavailable())?;
    let folders = if query.after.is_empty() {
        client
            .query(
                "WITH children AS (
                   SELECT split_part(substr(name, $3), '/', 1) AS child, updated_at, size_bytes
                   FROM lintdrive_objects
                   WHERE account_id = $1 AND state = 'ready' AND starts_with(name, $2)
                     AND strpos(substr(name, $3), '/') > 0
                   UNION ALL
                   SELECT split_part(substr(path, $3), '/', 1), NULL, 0 FROM lintdrive_folders
                   WHERE account_id = $1 AND starts_with(path, $2) AND char_length(path) >= $3
                 )
                 SELECT child, COUNT(updated_at), COALESCE(SUM(size_bytes), 0)::bigint,
                        extract(epoch FROM MAX(updated_at))::bigint
                 FROM children GROUP BY child ORDER BY child COLLATE \"C\"",
                &[&id, &prefix, &start],
            )
            .await
            .map_err(|_| unavailable())?
            .into_iter()
            .map(|row| {
                let name: String = row.get(0);
                Folder {
                    path: format!("{prefix}{name}"),
                    name,
                    files: row.get(1),
                    size_bytes: row.get(2),
                    modified_at: row.get(3),
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut files = client
        .query(
            "SELECT name, size_bytes, extract(epoch FROM updated_at)::bigint
             FROM lintdrive_objects
             WHERE account_id = $1 AND state = 'ready' AND starts_with(name, $2)
               AND strpos(substr(name, $3), '/') = 0 AND name COLLATE \"C\" > $4
             ORDER BY name COLLATE \"C\" LIMIT $5",
            &[&id, &prefix, &start, &query.after, &(PAGE_SIZE + 1)],
        )
        .await
        .map_err(|_| unavailable())?
        .iter()
        .map(file)
        .collect::<Vec<_>>();
    let next_after = if files.len() > PAGE_SIZE as usize {
        files.pop();
        files.last().map(|file| file.path.clone())
    } else {
        None
    };
    Ok(Json(Listing {
        folder: query.folder,
        folders,
        files,
        next_after,
    }))
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
}

#[derive(Serialize)]
struct Files {
    files: Vec<File>,
}

/// Files whose name contains the query, ignoring case.
async fn search(
    State(portal): PortalState,
    headers: HeaderMap,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<Files>> {
    let id = account(&portal, &headers).await?;
    let q = query.q.trim();
    if q.is_empty() || q.len() > MAX_SEGMENT_BYTES {
        return Ok(Json(Files { files: Vec::new() }));
    }
    let files = tenant_storage(&portal)?
        .pool()
        .get()
        .await
        .map_err(|_| unavailable())?
        .query(
            "SELECT name, size_bytes, extract(epoch FROM updated_at)::bigint
             FROM lintdrive_objects
             WHERE account_id = $1 AND state = 'ready'
               AND strpos(lower(regexp_replace(name, '^.*/', '')), lower($2)) > 0
             ORDER BY updated_at DESC, name LIMIT $3",
            &[&id, &q, &SEARCH_LIMIT],
        )
        .await
        .map_err(|_| unavailable())?
        .iter()
        .map(file)
        .collect();
    Ok(Json(Files { files }))
}

/// The most recently added files anywhere in the drive.
async fn recent(State(portal): PortalState, headers: HeaderMap) -> ApiResult<Json<Files>> {
    let id = account(&portal, &headers).await?;
    let files = tenant_storage(&portal)?
        .pool()
        .get()
        .await
        .map_err(|_| unavailable())?
        .query(
            "SELECT name, size_bytes, extract(epoch FROM updated_at)::bigint
             FROM lintdrive_objects WHERE account_id = $1 AND state = 'ready'
             ORDER BY updated_at DESC, name LIMIT $2",
            &[&id, &RECENT_LIMIT],
        )
        .await
        .map_err(|_| unavailable())?
        .iter()
        .map(file)
        .collect();
    Ok(Json(Files { files }))
}

#[derive(Deserialize)]
struct FolderRequest {
    path: String,
}

/// Whether a file or folder already uses this path.
async fn taken(client: &Transaction<'_>, id: &str, path: &str) -> ApiResult<bool> {
    let inside = format!("{path}/");
    Ok(client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM lintdrive_objects WHERE account_id = $1
                              AND state <> 'deleting' AND (name = $2 OR starts_with(name, $3)))
                 OR EXISTS (SELECT 1 FROM lintdrive_folders WHERE account_id = $1
                              AND (path = $2 OR starts_with(path, $3)))",
            &[&id, &path, &inside],
        )
        .await
        .map_err(|_| unavailable())?
        .get(0))
}

async fn create_folder(
    State(portal): PortalState,
    headers: HeaderMap,
    Json(request): Json<FolderRequest>,
) -> ApiResult<StatusCode> {
    check_origin(&portal, &headers)?;
    let id = account(&portal, &headers).await?;
    checked(&request.path)?;
    let mut client = tenant_storage(&portal)?
        .pool()
        .get()
        .await
        .map_err(|_| unavailable())?;
    let tx = client.transaction().await.map_err(|_| unavailable())?;
    lock_account(&tx, &id).await?;
    if taken(&tx, &id, &request.path).await? {
        return Err(ApiError::new(StatusCode::CONFLICT, "object_exists"));
    }
    keep_folder(&tx, &id, Some(&request.path)).await?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(StatusCode::CREATED)
}

/// Serializes changes to one account's names, as upload reservations do.
async fn lock_account(tx: &Transaction<'_>, id: &str) -> ApiResult<()> {
    tx.query_opt(
        "SELECT 1 FROM lintdrive_accounts WHERE id = $1 FOR UPDATE",
        &[&id],
    )
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(unavailable)?;
    Ok(())
}

/// Keeps a folder visible after its last file leaves it.
async fn keep_folder(client: &Transaction<'_>, id: &str, folder: Option<&str>) -> ApiResult<()> {
    if let Some(folder) = folder {
        client
            .execute(
                "INSERT INTO lintdrive_folders (account_id, path) VALUES ($1, $2)
                 ON CONFLICT DO NOTHING",
                &[&id, &folder],
            )
            .await
            .map_err(|_| unavailable())?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct MoveRequest {
    from: String,
    to: String,
    #[serde(default)]
    folder: bool,
}

#[derive(Serialize)]
struct Changed {
    files: u64,
}

/// Renames or moves a file, or a folder with everything inside it. Nothing
/// moves if any destination name is taken.
async fn move_item(
    State(portal): PortalState,
    headers: HeaderMap,
    Json(request): Json<MoveRequest>,
) -> ApiResult<Json<Changed>> {
    check_origin(&portal, &headers)?;
    let id = account(&portal, &headers).await?;
    let (from, to) = (request.from.as_str(), request.to.as_str());
    checked(from)?;
    checked(to)?;
    if from == to {
        return Ok(Json(Changed { files: 0 }));
    }
    let mut client = tenant_storage(&portal)?
        .pool()
        .get()
        .await
        .map_err(|_| unavailable())?;
    let tx = client.transaction().await.map_err(|_| unavailable())?;
    lock_account(&tx, &id).await?;
    if taken(&tx, &id, to).await? {
        return Err(ApiError::new(StatusCode::CONFLICT, "object_exists"));
    }
    let files = if request.folder {
        let inside = format!("{from}/");
        if to.starts_with(&inside) {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "move_into_itself"));
        }
        // Every name inside must still fit once the folder's own path changes.
        let row = tx
            .query_one(
                "SELECT COALESCE(MAX(octet_length(name)), 0)::bigint,
                        COALESCE(MAX(char_length(name) - char_length(replace(name, '/', ''))), 0)::bigint
                 FROM (SELECT name FROM lintdrive_objects WHERE account_id = $1
                         AND state <> 'deleting' AND starts_with(name, $2)
                       UNION ALL
                       SELECT path FROM lintdrive_folders WHERE account_id = $1
                         AND starts_with(path, $2)) inside",
                &[&id, &inside],
            )
            .await
            .map_err(|_| unavailable())?;
        let longest = row.get::<_, i64>(0) as usize;
        let deepest = row.get::<_, i64>(1) as usize;
        let depth_change = to.matches('/').count() as isize - from.matches('/').count() as isize;
        if longest + to.len() > MAX_PATH_BYTES + from.len()
            || (deepest as isize + depth_change) as usize >= MAX_DEPTH
        {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "path_too_long"));
        }
        let start = from.chars().count() as i32 + 1;
        let moved = tx
            .execute(
                "UPDATE lintdrive_objects SET name = $3 || substr(name, $4)
                 WHERE account_id = $1 AND state <> 'deleting' AND starts_with(name, $2)",
                &[&id, &inside, &to, &start],
            )
            .await
            .map_err(conflict)?;
        tx.execute(
            "UPDATE lintdrive_folders SET path = $4 || substr(path, $5)
             WHERE account_id = $1 AND (path = $2 OR starts_with(path, $3))",
            &[&id, &from, &inside, &to, &start],
        )
        .await
        .map_err(conflict)?;
        keep_folder(&tx, &id, Some(to)).await?;
        moved
    } else {
        let moved = tx
            .execute(
                "UPDATE lintdrive_objects SET name = $3
                 WHERE account_id = $1 AND name = $2 AND state = 'ready'",
                &[&id, &from, &to],
            )
            .await
            .map_err(conflict)?;
        if moved != 1 {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "object_not_found"));
        }
        moved
    };
    keep_folder(&tx, &id, parent(from)).await?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(Json(Changed { files }))
}

fn conflict(error: tokio_postgres::Error) -> ApiError {
    if error.code() == Some(&SqlState::UNIQUE_VIOLATION) {
        ApiError::new(StatusCode::CONFLICT, "object_exists")
    } else {
        unavailable()
    }
}

#[derive(Deserialize)]
struct DeleteRequest {
    path: String,
    #[serde(default)]
    folder: bool,
}

/// Deletes a file, or a folder with every file inside it. The storage sweep
/// then removes the bytes. An upload still in progress there finishes into
/// the folder, which then reappears.
async fn delete_item(
    State(portal): PortalState,
    headers: HeaderMap,
    Json(request): Json<DeleteRequest>,
) -> ApiResult<Json<Changed>> {
    check_origin(&portal, &headers)?;
    let id = account(&portal, &headers).await?;
    let path = request.path.as_str();
    checked(path)?;
    let mut client = tenant_storage(&portal)?
        .pool()
        .get()
        .await
        .map_err(|_| unavailable())?;
    let tx = client.transaction().await.map_err(|_| unavailable())?;
    lock_account(&tx, &id).await?;
    let files = if request.folder {
        let inside = format!("{path}/");
        let deleted = tx
            .execute(
                "UPDATE lintdrive_objects SET state = 'deleting', expires_at = now()
                 WHERE account_id = $1 AND state = 'ready' AND starts_with(name, $2)",
                &[&id, &inside],
            )
            .await
            .map_err(|_| unavailable())?;
        let folders = tx
            .execute(
                "DELETE FROM lintdrive_folders
                 WHERE account_id = $1 AND (path = $2 OR starts_with(path, $3))",
                &[&id, &path, &inside],
            )
            .await
            .map_err(|_| unavailable())?;
        if deleted == 0 && folders == 0 {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "object_not_found"));
        }
        deleted
    } else {
        let deleted = tx
            .execute(
                "UPDATE lintdrive_objects SET state = 'deleting', expires_at = now()
                 WHERE account_id = $1 AND name = $2 AND state = 'ready'",
                &[&id, &path],
            )
            .await
            .map_err(|_| unavailable())?;
        if deleted != 1 {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "object_not_found"));
        }
        deleted
    };
    keep_folder(&tx, &id, parent(path)).await?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(Json(Changed { files }))
}
