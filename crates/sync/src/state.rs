//! What the app remembers between launches: the session, the chosen folders
//! and what each file looked like when it was last saved to the drive.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The folder that holds the app's own files.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("LINTDRIVE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        home.map(|home| home.join("Library/Application Support/LintDrive"))
    } else if cfg!(windows) {
        std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("LintDrive"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.map(|home| home.join(".config")))
            .map(|dir| dir.join("lintdrive"))
    }
}

/// A paired session with one portal.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Session {
    pub origin: String,
    pub token: String,
    pub device: String,
}

impl Session {
    pub fn load(dir: &Path) -> Option<Self> {
        let text = fs::read_to_string(dir.join("session.json")).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        write_private(&dir.join("session.json"), &serde_json::to_vec(self)?)
    }

    pub fn forget(dir: &Path) {
        let _ = fs::remove_file(dir.join("session.json"));
    }
}

/// One local file as it was when it was last saved to the drive.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Record {
    pub size: u64,
    pub modified_ns: i128,
    /// The size the drive reported for our copy, to notice edits made elsewhere.
    pub remote_size: u64,
    /// The local file is gone but its drive copy was kept.
    #[serde(default)]
    pub local_gone: bool,
    /// The drive copy was changed elsewhere, so this computer's version is
    /// saved beside it under the conflict name instead.
    #[serde(default)]
    pub conflict: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Folder {
    pub local: PathBuf,
    /// Top-level folder on the drive, named after the local folder.
    pub remote: String,
    /// Delete a drive copy when its local file is deleted. Off unless the
    /// person turns it on for this folder.
    #[serde(default)]
    pub mirror_deletes: bool,
    #[serde(default)]
    pub files: BTreeMap<String, Record>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Saved {
    pub folders: Vec<Folder>,
}

impl Saved {
    pub fn load(dir: &Path) -> Self {
        fs::read_to_string(dir.join("folders.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        write_private(&dir.join("folders.json"), &serde_json::to_vec(self)?)
    }
}

/// Writes a file only its owner can read, replacing the old one in one step.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().expect("config files live in a folder");
    fs::create_dir_all(dir)?;
    let temporary = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_and_folders_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Session::load(dir.path()).is_none());
        let session = Session {
            origin: "http://127.0.0.1:8787".into(),
            token: "a".repeat(64),
            device: "Mac mini".into(),
        };
        session.save(dir.path()).unwrap();
        assert_eq!(Session::load(dir.path()), Some(session));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join("session.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let mut saved = Saved::default();
        saved.folders.push(Folder {
            local: "/tmp/Notes".into(),
            remote: "Notes".into(),
            mirror_deletes: false,
            files: BTreeMap::from([(
                "a.md".into(),
                Record {
                    size: 3,
                    modified_ns: 9,
                    remote_size: 3,
                    local_gone: false,
                    conflict: false,
                },
            )]),
        });
        saved.save(dir.path()).unwrap();
        let loaded = Saved::load(dir.path());
        assert_eq!(loaded.folders[0].files["a.md"].size, 3);
        Session::forget(dir.path());
        assert!(Session::load(dir.path()).is_none());
    }
}
