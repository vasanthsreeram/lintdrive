use std::{env, path::Path, sync::Arc};

use axum::http::header;
use reqwest::{Client, Method};
use rusty_s3::Credentials;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use super::{base_name, valid_path};
use crate::{
    BrowserAuth, Portal, app,
    connections::{Connections, Identity, now, random_hex},
    storage::Storage,
    tenants::Tenants,
    workos::WorkOs,
};

#[test]
fn paths_name_folders_and_files_a_desktop_can_create() {
    for path in [
        "notes.txt",
        "a/b/c.txt",
        "Photos 2026/IMG 0001 (1).jpg",
        "Résumé/Ünïcode – ok.pdf",
        ".hidden/file",
        "a.b/c-d_e",
    ] {
        assert!(valid_path(path), "{path}");
    }
    for path in [
        "",
        "/a",
        "a/",
        "a//b",
        "a/../b",
        "./a",
        "a/ b",
        "a /b",
        "a/b.",
        "a\\b",
        "a:b",
        "a*b",
        "a?b",
        "a\"b",
        "a<b",
        "a|b",
        "a\nb",
        "con",
        "docs/NUL.txt",
        "docs/com1 .txt",
    ] {
        assert!(!valid_path(path), "{path:?}");
    }
    assert!(valid_path(&"a".repeat(255)));
    assert!(!valid_path(&"a".repeat(256)));
    assert!(valid_path(&vec!["a"; 32].join("/")));
    assert!(!valid_path(&vec!["a"; 33].join("/")));
    assert!(!valid_path(&vec!["a".repeat(200); 6].join("/")));
    assert_eq!(base_name("a/b/c.txt"), "c.txt");
    assert_eq!(base_name("c.txt"), "c.txt");
}

/// A portal on the local check stack: Postgres on a Unix socket and an
/// S3-compatible store over loopback HTTP. See `docs/setup.md`.
async fn local_portal(origin: &str) -> Arc<Portal> {
    let endpoint = Url::parse(&env::var("LINTDRIVE_DRIVE_CHECK_S3").unwrap()).unwrap();
    assert!(
        endpoint.host_str() == Some("127.0.0.1"),
        "The drive check stores files on a loopback S3 endpoint only."
    );
    let tenants = Tenants::local_check(
        &env::var("LINTDRIVE_DRIVE_CHECK_PG_SOCKET").unwrap(),
        "lintdrive_drive_check",
        endpoint,
        "lintdrive-drive-check".into(),
        Credentials::new(
            env::var("LINTDRIVE_DRIVE_CHECK_S3_KEY").unwrap(),
            env::var("LINTDRIVE_DRIVE_CHECK_S3_SECRET").unwrap(),
        ),
        env::var("LINTDRIVE_DRIVE_CHECK_SINGLE_UPLOAD_BYTES")
            .map_or(100_000_000, |bytes| bytes.parse().unwrap()),
    )
    .await
    .unwrap()
    .with_direct_uploads(10_000_000_000, 5 * 1024 * 1024);
    Arc::new(Portal {
        public_origin: origin.to_owned(),
        auth: BrowserAuth::WorkOs(
            WorkOs::new("client_fixture".into(), "fixture-operator@example.test").unwrap(),
        ),
        devices: Connections::open(Path::new(":memory:")).unwrap(),
        storage: Storage::new("[]").unwrap(),
        tenants: Some(tenants),
    })
}

/// A signed-in personal account's cookie, as WorkOS sign-in would leave it.
async fn personal_session(portal: &Portal, email: &str) -> String {
    let tenants = portal.tenants.as_ref().unwrap();
    let id = tenants
        .provision(
            "client_fixture",
            &format!("user_{}", random_hex::<16>()),
            email,
        )
        .await
        .unwrap();
    let token = portal
        .devices
        .start_browser_session(
            &Identity {
                email: email.into(),
                account_id: Some(id),
            },
            "drive-check",
            now() + 12 * 3600,
        )
        .unwrap();
    format!("lintdrive-session={token}")
}

struct Drive {
    http: Client,
    origin: String,
    cookie: String,
}

