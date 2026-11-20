//! The portal's device API: pairing this computer, listing a folder on the
//! drive, and sending, replacing or deleting files by path.

use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::blocking::{Body, Client};
use serde::Deserialize;
use serde_json::json;
use url::Url;

pub const DEFAULT_PORTAL: &str = "https://drive.lintlabs.org";
pub const STORE: &str = "personal";
/// Larger files go straight to storage in parts. The hosted ingress takes
/// 100 MB in one request, so this stays below it.
pub const SINGLE_REQUEST_BYTES: u64 = 64 * 1024 * 1024;
const PART_ATTEMPTS: u32 = 4;

#[derive(Debug)]
pub enum RemoteError {
    /// The session ended or was revoked: pair this computer again.
    SignedOut,
    /// The portal refused this file for a reason that retrying will not fix.
    Refused(String),
    /// The network or the portal failed; try again later.
    Unavailable(String),
}

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SignedOut => f.write_str("Signed out. Connect this computer again."),
            Self::Refused(reason) | Self::Unavailable(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for RemoteError {}

type Result<T> = std::result::Result<T, RemoteError>;

fn network(error: reqwest::Error) -> RemoteError {
    RemoteError::Unavailable(format!(
        "Could not reach the drive: {}",
        error.without_url()
    ))
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
}

/// Turns a non-success answer into an error a person can act on.
fn refusal(response: reqwest::blocking::Response) -> RemoteError {
    let status = response.status();
    let code = response
        .json::<ErrorBody>()
        .map(|body| body.error)
        .unwrap_or_default();
    match (status, code.as_str()) {
        (StatusCode::UNAUTHORIZED, _) => RemoteError::SignedOut,
        (_, "quota_exceeded") => RemoteError::Refused("The drive is full.".into()),
        (_, "object_too_large") => {
            RemoteError::Refused("The file is larger than the drive accepts.".into())
        }
        (_, "invalid_object_name") => {
            RemoteError::Refused("The drive does not accept this name.".into())
        }
        (StatusCode::CONFLICT, _) => {
            RemoteError::Refused("A folder on the drive has this file's name.".into())
        }
        (status, _) if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS => {
            RemoteError::Unavailable(format!("The drive is busy ({status}). Retrying."))
        }
        (status, code) => {
            RemoteError::Refused(format!("The drive refused the file ({status} {code})."))
        }
    }
}

pub fn portal_origin(value: &str) -> Result<Url> {
    let url =
        Url::parse(value.trim()).map_err(|_| RemoteError::Refused("Not a web address.".into()))?;
    let loopback = url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    if (!loopback && url.scheme() != "https")
        || url.as_str().trim_end_matches('/') != url.origin().ascii_serialization()
    {
        return Err(RemoteError::Refused(
            "Use the drive's HTTPS address, such as https://drive.lintlabs.org.".into(),
        ));
    }
    Ok(url)
}

fn client() -> Client {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(None)
        .build()
        .expect("the HTTP client builds with its fixed settings")
}

#[derive(Clone, Debug, Deserialize)]
pub struct Challenge {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

impl Challenge {
    /// The approval page with the code filled in.
    pub fn approval_url(&self) -> String {
        format!("{}#pair={}", self.verification_uri, self.user_code)
    }
}

pub enum Exchange {
    Pending,
    Approved(String),
}

/// Starts pairing this computer under a device name.
pub fn start_pairing(origin: &Url, label: &str) -> Result<Challenge> {
    let response = client()
        .post(origin.join("/api/device/start").expect("fixed path"))
        .timeout(Duration::from_secs(20))
        .json(&json!({ "label": label }))
        .send()
        .map_err(network)?;
    if !response.status().is_success() {
        return Err(refusal(response));
    }
    let challenge: Challenge = response.json().map_err(network)?;
    let expected = origin.join("/manage").expect("fixed path");
    if Url::parse(&challenge.verification_uri).ok().as_ref() != Some(&expected) {
        return Err(RemoteError::Refused(
            "The approval page is not on this drive's address.".into(),
        ));
    }
    Ok(challenge)
}

pub fn exchange(origin: &Url, device_code: &str) -> Result<Exchange> {
    #[derive(Deserialize)]
    struct Token {
        access_token: String,
    }
    let response = client()
        .post(origin.join("/api/device/token").expect("fixed path"))
        .timeout(Duration::from_secs(20))
        .json(&json!({ "device_code": device_code }))
        .send()
        .map_err(network)?;
    match response.status() {
        StatusCode::ACCEPTED => Ok(Exchange::Pending),
        StatusCode::BAD_REQUEST => Err(RemoteError::Refused(
            "The connection code expired. Start again.".into(),
        )),
        status if status.is_success() => Ok(Exchange::Approved(
            response.json::<Token>().map_err(network)?.access_token,
        )),
        _ => Err(refusal(response)),
    }
}

#[derive(Clone)]
pub struct Remote {
    http: Client,
    origin: Url,
    token: String,
}

#[derive(Deserialize)]
struct Page {
    objects: Vec<Entry>,
    next_after: Option<String>,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    size_bytes: u64,
}

#[derive(Deserialize)]
struct DirectUpload {
    id: String,
    part_bytes: u64,
    parts: Vec<String>,
}

impl Remote {
    pub fn new(origin: Url, token: String) -> Self {
        Self {
            http: client(),
            origin,
            token,
        }
    }

    fn url(&self, base: &[&str], path: &str) -> Url {
        let mut url = self.origin.clone();
        url.path_segments_mut()
            .expect("an origin has a path")
            .clear()
            .extend(base)
            .extend(path.split('/').filter(|segment| !segment.is_empty()));
        url
    }

    /// Ends this computer's session on the portal.
    pub fn disconnect(&self) -> Result<()> {
        self.http
            .post(
                self.origin
                    .join("/api/device/disconnect")
                    .expect("fixed path"),
            )
            .timeout(Duration::from_secs(8))
            .bearer_auth(&self.token)
            .send()
            .map_err(network)?;
        Ok(())
    }

    /// Every file under a drive folder, by full path, with its size.
    pub fn list(&self, folder: &str) -> Result<HashMap<String, u64>> {
        let prefix = format!("{folder}/");
        let mut found = HashMap::new();
        let mut after = String::new();
        loop {
            let mut url = self.url(&["api", "files", STORE], "");
            url.query_pairs_mut()
                .append_pair("prefix", &prefix)
                .append_pair("after", &after);
            let response = self
                .http
                .get(url)
                .timeout(Duration::from_secs(60))
                .bearer_auth(&self.token)
                .send()
                .map_err(network)?;
            if !response.status().is_success() {
                return Err(refusal(response));
            }
            let page: Page = response.json().map_err(network)?;
            found.extend(
                page.objects
                    .into_iter()
                    .map(|entry| (entry.name, entry.size_bytes)),
            );
            match page.next_after {
                Some(next) => after = next,
                None => return Ok(found),
            }
        }
    }

    /// Downloads a file's bytes. Used to check what arrived.
    pub fn read(&self, path: &str) -> Result<Vec<u8>> {
        let response = self
            .http
            .get(self.url(&["api", "files", STORE], path))
            .timeout(Duration::from_secs(600))
            .bearer_auth(&self.token)
            .send()
            .map_err(network)?;
        if !response.status().is_success() {
            return Err(refusal(response));
        }
        Ok(response.bytes().map_err(network)?.to_vec())
    }

    pub fn delete(&self, path: &str) -> Result<()> {
        let response = self
            .http
            .delete(self.url(&["api", "files", STORE], path))
            .timeout(Duration::from_secs(30))
            .bearer_auth(&self.token)
            .send()
            .map_err(network)?;
        match response.status() {
            status if status.is_success() || status == StatusCode::NOT_FOUND => Ok(()),
            _ => Err(refusal(response)),
        }
    }

    /// Sends `source` to `path`, replacing any file there. Returns the bytes sent.
    pub fn upload(&self, path: &str, source: &Path, size: u64) -> Result<()> {
        if size > SINGLE_REQUEST_BYTES && self.upload_in_parts(path, source, size)? {
            return Ok(());
        }
        let file = File::open(source).map_err(|error| {
            RemoteError::Unavailable(format!("Could not read the file: {error}"))
        })?;
        let response = self
            .http
            .put(self.url(&["api", "files", STORE], path))
            .bearer_auth(&self.token)
            .header(reqwest::header::CONTENT_LENGTH, size)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::sized(file.take(size), size))
            .send()
            .map_err(network)?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(refusal(response))
        }
    }

    /// Sends a large file straight to storage in parts. Returns `false` when the
    /// portal only takes single-request uploads.
    fn upload_in_parts(&self, path: &str, source: &Path, size: u64) -> Result<bool> {
        let started = self
            .http
            .post(self.url(&["api", "uploads", STORE], ""))
            .timeout(Duration::from_secs(60))
            .bearer_auth(&self.token)
            .json(&json!({ "name": path, "size_bytes": size, "replace": true }))
            .send()
            .map_err(network)?;
        if started.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !started.status().is_success() {
            return Err(refusal(started));
        }
        let upload: DirectUpload = started.json().map_err(network)?;
        let upload_url =
            |rest: &str| self.url(&["api", "uploads", STORE], &format!("{}/{rest}", upload.id));
        let sent = (|| {
            if upload.part_bytes == 0
                || upload.parts.len() as u64 != size.div_ceil(upload.part_bytes)
            {
                return Err(RemoteError::Refused(
                    "The drive returned an unusable upload plan.".into(),
                ));
            }
            let mut renewed = Instant::now();
            for (index, part) in upload.parts.iter().enumerate() {
                let offset = index as u64 * upload.part_bytes;
                self.send_part(part, source, offset, upload.part_bytes.min(size - offset))?;
                // The drive holds the space only while the client keeps renewing it.
                if renewed.elapsed() > Duration::from_secs(300) {
                    let _ = self
                        .http
                        .post(upload_url("renew"))
                        .timeout(Duration::from_secs(8))
                        .bearer_auth(&self.token)
                        .send();
                    renewed = Instant::now();
                }
            }
            let done = self
                .http
                .post(upload_url("complete"))
                .timeout(Duration::from_secs(120))
                .bearer_auth(&self.token)
                .send()
                .map_err(network)?;
            if done.status().is_success() {
                Ok(())
            } else {
                Err(refusal(done))
            }
        })();
        if sent.is_err() {
            let mut cancel = self.origin.clone();
            cancel
                .path_segments_mut()
                .expect("origin")
                .clear()
                .extend(["api", "uploads", STORE, &upload.id]);
            let _ = self
                .http
                .delete(cancel)
                .timeout(Duration::from_secs(8))
                .bearer_auth(&self.token)
                .send();
        }
        sent.map(|()| true)
    }

    fn send_part(&self, part: &str, source: &Path, offset: u64, length: u64) -> Result<()> {
        let url = Url::parse(part).map_err(|_| {
            RemoteError::Refused("The drive returned an unusable upload link.".into())
        })?;
        if url.scheme() != "https" {
            return Err(RemoteError::Refused(
                "The drive returned an insecure upload link.".into(),
            ));
        }
        let mut attempt = 1;
        loop {
            let mut file = File::open(source).map_err(|error| {
                RemoteError::Unavailable(format!("Could not read the file: {error}"))
            })?;
            file.seek(SeekFrom::Start(offset))
                .map_err(|error| RemoteError::Unavailable(error.to_string()))?;
            // The link carries its own authorization and accepts exactly `length` bytes.
            let sent = self
                .http
                .put(url.clone())
                .header(reqwest::header::CONTENT_LENGTH, length)
                .body(Body::sized(file.take(length), length))
                .send();
            let retry = match &sent {
                Ok(response) if response.status().is_success() => return Ok(()),
                Ok(response) => {
                    response.status().is_server_error()
                        || response.status() == StatusCode::TOO_MANY_REQUESTS
                }
                Err(_) => true,
            };
            if !retry || attempt == PART_ATTEMPTS {
                return Err(match sent {
                    Ok(response) => RemoteError::Unavailable(format!(
                        "Storage refused part of the file ({}).",
                        response.status()
                    )),
                    Err(error) => network(error),
                });
            }
            std::thread::sleep(Duration::from_secs(1 << attempt));
            attempt += 1;
        }
    }
}
