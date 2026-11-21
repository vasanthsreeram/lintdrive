# Local-first mode for the mounted drive

`lintdrive-juicefs nfs --local-first DIR` answers file changes from a folder on
this computer and sends them to the shared volume in the background. Without
the flag the server behaves as before: every create, rename, delete and close
waits for the metadata database (Postgres on HQC1).

## Why

The 20 Nov same-Mac benchmark lost 11 rows to FlashDrive on small-file
metadata work. Each create, rename or delete is 15 to 45 SQL statements and
one to six transactions against Postgres on HQC1 (`benchmark-nvme`
evidence). Moving Postgres to NVMe did not change the result; a client in the
EU (167 to 247 ms from HQC1) would be slower still. FlashDrive acknowledges
on the Mac and uploads later. Local-first does the same, but keeps every
acknowledged change in a journal until it is on the shared volume.

## Where it sits

```
macOS NFS client -> go-nfs -> localFirst (this mode) -> jfsBilly -> JuiceFS -> Postgres + object store
                                  |
                                  +-- DIR/upper    this computer's copy of what it wrote
                                  +-- DIR/journal  changes not yet on the shared volume
                                  +-- DIR/state.json, DIR/status.json
```

`localFirst` (`nfs/lintdrive_nfs_localfirst.go`) is a billy filesystem that
go-nfs serves instead of `jfsBilly`. It is an overlay, like Linux overlayfs:

- **Upper**: a plain directory on the Mac's disk holding every file created or
  changed here, plus directories made here. Reads, stats and writes of these
  files are local system calls.
- **Lower**: the shared volume through `jfsBilly`. Its directory listings are
  cached, so lookups and stats of shared files do not wait for Postgres
  either. Listings used in the last 5 s are re-read every second, others
  every 5 s, at most 4 at a time (read-ahead, below, at most 16); a listing not re-read for 10 s is read
  again when used. Another device's changes show within about 1 to 2 s in a
  directory in use, as with the 1 s caches of the default mode. Fetching a
  listing also reads the listings below it ahead (up to 256 directories, 16 at a
  time), so a first walk of a shared tree finds most listings already here.
- **Merged view**: upper wins; a name deleted here is hidden by a whiteout
  until the delete reaches the shared volume; a directory made here hides
  whatever the shared volume has under that name until its creation is
  uploaded.

Changing a file that exists only on the shared volume first copies it into
upper (copy-up). Files above 64 MiB and directories that already exist on the
shared volume are renamed on the shared volume directly, after the queue
drains, because copying them would cost more than the round trip; such
renames need the shared volume online.

