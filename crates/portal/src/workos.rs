use std::{env, error::Error, time::Duration};

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;

use crate::{
    ApiError, ApiResult, BrowserAuth, Portal, PortalState, check_origin,
    connections::{Identity, now, random_hex},
    valid_token,
};

#[cfg(test)]
#[path = "workos_tests.rs"]
mod tests;

const WORKOS: &str = "https://api.workos.com";
const FLOW: &str = "__Host-lintdrive-auth";
const SESSION: &str = "__Host-lintdrive-session";

pub struct WorkOs {
    client_id: String,
    /// The client ID of the WorkOS environment's default application. Every
    /// application in an environment shares it as the token issuer, and it names
    /// the directory LintDrive's identities belong to.
    directory: String,
    api_key: Option<String>,
    approvers: Vec<String>,
    google_sign_in: bool,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct AuthenticatedUser {
    user: User,
    access_token: String,
}

#[derive(Deserialize)]
struct User {
    id: String,
    email: String,
    email_verified: bool,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    sid: String,
    exp: i64,
}

impl WorkOs {
    pub fn new(client_id: String, approvers: &str) -> Result<Self, Box<dyn Error>> {
        let approvers: Vec<_> = approvers
            .split(',')
            .map(str::trim)
            .filter(|email| !email.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        let directory = env::var("LINTDRIVE_WORKOS_ENVIRONMENT_CLIENT_ID")
            .ok()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| client_id.clone());
        if !valid_client_id(&client_id) || !valid_client_id(&directory) || approvers.is_empty() {
            return Err(
                "Configure the WorkOS Client ID and at least one workspace approver.".into(),
            );
        }
        Ok(Self {
            client_id,
            directory,
            api_key: env::var("WORKOS_API_KEY")
                .ok()
                .filter(|key| !key.is_empty()),
            approvers,
            google_sign_in: env::var("LINTDRIVE_GOOGLE_SIGN_IN").as_deref() == Ok("1"),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(12))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }

    pub fn allows(&self, email: &str) -> bool {
        self.approvers.iter().any(|operator| operator == email)
    }

    pub fn google_sign_in(&self) -> bool {
        self.google_sign_in
    }

    /// LintDrive shares a WorkOS environment with other Lint Labs apps when its
    /// application is not the environment's default one.
    fn shared_environment(&self) -> bool {
        self.directory != self.client_id
    }

    pub fn sign_in_page(&self) -> String {
        let google = if self.google_sign_in {
            r#"<a class="action account-option" href="/auth/login?provider=google">Continue with Google</a>"#
        } else {
            ""
        };
        let account = if self.shared_environment() {
            r#"<p>Use your Lint Labs account. It is the same one you use for Scribe and Learn.</p>"#
        } else {
            ""
        };
        include_str!("web/sign-in.html")
            .replace("<!-- google-sign-in -->", google)
            .replace("<!-- lint-labs-account -->", account)
    }

    async fn exchange(&self, code: &str, verifier: &str) -> ApiResult<AuthenticatedUser> {
        let mut payload = json!({
            "client_id": self.client_id,
            "grant_type": "authorization_code",
            "code": code,
            "code_verifier": verifier,
        });
        if let Some(key) = &self.api_key {
            payload["client_secret"] = json!(key);
        }
        self.http
            .post(format!("{WORKOS}/user_management/authenticate"))
            .json(&payload)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "workos_code_exchange_failed"))?
            .json()
            .await
            .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "workos_invalid_response"))
    }

    async fn claims(&self, token: &str) -> ApiResult<Claims> {
        let invalid = || ApiError::new(StatusCode::BAD_GATEWAY, "workos_invalid_token");
        let header = decode_header(token).map_err(|_| invalid())?;
        let kid = header.kid.ok_or_else(invalid)?;
        if header.alg != Algorithm::RS256 {
            return Err(invalid());
        }
        let keys: JwkSet = self
            .http
            .get(format!("{WORKOS}/sso/jwks/{}", self.client_id))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| invalid())?
            .json()
            .await
            .map_err(|_| invalid())?;
        let key =
            DecodingKey::from_jwk(keys.find(&kid).ok_or_else(invalid)?).map_err(|_| invalid())?;
        let mut validation = Validation::new(Algorithm::RS256);
        let issuer = format!("{WORKOS}/user_management/{}", self.directory);
        validation.set_issuer(&[issuer]);
        validation.set_required_spec_claims(&["sub", "iss", "exp"]);
        validation.set_audience(&[&self.client_id, &self.directory]);
        // WorkOS AuthKit access tokens do not require an aud claim. If present,
        // jsonwebtoken verifies it against this application or its environment.
        validation.leeway = 0;
        decode::<Claims>(token, &key, &validation)
            .map(|data| data.claims)
            .map_err(|_| invalid())
    }
}

fn valid_client_id(id: &str) -> bool {
    id.strip_prefix("client_").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn configured(portal: &Portal) -> ApiResult<&WorkOs> {
    match &portal.auth {
        BrowserAuth::WorkOs(workos) => Ok(workos),
        _ => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "workos_not_configured",
        )),
    }
}

pub fn session_cookie<'a>(portal: &Portal, headers: &'a HeaderMap) -> Option<&'a str> {
    cookie_value(headers, cookie_name(portal, SESSION)).filter(|token| valid_token(token))
}

fn secure_cookies(portal: &Portal) -> bool {
    portal.public_origin.starts_with("https://")
}

