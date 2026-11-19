mod access;
mod connections;
mod landing;
mod storage;
mod tenants;
mod workos;

use std::{env, error::Error, net::SocketAddr, path::PathBuf, sync::Arc};

use access::Access;
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use connections::{Connections, Exchange, Identity};
use serde::Deserialize;
use serde_json::json;
use storage::Storage;
use tenants::Tenants;
use url::Url;

struct Portal {
    public_origin: String,
    auth: BrowserAuth,
    devices: Connections,
    storage: Storage,
    tenants: Option<Tenants>,
}

enum BrowserAuth {
    Preview,
    Cloudflare(Access),
    WorkOs(workos::WorkOs),
}

#[derive(Debug)]
struct ApiError(StatusCode, &'static str);
type ApiResult<T> = Result<T, ApiError>;
type PortalState = State<Arc<Portal>>;

impl ApiError {
    fn new(status: StatusCode, code: &'static str) -> Self {
        Self(status, code)
    }

    fn internal() -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(_: rusqlite::Error) -> Self {
        Self::internal()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let bind: SocketAddr = env::var("LINTDRIVE_PORTAL_BIND")
        .unwrap_or_else(|_| "127.0.0.1:8787".to_owned())
        .parse()?;
    if !bind.ip().is_loopback() {
        return Err("Bind LintDrive to loopback and expose it through the HTTPS ingress.".into());
    }
    let preview = env::var("LINTDRIVE_LOCAL_PREVIEW").as_deref() == Ok("1");
    let configured_origin = env::var("LINTDRIVE_PUBLIC_ORIGIN").unwrap_or_else(|_| {
        if preview {
            format!("http://{bind}")
        } else {
            "https://drive.lintlabs.org".into()
        }
    });
    let origin = Url::parse(&configured_origin)?;
    let local_http = preview && origin.scheme() == "http" && origin.host_str() == Some("127.0.0.1");
    if !(local_http || (!preview && origin.scheme() == "https"))
        || origin.as_str().trim_end_matches('/') != origin.origin().ascii_serialization()
    {
        return Err(
            "LINTDRIVE_PUBLIC_ORIGIN must be the bare HTTPS origin or the loopback preview URL."
                .into(),
        );
    }
    let auth = if let Ok(client_id) = env::var("LINTDRIVE_WORKOS_CLIENT_ID") {
        BrowserAuth::WorkOs(workos::WorkOs::new(
            client_id,
            &env::var("LINTDRIVE_APPROVERS")?,
        )?)
    } else if preview {
        BrowserAuth::Preview
    } else {
        BrowserAuth::Cloudflare(
            Access::start(
                &env::var("LINTDRIVE_ACCESS_ISSUER")?,
                &env::var("LINTDRIVE_ACCESS_AUDIENCE")?,
                &env::var("LINTDRIVE_APPROVERS")?,
            )
            .await?,
        )
    };
    let registry = env::var_os("LINTDRIVE_CONNECTION_DB")
        .map(PathBuf::from)
        .or_else(|| preview.then(|| PathBuf::from(":memory:")))
        .ok_or("Set an absolute LINTDRIVE_CONNECTION_DB path for production.")?;
    if !preview && !registry.is_absolute() {
        return Err("Set an absolute LINTDRIVE_CONNECTION_DB path for production.".into());
    }
    let state = Arc::new(Portal {
        public_origin: origin.origin().ascii_serialization(),
        auth,
        devices: Connections::open(&registry)?,
        storage: Storage::new(&env::var("LINTDRIVE_STORES").unwrap_or_else(|_| "[]".to_owned()))?,
        tenants: Tenants::from_env().await?,
    });

    let listener = tokio::net::TcpListener::bind(bind).await?;
    println!("LintDrive portal listening on http://{bind}");
    axum::serve(listener, app(state)).await?;
    Ok(())
}

fn app(state: Arc<Portal>) -> Router {
    Router::new()
        .route("/", get(landing::page))
        .route("/assets/site-v1/lintdrive-demo.mp4", get(landing::demo))
        .route("/assets/site-v1/{file}", get(landing::asset))
        .route("/pricing", get(pricing))
        .route("/manage", get(page))
        .route("/auth/login", get(workos::login))
        .route("/auth/callback", get(workos::callback))
        .route("/auth/logout", post(workos::logout))
        .route("/assets/portal.css", get(css))
        .route("/assets/portal.js", get(script))
        .route("/assets/sign-in.js", get(sign_in_script))
        .route("/healthz", get(|| async { Json(json!({"status":"ok"})) }))
        .route("/api/device/start", post(start_device))
        .route("/api/device/token", post(exchange_device))
        .route("/api/device/disconnect", post(disconnect))
        .route("/manage/api", get(status))
        .route("/manage/api/review", post(review))
        .route("/manage/api/approve", post(approve))
        .route("/manage/api/devices/{id}/revoke", post(revoke))
        .route("/manage/api/objects", get(list_personal_objects))
        .route(
            "/manage/api/objects/{name}",
            get(read_personal_object)
                .put(write_personal_object)
                .delete(delete_personal_object),
        )
        .route("/manage/api/uploads", post(start_personal_upload))
        .route(
            "/manage/api/uploads/{upload}",
            axum::routing::delete(abort_personal_upload),
        )
        .route(
            "/manage/api/uploads/{upload}/complete",
            post(complete_personal_upload),
        )
        .route(
            "/manage/api/uploads/{upload}/renew",
            post(renew_personal_upload),
        )
        .route("/api/uploads/{store}/{upload}/renew", post(renew_upload))
        .route("/api/uploads/{store}", post(start_upload))
        .route(
            "/api/uploads/{store}/{upload}",
            axum::routing::delete(abort_upload),
        )
        .route(
            "/api/uploads/{store}/{upload}/complete",
            post(complete_upload),
        )
        .route("/api/files/{store}", get(list_device_objects))
        .route("/api/storage", get(list_storage))
        .route(
            "/api/storage/{store}/{name}",
            get(read_object).put(write_object),
        )
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_headers,
        ))
        .with_state(state)
}

