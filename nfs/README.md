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
mount_nfs -o port=19003,mountport=19003,tcp,vers=3,nolocks,locallocks,actimeo=1,rsize=1048576,wsize=1048576 127.0.0.1:/ ~/LintDrive
```

The NFS server has no authentication. It must listen on `127.0.0.1` only.

Add `--local-first ~/.lintdrive/local` to answer changes from a folder on this
computer and upload them in the background, with a crash-safe journal,
offline writes and conflict copies. See [local-first mode](../docs/local-first.md).
`nfs/localfirst_test/run.sh` runs its unit tests without building JuiceFS.

## How it works

`build.sh` clones JuiceFS 1.4.2, copies `lintdrive_nfs_cmd.go` and
`lintdrive_nfs_fs.go` into its `cmd` package, registers the command and builds.
The command sets up the volume the way `juicefs webdav` and `juicefs gateway`
do and serves it with [go-nfs](https://github.com/willscott/go-nfs) 0.0.4, the
NFS library `rclone serve nfs` also uses.

`build.sh` also patches its copy of go-nfs in three ways:

- **Durable fsync.** go-nfs answered every WRITE as already stored
  (`FILE_SYNC`) and ignored COMMIT, while the adapter still held the data in
  memory, so `fsync()` and `close()` returned before anything was stored and a
  killed server lost them. WRITE now answers `UNSTABLE` and COMMIT, which macOS
  sends for `fsync()` and `close()`, flushes the file. A file that was fsynced
  or closed survives `kill -9` of the server.
- **Concurrent requests.** macOS sends all of a mount's requests over one TCP
  connection and go-nfs answered them one at a time, so one slow call held up
  every other file operation on the mount. Up to 64 requests per connection
  now run at once.
- **Fewer metadata calls.** A CREATE uses the requested mode rather than 0666
  and a CHMOD after, and its size-0 attribute no longer truncates the new file.

go-nfs opens and closes the file for every READ and WRITE call. Against
JuiceFS that would flush and upload a separate object for every WRITE call.
The adapter handles writes this way:

- **Writes.** Writes to a file share one open handle, which a newly created
  file starts with. JuiceFS uploads each full 4 MiB block as it fills; the
  rest is flushed on COMMIT, when the file has been idle for
  `--write-flush-delay` (default 1 s), before anything else touches the file
  (a read, rename, removal, truncation or attribute change), and when the
  server receives SIGTERM, SIGINT or SIGHUP. Data written without a later
  `fsync()` or `close()` can be lost if the server is killed outright, as on a
  local disk. Stats of a file with buffered writes are answered from its open
  handle, without a metadata lookup.
- **Lookups.** The command's file entry cache defaults to 1 s, like the
  directory and attribute caches. With metadata in a remote database, every
  uncached name lookup is a network round trip.
- **Reads.** Each READ call opens the file again. Reusing read handles was
  tried and dropped: it saved nothing once each reuse checked that the file had
  not been replaced, and without that check macOS kept an old copy of a file
  another device had edited.
- **Sizes.** A file with buffered writes reports the length it will have once
  flushed, so its size never shrinks while it is being written.
- **File IDs.** NFS file IDs are JuiceFS inode numbers.

Mount with `rsize=1048576,wsize=1048576`; macOS otherwise reads and writes
32 KiB per call, and each call costs at least one metadata round trip. Mount
with `actimeo=1`. macOS's default attribute cache shows another
device's changes after about 5 s; `actimeo=1` brings that to about 1 s
without slowing warm reads, and `actimeo=0` makes warm reads about 40 times
slower.

## Metadata server (one request per operation)

With Postgres metadata, JuiceFS sends each file operation as 16-45 separate
SQL statements, each a network round trip from the Mac. `meta-serve` runs
JuiceFS's own SQL engine next to the database, and the client uses the
`ldrpc://` metadata URL, which sends each engine call (create, rename,
unlink, write commit, lookup, ...) as one request:

```sh
# next to Postgres (HQC1)
lintdrive-juicefs meta-serve --tls-cert cert.pem --tls-key key.pem --account operator \
  "postgres://USER@/DB?host=/run/postgresql" 0.0.0.0:17460
# on the Mac: the device token from `lintdrive-connect connect`, never in arguments
lintdrive-connect connect -- lintdrive-juicefs nfs ldrpc://meta.example:17460 127.0.0.1:19003 --no-bgjob ...
```

