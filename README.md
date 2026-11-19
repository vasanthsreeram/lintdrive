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

The desktop milestone covers mounting and agent read access. Browsable file versions and a hosted MCP endpoint are future work.

## Connect devices at the web portal

The Rust portal lets an operator approve a device code and disconnect the device later. The approved device can read and write through the portal's HTTP API to the configured storage directories. The portal gives the device a short-lived session and keeps JuiceFS and R2 credentials on the storage host.

Build both the portal and its connection CLI with `cargo build --locked -p lintdrive-portal`.

```sh
lintdrive-connect connect https://drive.lintlabs.org "Mac mini"
# Inside the connected shell
lintdrive-connect stores
lintdrive-connect put hqc1-disk sample.gguf ./sample.gguf
lintdrive-connect get hqc1-disk sample.gguf ./downloaded.gguf
```

To connect a service process, append `-- COMMAND ARGUMENTS` instead of opening a shell. The command receives `LINTDRIVE_PORTAL_URL` and `LINTDRIVE_SESSION_TOKEN` in its environment. Keep the session token out of logs and command arguments. Connections expire after 24 hours. The CLI ends the session when its child exits, and the portal can revoke a session immediately.

### Portal preview and deployment

`LINTDRIVE_LOCAL_PREVIEW=1 cargo run --locked -p lintdrive-portal --bin lintdrive-portal` starts a local preview on `http://127.0.0.1:8787` with an in-memory registry. For production, start the portal on the storage host with:

- `LINTDRIVE_PUBLIC_ORIGIN` set to the HTTPS origin, defaulting to `https://drive.lintlabs.org`.
- `LINTDRIVE_PORTAL_BIND` set to a loopback address. Point HTTPS ingress for the hostname at this listener.
- `LINTDRIVE_ACCESS_ISSUER`, `LINTDRIVE_ACCESS_AUDIENCE`, and `LINTDRIVE_APPROVERS` set to the Cloudflare Access team HTTPS origin, the Access application's audience, and a comma-separated list of operator emails. Protect `/manage` and its descendants with that Access application. The portal verifies the signed assertion. The device API under `/api` uses its own session protocol.
- `LINTDRIVE_CONNECTION_DB` set to an absolute SQLite path owned by the portal service.
- `LINTDRIVE_STORES` set to a JSON array such as `[{"id":"hqc1-disk","name":"HQC1 local disk","route":"HQC1","directory":"/srv/lintdrive/benchmark"}]`. Use dedicated directories the service can access. Start any storage mounts before starting the portal.

The file endpoints accept new objects by name and serve them back as bytes. They preserve existing objects when a name is reused. Each upload supports up to 512 MB, subject to the ingress request limit. Use the same object sizes, locations, endpoint type, and client when benchmarking portal traffic.
