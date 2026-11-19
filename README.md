# <img src="crates/portal/src/web/site/favicon.svg" width="36" height="36" align="absmiddle" alt=""> LintDrive

**A private drive for your browser and terminal.** Upload a project brief, approve another computer, and download the file straight into the folder where you work. A local agent can read that copy from a folder you choose.

<p>
  <a href="https://drive.lintlabs.org/"><img src="docs/assets/guide/open.svg" width="163" height="34" align="absmiddle" alt="Open drive.lintlabs.org"></a>
  <a href="https://github.com/vasanthsreeram/lintdrive/actions/workflows/ci.yml"><img src="docs/assets/guide/checks.svg" width="85" height="34" align="absmiddle" alt="Rust CI checks"></a>
  <a href="LICENSE"><img src="docs/assets/guide/license.svg" width="62" height="34" align="absmiddle" alt="MIT license"></a>
</p>

<picture>
  <source media="(max-width: 600px) and (prefers-reduced-motion: reduce)" srcset="docs/assets/guide/handoff-mobile-still.webp">
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/guide/handoff-still.webp">
  <source media="(max-width: 600px)" srcset="docs/assets/guide/handoff-mobile.webp">
  <img src="docs/assets/guide/handoff.webp" width="960" alt="Follow brief.md. Upload it in the browser, download a copy with the approved terminal, then let a local agent read the chosen folder.">
</picture>

[Watch the 32-second demo](https://drive.lintlabs.org/#demo) · [Try the handoff](#try-the-handoff) · [Desktop setup](docs/setup.md#start-the-desktop-app)

## Try the handoff

### Upload the brief

Open [drive.lintlabs.org](https://drive.lintlabs.org/) and sign in with email. Under **Files**, choose [the sample brief](docs/examples/brief.md) from this checkout and select **Upload**. Keep the name `brief.md`.

### Approve a terminal and download the file

From the repository root, install the CLI with stable Rust and start a session on the computer that needs the file.

```sh
cargo install --locked --path crates/portal --bin lintdrive-connect
lintdrive-connect connect "My laptop"
```

Open the link the CLI prints. Review **My laptop** in the browser and select **Approve connection**. In the connected shell, download a copy into a new folder.

```sh
mkdir handoff
lintdrive-connect get personal brief.md handoff/brief.md
```

To upload an edited copy, pick a fresh name. The drive preserves a file if you reuse its name.

```sh
lintdrive-connect put personal revised-brief.md handoff/brief.md
```

Type `exit` to end the session, or revoke it from the browser.

### Let an agent read the local copy

Build the Model Context Protocol (MCP) server. It exposes `list_directory` and `read_file` over stdio.

```sh
cargo build --locked -p lintdrive-mcp
```

<details>
<summary>Configure the MCP client</summary>

Replace both paths with absolute paths on the machine running the MCP client.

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

On Windows, use the `lintdrive-mcp.exe` binary and JSON-escaped paths.

</details>

Ask your agent **“What three topics does `brief.md` ask us to cover?”** It can list the folder and read the brief with LintDrive’s two tools.

## Where the files live

| Access | Storage and permissions |
| --- | --- |
| [Hosted personal drive](https://drive.lintlabs.org/) | The browser and approved CLI share one email-verified account. 20 GB free per account, 100 MB per hosted upload, and up to 24 hours per device session. [Paid plans](docs/pricing.md) go up to 1 TB. |
| [Self-hosted desktop mount](docs/setup.md#start-the-desktop-app) | An operator-managed JuiceFS volume opens in the file manager on macOS, Windows, and Linux. Try a [local development volume](docs/setup.md#local-development-volume) or configure a [shared PostgreSQL and R2 volume](docs/setup.md#shared-postgres-and-r2-volume). |
| [Local agent](docs/setup.md#connect-an-agent-over-mcp) | Read-only access to a chosen local or mounted folder. The server can list up to 200 names per call and read UTF-8 files up to 128 KiB. |

## Build and contribute

See [Desktop, agent and portal setup](docs/setup.md) for local development and [CONTRIBUTING](CONTRIBUTING.md) for the Rust workspace and test commands. The code uses the [MIT License](LICENSE). JuiceFS Community Edition uses [Apache 2.0](https://github.com/juicedata/juicefs/blob/main/LICENSE).
