<picture>
  <source media="(max-width: 600px)" srcset="docs/assets/lintdrive-cover-mobile.webp">
  <img src="docs/assets/lintdrive-cover.webp" alt="LintDrive, printed on a translucent orange file folder holding paper and aluminum sheets against a blue backdrop." width="1680">
</picture>

# File storage for people and AI agents

Move files between your browser and terminal in a private 20 GB workspace. Mount a shared drive on your desktop, or choose a local folder for an agent to read.

**[Open workspace](https://drive.lintlabs.org/manage)** &nbsp;·&nbsp; [Agents](#give-an-agent-a-folder) &nbsp;·&nbsp; [Desktop](#mount-a-shared-drive)

## Put this README on your drive

From the repository root, install the CLI with stable Rust and pair your computer.

```sh
cargo install --locked --path crates/portal --bin lintdrive-connect
lintdrive-connect connect "My laptop"
```

Open the link the CLI prints, sign in or create an account, then approve **My laptop**. In the connected shell, upload this README and download a copy.

```sh
lintdrive-connect stores
lintdrive-connect put personal readme.md README.md
lintdrive-connect get personal readme.md copy.md
```

The web app now lists `readme.md`, and `copy.md` is on disk. Type `exit` to disconnect. If you repeat the example, choose fresh names for both files.

## Give an agent a folder

The local Model Context Protocol (MCP) server exposes two read-only tools over stdio. `list_directory` lists up to 200 entries and `read_file` returns up to 128 KiB of UTF-8 text. Here it is reading this repository’s `crates/core` directory.

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/mcp-trace.png">
  <img src="docs/assets/mcp-trace.gif" alt="MCP trace. list_directory finds Cargo.toml and src in crates/core. read_file opens Cargo.toml and returns the lintdrive-core package manifest." width="640">
</picture>

Build the server from the repository root.

```sh
cargo build --locked -p lintdrive-mcp
```

In your MCP client’s stdio configuration, use absolute paths to the binary and the folder you want to share. Choose a local directory or a directory on a mounted volume.

```json
{
  "mcpServers": {
    "lintdrive": {
      "command": "/absolute/path/to/lintdrive/target/debug/lintdrive-mcp",
      "env": {
        "LINTDRIVE_SHARED_FOLDER": "/absolute/path/to/lintdrive/crates/core"
      }
    }
  }
}
```

## Mount a shared drive

Open an operator-managed JuiceFS volume in your file manager on macOS, Windows or Linux. Start with the [desktop prerequisites](docs/setup.md#start-the-desktop-app).

- [Try a local volume](docs/setup.md#local-development-volume) with SQLite metadata and files on your own disk.
- [Mount a shared volume](docs/setup.md#shared-postgres-and-r2-volume) with PostgreSQL metadata and Cloudflare R2 object storage.

## Run or contribute to LintDrive

[Run the portal locally](docs/setup.md#portal-preview-and-deployment), [configure R2-backed personal workspaces](docs/setup.md#personal-storage-rollout), or [contribute to the Rust workspace](CONTRIBUTING.md). Browsable file version history is planned.

LintDrive code is available under the [MIT License](LICENSE). JuiceFS Community Edition uses [Apache 2.0](https://github.com/juicedata/juicefs/blob/main/LICENSE). Other dependencies retain their respective licenses.