impl Drive {
    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.origin))
            .header(header::COOKIE, &self.cookie)
            .header(header::ORIGIN, &self.origin)
    }

    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.request(Method::POST, path)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn get(&self, path: &str) -> Value {
        self.request(Method::GET, path)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn list(&self, folder: &str) -> Value {
        self.get(&format!(
            "/manage/api/drive?folder={}",
            url::form_urlencoded::byte_serialize(folder.as_bytes()).collect::<String>()
        ))
        .await
    }

    async fn upload(&self, path: &str, body: &[u8]) {
        let status = self
            .request(Method::PUT, &object(path))
            .body(body.to_vec())
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 201, "{path}");
    }

    async fn download(&self, path: &str) -> reqwest::Response {
        self.request(Method::GET, &object(path))
            .send()
            .await
            .unwrap()
    }
}

fn object(path: &str) -> String {
    format!(
        "/manage/api/objects/{}",
        url::form_urlencoded::byte_serialize(path.as_bytes())
            .collect::<String>()
            .replace('+', "%20")
    )
}

fn names(listing: &Value, key: &str) -> Vec<String> {
    listing[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap().to_owned())
        .collect()
}

fn checksum(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[tokio::test]
#[ignore = "requires the local drive check stack (Postgres socket and loopback S3)"]
async fn folders_rename_move_delete_and_search() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let portal = local_portal(&origin).await;
    let cookie = personal_session(&portal, "drive-check@example.test").await;
    let other = personal_session(&portal, "drive-other@example.test").await;
    let state = portal.clone();
    let server = tokio::spawn(async move { axum::serve(listener, app(state)).await.unwrap() });
    let drive = Drive {
        http: Client::new(),
        origin: origin.clone(),
        cookie,
    };

    // Uploads keep their relative paths, so a synced folder shows nested.
    let report = b"quarterly report".repeat(1000);
    drive
        .upload("Projects/2026/report final.pdf", &report)
        .await;
    drive.upload("Projects/2026/notes.txt", b"notes").await;
    drive.upload("Projects/readme.md", b"readme").await;
    drive.upload("top.txt", b"top").await;
    let root = drive.list("").await;
    assert_eq!(names(&root, "folders"), ["Projects"]);
    assert_eq!(names(&root, "files"), ["top.txt"]);
    assert_eq!(root["folders"][0]["files"], 3);
    let projects = drive.list("Projects").await;
    assert_eq!(names(&projects, "folders"), ["2026"]);
    assert_eq!(names(&projects, "files"), ["readme.md"]);
    assert_eq!(projects["files"][0]["path"], "Projects/readme.md");
    assert!(projects["files"][0]["modified_at"].as_i64().unwrap() > now() - 600);

    // Downloads return the same bytes under the file's own name.
    let response = drive.download("Projects/2026/report final.pdf").await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()[header::CONTENT_DISPOSITION],
        "attachment; filename=\"report final.pdf\"; filename*=UTF-8''report%20final.pdf"
    );
    assert_eq!(
        checksum(&response.bytes().await.unwrap()),
        checksum(&report)
    );

    // An empty folder stays until it is deleted, and cannot be made twice.
    assert_eq!(
        drive
            .post(
                "/manage/api/drive/folders",
                json!({"path":"Projects/Empty"})
            )
            .await
            .status(),
        201
    );
    assert_eq!(
        drive
            .post(
                "/manage/api/drive/folders",
                json!({"path":"Projects/Empty"})
            )
            .await
            .status(),
        409
    );
    assert_eq!(
        drive
            .post("/manage/api/drive/folders", json!({"path":"top.txt"}))
            .await
            .status(),
        409
    );
    assert_eq!(
        drive
            .post("/manage/api/drive/folders", json!({"path":"bad/../x"}))
            .await
            .status(),
        400
    );
    assert_eq!(
        names(&drive.list("Projects").await, "folders"),
        ["2026", "Empty"]
    );

    // Rename a file in place; the old name is gone and the bytes are the same.
    let renamed = drive
        .post(
            "/manage/api/drive/move",
            json!({"from":"Projects/2026/report final.pdf","to":"Projects/2026/report v2.pdf"}),
        )
        .await;
    assert_eq!(renamed.status(), 200);
    assert_eq!(
        drive
            .download("Projects/2026/report final.pdf")
            .await
            .status(),
        404
    );
    let response = drive.download("Projects/2026/report v2.pdf").await;
    assert_eq!(
        checksum(&response.bytes().await.unwrap()),
        checksum(&report)
    );

    // A name that is taken refuses the move and changes nothing.
    let taken = drive
        .post(
            "/manage/api/drive/move",
            json!({"from":"Projects/2026/notes.txt","to":"Projects/2026/report v2.pdf"}),
        )
        .await;
    assert_eq!(taken.status(), 409);
    assert_eq!(
        names(&drive.list("Projects/2026").await, "files"),
        ["notes.txt", "report v2.pdf"]
    );

    // Move a whole folder with everything in it.
    let moved = drive
        .post(
            "/manage/api/drive/move",
            json!({"from":"Projects/2026","to":"Archive/2026","folder":true}),
        )
        .await;
    assert_eq!(moved.status(), 200);
    assert_eq!(moved.json::<Value>().await.unwrap()["files"], 2);
    assert_eq!(
        names(&drive.list("").await, "folders"),
        ["Archive", "Projects"]
    );
    assert_eq!(
        names(&drive.list("Archive/2026").await, "files"),
        ["notes.txt", "report v2.pdf"]
    );
    assert_eq!(names(&drive.list("Projects").await, "folders"), ["Empty"]);
    let response = drive.download("Archive/2026/report v2.pdf").await;
    assert_eq!(
        checksum(&response.bytes().await.unwrap()),
        checksum(&report)
    );
    assert_eq!(
        drive
            .post(
                "/manage/api/drive/move",
                json!({"from":"Archive","to":"Archive/2026/inside","folder":true}),
            )
            .await
            .status(),
        400
    );

    // Search matches file names anywhere, ignoring case; recent lists newest first.
    let found = drive.get("/manage/api/drive/search?q=REPORT").await;
    assert_eq!(names(&found, "files"), ["report v2.pdf"]);
    assert_eq!(found["files"][0]["path"], "Archive/2026/report v2.pdf");
    let recent = drive.get("/manage/api/drive/recent").await;
    assert_eq!(recent["files"].as_array().unwrap().len(), 4);

    // Another account sees none of it.
    let stranger = Drive {
        http: Client::new(),
        origin: origin.clone(),
        cookie: other,
    };
    assert!(names(&stranger.list("").await, "files").is_empty());
    assert!(
        names(
            &stranger.get("/manage/api/drive/search?q=report").await,
            "files"
        )
        .is_empty()
    );
    assert_eq!(stranger.download("top.txt").await.status(), 404);
    assert_eq!(
        stranger
            .post(
                "/manage/api/drive/delete",
                json!({"path":"Archive","folder":true})
            )
            .await
            .status(),
        404
    );

    // Deleting a file keeps its folder; deleting a folder removes everything in it.
    assert_eq!(
        drive
            .post(
                "/manage/api/drive/delete",
                json!({"path":"Projects/readme.md"})
            )
            .await
            .status(),
        200
    );
    assert_eq!(
        names(&drive.list("").await, "folders"),
        ["Archive", "Projects"]
    );
    let deleted = drive
        .post(
            "/manage/api/drive/delete",
            json!({"path":"Archive","folder":true}),
        )
        .await;
    assert_eq!(deleted.json::<Value>().await.unwrap()["files"], 2);
    assert_eq!(drive.download("Archive/2026/notes.txt").await.status(), 404);
    assert_eq!(names(&drive.list("").await, "folders"), ["Projects"]);
    let status = drive.get("/manage/api").await;
    assert_eq!(status["quota"]["used_bytes"], 3);

    // Requests from another site are refused.
    let forged = drive
        .http
        .post(format!("{origin}/manage/api/drive/delete"))
        .header(header::COOKIE, &drive.cookie)
        .header(header::ORIGIN, "https://example.test")
        .json(&json!({"path":"top.txt"}))
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), 403);
    server.abort();
}

/// Serves the drive on the local check stack for a browser, with one account
/// left empty and one to fill. Writes both session cookies to the file named by
/// `LINTDRIVE_DRIVE_PREVIEW_COOKIES` and runs until stopped.
#[tokio::test]
#[ignore = "runs a local preview server until stopped"]
async fn preview_server() {
    let bind = env::var("LINTDRIVE_PORTAL_BIND").unwrap_or_else(|_| "127.0.0.1:8787".into());
    let listener = tokio::net::TcpListener::bind(&bind).await.unwrap();
    let origin = format!("http://{bind}");
    let portal = local_portal(&origin).await;
    let empty = personal_session(&portal, "empty@example.test").await;
    let full = personal_session(&portal, "vas@example.test").await;
    std::fs::write(
        env::var("LINTDRIVE_DRIVE_PREVIEW_COOKIES").unwrap(),
        json!({"origin": origin, "empty": empty, "full": full}).to_string(),
    )
    .unwrap();
    println!("Drive preview on {origin}");
    axum::serve(listener, app(portal)).await.unwrap();
}
