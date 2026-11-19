use std::{path::Path, sync::Arc};

use axum::body::Bytes;
use reqwest::Client;
use serde_json::{Value, json};

use super::*;
use crate::{app, connections::Connections, storage::Storage, tenants::Tenants};

async fn register(
    portal: &Portal,
    workos: &WorkOs,
    sub: String,
    email: &str,
    verified: bool,
) -> Response {
    signed_in(
        portal,
        workos,
        &HeaderMap::new(),
        User {
            id: sub.clone(),
            email: email.to_owned(),
            email_verified: verified,
        },
        Claims {
            sub,
            sid: "fixture-session".into(),
            exp: now() + 3600,
        },
    )
    .await
    .unwrap()
}

fn session(response: &Response) -> String {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|raw| raw.to_str().ok())
        .filter_map(|raw| raw.split(';').next())
        .find(|cookie| cookie.starts_with("lintdrive-session="))
        .unwrap()
        .to_owned()
}

async fn status(http: &Client, origin: &str, cookie: &str) -> Value {
    http.get(format!("{origin}/manage/api"))
        .header(header::COOKIE, cookie)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn file(
    http: &Client,
    origin: &str,
    cookie: &str,
    name: &str,
    method: reqwest::Method,
) -> reqwest::RequestBuilder {
    http.request(method, format!("{origin}/manage/api/objects/{name}"))
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, origin)
}

