# LintDrive

Storage for humans and AI agents. Pair a device with your private workspace, mount a shared volume on your desktop, or give an agent read access to one folder.

![LintDrive. A sculpted stack of storage layers opens and closes.](docs/assets/lintdrive.gif)

## Choose how to connect

| Interface | What you can do | Where your files live |
| --- | --- | --- |
| Web + CLI | Manage your account, approve devices in the browser and transfer files from a terminal. | A private 20 GB hosted workspace backed by Cloudflare R2. |
| Desktop | Mount a shared volume on macOS, Windows or Linux and open files in your usual tools. | An operator-managed JuiceFS volume, or a local development volume. |
| MCP | Let an agent list a directory and read UTF-8 files through a local stdio process. | A folder you select, including a mounted volume or one of its subdirectories. |

## Pair your first device

Create or sign in to your [LintDrive account](https://drive.lintlabs.org). With stable Rust installed, run these commands from a checkout of this repository.

```sh
cargo install --locked --path crates/portal --bin lintdrive-connect
lintdrive-connect connect "My laptop"
```

Review the device name in the browser and approve the connection. In the connected shell, try a round trip with a small file named `notes.txt` in your current directory.

```sh
lintdrive-connect stores
lintdrive-connect put personal notes.txt ./notes.txt
lintdrive-connect get personal notes.txt ./downloaded-notes.txt
```

## Give an agent a folder

Build the server with `cargo build --locked -p lintdrive-mcp`. In your MCP client's stdio configuration, point the command at the binary and choose the directory it can read.

```json
{
  "mcpServers": {
    "lintdrive": {
      "command": "/absolute/path/to/lintdrive/target/debug/lintdrive-mcp",
      "env": { "LINTDRIVE_SHARED_FOLDER": "/absolute/path/to/shared-folder" }
    }
  }
}
```

The server exposes two tools. `list_directory` returns up to 200 entries and `read_file` reads up to 128 KiB of UTF-8 text. Browsable file version history is planned.

## Project guide

- [Try a local desktop volume](docs/setup.md#local-development-volume) with SQLite and a local object store.
- [Configure a shared mount](docs/setup.md#shared-postgres-and-r2-volume) with PostgreSQL metadata and R2 file storage.
- [Run the portal](docs/setup.md#portal-preview-and-deployment) or [configure personal storage](docs/setup.md#personal-storage-rollout).
- [Contribute](CONTRIBUTING.md) to the Rust workspace.

LintDrive-authored code is available under the [MIT License](LICENSE). JuiceFS Community Edition is separately licensed under [Apache 2.0](https://github.com/juicedata/juicefs/blob/main/LICENSE). Other dependencies retain their respective licenses.
