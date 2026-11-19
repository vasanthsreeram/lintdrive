use std::{
    env,
    error::Error,
    ffi::OsString,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use reqwest::{Client, StatusCode, header};
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;
use url::Url;

const ORIGIN: &str = "LINTDRIVE_PORTAL_URL";
const TOKEN: &str = "LINTDRIVE_SESSION_TOKEN";
const DEFAULT_PORTAL: &str = "https://drive.lintlabs.org";

#[derive(Deserialize)]
struct DeviceChallenge {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
struct Session {
    access_token: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let http = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(600))
        .build()?;
    match args.first().and_then(|value| value.to_str()) {
        Some("connect") => {
            let mut parts = args[1..].splitn(2, |arg| arg == "--");
            let connection = parts.next().unwrap_or_default();
            let (portal, label) = match connection {
                [] => (DEFAULT_PORTAL, "My device"),
                [first] => {
                    let first = text(first)?;
                    if first.contains("://") {
                        (first, "My device")
                    } else {
                        (DEFAULT_PORTAL, first)
                    }
                }
                [portal, label] => (text(portal)?, text(label)?),
                _ => return Err("Use connect [PORTAL_URL] [DEVICE_NAME] [-- COMMAND].".into()),
            };
            let origin = portal_url(portal)?;
            let mut command = match parts.next() {
                None => Command::new(shell()?),
                Some([program, rest @ ..]) => {
                    let mut child = Command::new(program);
                    child.args(rest);
                    child
                }
                Some([]) => return Err("Pass a command after --.".into()),
            };
            let token = connect(&http, &origin, label).await?;
            println!("Connected. The command can use this session for up to 24 hours.");
            let status = command
                .env(ORIGIN, origin.as_str())
                .env(TOKEN, &token)
                .status();
            let disconnected = http
                .post(origin.join("/api/device/disconnect")?)
                .timeout(Duration::from_secs(8))
                .bearer_auth(token)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status);
            if disconnected.is_err() {
                eprintln!(
                    "Could not end the session. Disconnect it in the portal to end access immediately."
                );
            }
            let status = status?;
            if !status.success() {
                std::process::exit(status.code().unwrap_or(1));
            }
        }
        Some("stores") if args.len() == 1 => {
            let (origin, token) = session()?;
            let result = http
                .get(origin.join("/api/storage")?)
                .bearer_auth(token)
                .send()
                .await?
                .error_for_status()?
                .json::<serde_json::Value>()
                .await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Some("put") if args.len() == 4 => {
            let (origin, token) = session()?;
            let url = object_url(origin, text(&args[1])?, text(&args[2])?)?;
            let file = tokio::fs::File::open(Path::new(&args[3])).await?;
            let size = file.metadata().await?.len();
            http.put(url)
                .bearer_auth(token)
                .header(header::CONTENT_LENGTH, size)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(reqwest::Body::wrap_stream(ReaderStream::new(file)))
                .send()
                .await?
                .error_for_status()?;
            println!("Stored {size} bytes.");
        }
        Some("get") if args.len() == 4 => {
            let (origin, token) = session()?;
            let url = object_url(origin, text(&args[1])?, text(&args[2])?)?;
            let target = Path::new(&args[3]);
            let parent = target
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let mut bytes = http
                .get(url)
                .bearer_auth(token)
                .send()
                .await?
                .error_for_status()?
                .bytes_stream();
            let (file, temporary) = tempfile::NamedTempFile::new_in(parent)?.into_parts();
            let mut file = tokio::fs::File::from_std(file);
            let mut size = 0;
            while let Some(chunk) = bytes.next().await {
                let chunk = chunk?;
                file.write_all(&chunk).await?;
                size += chunk.len();
            }
            file.sync_all().await?;
            drop(file);
            temporary.persist_noclobber(target)?;
            println!("Downloaded {size} bytes.");
        }
        _ => {
            println!(
                "lintdrive-connect connect [PORTAL_URL] [DEVICE_NAME] [-- COMMAND]\n\
                 lintdrive-connect stores\n\
                 lintdrive-connect put STORE OBJECT SOURCE_FILE\n\
                 lintdrive-connect get STORE OBJECT DESTINATION_FILE"
            );
        }
    }
    Ok(())
}

fn portal_url(value: &str) -> Result<Url, Box<dyn Error>> {
    let url = Url::parse(value)?;
    let loopback = url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    if (!loopback && url.scheme() != "https")
        || url.as_str().trim_end_matches('/') != url.origin().ascii_serialization()
    {
        return Err("Provide a bare HTTPS portal origin, or a loopback preview URL.".into());
    }
    Ok(url)
}

async fn connect(http: &Client, origin: &Url, label: &str) -> Result<String, Box<dyn Error>> {
    let challenge: DeviceChallenge = http
        .post(origin.join("/api/device/start")?)
        .json(&json!({ "label": label }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mut verification_url = origin.join("/manage")?;
    if Url::parse(&challenge.verification_uri)? != verification_url {
        return Err("The verification page did not match the portal origin.".into());
    }
    verification_url.set_fragment(Some(&format!("pair={}", challenge.user_code)));
    println!("Approve this device at {verification_url}");
    println!(
        "If asked for a connection code, enter {}.",
        challenge.user_code
    );
    if env::var_os("SSH_CONNECTION").is_none() {
        std::thread::spawn(move || {
            let _ = webbrowser::open(verification_url.as_str());
        });
    }
    let deadline = Instant::now() + Duration::from_secs(challenge.expires_in.min(300));
    let interval = Duration::from_secs(challenge.interval.clamp(1, 15));
    while Instant::now() < deadline {
        tokio::time::sleep(interval).await;
        let response = http
            .post(origin.join("/api/device/token")?)
            .json(&json!({ "device_code": challenge.device_code }))
            .send()
            .await?;
        if response.status() == StatusCode::ACCEPTED {
            continue;
        }
        return Ok(response
            .error_for_status()?
            .json::<Session>()
            .await?
            .access_token);
    }
    Err("Connection code expired. Start a new connection.".into())
}

fn session() -> Result<(Url, String), Box<dyn Error>> {
    let origin = portal_url(&env::var(ORIGIN)?)?;
    let token = env::var(TOKEN).map_err(|_| "Connect to a portal before using storage.")?;
    Ok((origin, token))
}

fn object_url(mut origin: Url, store: &str, name: &str) -> Result<Url, Box<dyn Error>> {
    origin
        .path_segments_mut()
        .map_err(|_| "Invalid portal origin.")?
        .clear()
        .extend(["api", "storage", store, name]);
    Ok(origin)
}

fn text(value: &OsString) -> Result<&str, Box<dyn Error>> {
    value
        .to_str()
        .ok_or_else(|| "Expected a UTF-8 argument.".into())
}

fn shell() -> Result<OsString, Box<dyn Error>> {
    let name = if cfg!(windows) { "COMSPEC" } else { "SHELL" };
    env::var_os(name).ok_or_else(|| "Pass the command to run after --.".into())
}
