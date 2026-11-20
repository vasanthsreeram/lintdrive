# Desktop, agent and portal setup

## Start the desktop app

Install stable Rust and [JuiceFS Community Edition 1.4.2](https://github.com/juicedata/juicefs/releases/tag/v1.4.2). Follow the [JuiceFS installation guide](https://juicefs.com/docs/community/getting-started/installation/) for macFUSE on macOS, WinFsp on Windows, or FUSE on Linux. On Linux, install your distribution's OpenGL and Wayland/X11 development dependencies before compiling the UI.

Set `LINTDRIVE_METADATA_ENDPOINT` to a credential-free endpoint for an initialized JuiceFS volume. The example selects TLS certificate and hostname verification. The mount process inherits an authorized `META_PASSWORD` binding at launch. Use your existing runtime secret provider and service-specific Keyholder bindings. Never put passwords in the URL or an environment file.

```sh
LINTDRIVE_METADATA_ENDPOINT='postgres://lintdrive@db.example.com/lintdrive?sslmode=verify-full' \
  cargo run --locked -p lintdrive-desktop
```

The app uses `juicefs` from `PATH` by default. Set `LINTDRIVE_JUICEFS_BIN` to use a specific executable and `LINTDRIVE_MOUNT_POINT` to prefill the mount location. Select an empty folder on macOS or Linux, or an unused drive letter such as `L:` on Windows. Once mounted, use **Open folder** or pass that path to your local agent as its workspace.

Mounts cache reads by default. **Cache repeated file opens** lets JuiceFS reuse open-file metadata for one second. On supported Linux kernels, **Cache directory listings** keeps filenames and entry types in the kernel. With both on, a warm walk of a 472-file repository took 5.1 ms against 75.5 ms without them, and a new file from another device appeared in a listing in about 0.6 s. Clear either box before mounting if every read must check the server first.

**Finish uploads in the background** is off by default. It acknowledges a save once the data is on your local disk and uploads it afterwards, which cut a 472-file copy from 188 s to 3.8 s in our test. A file that has not finished uploading is lost if the computer fails, and other devices cannot read it until the upload completes. [Benchmark results](storage-benchmark.md#cached-mounts-on-postgres-and-r2)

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
lintdrive-connect put shared sample.gguf ./sample.gguf
lintdrive-connect get shared sample.gguf ./downloaded.gguf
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
- `LINTDRIVE_STORES` set to a JSON array such as `[{"id":"shared","name":"Shared files","route":"Local","directory":"/srv/lintdrive/shared"}]`. Use dedicated directories the service can access. Start any storage mounts before starting the portal.

The file endpoints accept new objects by name and serve them back as bytes. They preserve existing objects when a name is reused. Each upload supports up to 512 MB, subject to the ingress request limit. Use the same object sizes, locations, endpoint type, and client when benchmarking portal traffic.

### Personal storage rollout

Verified WorkOS users can create private accounts when personal storage is configured. Each new account receives 20 GB (20,000,000,000 bytes). The account dashboard shows committed files, active upload reservations and available space. An approved device receives access to its account. Existing operator accounts and their device tokens still access their original operator stores.

Provision a dedicated PostgreSQL database owned by the portal's peer-authenticated system service role. Give only this role access to the database through a local Unix socket. The app creates its tables on startup. Provision a dedicated private Cloudflare R2 bucket and register a scoped Keyholder binding for the portal service with the existing provider tooling. The portal checks connectivity to PostgreSQL and R2 before opening its listener.

Use [the personal storage systemd override](../deploy/lintdrive-personal-storage.conf) and put only these settings in `/etc/lintdrive/personal-storage.conf`.

- `LINTDRIVE_TENANT_PG_SOCKET` and `LINTDRIVE_TENANT_PG_PORT` identify the local Unix socket directory and PostgreSQL port.
- `LINTDRIVE_TENANT_PG_DATABASE` and `LINTDRIVE_TENANT_PG_USER` identify the dedicated database and peer role.
- `LINTDRIVE_TENANT_R2_ENDPOINT` and `LINTDRIVE_TENANT_R2_BUCKET` identify the dedicated R2 account API endpoint and private bucket.
- `LINTDRIVE_TENANT_MAX_UPLOAD_BYTES` limits a file sent through the portal in one request. Set it to `100000000` on the hosted site to match its Cloudflare ingress. The total account quota remains 20 GB.
- `LINTDRIVE_TENANT_MAX_FILE_BYTES` turns on direct uploads and sets the largest file an account may store, up to 67,108,864,000 bytes. The hosted site uses `10000000000` (10 GB). Leave it unset to keep every upload inside one request.

#### Direct uploads

A file larger than one request goes straight from the browser or `lintdrive-connect` to the bucket in 64 MiB parts, so it never passes through the portal host or its ingress limit.

1. The client states the file's name and size. The portal reserves that size against the account's quota and refuses a file that is too large or does not fit. No link exists until the reservation succeeds.
2. The portal returns one signed link per part. Each link accepts exactly its share of the declared size, and the bucket refuses a body of any other length.
3. The client asks the portal to finish. The portal lists what the bucket holds, publishes the file only if every part is present at its expected size, and discards the upload otherwise.

A reservation lasts one hour and the client renews it every five minutes while it is sending, for up to 24 hours. Closing the page or interrupting the CLI cancels the upload and frees the space at once. An account may have 16 uploads in progress. Starting the same name again replaces an upload the client abandoned.

Browsers need permission to send parts to the bucket. Add one CORS rule to it that allows `PUT` from the portal's origin:

```json
[{"allowed": {"origins": ["https://drive.lintlabs.org"], "methods": ["PUT"], "headers": ["content-type"]}, "maxAgeSeconds": 3600}]
```

The CLI needs no bucket rule. A portal or store without direct uploads answers `404` and the CLI sends the file in one request instead.

The registered Keyholder runtime provides both AWS environment variables directly to the app. Personal accounts use the website and `lintdrive-connect` portal session. JuiceFS desktop mounts use their existing operator-managed storage and authorization.

#### Folders and the file browser

A personal file's name is its path in the drive, with `/` between folders. Uploading `Photos/2026/IMG 0001.jpg` puts the file in folder `2026` inside folder `Photos`, so a device that syncs a local folder sends each file under its relative path and the drive shows the same tree. Encode the path as one URL segment (`Photos%2F2026%2FIMG%200001.jpg`) in `/manage/api/objects/{name}` and `/api/storage/personal/{name}`, or send it as `name` when starting a direct upload. Each name may hold up to 255 bytes and any character a desktop can create except `/ \ : * ? " < > |` and control characters. It cannot be `.` or `..`, start or end with a space, end with a period, or be a reserved Windows device name. A path holds up to 32 names and 1024 bytes.

The browser uses these routes, all scoped to the signed-in personal account. Changes require a same-origin request.

| Route | Purpose |
| --- | --- |
| `GET /manage/api/drive?folder=a/b&after=` | The folders and files directly inside a folder, with sizes and modification times. Files arrive in pages of 500. |
| `GET /manage/api/drive/search?q=` | Up to 100 files whose name contains the text, ignoring case. |
| `GET /manage/api/drive/recent` | The 50 files added most recently. |
| `POST /manage/api/drive/folders` `{"path"}` | Creates an empty folder. |
| `POST /manage/api/drive/move` `{"from","to","folder"}` | Renames or moves a file, or a folder with everything inside it. Nothing moves if a destination name is taken. |
| `POST /manage/api/drive/delete` `{"path","folder"}` | Deletes a file, or a folder with every file inside it. |

A folder exists while a file lives under it. The portal also records folders that someone created or emptied, so they stay visible.

#### Check the file browser locally

The drive check runs the portal against a throwaway Postgres on a Unix socket and an S3-compatible store on loopback, without the hosted database or bucket. With Docker:

```sh
mkdir -p /tmp/ld-pg && chmod 777 /tmp/ld-pg
docker run -d --name ld-pg -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_USER=lintdrive \
  -e POSTGRES_DB=lintdrive_drive_check -v /tmp/ld-pg:/var/run/postgresql --network none postgres:15-alpine
# s3.json names one identity with a locally generated access key and secret.
docker run -d --name ld-s3 -p 127.0.0.1:8333:8333 -v "$PWD/s3.json:/etc/s3.json:ro" \
  chrislusf/seaweedfs server -dir=/data -s3 -s3.port=8333 -s3.config=/etc/s3.json
export LINTDRIVE_DRIVE_CHECK_PG_SOCKET=/tmp/ld-pg LINTDRIVE_DRIVE_CHECK_S3=http://127.0.0.1:8333
export LINTDRIVE_DRIVE_CHECK_S3_KEY=... LINTDRIVE_DRIVE_CHECK_S3_SECRET=...   # the local identity
cargo test -p lintdrive-portal drive:: -- --include-ignored --skip preview_server
```

To use the drive in a browser, set `LINTDRIVE_DRIVE_PREVIEW_COOKIES` to a file path and run `cargo test -p lintdrive-portal preview_server -- --ignored --nocapture`. It serves `http://127.0.0.1:8787` (or `LINTDRIVE_PORTAL_BIND`) and writes session cookies for an empty account and a second account to that file. Set `LINTDRIVE_DRIVE_CHECK_SINGLE_UPLOAD_BYTES` below a file's size to send it as a direct upload in 5 MiB parts.
