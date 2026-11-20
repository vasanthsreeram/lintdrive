//! The desktop app's folder sync without a window, for servers and tests.
//! It shares its settings with the app, so a folder added here shows there.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use lintdrive_sync::remote::{self, Exchange, Remote};
use lintdrive_sync::state::{Saved, Session, config_dir};
use lintdrive_sync::{Engine, Health, device_name};

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = config_dir().ok_or("Cannot find a settings folder. Set LINTDRIVE_CONFIG_DIR.")?;
    let session = Session::load(&config);
    let remote = session
        .as_ref()
        .map(|s| -> Result<Remote, Box<dyn std::error::Error>> {
            Ok(Remote::new(
                remote::portal_origin(&s.origin)?,
                s.token.clone(),
            ))
        });
    let remote = remote.transpose()?;
    let device = session
        .as_ref()
        .map_or_else(device_name, |s| s.device.clone());
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["connect", rest @ ..] => {
            let origin =
                remote::portal_origin(rest.first().copied().unwrap_or(remote::DEFAULT_PORTAL))?;
            let label = rest
                .get(1)
                .map_or_else(device_name, |label| (*label).to_owned());
            let challenge = remote::start_pairing(&origin, &label)?;
            println!("Approve this computer at {}", challenge.approval_url());
            println!("Connection code: {}", challenge.user_code);
            let deadline = Instant::now() + Duration::from_secs(challenge.expires_in.min(600));
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_secs(challenge.interval.clamp(1, 15)));
                if let Exchange::Approved(token) =
                    remote::exchange(&origin, &challenge.device_code)?
                {
                    Session {
                        origin: origin.as_str().trim_end_matches('/').to_owned(),
                        token,
                        device: label,
                    }
                    .save(&config)?;
                    println!("Connected.");
                    return Ok(());
                }
            }
            Err("The connection code expired.".into())
        }
        ["disconnect"] => {
            Session::forget(&config);
            println!("Signed out on this computer.");
            Ok(())
        }
        ["add", path] => with_engine(&config, device, remote, |engine| {
            Ok(engine.add(PathBuf::from(path))?)
        }),
        ["remove", path] => {
            let path = PathBuf::from(path).canonicalize()?;
            with_engine(&config, device, remote, |engine| {
                engine.remove(path);
                Ok(())
            })
        }
        ["deletes", path, setting @ ("on" | "off")] => {
            let path = PathBuf::from(path).canonicalize()?;
            with_engine(&config, device, remote, |engine| {
                engine.set_mirror_deletes(path, *setting == "on");
                Ok(())
            })
        }
        ["folders"] => {
            for folder in Saved::load(&config).folders {
                let files = folder.files.values().filter(|r| !r.local_gone).count();
                println!(
                    "{} -> {} ({files} files, deletes {})",
                    folder.local.display(),
                    folder.remote,
                    if folder.mirror_deletes { "on" } else { "off" }
                );
            }
            Ok(())
        }
        ["ls", folder] => {
            let remote = remote.ok_or("Connect first.")?;
            let mut files: Vec<_> = remote
                .list(folder.trim_end_matches('/'))?
                .into_iter()
                .collect();
            files.sort();
            for (name, size) in files {
                println!("{size:>12}  {name}");
            }
            Ok(())
        }
        ["cat", path] => {
            let remote = remote.ok_or("Connect first.")?;
            use std::io::Write;
            std::io::stdout().write_all(&remote.read(path)?)?;
            Ok(())
        }
        ["run"] => {
            let (tick, ticks) = mpsc::channel();
            let engine = Engine::start(config, device, remote, move || {
                let _ = tick.send(());
            });
            let started = Instant::now();
            let mut last = String::new();
            while ticks.recv().is_ok() {
                let line = engine
                    .status()
                    .iter()
                    .map(|f| {
                        let health = match &f.health {
                            Health::UpToDate => "up to date".to_owned(),
                            Health::Syncing { remaining: 0 } => "checking".to_owned(),
                            Health::Syncing { remaining } => format!("uploading {remaining}"),
                            Health::Retrying(reason) => format!("retrying: {reason}"),
                            Health::SignedOut => "signed out".to_owned(),
                        };
                        let refused = if f.refused.is_empty() {
                            String::new()
                        } else {
                            format!(", {} refused", f.refused.len())
                        };
                        format!("{}: {health} ({} files{refused})", f.remote, f.files)
                    })
                    .collect::<Vec<_>>()
                    .join(" | ");
                if line != last {
                    println!("{:>9.3}s  {line}", started.elapsed().as_secs_f64());
                    last = line;
                }
            }
            Ok(())
        }
        _ => {
            println!(
                "lintdrive-sync connect [PORTAL_URL] [DEVICE_NAME]\n\
                 lintdrive-sync disconnect\n\
                 lintdrive-sync add FOLDER | remove FOLDER | deletes FOLDER on|off\n\
                 lintdrive-sync folders\n\
                 lintdrive-sync run\n\
                 lintdrive-sync ls DRIVE_FOLDER | cat DRIVE_PATH"
            );
            Ok(())
        }
    }
}

/// Changes a setting through the engine, so the same checks apply as in the app.
fn with_engine(
    config: &std::path::Path,
    device: String,
    _remote: Option<Remote>,
    change: impl FnOnce(&Engine) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    // No session: the engine only edits settings and never contacts the drive.
    let engine = Engine::start(config.to_owned(), device, None, || {});
    change(&engine)?;
    drop(engine);
    println!("Saved.");
    Ok(())
}
