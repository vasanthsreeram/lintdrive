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

These figures are for the first port, a copy of the Rust app's mount screen
in the same 550 by 450 window, on one machine with no GPU. Both apps drew
through Mesa's software renderer on Xvfb. Launch times run from fork to the
first frame with drawn pixels, timed by an X client listening for the
window's map and DAMAGE events. Each is the median of 15 launches,
interleaved in random order. Sizes are stripped release binaries.

| | Rust + egui | Zig + nanoui | Zig + nanoui, GL off |
| --- | ---: | ---: | ---: |
| First frame, headless server | 73 ms | 681 ms | |
| First frame, session bus answering | 70 ms | 172 ms | 112 ms |
| First frame, cold shader cache | 113 ms | 807 ms | 113 ms |
| Memory when idle (PSS) | 61 MB | 141 MB | 69 MB |
| CPU over 30 s idle | 0 ms | 0 ms | |
| Binary | 11.0 MB | 2.1 MB | 2.1 MB |

- **Headless server.** GTK waits about half a second for desktop services on
  a session bus that has none of them running. `DBUS_SESSION_BUS_ADDRESS=disabled:`
  stands in for a desktop where they answer. egui does not use GTK.
- **Two GL stacks.** GTK starts EGL and then GLX, loads about 45 shaders for
  its own renderer, and nanoui then sets up its own GL. The window stays blank
  for about 50 ms after it maps. egui draws within 4 ms of mapping.
- **Cold shader cache.** `MESA_SHADER_CACHE_DISABLE=true` stands for a first
  launch or a driver update.
- **GL off** is `GSK_RENDERER=cairo NANOUI_RENDERER=cpu`. The window was
  pixel-identical to the default. Memory falls because the extra 76 MB of
  heap belongs to the GL renderers. Scrolling long lists was not tested.
- An earlier version of this table reported 779 ms. That harness polled
  `xwininfo`, which costs 28 ms a poll, and stopped at the window mapping
  rather than the first drawn frame.

On a Mac mini, where nanoui does not go through GTK, the Zig build started in
113.5 ms against 122.5 ms and used 61.9 MiB against 75.8 MiB
([wrapper benchmark](../../docs/wrapper-cache-benchmark.md#native-desktop-on-the-mac-mini)).

The redesigned app is 3.5 MB stripped, of which 0.5 MB is the Geist fonts.
With the session bus answering it drew its first frame in 174 ms and used
154 MB, against 151 ms and 137 MB for nanoui's own counter example. There is
no equivalent Rust app to compare it with.
