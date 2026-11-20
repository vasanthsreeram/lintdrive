use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use eframe::egui;
use lintdrive_core::{JuiceFs, MountCache};

const POLL_INTERVAL: Duration = Duration::from_millis(350);

pub enum Action {
    Check,
    Mount { path: PathBuf, cache: MountCache },
    Unmount,
    Open,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Busy,
    Starting,
    Mounted,
    Stopping,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Disconnected",
            Self::Busy => "Working",
            Self::Starting => "Connecting",
            Self::Mounted => "Mounted",
            Self::Stopping => "Disconnecting",
        }
    }
}

pub struct Update {
    pub phase: Phase,
    pub notice: String,
    pub command_finished: bool,
}

pub fn start(
    context: egui::Context,
    binary: PathBuf,
    metadata_endpoint: Option<String>,
) -> (Sender<Action>, Receiver<Update>) {
    let (send_action, actions) = mpsc::channel();
    let (updates, receive_update) = mpsc::channel();
    thread::spawn(move || {
        DriveService {
            juicefs: JuiceFs::new(binary),
            metadata_endpoint,
            drive: None,
            updates,
            context,
        }
        .run(actions);
    });
    (send_action, receive_update)
}

struct ActiveDrive {
    mount_point: PathBuf,
    child: Child,
    state: DriveState,
}

#[derive(PartialEq, Eq)]
enum DriveState {
    Starting,
    Ready,
    Stopping,
}

struct DriveService {
    juicefs: JuiceFs,
    metadata_endpoint: Option<String>,
    drive: Option<ActiveDrive>,
    updates: Sender<Update>,
    context: egui::Context,
}

impl DriveService {
    fn run(mut self, actions: Receiver<Action>) {
        loop {
            match actions.recv_timeout(POLL_INTERVAL) {
                Ok(action) => {
                    let notice = match action {
                        Action::Check => self.check(),
                        Action::Mount { path, cache } => self.mount(path, cache),
                        Action::Unmount => self.unmount(),
                        Action::Open => self.open(),
                    };
                    self.report(notice, true);
                }
                Err(RecvTimeoutError::Timeout) => self.poll_drive(),
                Err(RecvTimeoutError::Disconnected) => {
                    self.unmount();
                    return;
                }
            }
        }
    }

    fn check(&self) -> String {
        match self.juicefs.probe() {
            Ok(version) => format!("Found {version}."),
            Err(error) => error.to_string(),
        }
    }

    fn mount(&mut self, mount_point: PathBuf, cache: MountCache) -> String {
        let Some(endpoint) = &self.metadata_endpoint else {
            return "Set LINTDRIVE_METADATA_ENDPOINT before launching.".to_owned();
        };
        match self.juicefs.mount_with_cache(endpoint, &mount_point, cache) {
            Ok(child) => {
                self.drive = Some(ActiveDrive {
                    mount_point,
                    child,
                    state: DriveState::Starting,
                });
                "Waiting for the shared folder to become available…".to_owned()
            }
            Err(error) => error.to_string(),
        }
    }

    fn unmount(&mut self) -> String {
        let Some(drive) = &mut self.drive else {
            return "The drive is disconnected.".to_owned();
        };

        match drive.child.try_wait() {
            Ok(Some(_)) => {
                self.drive = None;
                return "The drive is disconnected.".to_owned();
            }
            Ok(None) => {}
            Err(error) => return format!("Could not check JuiceFS status. {error}"),
        }

        if drive.state == DriveState::Stopping {
            return "Waiting for JuiceFS to exit…".to_owned();
        }
        if drive.state == DriveState::Ready || self.juicefs.is_mounted(&drive.mount_point) {
            if let Err(error) = self.juicefs.unmount(&drive.mount_point) {
                return error.to_string();
            }
            // On macOS the child is the NFS server; stopping it flushes writes.
            if cfg!(target_os = "macos") {
                if let Err(error) = cancel_start(&mut drive.child) {
                    return format!("Could not stop the drive server. {error}");
                }
            }
        } else if let Err(error) = cancel_start(&mut drive.child) {
            return format!("Could not stop JuiceFS. {error}");
        }
        drive.state = DriveState::Stopping;
        "Waiting for JuiceFS to exit…".to_owned()
    }