fn cookie_name(portal: &Portal, name: &'static str) -> &'static str {
    if secure_cookies(portal) {
        name
    } else {
        name.strip_prefix("__Host-").expect("host-prefixed cookie")
    }
}

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value))
}

fn set_cookie(portal: &Portal, response: &mut Response, name: &'static str, value: &str, age: i64) {
    let name = cookie_name(portal, name);
    let secure = if secure_cookies(portal) {
        "; Secure"
    } else {
        ""
    };
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!(
            "{name}={value}; Max-Age={age}; Path=/; HttpOnly; SameSite=Lax{secure}"
        ))
        .expect("generated cookie is valid"),
    );
}

#[derive(Deserialize)]
pub struct Login {
    mode: Option<String>,
    provider: Option<LoginProvider>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum LoginProvider {
    Google,
}

pub async fn login(State(portal): PortalState, Query(login): Query<Login>) -> ApiResult<Response> {
    let workos = configured(&portal)?;
    let signup = login.mode.as_deref() == Some("signup");
    let provider = match login.provider {
        Some(LoginProvider::Google) if workos.google_sign_in() => "GoogleOAuth",
        Some(LoginProvider::Google) => {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "google_sign_in_unavailable",
            ));
        }
        None => "authkit",
    };
    let state = random_hex::<32>();
    let verifier = random_hex::<32>();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let callback = format!("{}/auth/callback", portal.public_origin);
    let mut url =
        Url::parse(&format!("{WORKOS}/user_management/authorize")).expect("fixed WorkOS URL");
    url.query_pairs_mut().extend_pairs([
        ("client_id", workos.client_id.as_str()),
        ("redirect_uri", &callback),
        ("response_type", "code"),
        ("provider", provider),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ]);
    if provider == "authkit" {
        url.query_pairs_mut()
            .append_pair("screen_hint", if signup { "sign-up" } else { "sign-in" });
    }
    let mut response = Redirect::to(url.as_str()).into_response();
    set_cookie(
        &portal,
        &mut response,
        FLOW,
        &format!("{state}.{verifier}"),
        600,
    );
    Ok(response)
}

#[derive(Deserialize)]
pub struct Callback {
    code: Option<String>,
    state: Option<String>,
}

pub async fn callback(
    State(portal): PortalState,
    headers: HeaderMap,
    Query(callback): Query<Callback>,
) -> ApiResult<Response> {
    let workos = configured(&portal)?;
    let denied = || ApiError::new(StatusCode::BAD_REQUEST, "workos_login_expired");
    let mut flow = cookie_value(&headers, cookie_name(&portal, FLOW))
        .ok_or_else(denied)?
        .split('.');
    let state = flow
        .next()
        .filter(|value| valid_token(value))
        .ok_or_else(denied)?;
    let verifier = flow
        .next()
        .filter(|value| valid_token(value))
        .ok_or_else(denied)?;
    if callback.state.as_deref() != Some(state) || flow.next().is_some() {
        return Err(denied());
    }
    let code = callback
        .code
        .filter(|value| !value.is_empty())
        .ok_or_else(denied)?;
    let identity = workos.exchange(&code, verifier).await?;
    let claims = workos.claims(&identity.access_token).await?;
    signed_in(&portal, workos, &headers, identity.user, claims).await
}

async fn signed_in(
    portal: &Portal,
    workos: &WorkOs,
    headers: &HeaderMap,
    user: User,
    claims: Claims,
) -> ApiResult<Response> {
    let email = user.email.to_ascii_lowercase();
    if claims.sub != user.id || claims.sid.is_empty() || claims.exp <= now() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "workos_invalid_token",
        ));
    }
    let account = if !user.email_verified {
        None
    } else if workos.allows(&email) {
        Some(Identity::operator(email))
    } else if let Some(tenants) = &portal.tenants {
        let id = tenants
            .provision(&workos.directory, &claims.sub, &email)
            .await?;
        Some(Identity {
            email,
            account_id: Some(id),
        })
    } else {
        None
    };
    let mut response = if let Some(account) = account {
        let expires_at = claims.exp.min(now() + 3600);
        if let Some(previous) = session_cookie(portal, headers) {
            portal.devices.end_browser_session(previous)?;
        }
        let token = portal
            .devices
            .start_browser_session(&account, &claims.sid, expires_at)?;
        let mut signed_in = Redirect::to("/manage").into_response();
        set_cookie(
            portal,
            &mut signed_in,
            SESSION,
            &token,
            (expires_at - now()).max(0),
        );
        signed_in
    } else {
        (
            StatusCode::FORBIDDEN,
            Html(include_str!("web/access-required.html")),
        )
            .into_response()
    };
    set_cookie(portal, &mut response, FLOW, "", 0);
    Ok(response)
}

pub async fn logout(State(portal): PortalState, headers: HeaderMap) -> ApiResult<Response> {
    configured(&portal)?;
    check_origin(&portal, &headers)?;
    let next = if let Some(token) = session_cookie(&portal, &headers)
        && let Some(sid) = portal.devices.end_browser_session(token)?
    {
        let mut url = Url::parse(&format!("{WORKOS}/user_management/sessions/logout"))
            .expect("fixed WorkOS URL");
        url.query_pairs_mut()
            .append_pair("session_id", &sid)
            .append_pair("return_to", &format!("{}/", portal.public_origin));
        url.to_string()
    } else {
        "/".to_owned()
    };
    let mut response = Json(json!({"next": next})).into_response();
    set_cookie(&portal, &mut response, SESSION, "", 0);
    Ok(response)
}
