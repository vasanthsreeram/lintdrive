//! Keeps folders on this computer saved to a LintDrive account.
//!
//! Pick folders; every new or changed file in them is sent to the drive under
//! a top-level folder named after the local one, keeping relative paths. See
//! [`plan`] for how edits made elsewhere and deletions are handled.

pub mod engine;
pub mod exclude;
pub mod plan;
pub mod remote;
pub mod state;

pub use engine::{Engine, FolderStatus, Health};

/// One name the drive accepts in a path. Matches the portal's `valid_path`.
pub fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 255
        && segment != "."
        && segment != ".."
        && !segment
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\')
}

/// A `/`-separated path the drive accepts.
pub fn valid_path(path: &str) -> bool {
    path.len() <= 1024 - 256 && path.split('/').count() < 32 && path.split('/').all(valid_segment)
}

/// The name this computer goes by, for pairing and conflict copies.
pub fn device_name() -> String {
    std::process::Command::new("hostname")
        .arg("-s")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "This computer".into())
}
