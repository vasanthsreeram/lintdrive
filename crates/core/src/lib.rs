use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use url::Url;

#[derive(Clone)]
pub struct JuiceFs {
    binary: PathBuf,
}

/// Caches a mount uses. Both read caches are on by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MountCache {
    pub file_opens: bool,
    pub directory_listings: bool,
    /// Acknowledge writes from local disk and upload them in the background.
    /// A file that has not finished uploading is lost if this machine fails.
    pub background_uploads: bool,
}

impl Default for MountCache {
    fn default() -> Self {
        Self {
            file_opens: true,
            directory_listings: true,
            background_uploads: false,
        }
    }
}

impl MountCache {
    /// Every read checks the metadata server, so other devices' changes appear at once.
    pub const OFF: Self = Self {
        file_opens: false,
        directory_listings: false,
        background_uploads: false,
    };

    fn flags(self) -> Vec<&'static str> {
        let mut flags = Vec::new();
        if self.file_opens {
            flags.push("--open-cache=1s");
        }
        if cfg!(target_os = "linux") && self.directory_listings {
            flags.extend(["--readdir-cache", "--skip-dir-mtime=0s"]);
        }
        if self.background_uploads {
            flags.push("--writeback");
        }
        flags
    }
}

#[derive(Debug)]
pub enum JuiceFsError {
    InvalidMetadataEndpoint,
    InvalidMountPoint,
    OccupiedMountPoint,
    PrepareMountPoint(io::Error),
    Launch(io::Error),
    CommandFailed(&'static str, ExitStatus),
    UnexpectedVersion,
    NfsMount,
}

impl fmt::Display for JuiceFsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMetadataEndpoint => formatter.write_str(
                "Use a Postgres endpoint with no password and an encrypted connection, or an absolute SQLite endpoint.",
            ),
            Self::InvalidMountPoint => {
                formatter.write_str("Use an absolute folder path or an unused Windows drive letter.")
            }
            Self::OccupiedMountPoint => formatter.write_str("Choose an empty folder or an unused drive letter."),
            Self::PrepareMountPoint(error) => write!(formatter, "Could not prepare the mount point: {error}"),
            Self::Launch(error) => write!(formatter, "Could not start JuiceFS: {error}"),
            Self::CommandFailed(action, status) => write!(formatter, "JuiceFS {action} failed ({status})."),
            Self::UnexpectedVersion => formatter.write_str("JuiceFS returned an unexpected version response."),
            Self::NfsMount => formatter.write_str("The drive server did not start or macOS refused the NFS mount."),
        }
    }
}

impl std::error::Error for JuiceFsError {}

