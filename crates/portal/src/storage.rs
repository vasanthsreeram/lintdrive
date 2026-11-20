use std::{collections::BTreeMap, io, path::PathBuf, sync::Arc};

use axum::{
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::{fs, io::AsyncWriteExt, sync::Semaphore};
use tokio_util::io::ReaderStream;

use crate::{ApiError, ApiResult};

pub(crate) const MAX_OBJECT_BYTES: u64 = 512_000_000;

#[derive(Deserialize, Serialize)]
pub struct Store {
    pub id: String,
    pub name: String,
    pub route: String,
    #[serde(skip_serializing)]
    pub directory: PathBuf,
}

pub struct Storage {
    stores: BTreeMap<String, Store>,
    writes: Arc<Semaphore>,
}

impl Storage {
    pub fn new(configuration: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let values: Vec<Store> = serde_json::from_str(configuration)?;
        let mut stores = BTreeMap::new();
        for mut store in values {
            if !valid_name(&store.id)
                || store.name.trim().is_empty()
                || store.route.trim().is_empty()
            {
                return Err(
                    "Each storage location needs an ID, display name and route label.".into(),
                );
            }
            if !store.directory.is_absolute() {
                return Err("Storage locations must be absolute directories.".into());
            }
            store.directory = store.directory.canonicalize()?;
            if !store.directory.is_dir() || store.directory.parent().is_none() {
                return Err("Each storage location must be a dedicated existing directory.".into());
            }
            if stores.insert(store.id.clone(), store).is_some() {
                return Err("Duplicate storage location ID.".into());
            }
        }
        Ok(Self {
            stores,
            writes: Arc::new(Semaphore::new(2)),
        })
    }

    pub fn list(&self) -> Vec<&Store> {
        self.stores.values().collect()
    }

    fn target(&self, store: &str, name: &str) -> ApiResult<PathBuf> {
        if !valid_name(name) {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_object_name",
            ));
        }
        let store = self
            .stores
            .get(store)
            .ok_or(ApiError::new(StatusCode::NOT_FOUND, "unknown_storage"))?;
        Ok(store.directory.join(name))
    }

    pub async fn get(&self, store: &str, name: &str) -> ApiResult<Response> {
        serve(self.target(store, name)?).await
    }

    pub async fn put(
        &self,
        store: &str,
        name: &str,
        headers: &HeaderMap,
        body: Body,
    ) -> ApiResult<StatusCode> {
        let target = self.target(store, name)?;
        self.receive(target, headers, body, false).await
    }

    async fn receive(
        &self,
        target: PathBuf,
        headers: &HeaderMap,
        body: Body,
        replace: bool,
    ) -> ApiResult<StatusCode> {
        let expected = expected_upload_size(headers)?;
        let _permit = self
            .writes
            .try_acquire()
            .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "uploads_busy"))?;
        let parent = target
            .parent()
            .expect("storage object has a parent")
            .to_path_buf();
        let (file, temporary) =
            tokio::task::spawn_blocking(move || tempfile::NamedTempFile::new_in(parent))
                .await
                .map_err(|_| ApiError::internal())?
                .map_err(file_error)?
                .into_parts();
        let mut file = fs::File::from_std(file);
        let mut received = 0_u64;
        let mut chunks = body.into_data_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk =
                chunk.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "incomplete_upload"))?;
            received += chunk.len() as u64;
            if received > expected {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "incorrect_content_length",
                ));
            }
            file.write_all(&chunk).await.map_err(file_error)?;
        }
        if received != expected {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "incorrect_content_length",
            ));
        }
        file.sync_all().await.map_err(file_error)?;
        drop(file);
        tokio::task::spawn_blocking(move || {
            if replace {
                temporary.persist(target).map(drop)
            } else {
                temporary.persist_noclobber(target).map(drop)
            }
            .map_err(|error| error.error)
        })
        .await
        .map_err(|_| ApiError::internal())?
        .map_err(file_error)?;
        Ok(StatusCode::CREATED)
    }
}

/// Folder paths a synced computer sends: `/`-separated names a person would
/// recognise, including spaces and non-ASCII letters. Every flat object name the
/// portal already accepts is also a valid path.
pub(crate) fn valid_path(path: &str) -> bool {
    path.len() <= MAX_PATH_BYTES
        && path.split('/').count() <= MAX_PATH_DEPTH
        && path.split('/').all(|segment| {
            !segment.is_empty()
                && segment.len() <= 255
                && segment != "."
                && segment != ".."
                && !segment.chars().any(|c| c.is_control() || c == '\\')
        })
}

pub(crate) const MAX_PATH_BYTES: usize = 1024;
const MAX_PATH_DEPTH: usize = 32;

#[derive(Serialize)]
pub struct PathEntry {
    pub name: String,
    pub size_bytes: u64,
}

#[derive(Serialize)]
pub struct PathPage {
    pub objects: Vec<PathEntry>,
    pub next_after: Option<String>,
}

pub(crate) const PATH_PAGE_SIZE: usize = 1000;