    fn open(&self) -> String {
        let Some(drive) = self
            .drive
            .as_ref()
            .filter(|drive| drive.state == DriveState::Ready)
        else {
            return "Connect the drive before opening its folder.".to_owned();
        };
        match open_folder(&drive.mount_point) {
            Ok(()) => "Opening the mounted folder in the file manager.".to_owned(),
            Err(error) => format!("Could not open the file manager. {error}"),
        }
    }

    fn poll_drive(&mut self) {
        let Some(drive) = &mut self.drive else {
            return;
        };
        match drive.child.try_wait() {
            Ok(Some(exit)) => {
                let notice = if drive.state == DriveState::Stopping {
                    "The drive is disconnected.".to_owned()
                } else {
                    format!("JuiceFS exited ({exit}). {}", platform_mount_help())
                };
                self.drive = None;
                self.report(notice, false);
            }
            Ok(None)
                if drive.state == DriveState::Starting
                    && self.juicefs.is_mounted(&drive.mount_point) =>
            {
                drive.state = DriveState::Ready;
                self.report("The drive is mounted and ready to open.".to_owned(), false);
            }
            Ok(None) => {}
            Err(error) => {
                self.report(format!("Could not check JuiceFS status. {error}"), false);
            }
        }
    }

    fn report(&self, notice: String, command_finished: bool) {
        let phase = match &self.drive {
            None => Phase::Idle,
            Some(drive) => match drive.state {
                DriveState::Starting => Phase::Starting,
                DriveState::Ready => Phase::Mounted,
                DriveState::Stopping => Phase::Stopping,
            },
        };
        self.updates
            .send(Update {
                phase,
                notice,
                command_finished,
            })
            .ok();
        self.context.request_repaint();
    }
}

#[cfg(unix)]
fn cancel_start(child: &mut Child) -> io::Result<()> {
    let pid = libc::pid_t::try_from(child.id()).map_err(io::Error::other)?;
    // The JuiceFS supervisor forwards SIGTERM to the actual mount process.
    // The process ID comes from the child handle we still own.
    if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
        Ok(())
    } else {
        let error = io::Error::last_os_error();
        if child.try_wait()?.is_some() {
            Ok(())
        } else {
            Err(error)
        }
    }
}

#[cfg(windows)]
fn cancel_start(child: &mut Child) -> io::Result<()> {
    match child.kill() {
        Err(error) if child.try_wait()?.is_none() => Err(error),
        _ => Ok(()),
    }
}

fn platform_mount_help() -> &'static str {
    if cfg!(target_os = "macos") {
        "Check that the volume is reachable."
    } else if cfg!(windows) {
        "Check that WinFsp is installed and that the volume is reachable."
    } else {
        "Check that FUSE is available and that the volume is reachable."
    }
}

fn open_folder(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut command = Command::new("/usr/bin/open");
    #[cfg(target_os = "linux")]
    let mut command = Command::new("xdg-open");
    #[cfg(windows)]
    let mut command = Command::new("explorer.exe");
    #[cfg(windows)]
    let absolute_drive = if path.is_absolute() {
        path.to_owned()
    } else {
        path.join(r"\")
    };

    #[cfg(windows)]
    let path = absolute_drive.as_path();
    // The file manager only needs its desktop session, not the mount credentials.
    const DESKTOP_ENVIRONMENT: &[&str] = &[
        "PATH",
        "HOME",
        "LANG",
        "LC_ALL",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "XDG_CURRENT_DESKTOP",
        "DESKTOP_SESSION",
        "SystemRoot",
        "WINDIR",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
    ];
    let desktop_environment = DESKTOP_ENVIRONMENT
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name, value)));
    let mut process = command
        .arg(path)
        .env_clear()
        .envs(desktop_environment)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    thread::spawn(move || {
        let _ = process.wait();
    });
    Ok(())
}
