use std::{error::Error, sync::Arc, time::Duration};

use axum::http::HeaderMap;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde::Deserialize;
use tokio::sync::RwLock;
use url::Url;

pub struct Access {
    keys: Arc<RwLock<JwkSet>>,
    validation: Validation,
    approvers: Vec<String>,
}

#[derive(Deserialize)]
struct Claims {
    email: String,
}

impl Access {
    pub async fn start(
        issuer: &str,
        audience: &str,
        approvers: &str,
    ) -> Result<Self, Box<dyn Error>> {
        let issuer = Url::parse(issuer)?;
        if issuer.scheme() != "https"
            || !issuer
                .host_str()
                .is_some_and(|host| host.ends_with(".cloudflareaccess.com"))
            || !issuer.username().is_empty()
            || issuer.password().is_some()
            || issuer.port().is_some()
            || issuer.path() != "/"
            || issuer.query().is_some()
            || issuer.fragment().is_some()
        {
            return Err(
                "Set LINTDRIVE_ACCESS_ISSUER to the Cloudflare Access team HTTPS origin.".into(),
            );
        }
        let approvers: Vec<String> = approvers
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        if approvers.is_empty() || audience.trim().is_empty() {
            return Err("Set the Cloudflare Access audience and at least one approver.".into());
        }
        let jwks_url = issuer.join("/cdn-cgi/access/certs")?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let keys: JwkSet = http
            .get(jwks_url.clone())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if keys.keys.is_empty() {
            return Err("Cloudflare Access returned no signing keys.".into());
        }
        let keys = Arc::new(RwLock::new(keys));
        let refresh = Arc::clone(&keys);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(300)).await;
                if let Ok(response) = http.get(jwks_url.clone()).send().await {
                    if let Ok(response) = response.error_for_status() {
                        if let Ok(next) = response.json::<JwkSet>().await {
                            if !next.keys.is_empty() {
                                *refresh.write().await = next;
                            }
                        }
                    }
                }
            }
        });
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[issuer.as_str().trim_end_matches('/')]);
        validation.set_audience(&[audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.leeway = 15;
        Ok(Self {
            keys,
            validation,
            approvers,
        })
    }

    pub async fn operator(&self, headers: &HeaderMap) -> Option<String> {
        let token = headers.get("cf-access-jwt-assertion")?.to_str().ok()?;
        let header = decode_header(token).ok()?;
        if header.alg != Algorithm::RS256 {
            return None;
        }
        let keys = self.keys.read().await;
        let key = DecodingKey::from_jwk(keys.find(&header.kid?)?).ok()?;
        let claims = decode::<Claims>(token, &key, &self.validation).ok()?.claims;
        let identity = claims.email.to_ascii_lowercase();
        self.approvers.contains(&identity).then_some(identity)
    }
}