impl Storage {
    /// The file a path names inside a store, refusing any step through a link.
    async fn path_target(&self, store: &str, path: &str) -> ApiResult<PathBuf> {
        if !valid_path(path) {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_object_name",
            ));
        }
        let store = self
            .stores
            .get(store)
            .ok_or(ApiError::new(StatusCode::NOT_FOUND, "unknown_storage"))?;
        let mut target = store.directory.clone();
        let mut segments = path.split('/').peekable();
        while let Some(segment) = segments.next() {
            target.push(segment);
            if segments.peek().is_some() {
                match fs::symlink_metadata(&target).await {
                    Ok(metadata) if metadata.is_dir() => {}
                    Ok(_) => return Err(ApiError::new(StatusCode::CONFLICT, "object_exists")),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(file_error(error)),
                }
            }
        }
        Ok(target)
    }

    /// Files under `prefix`, in byte order of their paths, one page at a time.
    pub async fn list_paths(&self, store: &str, prefix: &str, after: &str) -> ApiResult<PathPage> {
        let root = self
            .stores
            .get(store)
            .ok_or(ApiError::new(StatusCode::NOT_FOUND, "unknown_storage"))?
            .directory
            .clone();
        let mut names = tokio::task::spawn_blocking(move || {
            let mut found = Vec::new();
            let mut pending = vec![(root, String::new())];
            while let Some((directory, relative)) = pending.pop() {
                let Ok(entries) = std::fs::read_dir(&directory) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let Ok(name) = entry.file_name().into_string() else {
                        continue;
                    };
                    if name.starts_with(".tmp") {
                        continue;
                    }
                    let path = if relative.is_empty() {
                        name
                    } else {
                        format!("{relative}/{name}")
                    };
                    match entry.file_type() {
                        Ok(kind) if kind.is_dir() => pending.push((entry.path(), path)),
                        Ok(kind) if kind.is_file() => {
                            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                            found.push(PathEntry {
                                name: path,
                                size_bytes: size,
                            });
                        }
                        _ => {}
                    }
                }
            }
            found
        })
        .await
        .map_err(|_| ApiError::internal())?;
        names.retain(|entry| entry.name.starts_with(prefix) && entry.name.as_str() > after);
        names.sort_by(|left, right| left.name.cmp(&right.name));
        let next_after = (names.len() > PATH_PAGE_SIZE).then(|| {
            names.truncate(PATH_PAGE_SIZE);
            names[PATH_PAGE_SIZE - 1].name.clone()
        });
        Ok(PathPage {
            objects: names,
            next_after,
        })
    }

    /// Writes a file at a path, replacing what was there once every byte arrived.
    pub async fn put_path(
        &self,
        store: &str,
        path: &str,
        headers: &HeaderMap,
        body: Body,
    ) -> ApiResult<StatusCode> {
        let target = self.path_target(store, path).await?;
        let parent = target
            .parent()
            .expect("storage object has a parent")
            .to_path_buf();
        fs::create_dir_all(&parent).await.map_err(file_error)?;
        if fs::symlink_metadata(&target)
            .await
            .is_ok_and(|metadata| !metadata.is_file())
        {
            return Err(ApiError::new(StatusCode::CONFLICT, "object_exists"));
        }
        self.receive(target, headers, body, true).await
    }

    pub async fn get_path(&self, store: &str, path: &str) -> ApiResult<Response> {
        let target = self.path_target(store, path).await?;
        serve(target).await
    }

    pub async fn delete_path(&self, store: &str, path: &str) -> ApiResult<StatusCode> {
        let target = self.path_target(store, path).await?;
        let metadata = fs::symlink_metadata(&target).await.map_err(file_error)?;
        if !metadata.is_file() {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "object_not_found"));
        }
        fs::remove_file(&target).await.map_err(file_error)?;
        Ok(StatusCode::NO_CONTENT)
    }
}

async fn serve(target: PathBuf) -> ApiResult<Response> {
    let metadata = fs::symlink_metadata(&target).await.map_err(file_error)?;
    if !metadata.is_file() {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "object_not_found"));
    }
    let file = fs::File::open(target).await.map_err(file_error)?;
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
        (header::CONTENT_LENGTH, metadata.len().to_string()),
    ];
    Ok((headers, Body::from_stream(ReaderStream::new(file))).into_response())
}

pub(crate) fn expected_upload_size(headers: &HeaderMap) -> ApiResult<u64> {
    let expected = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or(ApiError::new(
            StatusCode::LENGTH_REQUIRED,
            "content_length_required",
        ))?;
    if expected > MAX_OBJECT_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "object_too_large",
        ));
    }
    Ok(expected)
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        && ![
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ]
        .contains(
            &name
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase()
                .as_str(),
        )
}

fn file_error(error: io::Error) -> ApiError {
    match error.kind() {
        io::ErrorKind::NotFound => ApiError::new(StatusCode::NOT_FOUND, "object_not_found"),
        io::ErrorKind::AlreadyExists => ApiError::new(StatusCode::CONFLICT, "object_exists"),
        _ => ApiError::internal(),
    }
}

#[cfg(test)]
mod tests {
    use super::{valid_name, valid_path};

    #[test]
    fn folder_paths_keep_the_names_people_use() {
        for path in [
            "notes.md",
            "Photos/2026/Beach day (1).jpg",
            "Résumé/CV final.pdf",
            "a/b/c.txt",
        ] {
            assert!(valid_path(path), "{path}");
        }
        for path in [
            "",
            "/a",
            "a/",
            "a//b",
            "../a",
            "a/./b",
            "a\\b",
            "a\nb",
            &"x/".repeat(40),
        ] {
            assert!(!valid_path(path), "{path:?}");
        }
        assert!(
            ["brief.md", "report-v2.pdf"]
                .iter()
                .all(|name| valid_name(name) && valid_path(name))
        );
    }
}
