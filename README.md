# LintDrive

LintDrive mounts a shared folder on macOS, Windows, or Linux so people and local AI agents can work with the same files. The Rust desktop app starts and stops a JuiceFS Community Edition mount. JuiceFS connects to a Postgres metadata database and stores file data in Cloudflare R2. Agents that need narrower access can use the Rust MCP server to read a folder you choose.

## Start the desktop app

Install stable Rust and [JuiceFS Community Edition 1.4.2](https://github.com/juicedata/juicefs/releases/tag/v1.4.2). Follow the [JuiceFS installation guide](https://juicefs.com/docs/community/getting-started/installation/) for macFUSE on macOS, WinFsp on Windows, or FUSE on Linux. On Linux, install your distribution's OpenGL and Wayland/X11 development dependencies before compiling the UI.

Set `LINTDRIVE_METADATA_ENDPOINT` to a credential-free endpoint for an initialized JuiceFS volume. The example selects TLS certificate and hostname verification. The mount process inherits an authorized `META_PASSWORD` binding at launch. Use your existing runtime secret provider and service-specific Keyholder bindings. Never put passwords in the URL or an environment file.

```sh
LINTDRIVE_METADATA_ENDPOINT='postgres://lintdrive@db.example.com/lintdrive?sslmode=verify-full' \
  cargo run --locked -p lintdrive-desktop
```

The app uses `juicefs` from `PATH` by default. Set `LINTDRIVE_JUICEFS_BIN` to use a specific executable and `LINTDRIVE_MOUNT_POINT` to prefill the mount location. Select an empty folder on macOS or Linux, or an unused drive letter such as `L:` on Windows. Once mounted, use **Open folder** or pass that path to your local agent as its workspace.

### Local development volume

An isolated directory with SQLite metadata and a local object store lets you test without an R2 account or a database server. These commands use a Bash-compatible shell.

```sh
lintdrive_demo=$(mktemp -d)
mkdir "$lintdrive_demo/objects"
juicefs format --storage file --bucket "$lintdrive_demo/objects" \
  "sqlite3://$lintdrive_demo/metadata.db" lintdrive-demo
LINTDRIVE_METADATA_ENDPOINT="sqlite3://$lintdrive_demo/metadata.db" \
  LINTDRIVE_MOUNT_POINT="$lintdrive_demo/drive" \
  cargo run --locked -p lintdrive-desktop
```

### Shared Postgres and R2 volume

Use a dedicated database and a dedicated R2 bucket. An operator can initialize the volume with `juicefs format --storage s3 --bucket https://ACCOUNT_ID.r2.cloudflarestorage.com/BUCKET POSTGRES_ENDPOINT lintdrive` from the registered runtime with the database and R2 bindings. Keep database access scoped to trusted mount hosts. A stock JuiceFS client needs direct access to its metadata backend, so a public customer deployment needs an access model before distributing mount credentials.

The adapter disables JuiceFS's automatic metadata backups to follow its [R2 compatibility guidance](https://juicefs.com/docs/community/reference/how_to_set_up_object_storage/#cloudflare-r2). Use Postgres backups and verify restore procedures before storing customer data.

## Connect an agent over MCP

Build the `lintdrive-mcp` binary and configure a stdio MCP client to start it with `LINTDRIVE_SHARED_FOLDER` set to an absolute path on the host running the MCP process. That path can be the JuiceFS mount or a specific directory within it. `list_directory` returns up to 200 names. `read_file` reads UTF-8 files up to 128 KiB. The stdio server does not listen on a network port.

```sh
cargo build --locked -p lintdrive-mcp
```

The first milestone covers mounting and agent read access. Browsable file versions, sign-in, and a hosted MCP endpoint are future work.