async fn page(State(portal): PortalState, headers: HeaderMap) -> ApiResult<Response> {
    if let BrowserAuth::WorkOs(workos) = &portal.auth {
        match browser_identity(&portal, &headers).await {
            Ok(_) => {}
            Err(ApiError(StatusCode::UNAUTHORIZED, _)) => {
                let google = if workos.google_sign_in() {
                    r#"<a class="action account-option" href="/auth/login?provider=google">Continue with Google</a>"#
                } else {
                    ""
                };
                let page =
                    include_str!("web/sign-in.html").replace("<!-- google-sign-in -->", google);
                return Ok(Html(page).into_response());
            }
            Err(error) => return Err(error),
        }
    } else {
        browser_identity(&portal, &headers).await?;
    }
    Ok(Html(include_str!("web/index.html")).into_response())
}

async fn pricing() -> impl IntoResponse {
    Html(include_str!("web/pricing.html"))
}

async fn css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("web/portal.css"),
    )
}

async fn script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("web/portal.js"),
    )
}

async fn sign_in_script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("web/sign-in.js"),
    )
}

async fn status(
    State(portal): PortalState,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    let identity = browser_identity(&portal, &headers).await?;
    let (account_type, storage, quota, upload_limit_bytes, single_upload_bytes) =
        match identity.account_id.as_deref() {
            Some(id) => {
                let storage = tenant_storage(&portal)?;
                (
                    "personal",
                    tenants::store_list(),
                    Some(storage.quota(id).await?),
                    storage.max_file_bytes(),
                    storage.max_upload_bytes(),
                )
            }
            None => (
                "operator",
                json!(portal.storage.list()),
                None,
                storage::MAX_OBJECT_BYTES,
                storage::MAX_OBJECT_BYTES,
            ),
        };
    Ok(Json(json!({
        "identity": identity.email,
        "account_type": account_type,
        "quota": quota,
        "upload_limit_bytes": upload_limit_bytes,
        "single_upload_bytes": single_upload_bytes,
        "preview": matches!(portal.auth, BrowserAuth::Preview),
        "uses_workos": matches!(portal.auth, BrowserAuth::WorkOs(_)),
        "origin": portal.public_origin,
        "devices": portal.devices.list(&identity)?,
        "storage": storage
    })))
}