Simpler options considered: JuiceFS `--writeback` defers only object
uploads, not metadata, so it does not help these rows (measured: background
uploads still lose 11). A local SQLite JuiceFS volume replicated to Postgres
would need two-way metadata replication. The folder-sync engine in
`crates/sync` (PR #9) uploads through the portal API, not the mounted
volume, so only its conflict rule is reused.

## Directory times

macOS keeps a directory's cached names and listing for as long as the
directory's time is unchanged, so the time reported must change whenever the
entries served change, and must never be newer than them:

- A directory held here reports the later of its local and shared times.
- A shared directory's time comes from its own cached listing, read just
  before its entries, not from its parent's listing.
- go-nfs reads a directory's attributes after its entries; the attributes
  read before the entries are pinned for 200 ms so a refresh in between cannot
  pair old entries with a new time.
- JuiceFS does not update a directory's time within 100 ms of its last update
  (`--skip-dir-mtime`), so a burst of uploads can end with the time it had
  mid-burst. When a refresh sees a listing's entries change, the time reported
  moves to the moment it saw the change.

Without these, a second client missed a few of 472 copied files in about one
run in three, indefinitely.

## NFS file handles and IDs

go-nfs's caching handler already gives out handles by path (a UUID per path),
so a handle needs no server-assigned inode. File IDs are the upper file's
inode with the top bit set, or the JuiceFS inode for files held only on the
shared volume, so the two never collide. A file's ID changes when another
device replaces it, as it already does in the default mode when a file is
replaced by a rename.

## Journal

`DIR/journal` is one JSON record per line:

| op | meaning | uploaded as |
| --- | --- | --- |
| `put P` | P (a file or symlink) changed here; recorded the first time it changes after an upload | upload the current upper copy to a temporary name beside P, then rename over P |
| `mkdir P` | directory made here | mkdir |
| `rm P` | P deleted here | delete, unless another device changed it |
| `mv P T` | rename here | rename, then upload anything under T still not uploaded |

Each record carries the version (inode, size, mtime) of the shared copy it was
made against. A record is written and fsynced before the NFS reply, so an
acknowledged change survives `kill -9` of the server and a restart of macOS.
Concurrent requests share one fsync. File content is not in the journal: it
is the upper copy, which COMMIT (sent by macOS for `fsync()` and `close()`)
fsyncs. The fsync is plain `fsync`, not `F_FULLFSYNC`; like SQLite's default
on macOS, it survives a crash or reboot but not a power cut that loses the
SSD's own write cache.

On restart the server reads `state.json` (the in-memory state as of the last
uploaded batch), replays the effect of later records on that state, drops a
torn final record (it was never acknowledged), and queues every record not yet
uploaded. Once the queue is empty the journal is truncated.

## Order

The background sync applies records in journal order. Runs of `put` and
`mkdir` on distinct paths go together: directories first, then up to 16
uploads at once. An upload waits until its file has had no changes for 300 ms
(10 s at most), so a file still being written is sent once. A `put` is skipped when a later `rm` or `mv` of the same path
is queued, because the upper copy then belongs to the later name or to a new
file of the same name, whose own record uploads it. After a rename the sync
walks the new name and uploads anything recorded under the old name that
never got there. Re-applying a record after a crash is harmless: mkdir and
delete ignore "already done", and an upload whose content is already there is
recognised by comparing the bytes. Versions this process uploaded are
remembered by inode (which a rename keeps), so a later upload or rename over
one of them is not taken for another device's change.

## Conflicts

Same rule as folder sync (`crates/sync/src/plan.rs`), never losing either side:

- **Changed on both sides**: if the shared copy is not the version this
  computer last saw, the other device's version stays at the name and this
  computer's is saved beside it as `name (from DEVICE).ext`. The local view
  shows both.
- **Created on both sides**: same as above.
- **Deleted here, changed there**: the other device's version is kept and
  reappears here.
- **Directory deleted here, files added there**: the directory and the new
  files are kept.
- **Renamed onto a name another device just created**: this computer's file
  goes to `name (from DEVICE).ext`.

`--device-name` sets DEVICE (default: host name). Conflicts are logged and
counted in `status.json`.

## Offline

If the shared volume does not answer, uploads stop and retry with backoff (up
to 5 s); writes, renames and deletes of local copies, and lookups served from
cached listings, carry on. A listing that is not cached waits up to 10 s
(far clients need several round trips per listing) and then fails; for the
next 5 s uncached listings fail at once. Reading a shared file that was never copied here needs the shared
volume. On reconnect the queue uploads in order.

With the metadata server (`ldrpc://`, see [nfs/README.md](../nfs/README.md#metadata-server-one-request-per-operation)),
an upload request whose reply never arrives fails after `LDRPC_CALL_TIMEOUT`
(30 s) and the connection is dialled again, so the queue carries on after a
dead link. With Postgres as the metadata URL there is no per-query timeout:
a lost reply holds the queue until TCP gives up.

## Status for the desktop app

`DIR/status.json`, rewritten every second:

```json
{"pending": 12, "oldest_pending_seconds": 3.4, "online": true, "conflicts": 0,
 "last_sync": "2026-11-21T00:10:02.1+08:00", "updated": "..."}
```

`pending` is the number of journal records not yet on the shared volume (the
"N changes not yet uploaded" line); `oldest_pending_seconds` is the age of the
oldest one. `online` is false when the last upload or listing failed, or when the
shared volume has not answered for 3 s (a metadata server that stops
answering leaves calls waiting rather than failing).

## Disk cost

Upper holds a full copy of every file written or changed on this computer
(they stay as a local cache after upload and are dropped when another device
changes them), plus the journal (about 150 bytes per pending change) and
`state.json` (about 100 bytes per file held here). JuiceFS's own block cache is
separate. There is no eviction of clean copies by size yet.

## What it does not do yet

- Directory attributes (mode, times) stay local; file mode and mtime upload.
- Hard links and special files are not supported, as in the default mode.
- No size limit or eviction for clean copies in upper.
- A server killed between changing the upper copy and writing the journal
  record (a few microseconds, before the reply) can leave that one change
  local only; the NFS client then retries the call and gets an error.
- Renaming a directory that already exists on the shared volume needs the
  shared volume online and waits for the queue to drain.
