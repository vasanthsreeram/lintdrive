# LintDrive desktop in nanoui (experiment)

The desktop app's one screen and its JuiceFS mount logic, rewritten in Zig on
[nanoui](https://github.com/justrach/nanoui) to compare with the Rust and egui
app in `crates/desktop`. It is not shipped.

```sh
zig build -Doptimize=ReleaseFast   # Zig 0.17.0; the binary is zig-out/bin/lintdrive_nano
zig build test                     # the view and endpoint checks, rendered offscreen
```

It reads the same `LINTDRIVE_JUICEFS_BIN`, `LINTDRIVE_METADATA_ENDPOINT` and
`LINTDRIVE_MOUNT_POINT` settings as the Rust app.

## Measured on Linux x86-64, 20 Nov 2026

One machine with no GPU, so both apps drew through Mesa's software renderer on
a virtual display. Sizes are stripped release binaries.

| | Rust + egui | Zig + nanoui (ReleaseFast) |
| --- | ---: | ---: |
| Binary | 11.0 MB | 2.1 MB (1.9 MB ReleaseSafe, 1.2 MB ReleaseSmall) |
| Launch to window, median of 7 | 61 ms | 779 ms |
| Memory when idle (PSS) | 60 MB | 136 MB |
| CPU over 30 s idle | 10 ms | 0 ms |
| CPU over 30 s mounted | 0 ms | 0 ms |
| Click to mounted, warm | 256 to 454 ms | 382 to 438 ms |
| Source lines (app and mount logic) | 855 | 502 |

## Not ported

- Cancelling a mount that is still starting on Windows.
- The spinner beside the status line.
- The Rust version passes a reduced environment to the file manager; this one
  passes its own.