#[derive(Deserialize)]
struct StartRequest {
    label: String,
}

async fn start_device(
    State(portal): PortalState,
    Json(request): Json<StartRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let label = request.label.trim();
    if label.is_empty() || label.len() > 80 || label.chars().any(char::is_control) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_device_label",
        ));
    }
    let pairing = portal.devices.start(label)?.ok_or(ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "too_many_pairings",
    ))?;
    Ok(Json(json!({
        "device_code": pairing.device_code,
        "user_code": pairing.user_code,
        "verification_uri": format!("{}/manage", portal.public_origin),
        "expires_in": pairing.expires_in,
        "interval": pairing.interval
    })))
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
}

async fn exchange_device(
    State(portal): PortalState,
    Json(request): Json<DeviceCode>,
) -> ApiResult<Json<serde_json::Value>> {
    let result = if valid_token(&request.device_code) {
        portal.devices.exchange(&request.device_code)?
    } else {
        Exchange::Invalid
    };
    match result {
        Exchange::Invalid => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_or_expired_device_code",
        )),
        Exchange::Pending => Err(ApiError::new(StatusCode::ACCEPTED, "authorization_pending")),
        Exchange::Ready(token) => Ok(Json(
            json!({"access_token":token,"token_type":"Bearer","expires_in":86400}),
        )),
    }
}

#[derive(Deserialize)]
struct UserCode {
    user_code: String,
}

fn normalize_code(code: &str) -> ApiResult<String> {
    let clean = code.trim().to_ascii_uppercase();
    let bytes = clean.as_bytes();
    if bytes.len() != 9
        || bytes[4] != b'-'
        || !bytes[..4]
            .iter()
            .chain(&bytes[5..])
            .all(u8::is_ascii_hexdigit)
    {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_user_code"));
    }
    Ok(clean)
}

async fn review(
    State(portal): PortalState,
    headers: HeaderMap,
    Json(request): Json<UserCode>,
) -> ApiResult<Json<serde_json::Value>> {
    check_origin(&portal, &headers)?;
    browser_identity(&portal, &headers).await?;
    let label = portal
        .devices
        .review(&normalize_code(&request.user_code)?)?
        .ok_or(ApiError::new(StatusCode::NOT_FOUND, "pairing_not_found"))?;
    Ok(Json(json!({"label":label})))
}