- The transaction runs on the server and commits before the reply, so an
  operation still returns only once its metadata is durable.
- The client keeps JuiceFS's client-side logic (caches, open files,
  directory statistics). It also keeps what its own changes returned, and a
  lookup it cannot answer fetches the whole directory with attributes in the
  same request (up to 4096 entries).
- **Change notices.** Each client keeps a watch request open on the server,
  which queues every change (a directory's entries, an inode's attributes)
  for the other clients and answers at once. While notices arrive the client
  keeps entries, attributes and listings for 10 s and answers lookups of
  missing names (macOS makes several per create, rename and delete) from
  its listings, so repeated work is answered on the Mac and another
  device's change still reaches it within one round trip. A reply that
  started before an applied notice is not cached. If the watch breaks, the
  client drops its cache and falls back to 250 ms listings, which answer
  missing names only for AppleDouble (`._name`) lookups.
  `LDRPC_NO_WATCH=1` turns notices off. Only changes made through the
  server are announced: anything that writes the database directly must
  not be used alongside long-lived clients.
- The server keeps no client state beyond the notice queues: each request
  carries the client's session and, for removals, the files it has open, so
  a file removed while open keeps its data until it is closed. Restarting
  the server fails the requests in flight and empties the clients' caches.
- The server deletes removed files' data and runs the volume's background
  jobs, so it needs the object store; clients mount with `--no-bgjob`.
- **Sign-in.** Every connection is TLS 1.3 and signs in before any request
  is read: the client sends its LintDrive device session token
  (`LINTDRIVE_SESSION_TOKEN`, which `lintdrive-connect connect -- COMMAND`
  sets), and `meta-serve` asks the portal (`--portal`, default
  `http://127.0.0.1:8787`, route `GET /api/device/identity`) whose token it
  is. Only tokens of the account that owns the volume (`--account`, or
  `operator` for operator devices) are accepted; no, unknown, expired or
  revoked tokens, other accounts' tokens and plaintext connections are
  refused. Each open connection is checked again every `--auth-recheck`
  (15 s; answers are cached as long), so a revoked device is cut off within
  about 30 s. `meta-serve` will not start without `--tls-cert`, `--tls-key`
  and `--account`. Clients check the certificate against the system roots,
  or `LDRPC_CA_FILE`; `LDRPC_SERVER_NAME` overrides the name checked.
- **Timeouts.** A request without a reply in `LDRPC_CALL_TIMEOUT` (30 s)
  fails with EIO and the client reconnects, so a dead link cannot hold the
  mount or the local-first upload queue for the many minutes TCP takes to
  give up.
- Object store keys are part of the volume's settings, which every signed-in
  client loads; a device token therefore also gives that device the object
  store keys.
- Not supported through the server: ACLs, quotas (not enforced), locks across
  computers (the mount uses `nolocks,locallocks`), `copy_file_range`, and
  admin commands (`dump`, `load`, `gc`, `fsck`): run those against the
  database.
- `build.sh` patches three spots in JuiceFS's SQL engine so it checks the
  requesting client's open files and session instead of the server's own.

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
- These figures predate durable fsync. The 259 ms write and the copy times
  returned before the data was stored; with SQLite and a local object store
  that gap was small. Measurements against remote Postgres metadata and a
  remote object store, with durable fsync, are in
  [the storage benchmark](../docs/storage-benchmark.md).

## Safety checks

`bench/safety.py` runs against a mounted server. On 20 Nov it passed all of:
a 64 MB write read back identical at once; the size right after writing;
rename and delete straight after writing; a file's size never shrinking during
a long write; four writers to disjoint ranges of one file; overwrite then read.
Separately, a file flushed before SIGTERM and a file written just before
SIGTERM both read back identical after a restart.

## What is not done

- Measured against Postgres on HQC1 and an S3 object store on HQC1, not yet
  against R2 (see the storage benchmark).
- The desktop app does not start the server or mount the drive yet.
- There is no NFS locking (`nolocks,locallocks`): locks are per computer.
- Hard links, special files and extended attributes are not supported.
