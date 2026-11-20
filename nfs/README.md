# Mounting LintDrive over NFS (no macFUSE)

macOS can only mount a FUSE filesystem after the person installs macFUSE, a
kernel extension that needs a reboot and a security approval. macOS has its
own NFS client, so a program on the same computer can serve the drive over
NFS on `127.0.0.1` and macOS mounts it without root. FlashDrive works this way.

`lintdrive-juicefs` is JuiceFS 1.4.2 with one added command, `nfs`, that serves
a volume over NFSv3 from the JuiceFS library itself. It replaces an earlier
prototype that chained JuiceFS's S3 gateway and `rclone serve nfs`.

```sh
nfs/build.sh                       # Go 1.25+ and a C compiler; writes nfs/lintdrive-juicefs
nfs/lintdrive-juicefs nfs META-URL 127.0.0.1:19003 --cache-dir ~/.cache/lintdrive
mkdir -p ~/LintDrive
mount_nfs -o port=19003,mountport=19003,tcp,vers=3,nolocks,locallocks,actimeo=1 127.0.0.1:/ ~/LintDrive
```

The server has no authentication. It must listen on `127.0.0.1` only.

## How it works

`build.sh` clones JuiceFS 1.4.2, copies `lintdrive_nfs_cmd.go` and
`lintdrive_nfs_fs.go` into its `cmd` package, registers the command and builds.
The command sets up the volume the way `juicefs webdav` and `juicefs gateway`
do and serves it with [go-nfs](https://github.com/willscott/go-nfs) 0.0.4, the
NFS library `rclone serve nfs` also uses.

go-nfs opens and closes the file for every READ and WRITE call. Against
JuiceFS that would flush and upload a separate object for every WRITE call,
since macOS sends tens of KiB at a time. The adapter handles writes this way:

- **Writes.** Writes to a file share one open handle. JuiceFS uploads each
  full 4 MiB block as it fills; the rest is flushed when the file has been idle
  for `--write-flush-delay` (default 1 s), before anything else touches the
  file (a read, rename, removal, truncation or attribute change), and when the
  server receives SIGTERM, SIGINT or SIGHUP. Writes are acknowledged before
  that flush, so if the server process is killed outright, up to the last
  second of writes to a file can be lost. `--write-flush-delay=0` flushes every
  WRITE call.
- **Reads.** Each READ call opens the file again. Reusing read handles was
  tried and dropped: it saved nothing once each reuse checked that the file had
  not been replaced, and without that check macOS kept an old copy of a file
  another device had edited.
- **Sizes.** A file with buffered writes reports the length it will have once
  flushed, so its size never shrinks while it is being written.
- **File IDs.** NFS file IDs are JuiceFS inode numbers.

Mount with `actimeo=1`. macOS's default attribute cache shows another
device's changes after about 5 s; `actimeo=1` brings that to about 1 s
without slowing warm reads, and `actimeo=0` makes warm reads about 40 times
slower.

## Measured on a Mac mini, 20 Nov 2026

All four mounts served the same JuiceFS volume (SQLite metadata, objects on
the Mac's own disk) on a Mac mini (M-series, macOS 15.5), mounted with
`actimeo=1`. FlashDrive's numbers come from its own mount of the same 472
files. Warm figures are the median of 30 runs; first-search and first-read are
the median of 3 fresh starts of the server and mount.

| | Mac SSD | FlashDrive | rclone chain | LintDrive NFS, flush every write | **LintDrive NFS** |
| --- | ---: | ---: | ---: | ---: | ---: |
| Warm text search, 224 files | 3.6 ms | 4.9 ms | 4.4 ms | 4.6 ms | **4.5 ms** |
| Warm open and close, 224 files | 1.6 ms | 2.7 ms | 2.3 ms | 2.3 ms | **2.3 ms** |
| Warm walk, 472 files | 2.2 ms | 2.4 ms | 2.3 ms | 2.2 ms | **2.2 ms** |
| First search after mounting | | | 319 ms | 96 ms | **99 ms** |
| First read of a 100 MB file | | | 1,124 ms | 333 ms | **334 ms** |
| Write and fsync 100 MB | | | 454 ms | 977 ms | **259 ms** |
| Copy 472 files | | | 855 ms | 1,342 ms | **1,145 ms** |
| Another device's new file appears | | | 1.6 s | | **0.93 s** |
| Another device's edit appears | | | 1.9 s | | **0.93 s** |

- Warm reads are within 1 ms of the SSD and slightly ahead of FlashDrive. The
  gap to the SSD is macOS's NFS client, which costs about 3 µs per file opened
  before any request reaches the server; no mount option tried
  (`rdirplus`, `nonegnamecache`, read sizes, readahead) changed it.
- Cold reads are 3 times faster than the rclone chain, which went through
  rclone and an HTTP gateway for every file.
- rclone copies small files faster because its cache acknowledges each file on
  the Mac's disk and uploads it later. This server writes each new file
  through JuiceFS before answering.
- The rclone chain's visibility figures are from an earlier run on the same
  day. Every copy and write above was read back and compared.
- `bench/compare.py` produces this table.

## Safety checks

`bench/safety.py` runs against a mounted server. On 20 Nov it passed all of:
a 64 MB write read back identical at once; the size right after writing;
rename and delete straight after writing; a file's size never shrinking during
a long write; four writers to disjoint ranges of one file; overwrite then read.
Separately, a file flushed before SIGTERM and a file written just before
SIGTERM both read back identical after a restart.

## What is not done

- Tested on macOS 15.5 against local storage only. Behaviour against R2 and
  Postgres on HQC1 has not been measured.
- The desktop app does not start the server or mount the drive yet.
- There is no NFS locking (`nolocks,locallocks`): locks are per computer.
- Hard links, special files and extended attributes are not supported.