#[tokio::test]
#[ignore = "requires the dedicated Postgres and R2 tenant check service"]
async fn verified_signup_quota_isolation_and_recovery() {
    assert_eq!(
        env::var("LINTDRIVE_TENANT_PG_DATABASE").as_deref(),
        Ok("lintdrive_personal_check")
    );
    let tenants = Tenants::from_env().await.unwrap().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let portal = Arc::new(Portal {
        public_origin: origin.clone(),
        auth: BrowserAuth::WorkOs(
            WorkOs::new("client_fixture".into(), "fixture-operator@example.test").unwrap(),
        ),
        devices: Connections::open(Path::new(":memory:")).unwrap(),
        storage: Storage::new("[]").unwrap(),
        tenants: Some(tenants.clone()),
    });
    let BrowserAuth::WorkOs(workos) = &portal.auth else {
        panic!("WorkOS fixture missing");
    };
    let left_sub = format!("user_{}", random_hex::<16>());
    let right_sub = format!("user_{}", random_hex::<16>());
    assert_eq!(
        register(
            &portal,
            workos,
            left_sub.clone(),
            "left@example.test",
            false
        )
        .await
        .status(),
        StatusCode::FORBIDDEN,
    );
    let left =
        session(&register(&portal, workos, left_sub.clone(), "left@example.test", true).await);
    let right = session(&register(&portal, workos, right_sub, "right@example.test", true).await);
    let operator = session(
        &register(
            &portal,
            workos,
            "user_operator".into(),
            "fixture-operator@example.test",
            true,
        )
        .await,
    );
    let tenant_id = |cookie: &str| {
        portal
            .devices
            .browser_identity(cookie.split_once('=').unwrap().1)
            .unwrap()
            .unwrap()
            .account_id
            .unwrap()
    };
    let left_id = tenant_id(&left);
    let right_id = tenant_id(&right);
    assert_ne!(left_id, right_id);
    let state = portal.clone();
    let server = tokio::spawn(async move { axum::serve(listener, app(state)).await.unwrap() });
    let http = Client::new();
    let left_status = status(&http, &origin, &left).await;
    assert_eq!(left_status["account_type"], "personal");
    assert_eq!(left_status["quota"]["available_bytes"], 20_000_000_000_u64);
    assert_eq!(left_status["storage"][0]["id"], "personal");
    assert_eq!(
        status(&http, &origin, &operator).await["account_type"],
        "operator"
    );

    let renamed =
        session(&register(&portal, workos, left_sub, "new-left@example.test", true).await);
    assert_eq!(tenant_id(&renamed), left_id);
    let db = tenants.test_database().get().await.unwrap();
    db.execute(
        "UPDATE lintdrive_accounts SET quota_bytes = 8 WHERE id = $1",
        &[&left_id],
    )
    .await
    .unwrap();
    drop(db);
    let (a, b) = tokio::join!(
        file(&http, &origin, &left, "one.txt", reqwest::Method::PUT)
            .body("alpha")
            .send(),
        file(&http, &origin, &left, "two.txt", reqwest::Method::PUT)
            .body("bravo")
            .send(),
    );
    let codes = [a.unwrap().status(), b.unwrap().status()];
    let selected = if codes[0] == StatusCode::CREATED {
        ("one.txt", "alpha")
    } else {
        ("two.txt", "bravo")
    };
    assert_eq!(
        codes
            .iter()
            .filter(|&&code| code == StatusCode::CREATED)
            .count(),
        1
    );
    assert_eq!(
        codes
            .iter()
            .filter(|&&code| code == StatusCode::INSUFFICIENT_STORAGE)
            .count(),
        1
    );
    assert_eq!(
        status(&http, &origin, &left).await["quota"]["used_bytes"],
        5
    );

    assert_eq!(
        file(&http, &origin, &right, selected.0, reqwest::Method::GET)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        file(&http, &origin, &operator, selected.0, reqwest::Method::GET)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        file(&http, &origin, &right, selected.0, reqwest::Method::PUT)
            .body("other")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        file(&http, &origin, &left, selected.0, reqwest::Method::GET)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        selected.1
    );
    let list: Value = http
        .get(format!("{origin}/manage/api/objects"))
        .header(header::COOKIE, &left)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        list,
        json!({"objects":[{"name":selected.0,"size_bytes":5}],"next_after":null})
    );
    assert_eq!(
        file(&http, &origin, &left, selected.0, reqwest::Method::DELETE)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status(&http, &origin, &left).await["quota"]["available_bytes"],
        8
    );
    assert_eq!(
        status(&http, &origin, &right).await["quota"]["used_bytes"],
        5
    );

    let send = file(
        &http,
        &origin,
        &left,
        "incomplete.bin",
        reqwest::Method::PUT,
    )
    .header(header::CONTENT_LENGTH, 6)
    .body(reqwest::Body::wrap_stream(futures_util::StreamExt::chain(
        futures_util::stream::once(async { Ok::<_, io::Error>(Bytes::from_static(b"ab")) }),
        futures_util::stream::pending(),
    )));
    let upload = tokio::spawn(send.send());
    wait_for_quota(&http, &origin, &left, 6).await;
    upload.abort();
    wait_for_quota(&http, &origin, &left, 0).await;
    assert_eq!(
        file(
            &http,
            &origin,
            &left,
            "incomplete.bin",
            reqwest::Method::GET
        )
        .send()
        .await
        .unwrap()
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        file(
            &http,
            &origin,
            &left,
            "incomplete.bin",
            reqwest::Method::PUT
        )
        .body("retry!")
        .send()
        .await
        .unwrap()
        .status(),
        StatusCode::CREATED
    );

    let pairing: Value = http
        .post(format!("{origin}/api/device/start"))
        .json(&json!({"label":"Fixture device"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    http.post(format!("{origin}/manage/api/approve"))
        .header(header::COOKIE, &left)
        .header(header::ORIGIN, &origin)
        .json(&json!({"user_code":pairing["user_code"]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let exchanged: Value = http
        .post(format!("{origin}/api/device/token"))
        .json(&json!({"device_code":pairing["device_code"]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = exchanged["access_token"].as_str().unwrap();
    let device_stores: Value = http
        .get(format!("{origin}/api/storage"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(device_stores["storage"][0]["id"], "personal");
    let device = status(&http, &origin, &left).await["devices"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(status(&http, &origin, &right).await["devices"], json!([]));
    assert_eq!(
        status(&http, &origin, &operator).await["devices"],
        json!([])
    );
    assert_eq!(
        http.post(format!("{origin}/manage/api/devices/{device}/revoke"))
            .header(header::COOKIE, &right)
            .header(header::ORIGIN, &origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        http.get(format!("{origin}/api/storage/hqc1-disk/one.txt"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    http.get(format!("{origin}/api/storage/personal/incomplete.bin"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    server.abort();

    let db = tenants.test_database().get().await.unwrap();
    db.execute(
        "UPDATE lintdrive_objects SET state = 'deleting', expires_at = now()
                WHERE account_id IN ($1, $2)",
        &[&left_id, &right_id],
    )
    .await
    .unwrap();
    drop(db);
    tenants.cleanup().await.unwrap();
}

use std::io;

async fn wait_for_quota(http: &Client, origin: &str, cookie: &str, expected: u64) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if status(http, origin, cookie).await["quota"]["reserved_bytes"] == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("portal reservation did not reach expected state");
}
