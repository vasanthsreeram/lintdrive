//! Folder-aware file routes for paired computers that sync local folders.
//!
//! A synced computer names files by `/`-separated paths, replaces a file when
//! its local copy changes, lists one folder to compare, and may delete a file
//! when the person turned on deletion for that folder. Files larger than one
//! request still use `/api/uploads/{store}`, with `"replace": true`.

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::Deserialize;

use crate::{ApiResult, PortalState, service, storage::PathPage, tenant_storage, tenants};

#[derive(Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    after: String,
}

pub async fn list(
    State(portal): PortalState,
    headers: HeaderMap,
    Path(store): Path<String>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<PathPage>> {
    Ok(Json(match service(&portal, &headers)?.account_id {
        Some(id) => {
            tenants::personal_storage(&store)?;
            tenant_storage(&portal)?
                .list_paths(&id, &query.prefix, &query.after)
                .await?
        }
        None => {
            portal
                .storage
                .list_paths(&store, &query.prefix, &query.after)
                .await?
        }
    }))
}

pub async fn get(
    State(portal): PortalState,
    headers: HeaderMap,
    Path((store, path)): Path<(String, String)>,
) -> ApiResult<Response> {
    match service(&portal, &headers)?.account_id {
        Some(id) => {
            tenants::personal_storage(&store)?;
            tenant_storage(&portal)?.get(&id, &path).await
        }
        None => portal.storage.get_path(&store, &path).await,
    }
}

pub async fn put(
    State(portal): PortalState,
    headers: HeaderMap,
    Path((store, path)): Path<(String, String)>,
    body: Body,
) -> ApiResult<StatusCode> {
    match service(&portal, &headers)?.account_id {
        Some(id) => {
            tenants::personal_storage(&store)?;
            tenant_storage(&portal)?
                .put(&id, &path, &headers, body, true)
                .await
        }
        None => portal.storage.put_path(&store, &path, &headers, body).await,
    }
}

pub async fn delete(
    State(portal): PortalState,
    headers: HeaderMap,
    Path((store, path)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    match service(&portal, &headers)?.account_id {
        Some(id) => {
            tenants::personal_storage(&store)?;
            tenant_storage(&portal)?.delete(&id, &path).await
        }
        None => portal.storage.delete_path(&store, &path).await,
    }
}
