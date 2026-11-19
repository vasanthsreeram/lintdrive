# Contributing to LintDrive

The Cargo workspace contains four crates. Choose the one closest to the change you want to make.

| Crate | Responsibility |
| --- | --- |
| `lintdrive-core` | JuiceFS command construction, validation and mount process management. |
| `lintdrive-desktop` | Desktop UI and the JuiceFS mount lifecycle. |
| `lintdrive-mcp` | Local stdio server for agent read access. |
| `lintdrive-portal` | Web portal, device pairing, storage API and the `lintdrive-connect` client. |

## Build and check

Install stable Rust with the rustfmt and Clippy components. On Linux, install the OpenGL and Wayland/X11 development packages required by the desktop UI. Run from the workspace root.

```sh
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets
cargo test --locked --workspace
cargo build --locked --workspace
```

To iterate on one crate, use its package name, for example `cargo test --locked -p lintdrive-core`. To exercise the browser and device flow locally, start the preview server.

```sh
LINTDRIVE_LOCAL_PREVIEW=1 cargo run --locked -p lintdrive-portal --bin lintdrive-portal
```

Open http://127.0.0.1:8787. For changes to mounting, follow the [local development volume instructions](docs/setup.md#local-development-volume), including the JuiceFS binary and filesystem driver for your OS.

## Submit a change

Describe the user-visible behavior, the platforms you exercised and the checks you ran. Include a screenshot for a visible desktop or portal change. Use disposable files when testing storage changes and redact session tokens, credentials and private storage paths from reports.
