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

#[tokio::test]
#[ignore = "requires the dedicated Postgres and R2 tenant check service"]
async fn direct_uploads_reserve_quota_and_publish_only_what_was_declared() {
    const PART: u64 = 5 * 1024 * 1024;
    const SIZE: u64 = PART + 5;
    assert_eq!(
        env::var("LINTDRIVE_TENANT_PG_DATABASE").as_deref(),
        Ok("lintdrive_personal_check")
    );
    let tenants = Tenants::from_env()
        .await
        .unwrap()
        .unwrap()
        .with_direct_uploads(PART + 1024, PART);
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
    let owner = session(
        &register(
            &portal,
            workos,
            format!("user_{}", random_hex::<16>()),
            "direct@example.test",
            true,
        )
        .await,
    );
    let other = session(
        &register(
            &portal,
            workos,
            format!("user_{}", random_hex::<16>()),
            "other@example.test",
            true,
        )
        .await,
    );
    let account = |cookie: &str| {
        portal
            .devices
            .browser_identity(cookie.split_once('=').unwrap().1)
            .unwrap()
            .unwrap()
            .account_id
            .unwrap()
    };
    let (owner_id, other_id) = (account(&owner), account(&other));
    let state = portal.clone();
    let server = tokio::spawn(async move { axum::serve(listener, app(state)).await.unwrap() });
    let http = Client::new();
    let db = tenants.test_database().get().await.unwrap();
    db.execute(
        "UPDATE lintdrive_accounts SET quota_bytes = $2 WHERE id = $1",
        &[&owner_id, &((SIZE + 3) as i64)],
    )
    .await
    .unwrap();
    drop(db);

    let start = |cookie: &str, name: &str, size: u64| {
        http.post(format!("{origin}/manage/api/uploads"))
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, &origin)
            .json(&json!({"name":name,"size_bytes":size}))
            .send()
    };
    let finish = |cookie: &str, upload: &Value, method: reqwest::Method| {
        let complete = if method == reqwest::Method::POST {
            "/complete"
        } else {
            ""
        };
        http.request(
            method,
            format!(
                "{origin}/manage/api/uploads/{}{complete}",
                upload["id"].as_str().unwrap()
            ),
        )
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, &origin)
        .send()
    };
    let reserved = async |cookie: &str| {
        status(&http, &origin, cookie).await["quota"]["reserved_bytes"].clone()
    };

    let limits = status(&http, &origin, &owner).await;
    assert!(limits["upload_limit_bytes"].as_u64() >= limits["single_upload_bytes"].as_u64());
    let policy = http
        .get(format!("{origin}/healthz"))
        .send()
        .await
        .unwrap()
        .headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(policy.contains("; connect-src 'self' https://"));
    assert!(policy.ends_with(".r2.cloudflarestorage.com"));

    // A file that is too large or does not fit the account never gets a link.
    assert_eq!(
        start(&owner, "big.bin", PART + 1025)
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        start(&owner, "big.bin", SIZE + 4).await.unwrap().status(),
        StatusCode::INSUFFICIENT_STORAGE
    );
    assert_eq!(
        start(&owner, "big.bin", 0).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        http.post(format!("{origin}/manage/api/uploads"))
            .header(header::COOKIE, &owner)
            .json(&json!({"name":"big.bin","size_bytes":SIZE}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(reserved(&owner).await, 0);

    // One account can only keep a bounded number of uploads in progress.
    let mut waiting = Vec::new();
    for index in 0..16 {
        waiting.push(
            start(&owner, &format!("waiting-{index}.bin"), 1)
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap(),
        );
    }
    assert_eq!(
        start(&owner, "waiting-16.bin", 1).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        start(&other, "waiting-16.bin", 1).await.unwrap().status(),
        StatusCode::OK
    );
    for upload in &waiting {
        assert_eq!(
            finish(&owner, upload, reqwest::Method::DELETE)
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(reserved(&owner).await, 0);

    // The declared size is reserved before anything is sent.
    let upload: Value = start(&owner, "big.bin", SIZE)
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(upload["part_bytes"], PART);
    let parts = upload["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(reserved(&owner).await, SIZE);
    assert_eq!(
        start(&owner, "small.bin", 4).await.unwrap().status(),
        StatusCode::INSUFFICIENT_STORAGE
    );

    // A link takes exactly its share of the declared size and nothing else.
    for wrong in ["omega!", "omeg"] {
        assert!(
            !http
                .put(parts[1].as_str().unwrap())
                .body(wrong)
                .send()
                .await
                .unwrap()
                .status()
                .is_success(),
            "a part link accepted a body of the wrong size"
        );
    }
    // Only the owner can keep the reservation alive.
    let renew = |cookie: &str| {
        http.post(format!(
            "{origin}/manage/api/uploads/{}/renew",
            upload["id"].as_str().unwrap()
        ))
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, &origin)
        .send()
    };
    assert_eq!(
        renew(&owner).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(renew(&other).await.unwrap().status(), StatusCode::NOT_FOUND);
    // Another account cannot finish or cancel this upload.
    for method in [reqwest::Method::POST, reqwest::Method::DELETE] {
        assert_eq!(
            finish(&other, &upload, method).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
    // Finishing with parts missing discards the upload and frees the space.
    http.put(parts[1].as_str().unwrap())
        .body("omega")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        finish(&owner, &upload, reqwest::Method::POST)
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(reserved(&owner).await, 0);
    assert_eq!(renew(&owner).await.unwrap().status(), StatusCode::NOT_FOUND);
    assert_eq!(
        file(&http, &origin, &owner, "big.bin", reqwest::Method::GET)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // A complete upload is published with exactly the declared bytes.
    let upload: Value = start(&owner, "big.bin", SIZE)
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let parts = upload["parts"].as_array().unwrap();
    let head: Vec<u8> = (0..PART).map(|index| (index % 251) as u8).collect();
    for (part, body) in parts.iter().zip([head.clone(), b"omega".to_vec()]) {
        http.put(part.as_str().unwrap())
            .body(body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    assert_eq!(
        file(&http, &origin, &owner, "big.bin", reqwest::Method::GET)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        finish(&owner, &upload, reqwest::Method::POST)
            .await
            .unwrap()
            .status(),
        StatusCode::CREATED
    );
    let stored = file(&http, &origin, &owner, "big.bin", reqwest::Method::GET)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(stored.len() as u64, SIZE);
    assert!(stored.starts_with(&head) && stored.ends_with(b"omega"));
    let quota = status(&http, &origin, &owner).await["quota"].clone();
    assert_eq!(quota["used_bytes"], SIZE);
    assert_eq!(quota["reserved_bytes"], 0);
    assert_eq!(
        finish(&owner, &upload, reqwest::Method::POST)
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        start(&owner, "big.bin", 3).await.unwrap().status(),
        StatusCode::CONFLICT
    );

    // Starting the same name again replaces an upload the client walked away from.
    let stale: Value = start(&owner, "again.bin", 3)
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let fresh: Value = start(&owner, "again.bin", 3)
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reserved(&owner).await, 3);
    assert_eq!(
        finish(&owner, &stale, reqwest::Method::POST)
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    // Canceling frees the space, and cleanup withdraws the links.
    assert_eq!(
        finish(&owner, &fresh, reqwest::Method::DELETE)
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(reserved(&owner).await, 0);
    assert_eq!(
        finish(&owner, &fresh, reqwest::Method::DELETE)
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    tenants.cleanup().await.unwrap();
    tokio::time::timeout(Duration::from_secs(40), async {
        while http
            .put(fresh["parts"][0].as_str().unwrap())
            .body("abc")
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
        {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("a canceled upload still accepted parts");

    // A paired device uses the same reservation through the device API.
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
        .header(header::COOKIE, &owner)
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
    assert_eq!(
        http.post(format!("{origin}/api/uploads/hqc1-disk"))
            .bearer_auth(token)
            .json(&json!({"name":"device.bin","size_bytes":3}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        http.post(format!("{origin}/api/uploads/personal"))
            .json(&json!({"name":"device.bin","size_bytes":3}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let device: Value = http
        .post(format!("{origin}/api/uploads/personal"))
        .bearer_auth(token)
        .json(&json!({"name":"device.bin","size_bytes":3}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    http.put(device["parts"][0].as_str().unwrap())
        .body("abc")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        http.post(format!(
            "{origin}/api/uploads/personal/{}/complete",
            device["id"].as_str().unwrap()
        ))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        http.get(format!("{origin}/api/storage/personal/device.bin"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "abc"
    );
    server.abort();

    let db = tenants.test_database().get().await.unwrap();
    db.execute(
        "UPDATE lintdrive_objects SET state = 'deleting', expires_at = now()
                WHERE account_id IN ($1, $2)",
        &[&owner_id, &other_id],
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

fn application(client_id: &str, directory: &str) -> WorkOs {
    WorkOs {
        client_id: client_id.into(),
        directory: directory.into(),
        api_key: None,
        approvers: vec!["fixture-operator@example.test".into()],
        google_sign_in: false,
        http: reqwest::Client::new(),
    }
}

#[test]
fn the_sign_in_page_names_the_lint_labs_account_only_in_the_shared_environment() {
    let own = application("client_01LINTDRIVE", "client_01LINTDRIVE").sign_in_page();
    assert!(!own.contains("Lint Labs account"));
    assert!(!own.contains("<!--"));
    let shared = application("client_01LINTDRIVE", "client_01LINTLABS").sign_in_page();
    assert!(shared.contains("Use your Lint Labs account"));
    assert!(shared.contains("Scribe and Learn"));
    assert!(!shared.contains("<!--"));
}

#[test]
fn client_ids_are_checked_before_use() {
    assert!(valid_client_id("client_01M519RNJ1P0VG7M3E02SPMWK4"));
    assert!(!valid_client_id("client_"));
    assert!(!valid_client_id("client_01/../x"));
    assert!(!valid_client_id("01M519RNJ1P0VG7M3E02SPMWK4"));
}
