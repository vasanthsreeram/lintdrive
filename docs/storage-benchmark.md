# LintDrive storage benchmark

The tests used a 161,393,408-byte public model and 472 source files from public repositories totaling 32,347,956 bytes. Content checksums matched where reported. LintDrive used the same JuiceFS and Postgres setup on HQC1 with either local disk or Cloudflare R2 for objects. FlashDrive's macOS CLI and its NFS mount ran on the Mac mini. No USB drive was attached.

## Cached mounts on Postgres and R2

This run tested the mount settings the desktop app now uses by default. Each profile had a writer mount and a second, independent mount on HQC1, with PostgreSQL 15 metadata on a local socket, Cloudflare R2 objects, JuiceFS 1.4.2 and a 1 GiB local block cache for each mount. The second mount started with an empty block cache. Walks and searches are the median of 30 warm samples. Large-file results are the median of three.

| Operation | HQC1 local disk | Caching off | Default caching | Default caching and background uploads |
| --- | ---: | ---: | ---: | ---: |
| Warm walk using directory entry types | 3.6 ms | 75.5 ms | 5.1 ms | 4.1 ms |
| Warm recursive walk | 16.1 ms | 177.4 ms | 18.3 ms | 14.4 ms |
| Warm text search of 224 files | 4.9 ms | 39.8 ms | 14.5 ms | 12.8 ms |
| First text search on the second mount | — | 36.9 s | 36.6 s | 35.0 s |
| Copy and flush 472 source files | — | 199.4 s | 187.7 s | 3.8 s |
| Same copy, verified on the second mount | — | 310.1 s | 300.8 s | 115.6 s |
| Write and flush 161 MB | — | 1.54 s | 1.76 s | 0.25 s |
| First read of 161 MB on the second mount | — | 3.63 s | 3.00 s | 4.85 s |
| Repeat read of 161 MB | — | 0.40 s | 0.40 s | 0.38 s |
| New file appears in a listing on the second mount | — | 1.6 ms | 642 ms | not measured |

Default caching is `--open-cache=1s --readdir-cache --skip-dir-mtime=0s`. It made the warm walk 15 times as fast as an uncached mount and left it 1.5 ms behind the local disk. Writes and first reads are unchanged, since those still go to R2. The first search reads each of the 224 files from R2 one at a time.

The listing test warmed the second mount's listing, wrote a file on the first mount, and then polled only the listing. With default caching all ten files appeared, in 605 to 706 ms. No sample reached the 60-second limit. An earlier test on SQLite metadata had seen a cached listing miss a new file for five seconds. This run did not reproduce that with both mounts using the default settings.

Background uploads add `--writeback` to the writer. JuiceFS then acknowledges a write once it is on the local disk and uploads it afterwards. The 472-file copy returned in 3.8 s and all files read back correctly from the second mount 115.6 s after the copy started. Most of that time was the second mount's own first read. The 161 MB file read back correctly from the second mount 3.6 to 5.9 s after the write started. A file that has not finished uploading is lost if the writing machine fails, so the desktop app leaves this setting off unless you select it.

### FlashDrive read times with the same walker

The earlier FlashDrive listing used the recursive walk. We reran the same three operations on the Mac mini, on the FlashDrive mount that had written the files.

| Warm operation | Mac mini SSD | FlashDrive writing mount | LintDrive default caching on HQC1 |
| --- | ---: | ---: | ---: |
| Walk using directory entry types | 3.4 ms | 3.1 ms | 5.1 ms |
| Recursive walk | 27.1 ms | 18.0 ms | 18.3 ms |
| Text search of 224 files | 4.2 ms | 4.8 ms | 14.5 ms |

FlashDrive's first search on that mount took 41.4 s. The hosts and operating systems differ, so compare each mount with its own local disk. Both mounts walk a warm repository at close to local speed. FlashDrive's warm search is about 10 ms faster.

When this rerun started, three hours after the original FlashDrive copy, its writing mount still reported 429 of the 472 files waiting to upload, with the message "The upload is retained and waiting for write access". Its second mount showed 99 of the 472 files. We did not establish the cause, and the CLI could not read its saved session from an SSH shell. FlashDrive's 12.9 s copy time therefore covers local acknowledgement only in our run.

## Network transfer from the Mac mini

The LintDrive client used the portal over an SSH tunnel on Tailscale. Each result is the median of three runs. The FlashDrive CLI result is one verified upload and download. The clients, routes and acknowledgement semantics differ.

| Route | Upload | Download |
| --- | ---: | ---: |
| LintDrive, HQC1 disk over Tailscale | 1.84 s | 1.48 s |
| LintDrive, JuiceFS and R2 over Tailscale | 3.49 s | 3.93 s |
| FlashDrive CLI | 110.11 s | 20.21 s |