impl JuiceFs {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
        }
    }

    pub fn probe(&self) -> Result<String, JuiceFsError> {
        let output = self
            .command()
            .arg("--version")
            .stdout(Stdio::piped())
            .output()
            .map_err(JuiceFsError::Launch)?;
        if !output.status.success() {
            return Err(JuiceFsError::CommandFailed("version check", output.status));
        }
        let version = String::from_utf8_lossy(&output.stdout);
        let version = version.trim();
        if !version.starts_with("juicefs version ") || version.len() > 120 || version.contains('\n')
        {
            return Err(JuiceFsError::UnexpectedVersion);
        }
        Ok(version.to_owned())
    }

    pub fn mount(
        &self,
        metadata_endpoint: &str,
        mount_point: &Path,
    ) -> Result<Child, JuiceFsError> {
        self.mount_with_cache(metadata_endpoint, mount_point, MountCache::default())
    }

    pub fn mount_with_cache(
        &self,
        metadata_endpoint: &str,
        mount_point: &Path,
        cache: MountCache,
    ) -> Result<Child, JuiceFsError> {
        validate_metadata_endpoint(metadata_endpoint)?;
        prepare_mount_point(mount_point)?;
        if cfg!(target_os = "macos") {
            return self.mount_over_nfs(metadata_endpoint, mount_point, cache);
        }
        let mut command = self.command();
        command.arg("mount").args([
            "--backup-meta",
            "0",
            "--no-usage-report",
            "--no-syslog",
            "--hide-internal",
        ]);
        command
            .args(cache.flags())
            .arg(metadata_endpoint)
            .arg(mount_point)
            .spawn()
            .map_err(JuiceFsError::Launch)
    }

    /// macOS has no FUSE without a kernel extension, so the volume is served
    /// over NFSv3 on loopback by the bundled `lintdrive-juicefs nfs` and
    /// mounted with the system's own NFS client. The returned child is the
    /// server; it flushes pending writes when it gets SIGTERM.
    fn mount_over_nfs(
        &self,
        metadata_endpoint: &str,
        mount_point: &Path,
        cache: MountCache,
    ) -> Result<Child, JuiceFsError> {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .map_err(JuiceFsError::Launch)?
            .port();
        let address = format!("127.0.0.1:{port}");
        let mut server = self
            .command()
            .arg("nfs")
            .args([
                "--backup-meta",
                "0",
                "--no-usage-report",
                "--no-syslog",
                "--hide-internal",
            ])
            .args(cache.flags())
            .arg(metadata_endpoint)
            .arg(&address)
            .spawn()
            .map_err(JuiceFsError::Launch)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let ready = loop {
            if std::net::TcpStream::connect(&address).is_ok() {
                break true;
            }
            if std::time::Instant::now() > deadline || server.try_wait().ok().flatten().is_some() {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        let mounted = ready
            && Command::new("/sbin/mount_nfs")
                .arg("-o")
                .arg(format!(
                    "port={port},mountport={port},tcp,vers=3,nolocks,locallocks,actimeo=1"
                ))
                .arg("127.0.0.1:/")
                .arg(mount_point)
                .stdin(Stdio::null())
                .status()
                .map_err(JuiceFsError::Launch)?
                .success();
        if !mounted {
            let _ = server.kill();
            let _ = server.wait();
            return Err(JuiceFsError::NfsMount);
        }
        Ok(server)
    }

    pub fn unmount(&self, mount_point: &Path) -> Result<(), JuiceFsError> {
        if cfg!(target_os = "macos") {
            let status = Command::new("/sbin/umount")
                .arg(mount_point)
                .stdin(Stdio::null())
                .status()
                .map_err(JuiceFsError::Launch)?;
            return if status.success() {
                Ok(())
            } else {
                Err(JuiceFsError::CommandFailed("unmount", status))
            };
        }
        let status = self
            .command()
            .arg("umount")
            .arg(mount_point)
            .status()
            .map_err(JuiceFsError::Launch)?;
        if !status.success() {
            return Err(JuiceFsError::CommandFailed("unmount", status));
        }
        Ok(())
    }

    pub fn is_mounted(&self, mount_point: &Path) -> bool {
        if cfg!(target_os = "macos") {
            // NFS mounts have no `.stats`; ask the system's mount table.
            let Ok(output) = Command::new("/sbin/mount").stdin(Stdio::null()).output() else {
                return false;
            };
            let needle = format!(" on {} (nfs", mount_point.display());
            return String::from_utf8_lossy(&output.stdout).contains(&needle);
        }
        let root = if windows_drive_letter(mount_point) {
            PathBuf::from(format!("{}\\", mount_point.display()))
        } else {
            mount_point.to_path_buf()
        };
        root.join(".stats").is_file()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }
}

fn validate_metadata_endpoint(endpoint: &str) -> Result<(), JuiceFsError> {
    let invalid = JuiceFsError::InvalidMetadataEndpoint;
    if let Some(path) = endpoint.strip_prefix("sqlite3://") {
        return if Path::new(path).is_absolute() && !path.contains(['?', '#', '\n', '\r']) {
            Ok(())
        } else {
            Err(invalid)
        };
    }

    let url = Url::parse(endpoint).map_err(|_| JuiceFsError::InvalidMetadataEndpoint)?;
    let params: Vec<_> = url.query_pairs().collect();
    let valid_tls = match params.as_slice() {
        [] => true,
        [(key, value)] => {
            key == "sslmode" && matches!(value.as_ref(), "require" | "verify-ca" | "verify-full")
        }
        _ => false,
    };
    if !matches!(url.scheme(), "postgres" | "postgresql")
        || !url.has_host()
        || url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.path().len() < 2
        || !valid_tls
    {
        return Err(invalid);
    }
    Ok(())
}

fn prepare_mount_point(path: &Path) -> Result<(), JuiceFsError> {
    if windows_drive_letter(path) {
        let root = PathBuf::from(format!("{}\\", path.display()));
        return if root.try_exists().map_err(JuiceFsError::PrepareMountPoint)? {
            Err(JuiceFsError::OccupiedMountPoint)
        } else {
            Ok(())
        };
    }
    if !path.is_absolute() {
        return Err(JuiceFsError::InvalidMountPoint);
    }
    fs::create_dir_all(path).map_err(JuiceFsError::PrepareMountPoint)?;
    if let Some(entry) = fs::read_dir(path)
        .map_err(JuiceFsError::PrepareMountPoint)?
        .next()
    {
        entry.map_err(JuiceFsError::PrepareMountPoint)?;
        return Err(JuiceFsError::OccupiedMountPoint);
    }
    Ok(())
}

fn windows_drive_letter(path: &Path) -> bool {
    cfg!(windows)
        && matches!(path.to_str().map(str::as_bytes), Some([letter, b':']) if letter.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::{MountCache, validate_metadata_endpoint};

    #[test]
    fn mounts_cache_reads_unless_turned_off() {
        let flags = MountCache::default().flags();
        assert!(flags.contains(&"--open-cache=1s"));
        assert_eq!(
            flags.contains(&"--readdir-cache"),
            cfg!(target_os = "linux")
        );
        assert!(!flags.contains(&"--writeback"));
        assert!(MountCache::OFF.flags().is_empty());
        let background = MountCache {
            background_uploads: true,
            ..MountCache::OFF
        };
        assert_eq!(background.flags(), ["--writeback"]);
    }

    #[test]
    fn accepts_encrypted_postgres_endpoints() {
        assert!(validate_metadata_endpoint("postgres://lintdrive@db.example/lintdrive").is_ok());
        assert!(
            validate_metadata_endpoint(
                "postgres://lintdrive@db.example/lintdrive?sslmode=verify-full"
            )
            .is_ok()
        );
    }

    #[test]
    fn refuses_to_pass_credentials_or_insecure_options_to_the_client() {
        for endpoint in [
            "postgres://user:example@db.example/lintdrive",
            "postgres://user@db.example/lintdrive?password=example",
            "postgres://user@db.example/lintdrive?sslmode=disable",
            "postgres://user@db.example/lintdrive?sslmode=require&sslmode=disable",
            "sqlite3://relative.db",
        ] {
            assert!(validate_metadata_endpoint(endpoint).is_err());
        }
    }
}
