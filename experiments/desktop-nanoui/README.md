# LintDrive desktop in nanoui (experiment)

A desktop app for the hosted drive, written in Zig on
[nanoui](https://github.com/justrach/nanoui). It is a trial beside the Rust
and egui app in `crates/desktop`, and it is not shipped.

The app does the setup itself. A person presses **Connect this computer**,
approves the device in the browser that opens, and sees their files.

- Drop files on the window, choose them, or name them on the command line
  (`lintdrive_nano report.pdf`) to add them to the drive.
- Names the portal would refuse are fixed without asking: `My notes (v2).txt`
  becomes `My-notes-v2.txt`.
- A file over 64 MiB goes straight to storage in parts, with a progress bar.
- **Save** puts a file in Downloads and never replaces one already there.
- The session is kept in `~/.config/lintdrive/session`, readable only by its
  owner, so the app opens on the drive next time.

```sh
zig build -Doptimize=ReleaseFast   # Zig 0.17.0; the binary is zig-out/bin/lintdrive_nano
zig build test                     # the three screens and name handling, rendered offscreen
```

`LINTDRIVE_PORTAL_URL` points it at another portal. It needs the portal's
`GET /api/files/{store}`, which this branch adds.

## What is missing

- It does not mount a folder. The Rust app mounts storage you host yourself;
  this one works with a hosted account through the portal.
- A file is held in memory while it is saved, so very large downloads are not
  practical yet. Uploads read one 64 MiB part at a time.
- Files cannot be deleted from the app, since the device API has no delete.
- Only Linux has been built and run.

## Found while building it

- On Linux and Windows, nanoui's HTTP client sends `GET` in place of `PUT` or
  `DELETE` to a server without HTTP/2. The storage endpoint is one, so parts
  are sent with Zig's `std.http.Client` on a thread.
- One memory bug reached a real run: strings parsed from an answer pointed
  into a buffer the client reuses. It showed as a failed large upload, only
  when another request came first. Rust would have refused to compile it.

## Measured on Linux x86-64, 20 Nov 2026

These figures are for the first port, a copy of the Rust app's mount screen,
on one machine with no GPU. Both apps drew through Mesa's software renderer
on a virtual display. Sizes are stripped release binaries.

| | Rust + egui | Zig + nanoui (ReleaseFast) |
| --- | ---: | ---: |
| Binary | 11.0 MB | 2.1 MB (1.9 MB ReleaseSafe, 1.2 MB ReleaseSmall) |
| Launch to window, median of 7 | 61 ms | 779 ms |
| Memory when idle (PSS) | 60 MB | 136 MB |
| CPU over 30 s idle | 10 ms | 0 ms |
| CPU over 30 s mounted | 0 ms | 0 ms |
| Click to mounted, warm | 256 to 454 ms | 382 to 438 ms |

The redesigned app is 3.5 MB stripped, of which 0.5 MB is the Geist fonts. It
has not been benchmarked against an equivalent Rust app, because there is none.
