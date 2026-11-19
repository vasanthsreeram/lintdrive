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

Select **Cache repeated file opens** before mounting to let JuiceFS reuse open-file metadata for one second. Other devices' edits can take longer to appear with this option. On supported Linux kernels, **Cache directory listings** caches filenames and entry types separately. This is intended for folders that rarely change since a cached listing can miss new files from other devices. Remount if a listing stays stale. Both settings are off by default and preserve JuiceFS's existing file-data cache and write behavior.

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

For a new workspace member, ask the operator to approve your email. With WorkOS, use **Create account** on the portal and verify your email. Existing members can select **Sign in**. On a Cloudflare Access deployment, the operator adds the email to both the Access policy and portal allowlist. To install the connection CLI, run `cargo install --locked --path crates/portal --bin lintdrive-connect` from this repository. The CLI connects to storage over HTTPS and works without a filesystem driver.

```sh
lintdrive-connect connect "Mac mini"
# Inside the connected shell
lintdrive-connect stores
lintdrive-connect put hqc1-disk sample.gguf ./sample.gguf
lintdrive-connect get hqc1-disk sample.gguf ./downloaded.gguf
```

On a desktop, the CLI opens your browser. On a remote server, open the printed link on your own computer. The link fills in the connection code, so you can select **Review**, confirm the device name, and select **Approve connection**. The terminal prints **Connected** when the session is ready. To use a self-hosted portal, pass its HTTPS URL before the device name.

To connect a service process, append `-- COMMAND ARGUMENTS` instead of opening a shell. The command receives `LINTDRIVE_PORTAL_URL` and `LINTDRIVE_SESSION_TOKEN` in its environment. Keep the session token out of logs and command arguments. Connections expire after 24 hours. The CLI ends the session when its child exits, and the portal can revoke a session immediately.

### Portal preview and deployment

`LINTDRIVE_LOCAL_PREVIEW=1 cargo run --locked -p lintdrive-portal --bin lintdrive-portal` starts a local preview on `http://127.0.0.1:8787` with an in-memory registry. For production, start the portal on the storage host with:

- `LINTDRIVE_PUBLIC_ORIGIN` set to the HTTPS origin, defaulting to `https://drive.lintlabs.org`.
- `LINTDRIVE_PORTAL_BIND` set to a loopback address. Point HTTPS ingress for the hostname at this listener.
- `LINTDRIVE_APPROVERS` set to a comma-separated list of approved emails. Each approved account can manage connections and approve devices with access to the configured workspace storage.
- For Cloudflare Access, set `LINTDRIVE_ACCESS_ISSUER` and `LINTDRIVE_ACCESS_AUDIENCE` to the Access team HTTPS origin and the application's audience. Protect `/manage` and its descendants with that Access application. The portal verifies the signed assertion.
- For WorkOS, set `LINTDRIVE_WORKOS_CLIENT_ID` to the AuthKit client ID. In the WorkOS application's Redirects tab, add `<portal-origin>/auth/callback` as a redirect, `<portal-origin>/auth/login` as the initiate login URI, and `<portal-origin>/` as the default sign-out URI. Forward `/manage` and `/auth` to the authenticated portal. If the WorkOS application requires a confidential client, bind its own `WORKOS_API_KEY` through the portal's registered Keyholder service. The device API under `/api` keeps its existing session protocol.
- To show **Continue with Google**, configure the LintDrive WorkOS environment's [Google OAuth provider](https://workos.com/docs/integrations/google-oauth) with a dedicated Google web application OAuth client. Use the redirect URI shown in the WorkOS provider settings and transfer the client secret through an approved credential workflow. Set `LINTDRIVE_GOOGLE_SIGN_IN=1` after verifying the provider. The portal initiates the same session-protected callback for both sign-in methods.
- `LINTDRIVE_CONNECTION_DB` set to an absolute SQLite path owned by the portal service.
- `LINTDRIVE_STORES` set to a JSON array such as `[{"id":"hqc1-disk","name":"HQC1 local disk","route":"HQC1","directory":"/srv/lintdrive/benchmark"}]`. Use dedicated directories the service can access. Start any storage mounts before starting the portal.

The file endpoints accept new objects by name and serve them back as bytes. They preserve existing objects when a name is reused. Each upload supports up to 512 MB, subject to the ingress request limit. Use the same object sizes, locations, endpoint type, and client when benchmarking portal traffic.

### Personal storage rollout

Verified WorkOS users can create private accounts when personal storage is configured. Each new account receives 20 GB (20,000,000,000 bytes). The account dashboard shows committed files, active upload reservations and available space. An approved device receives access to its account. Existing operator accounts and their device tokens still access their original operator stores.

Provision a dedicated PostgreSQL database owned by the portal's peer-authenticated system service role. Give only this role access to the database through a local Unix socket. The app creates its tables on startup. Provision a dedicated private Cloudflare R2 bucket and register a scoped Keyholder binding for the portal service with the existing provider tooling. The portal checks connectivity to PostgreSQL and R2 before opening its listener.

Use [the personal storage systemd override](deploy/lintdrive-personal-storage.conf) and put only these settings in `/etc/lintdrive/personal-storage.conf`.

- `LINTDRIVE_TENANT_PG_SOCKET` and `LINTDRIVE_TENANT_PG_PORT` identify the local Unix socket directory and PostgreSQL port.
- `LINTDRIVE_TENANT_PG_DATABASE` and `LINTDRIVE_TENANT_PG_USER` identify the dedicated database and peer role.
- `LINTDRIVE_TENANT_R2_ENDPOINT` and `LINTDRIVE_TENANT_R2_BUCKET` identify the dedicated R2 account API endpoint and private bucket.
- `LINTDRIVE_TENANT_MAX_UPLOAD_BYTES` limits a single file transfer. Set it to `100000000` on the hosted site to match its Cloudflare ingress. The total account quota remains 20 GB.

The registered Keyholder runtime provides both AWS environment variables directly to the app. Personal accounts use the website and `lintdrive-connect` portal session. JuiceFS desktop mounts use their existing operator-managed storage and authorization.

See the [storage benchmark](docs/storage-benchmark.md) for measured results and the scope of each test.
The [Rust and Zig benchmark](docs/wrapper-cache-benchmark.md) covers the desktop wrappers, path caching, and local SSD baselines.
