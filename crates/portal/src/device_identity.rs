//! `GET /api/device/identity`: whose a device session token is.
//!
//! The metadata server (`lintdrive-juicefs meta-serve`, see `nfs/meta_rpc_auth.go`)
//! asks this for every device that signs in and again while it stays connected, and
//! accepts the device only for the volume of the account in the answer. Unknown,
//! expired and revoked tokens get 401, as on every other device route. The answer
//! names only the account (`null` for an operator device), not the person.

use axum::{Json, http::HeaderMap};
use serde_json::{Value, json};

use super::{ApiResult, PortalState, service};

pub(crate) async fn identity(
    axum::extract::State(portal): PortalState,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let identity = service(&portal, &headers)?;
    Ok(Json(json!({ "account_id": identity.account_id })))
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use reqwest::StatusCode;

    use crate::{
        BrowserAuth, Portal, app,
        connections::{Connections, Exchange, Identity},
        storage::Storage,
    };

    fn pair(registry: &Connections, identity: &Identity) -> String {
        let pairing = registry.start("Device").unwrap().unwrap();
        assert!(registry.approve(&pairing.user_code, identity).unwrap());
        let Exchange::Ready(token) = registry.exchange(&pairing.device_code).unwrap() else {
            panic!("pairing did not produce a device token");
        };
        token
    }

    #[tokio::test]
    async fn identity_names_the_account_and_refuses_bad_tokens() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let portal = Arc::new(Portal {
            public_origin: origin.clone(),
            auth: BrowserAuth::Preview,
            devices: Connections::open(Path::new(":memory:")).unwrap(),
            storage: Storage::new("[]").unwrap(),
            tenants: None,
        });
        let operator = pair(
            &portal.devices,
            &Identity::operator("owner@example.test".into()),
        );
        let personal = pair(
            &portal.devices,
            &Identity {
                email: "member@example.test".into(),
                account_id: Some("acct-member".into()),
            },
        );
        let revoked = pair(
            &portal.devices,
            &Identity::operator("owner@example.test".into()),
        );
        portal.devices.disconnect(&revoked).unwrap();
        let expired = pair(
            &portal.devices,
            &Identity {
                email: "late@example.test".into(),
                account_id: Some("acct-late".into()),
            },
        );
        portal.devices.expire_for_test(&expired);
        tokio::spawn(axum::serve(listener, app(portal.clone())).into_future());

        let http = reqwest::Client::new();
        let url = format!("{origin}/api/device/identity");
        let ask = |token: Option<&str>| {
            let mut request = http.get(&url);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            request.send()
        };
        let answer = ask(Some(&operator)).await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        assert_eq!(
            answer.json::<serde_json::Value>().await.unwrap(),
            serde_json::json!({"account_id": null})
        );
        let answer = ask(Some(&personal)).await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        assert_eq!(
            answer.json::<serde_json::Value>().await.unwrap(),
            serde_json::json!({"account_id": "acct-member"})
        );
        let unknown = "ab".repeat(32);
        for token in [
            None,
            Some("short"),
            Some(unknown.as_str()),
            Some(revoked.as_str()),
            Some(expired.as_str()),
        ] {
            assert_eq!(
                ask(token).await.unwrap().status(),
                StatusCode::UNAUTHORIZED,
                "{token:?}"
            );
        }
    }
}
