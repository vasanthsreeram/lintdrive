use std::env;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{ErrorData, ServiceExt, schemars, tool, tool_router, transport::stdio};

const MAX_FILE_BYTES: u64 = 128 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 200;

#[derive(Clone)]
struct Drive {
    root: Arc<Dir>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct FilePath {
    #[schemars(description = "Path relative to the shared folder. Use '.' for its root.")]
    path: String,
}

#[tool_router(server_handler)]
impl Drive {
    #[tool(description = "List up to 200 names in a directory of the shared folder.")]
    async fn list_directory(
        &self,
        Parameters(input): Parameters<FilePath>,
    ) -> Result<String, ErrorData> {
        let path = shared_path(input.path)?;
        let root = Arc::clone(&self.root);
        storage_task(move || {
            let mut names = Vec::new();
            let mut truncated = false;
            for entry in open_directory(&root, &path)?.entries()? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if internal_name(&name) || entry.file_type()?.is_symlink() {
                    continue;
                }
                if names.len() == MAX_DIRECTORY_ENTRIES {
                    truncated = true;
                    break;
                }
                names.push(name);
            }
            names.sort();
            if truncated {
                names.push("[More entries available in this directory]".to_owned());
            }
            Ok(names.join("\n"))
        })
        .await
    }

    #[tool(description = "Read a UTF-8 text file of up to 128 KiB from the shared folder.")]
    async fn read_file(
        &self,
        Parameters(input): Parameters<FilePath>,
    ) -> Result<String, ErrorData> {
        let path = shared_path(input.path)?;
        let root = Arc::clone(&self.root);
        storage_task(move || {
            let invalid_file =
                || io::Error::new(io::ErrorKind::InvalidInput, "Choose a regular file.");
            let (parent, name) = path
                .parent()
                .zip(path.file_name())
                .ok_or_else(invalid_file)?;
            let directory = open_directory(&root, parent)?;
            let mut options = OpenOptions::new();
            options.read(true).follow(FollowSymlinks::No).nonblock(true);
            let file = directory.open_with(name, &options)?;
            if !file.metadata()?.is_file() {
                return Err(invalid_file());
            }
            let mut data = Vec::new();
            file.take(MAX_FILE_BYTES + 1).read_to_end(&mut data)?;
            if data.len() as u64 > MAX_FILE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "File exceeds 128 KiB.",
                ));
            }
            String::from_utf8(data)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "File is not UTF-8 text."))
        })
        .await
    }
}

fn shared_path(path: String) -> Result<PathBuf, ErrorData> {
    let path = PathBuf::from(path);
    let allowed = |component| match component {
        Component::CurDir => true,
        Component::Normal(name) => !internal_name(&name.to_string_lossy()),
        _ => false,
    };
    if path.as_os_str().is_empty() || !path.components().all(allowed) {
        return Err(ErrorData::invalid_params(
            "Use a path inside the shared folder.",
            None,
        ));
    }
    Ok(path)
}

fn open_directory(root: &Dir, path: &Path) -> io::Result<Dir> {
    let mut directory = root.try_clone()?;
    for component in path.components() {
        if let Component::Normal(name) = component {
            directory = directory.open_dir_nofollow(name)?;
        }
    }
    Ok(directory)
}

fn internal_name(name: &str) -> bool {
    let name = name.trim_end_matches([' ', '.']).to_ascii_lowercase();
    matches!(
        name.as_str(),
        ".accesslog" | ".config" | ".control" | ".stats" | ".trash"
    ) || name.starts_with(".jfs.")
}

async fn storage_task(
    read: impl FnOnce() -> io::Result<String> + Send + 'static,
) -> Result<String, ErrorData> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|_| ErrorData::internal_error("Filesystem task failed.", None))?
        .map_err(|error| ErrorData::invalid_params(error.to_string(), None))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = env::var_os("LINTDRIVE_SHARED_FOLDER")
        .ok_or("Set LINTDRIVE_SHARED_FOLDER to the folder this MCP process may read.")?;
    if !Path::new(&path).is_absolute() {
        return Err("LINTDRIVE_SHARED_FOLDER must be an absolute path.".into());
    }
    let root = Dir::open_ambient_dir(path, ambient_authority())?;
    let server = Drive {
        root: Arc::new(root),
    }
    .serve(stdio())
    .await?;
    server.waiting().await?;
    Ok(())
}
