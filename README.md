# <img src="crates/portal/src/web/site/favicon.svg" width="38" height="38" align="absmiddle" alt=""> LintDrive

**A shared file home for people, scripts, and AI agents.** A brief a teammate uploads at **[drive.lintlabs.org](https://drive.lintlabs.org/)** can feed a terminal job and give an agent context. Download a copy into a project folder and give the agent read-only access.

<p>
  <a href="https://drive.lintlabs.org/"><img src="docs/assets/guide/open.svg" width="142" alt="Open LintDrive" align="absmiddle"></a>
  <a href="https://github.com/vasanthsreeram/lintdrive/actions/workflows/ci.yml"><img src="docs/assets/guide/checks.svg" width="82" alt="View current Rust CI checks" align="absmiddle"></a>&nbsp;<a href="LICENSE"><img src="docs/assets/guide/license.svg" width="90" alt="MIT license" align="absmiddle"></a>
</p>

<p>
<picture>
  <source media="(max-width: 600px) and (prefers-reduced-motion: reduce)" srcset="docs/assets/guide/handoff-mobile-still.webp">
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/guide/handoff-still.webp">
  <source media="(max-width: 600px)" srcset="docs/assets/guide/handoff-mobile.webp">
  <img src="docs/assets/guide/handoff.webp" alt="Follow brief.md. A browser uploads it, a paired terminal downloads a local copy, and an agent reads the chosen folder over MCP." width="960">
</picture>
</p>

[Try the handoff](#try-the-handoff) &nbsp;·&nbsp; [32s demo](https://drive.lintlabs.org/assets/site-v1/lintdrive-demo.mp4) &nbsp;·&nbsp; [Setup](#desktop-and-self-hosting)

## Where the files live

The browser and CLI share a hosted personal workspace. Downloading creates a local copy. Teams can also mount a shared JuiceFS volume and point the agent at a directory on that drive.

<p>
<picture>
  <source media="(max-width: 600px)" srcset="docs/assets/guide/storage-map-mobile.svg">
  <img src="docs/assets/guide/storage-map.svg" alt="The browser and CLI use an HTTPS portal with private R2 objects. Desktop file managers use an operator-managed JuiceFS volume backed by PostgreSQL and R2. An MCP client reads a selected local or mounted folder through stdio." width="960">
</picture>
</p>

## Try the handoff

### Upload the brief

From this checkout, upload [the sample brief](docs/examples/brief.md) to your [LintDrive workspace](https://drive.lintlabs.org/). In **Files**, choose the file and select **Upload**. Keep the filename `brief.md`.

<details>
<summary>See the browser workspace</summary>

<img src="crates/portal/src/web/site/workspace.jpg" alt="A sample LintDrive account showing storage usage, the file chooser, the Upload button, and an uploaded project brief." width="660">

</details>

### Pair a terminal and download a copy

With stable Rust installed, run these commands from the repository root.

```sh
cargo install --locked --path crates/portal --bin lintdrive-connect
lintdrive-connect connect "My laptop"
```

Open the link the CLI prints and approve **My laptop**. In the connected shell, download the brief into a new folder.

```sh
lintdrive-connect stores
mkdir handoff
lintdrive-connect get personal brief.md handoff/brief.md
```

To send an edited copy back, choose a fresh object name. The portal preserves existing objects. Type `exit` when you want to end the device session.

```sh
lintdrive-connect put personal revised-brief.md handoff/brief.md
```

### Let an agent read the brief

Build the local Model Context Protocol (MCP) server. It exposes `list_directory` and `read_file` over stdio.

```sh
cargo build --locked -p lintdrive-mcp
```

<details>
<summary><strong>Configure the MCP client</strong></summary>

Set both paths to absolute paths on the host running the client. The `handoff` directory is the folder the server can read.

```json
{
  "mcpServers": {
    "lintdrive": {
      "command": "/absolute/path/to/lintdrive/target/debug/lintdrive-mcp",
      "env": {
        "LINTDRIVE_SHARED_FOLDER": "/absolute/path/to/lintdrive/handoff"
      }
    }
  }
}
```

</details>

Ask your agent, **“What three topics does `brief.md` ask us to cover?”** The tool calls below show the file listing and an excerpt of the response from LintDrive’s MCP server.

<p>
<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/guide/brief-trace.png">
  <img src="docs/assets/guide/brief-trace.gif" alt="The local MCP server lists brief.md, then reads instructions to approve the laptop, download the brief, and choose a folder for the agent." width="640">
</picture>
</p>

## Access limits

<p>
<picture>
  <source media="(max-width: 600px)" srcset="docs/assets/guide/limits-mobile.svg">
  <img src="docs/assets/guide/limits.svg" alt="20 GB per hosted personal workspace, 100 MB per hosted upload, up to 24 hours per paired device session, and 128 KiB per MCP text read." width="960">
</picture>
</p>

The portal lets you revoke a device before its session expires. An agent can list up to 200 entries per directory call and read UTF-8 text files from its selected folder.

## Desktop and self-hosting

- **Mount a drive.** Install the [driver for your OS](docs/setup.md#start-the-desktop-app), then [try a local volume](docs/setup.md#local-development-volume) with SQLite and files on disk, or [mount a shared PostgreSQL and R2 volume](docs/setup.md#shared-postgres-and-r2-volume). The desktop app runs on macOS, Windows, and Linux.
- **Run a portal.** [Start the local preview](docs/setup.md#portal-preview-and-deployment) or [configure R2-backed personal workspaces](docs/setup.md#personal-storage-rollout).
- **Contribute.** The [contributor guide](CONTRIBUTING.md) maps the four Rust crates and their build and test commands. Browsable file version history is planned.

LintDrive code uses the [MIT License](LICENSE). JuiceFS Community Edition uses [Apache 2.0](https://github.com/juicedata/juicefs/blob/main/LICENSE). Other dependencies retain their respective licenses.
