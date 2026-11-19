# LintDrive Zig

This desktop prototype uses native NanoUI controls and runs JuiceFS Community Edition as the filesystem client. The headless client uses the same mount, cache, and unmount implementation.

## Run

Install [Zig 0.17.0](https://ziglang.org/download/) and [JuiceFS Community Edition 1.4.2](https://github.com/juicedata/juicefs/releases/tag/v1.4.2). Install macFUSE on macOS, FUSE on Linux, or WinFsp on Windows to mount a drive. Building the macOS desktop client requires the macOS SDK. Running the Linux desktop client requires GTK 3 or GTK 4.

```sh
cd prototypes/zig
zig build -Doptimize=ReleaseFast
LINTDRIVE_JUICEFS_BIN=/absolute/path/to/juicefs \
  LINTDRIVE_METADATA_ENDPOINT='postgres://lintdrive@db.example/lintdrive?sslmode=verify-full' \
  ./zig-out/bin/lintdrive-zig
```

Run the commands from a checkout of this branch. The first desktop build fetches the pinned NanoUI source. On Windows, set the same environment variables in PowerShell and launch `zig-out\bin\lintdrive-zig.exe`. The installed JuiceFS binary is discovered on `PATH` when `LINTDRIVE_JUICEFS_BIN` is unset.

Choose an empty absolute folder and select **Connect**. The app can also prefill the folder from `LINTDRIVE_MOUNT_POINT`. Disconnecting unmounts the drive. A background mount can be reopened by entering its path after restarting the app. The endpoint points at an existing JuiceFS volume. This prototype uses the registered runtime to supply credentials for shared metadata and accepts absolute SQLite paths for isolated tests.

## Cache behavior

**Cache folder listings** enables kernel directory-list caching on Linux 4.20 or newer. In a two-mount test, a new file stayed hidden for more than five seconds on the mount with directory caching. Reconnect the drive to refresh cached listings. **Cache file opens** separately reuses open-file metadata for one second and can briefly show another client’s earlier file contents. Every mode uses JuiceFS’s normal write flush behavior.

## Headless comparison

```sh
zig build -Dheadless -Doptimize=ReleaseFast
zig build test -Dheadless
zig-out/bin/lintdrive-zig-cli --probe
zig-out/bin/lintdrive-zig-cli --mount /absolute/mount/path --fast-reads
zig-out/bin/lintdrive-zig-cli --unmount /absolute/mount/path
```

For a path-only benchmark, pass `--cache-directory-listings` on Linux. The `--fast-reads` shortcut enables both optimizations on Linux and file-open caching on macOS and Windows.

Use the same JuiceFS version, storage, cache profile, host, and corpus when comparing with the Rust app. Benchmark storage operations on the mounted folders, separately from desktop startup and rendering.

## Initial desktop comparison

On the same Apple Silicon Mac mini, the release builds started alternately over eight launches per app. The startup median excludes each app's first launch. The clock stopped when macOS reported the first visible window for the process. Resident memory was sampled about 150 ms later.

| Desktop build | Median warm startup | Median resident memory | Executable size |
| --- | ---: | ---: | ---: |
| Rust with egui | 122.5 ms | 75.8 MiB | 5.86 MiB |
| Zig with NanoUI | 113.5 ms | 61.9 MiB | 1.62 MiB |

Both clients delegate mounted filesystem operations to the same JuiceFS binary. The matched Linux filesystem benchmark used local data storage and SQLite metadata. The Zig CLI also verified a flushed write through a second mount and unmounted both. The macOS comparison covered the desktop window only. The Windows desktop and CLI were cross-compiled. See the [matched Rust and Zig benchmark report](../../docs/wrapper-cache-benchmark.md) for the mount results and methodology.

## Dependencies

- [NanoUI 0.14.6](https://github.com/justrach/nanoui/tree/v0.14.6), by Rach Pradhan, is MIT licensed. Zig fetches the exact revision and verifies its package hash from `build.zig.zon`. See [NanoUI’s license](https://github.com/justrach/nanoui/blob/v0.14.6/LICENSE) and [third-party notices](https://github.com/justrach/nanoui/blob/v0.14.6/THIRD_PARTY_NOTICES.md).
- [JuiceFS Community Edition](https://github.com/juicedata/juicefs) is separately installed and invoked as a child process. See the [Apache 2.0 license](https://github.com/juicedata/juicefs/blob/main/LICENSE).
