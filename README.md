<p>
  <a href="https://drive.lintlabs.org/"><img src="docs/assets/readme/banner.png" alt="LintDrive by LintLabs. One drive for you and your agents: a browser, a terminal, Claude Code, Codex and a CI runner all reach the same drive." width="100%"></a>
</p>

# LintDrive

**One drive for you and your AI agents.** Put a file in from the browser, pull it from any terminal you approve, and point Claude Code or Codex at the same folder. The hosted drive at **[drive.lintlabs.org](https://drive.lintlabs.org/)** starts with 20 GB free.

[Open your drive](https://drive.lintlabs.org/) · [Pricing](https://drive.lintlabs.org/pricing) · [Quick start](#quick-start) · [Run your own](#run-your-own)

## Three ways in, one set of files

<p>
  <img src="docs/assets/readme/ways.png" alt="Three ways to reach the same files. In the browser you upload files to a private drive. In a paired terminal you run lintdrive-connect to download them. An agent lists and reads the folder through the LintDrive MCP server." width="100%">
</p>

| Way in | What it does | Limits |
| --- | --- | --- |
| **Browser** | Upload, download and delete files in a private account. | 20 GB free, up to 10 GB per file |
| **Paired terminal** | `lintdrive-connect` moves files after you approve the device in the browser. | Sessions last up to 24 hours and can be revoked |
| **Agent over MCP** | `lintdrive-mcp` lets an MCP client list and read one folder you choose. | Read-only, 200 names per listing, 128 KiB per file |
| **Desktop mount** | The desktop app mounts a shared volume as an ordinary folder on macOS, Windows and Linux. | Runs on storage you host |

## Quick start

You need stable Rust. Run these from a clone of this repository.

**1. Put a file in your drive.** Sign in at [drive.lintlabs.org](https://drive.lintlabs.org/) and upload [`docs/examples/brief.md`](docs/examples/brief.md).

**2. Pair a terminal and pull the file.**

```sh
cargo install --locked --path crates/portal --bin lintdrive-connect
lintdrive-connect connect "My laptop"
```

Open the link it prints and approve **My laptop**. The command starts a connected shell. Download the brief into a new folder:

```sh
mkdir handoff
lintdrive-connect get personal brief.md handoff/brief.md
```

To send a file back, give it a name the drive has not used. Existing files are never overwritten.

```sh
lintdrive-connect put personal notes.md handoff/notes.md
```

Type `exit` to end the session.

**3. Give the folder to your agent.**

```sh
cargo build --locked -p lintdrive-mcp
```

Add the server to your MCP client. Use absolute paths.

```json
{
  "mcpServers": {
    "lintdrive": {
      "command": "/absolute/path/to/lintdrive/target/debug/lintdrive-mcp",
      "env": { "LINTDRIVE_SHARED_FOLDER": "/absolute/path/to/lintdrive/handoff" }
    }
  }
}
```

Ask the agent what `brief.md` says. It can call `list_directory` and `read_file`, and it cannot read anything outside that folder.

## Mount it like a disk

The desktop app mounts a [JuiceFS](https://juicefs.com/docs/community/introduction/) volume, with file contents in your R2 bucket and names and folders in your Postgres. Reads are cached on your machine by default, so a warm walk of a repository takes about as long as it does on a local disk.

<p>
  <img src="docs/assets/readme/walk.png" alt="Warm walk of a 472-file repository. Local SSD 3.6 ms, LintDrive mount 5.1 ms, LintDrive with caching off 75.5 ms." width="100%">
</p>

| Mounted volume on Postgres and R2 | Caching off | Default |
| --- | ---: | ---: |
| Warm walk of 472 files | 75.5 ms | 5.1 ms |
| Warm text search of 224 files | 39.8 ms | 14.5 ms |
| New file appears on another device | 2 ms | 0.6 s |

Writes still wait for R2 by default. An optional setting acknowledges saves from local disk and uploads them in the background, which cut a 472-file copy from 188 s to 3.8 s.

[How to mount a drive](docs/setup.md#start-the-desktop-app) · [Full results and method](docs/storage-benchmark.md#cached-mounts-on-postgres-and-r2)

## Measured against FlashDrive

<p>
  <img src="docs/assets/readme/speed.png" alt="Transfer times. Upload a 161 MB model: LintDrive 3.5 s, FlashDrive 110.1 s. Download it again: 3.9 s against 20.2 s. Upload a 1 KB note from Germany: 0.65 s against 6.58 s." width="100%">
</p>

The first two rows used the same Mac mini and the same file. LintDrive is the median of three runs over a private link to its Singapore server, and FlashDrive is one run to its hosted service. The third row ran from one server in Germany. LintDrive is slower in one case we measured: a 64 MB download from Germany took 41 s against FlashDrive's 8 s, since LintDrive stores files in Singapore. [Every number and how it was measured](docs/storage-benchmark.md)

## Hosted plans

| Plan | Space | Per month |
| --- | ---: | ---: |
| Free | 20 GB | $0 |
| Plus | 100 GB | $4 |
| Pro | 500 GB | $14 |
| Max | 1 TB | $26 |

Downloads are never metered. Paid plans are opening soon. [How the prices are set](docs/pricing.md)

## Run your own

- **Portal.** [Start a local preview](docs/setup.md#portal-preview-and-deployment) or [serve personal drives from your own R2 bucket and Postgres](docs/setup.md#personal-storage-rollout).
- **Mounted volume.** [Try a local volume](docs/setup.md#local-development-volume) with SQLite and files on disk, or [share one backed by Postgres and R2](docs/setup.md#shared-postgres-and-r2-volume).
- **Contribute.** The [contributor guide](CONTRIBUTING.md) maps the four Rust crates and their build and test commands.

| Crate | What it is |
| --- | --- |
| `crates/portal` | The web portal, the device pairing API and the `lintdrive-connect` CLI |
| `crates/desktop` | The desktop app that mounts and unmounts a drive |
| `crates/mcp` | The read-only MCP server |
| `crates/core` | Shared mount logic |

## License

LintDrive is released under the [MIT License](LICENSE). JuiceFS Community Edition uses [Apache 2.0](https://github.com/juicedata/juicefs/blob/main/LICENSE). The site uses [Geist](https://vercel.com/font) under the [SIL Open Font License](crates/portal/src/web/site/Geist-LICENSE.txt).

<p>
  <a href="https://lintlabs.org/"><img src="docs/assets/readme/lintlabs.png" alt="A LintLabs product" width="190"></a>
</p>