async fn approve(
    State(portal): PortalState,
    headers: HeaderMap,
    Json(request): Json<UserCode>,
) -> ApiResult<StatusCode> {
    check_origin(&portal, &headers)?;
    let identity = browser_identity(&portal, &headers).await?;
    if !portal
        .devices
        .approve(&normalize_code(&request.user_code)?, &identity)?
    {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "pairing_not_found"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn revoke(
    State(portal): PortalState,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    check_origin(&portal, &headers)?;
    let identity = browser_identity(&portal, &headers).await?;
    if !portal.devices.revoke(&id, &identity)? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "device_not_found"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn list_storage(
    State(portal): PortalState,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    let identity = service(&portal, &headers)?;
    let storage = if identity.account_id.is_some() {
        tenants::store_list()
    } else {
        json!(portal.storage.list())
    };
    Ok(Json(json!({"storage":storage})))
}

async fn read_object(
    State(portal): PortalState,
    headers: HeaderMap,
    Path((store, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    match service(&portal, &headers)?.account_id.as_deref() {
        Some(id) => {
            tenants::personal_storage(&store)?;
            tenant_storage(&portal)?.get(id, &name).await
        }
        None => portal.storage.get(&store, &name).await,
    }
}

async fn write_object(
    State(portal): PortalState,
    headers: HeaderMap,
    Path((store, name)): Path<(String, String)>,
    body: Body,
) -> ApiResult<StatusCode> {
    match service(&portal, &headers)?.account_id.as_deref() {
        Some(id) => {
            tenants::personal_storage(&store)?;
            tenant_storage(&portal)?
                .put(id, &name, &headers, body)
                .await
        }
        None => portal.storage.put(&store, &name, &headers, body).await,
    }
}

/// Direct uploads exist only for personal accounts, whose files live in the bucket.
fn device_account(portal: &Portal, headers: &HeaderMap, store: &str) -> ApiResult<String> {
    let id = service(portal, headers)?.account_id.ok_or(ApiError::new(
        StatusCode::NOT_FOUND,
        "direct_upload_unavailable",
    ))?;
    tenants::personal_storage(store)?;
    Ok(id)
}

fn upload_id(upload: &str) -> ApiResult<&str> {
    if valid_token(upload) {
        Ok(upload)
    } else {
        Err(ApiError::new(StatusCode::NOT_FOUND, "upload_not_found"))
    }
}

async fn start_upload(
    State(portal): PortalState,
    headers: HeaderMap,
    Path(store): Path<String>,
    Json(request): Json<tenants::UploadRequest>,
) -> ApiResult<Json<tenants::DirectUpload>> {
    let id = device_account(&portal, &headers, &store)?;
    Ok(Json(
        tenant_storage(&portal)?.start_upload(&id, &request).await?,
    ))
}

async fn complete_upload(
    State(portal): PortalState,
    headers: HeaderMap,
    Path((store, upload)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let id = device_account(&portal, &headers, &store)?;
    tenant_storage(&portal)?
        .complete_upload(&id, upload_id(&upload)?)
        .await
}

async fn renew_upload(
    State(portal): PortalState,
    headers: HeaderMap,
    Path((store, upload)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let id = device_account(&portal, &headers, &store)?;
    tenant_storage(&portal)?
        .renew_upload(&id, upload_id(&upload)?)
        .await
}

async fn renew_personal_upload(
    State(portal): PortalState,
    headers: HeaderMap,
    Path(upload): Path<String>,
) -> ApiResult<StatusCode> {
    check_origin(&portal, &headers)?;
    let id = personal_account(&portal, &headers).await?;
    tenant_storage(&portal)?
        .renew_upload(&id, upload_id(&upload)?)
        .await
}

async fn abort_upload(
    State(portal): PortalState,
    headers: HeaderMap,
    Path((store, upload)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let id = device_account(&portal, &headers, &store)?;
    tenant_storage(&portal)?
        .abort_upload(&id, upload_id(&upload)?)
        .await
}

async fn start_personal_upload(
    State(portal): PortalState,
    headers: HeaderMap,
    Json(request): Json<tenants::UploadRequest>,
) -> ApiResult<Json<tenants::DirectUpload>> {
    check_origin(&portal, &headers)?;
    let id = personal_account(&portal, &headers).await?;
    Ok(Json(
        tenant_storage(&portal)?.start_upload(&id, &request).await?,
    ))
}

async fn complete_personal_upload(
    State(portal): PortalState,
    headers: HeaderMap,
    Path(upload): Path<String>,
) -> ApiResult<StatusCode> {
    check_origin(&portal, &headers)?;
    let id = personal_account(&portal, &headers).await?;
    tenant_storage(&portal)?
        .complete_upload(&id, upload_id(&upload)?)
        .await
}

async fn abort_personal_upload(
    State(portal): PortalState,
    headers: HeaderMap,
    Path(upload): Path<String>,
) -> ApiResult<StatusCode> {
    check_origin(&portal, &headers)?;
    let id = personal_account(&portal, &headers).await?;
    tenant_storage(&portal)?
        .abort_upload(&id, upload_id(&upload)?)
        .await
}

#[derive(Deserialize)]
struct ObjectListQuery {
    #[serde(default)]
    after: String,
}

/// A paired device's view of its account: one page of files and the space left.
async fn list_device_objects(
    State(portal): PortalState,
    headers: HeaderMap,
    Path(store): Path<String>,
    Query(query): Query<ObjectListQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let id = service(&portal, &headers)?
        .account_id
        .ok_or(ApiError::new(StatusCode::NOT_FOUND, "unknown_storage"))?;
    tenants::personal_storage(&store)?;
    let storage = tenant_storage(&portal)?;
    Ok(Json(json!({
        "files": storage.list(&id, &query.after).await?,
        "quota": storage.quota(&id).await?,
    })))
}

async fn list_personal_objects(
    State(portal): PortalState,
    headers: HeaderMap,
    Query(query): Query<ObjectListQuery>,
) -> ApiResult<Json<tenants::ObjectPage>> {
    let id = personal_account(&portal, &headers).await?;
    Ok(Json(
        tenant_storage(&portal)?.list(&id, &query.after).await?,
    ))
}

async fn read_personal_object(
    State(portal): PortalState,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let id = personal_account(&portal, &headers).await?;
    tenant_storage(&portal)?.get(&id, &name).await
}

async fn write_personal_object(
    State(portal): PortalState,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Body,
) -> ApiResult<StatusCode> {
    check_origin(&portal, &headers)?;
    let id = personal_account(&portal, &headers).await?;
    tenant_storage(&portal)?
        .put(&id, &name, &headers, body)
        .await
}

async fn delete_personal_object(
    State(portal): PortalState,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    check_origin(&portal, &headers)?;
    let id = personal_account(&portal, &headers).await?;
    tenant_storage(&portal)?.delete(&id, &name).await
}

async fn personal_account(portal: &Portal, headers: &HeaderMap) -> ApiResult<String> {
    browser_identity(portal, headers)
        .await?
        .account_id
        .ok_or(ApiError::new(
            StatusCode::FORBIDDEN,
            "personal_account_required",
        ))
}

fn tenant_storage(portal: &Portal) -> ApiResult<&Tenants> {
    portal.tenants.as_ref().ok_or(ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "personal_storage_unavailable",
    ))
}

fn valid_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn service(portal: &Portal, headers: &HeaderMap) -> ApiResult<Identity> {
    portal
        .devices
        .device_identity(bearer(headers)?)?
        .ok_or(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "device_sign_in_required",
        ))
}

fn bearer(headers: &HeaderMap) -> ApiResult<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|value| valid_token(value))
        .ok_or(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "device_sign_in_required",
        ))
}

async fn disconnect(State(portal): PortalState, headers: HeaderMap) -> ApiResult<StatusCode> {
    portal.devices.disconnect(bearer(&headers)?)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn browser_identity(portal: &Portal, headers: &HeaderMap) -> ApiResult<Identity> {
    let identity = match &portal.auth {
        BrowserAuth::Cloudflare(access) => access.operator(headers).await.map(Identity::operator),
        BrowserAuth::WorkOs(workos) => match workos::session_cookie(portal, headers) {
            Some(token) => portal.devices.browser_identity(token)?.filter(|identity| {
                if identity.account_id.is_some() {
                    portal.tenants.is_some()
                } else {
                    workos.allows(&identity.email)
                }
            }),
            None => None,
        },
        BrowserAuth::Preview
            if headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                == portal.public_origin.strip_prefix("http://") =>
        {
            Some(Identity::operator("Local preview".to_owned()))
        }
        BrowserAuth::Preview => None,
    };
    identity.ok_or(ApiError::new(
        StatusCode::UNAUTHORIZED,
        "workspace_sign_in_required",
    ))
}

fn check_origin(portal: &Portal, headers: &HeaderMap) -> ApiResult<()> {
    if headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        != Some(&portal.public_origin)
    {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "same_origin_required"));
    }
    Ok(())
}

async fn security_headers(
    State(portal): PortalState,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // Browsers ignore this header on the plain-HTTP loopback preview.
    headers.insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static("max-age=31536000"),
    );
    const POLICY: &str = "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";
    // Browsers send the parts of a large file straight to the bucket.
    let policy = portal
        .tenants
        .as_ref()
        .and_then(Tenants::direct_upload_origin)
        .and_then(|bucket| {
            HeaderValue::from_str(&format!("{POLICY}; connect-src 'self' {bucket}")).ok()
        })
        .unwrap_or(HeaderValue::from_static(POLICY));
    headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    response
}