FlashDrive's single CLI run took 31.5 times as long to upload and 5.1 times as long to download as the median for the R2-backed LintDrive portal. A separate diagnostic run using the Cloudflare CLI directly from HQC1 took 11.64 s up and 5.35 s down. That diagnostic measures object storage access alone. The R2-backed LintDrive portal was tested over Tailscale. Public HTTPS through the production ingress was outside this transfer comparison.

## Filesystem workloads

The LintDrive mounts in this section ran with the local block cache turned off (`--cache-size 0`), so every read of file contents went to R2. [Cached mounts on Postgres and R2](#cached-mounts-on-postgres-and-r2) repeats the read tests with the cache on. Each LintDrive observer used a separate HQC1 mount. FlashDrive's numbers below use the writing mount and include local acknowledgements and cached data. Its separate read-only mount did see the earlier workload folder, then missed a fresh folder during a 120-second observation window. A remote API listing showed the earlier workload folder with a subfolder and no direct files at the time of inspection. Consequently the FlashDrive numbers below establish application responsiveness at the writing mount. Cross-client visibility and remote write completion remain unmeasured.

| Operation | LintDrive disk | LintDrive R2 | FlashDrive same-mount |
| --- | ---: | ---: | ---: |
| Copy and flush 472 source files | 3.91 s | 173.20 s | 12.90 s |
| Recursive listing, median / p95 | 180 / 263 ms | 184 / 220 ms | 18 / 19 ms |
| First small read, median / p95 | 0.55 / 0.67 ms | 167 / 251 ms | 0.10 / 1.95 ms |
| Source-text search | 0.110 s | 42.78 s | 0.018 s |
| Git status with an external index, median | 89 ms | 123 ms | 9 ms |
| Rename, median / p95 | 4.52 / 513 ms | 4.31 / 349 ms | 4.12 / 4.99 ms |
| Write and flush 161 MB, median | 0.131 s | 2.00 s | 29.68 s |
| First large read and checksum, median | 0.50 s | 2.69 s | 0.27 s |
| Repeat large read and checksum, median | 0.39 s | 0.41 s | 0.10 s |
| Resume a killed writer using the flushed 1 MiB prefix, then verify 8 MiB | 0.21 s | 1.55 s | 0.09 s |

Search matched 27 files on each mount. Listing and rename each had 20 samples. Small reads had 30, Git status had five, and large transfers had three. Copy, search, and killed-writer recovery had one run per path.

### Parallel file writes

Each worker wrote and flushed one 1 MiB file. The observer read and verified the files afterwards. These are aggregate write rates from one run at each concurrency level.

| Workers | LintDrive disk | LintDrive R2 | FlashDrive same-mount |
| --- | ---: | ---: | ---: |
| 1 | 71.0 MB/s | 3.0 MB/s | 39.5 MB/s |
| 4 | 160.5 MB/s | 7.1 MB/s | 41.3 MB/s |
| 16 | 14.0 MB/s | 28.5 MB/s | 40.3 MB/s |

All three paths returned matching bytes for each completed write. One local-disk run slowed sharply at 16 workers. More samples are needed to establish whether that behavior repeats.

## Cross-host visibility and recovery

An HQC1 writer created and edited files on its write mount. A Mac mini reader polled the LintDrive portal on Tailscale, which read through a separate HQC1 mount. Times include the remote write and 50 ms polling cadence. Each operation had 20 samples per backend.

| Operation | LintDrive disk median / p95 | LintDrive R2 median / p95 |
| --- | ---: | ---: |
| New file becomes readable to the Mac | 70 / 75 ms | 605 / 683 ms |
| Edited bytes become readable to the Mac | 70 / 72 ms | 567 / 639 ms |

The R2 reader retried 20 incomplete HTTP responses while the underlying files were being overwritten in place. All 40 observations eventually returned the expected bytes. A dropped HTTP upload hid the partially received object on both backends. A fresh 8 MiB retry and checksum took 0.26 s on disk and 1.61 s on R2. These retry timings start after the failed connection closes. They do not measure Tailscale relaying or reconnection after a network outage.

## Local read caching on HQC1

An A/B test used three fresh JuiceFS mounts on HQC1 with SQLite metadata, a local object store, and a separate disk cache for each mount. The writer copied the same 472 files once. One reader used standard mount settings and the other used the desktop app's **Cache repeated reads** settings. Search checked the same 224 text files and verified all 27 matches.

| Operation | Standard | Cache repeated reads |
| --- | ---: | ---: |
| First recursive listing | 136.28 ms | 97.35 ms |
| Warm recursive listing, median of 20 | 107.08 ms | 12.74 ms |
| First text search | 73.36 ms | 64.83 ms |
| Warm text search, median of 20 | 31.22 ms | 13.04 ms |
| One edit from another mount became readable | 0.52 ms | 345.43 ms |

The repeat results measure a warm working set on this Linux host. This run used local object storage and did not exercise macOS or R2. The edit timings illustrate the consistency trade-off for a short metadata cache. They are single observations, not a latency distribution. Write-behind was disabled on both mounts.
