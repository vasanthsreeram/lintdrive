# LintDrive storage benchmark

The tests used a 161,393,408-byte public model and 472 source files from public repositories totaling 32,347,956 bytes. Content checksums matched where reported. LintDrive used the same JuiceFS and Postgres setup on HQC1 with either local disk or Cloudflare R2 for objects. FlashDrive's macOS CLI and its NFS mount ran on the Mac mini. No USB drive was attached.

## Network transfer from the Mac mini

The LintDrive client used the portal over an SSH tunnel on Tailscale. Each result is the median of three runs. The FlashDrive CLI result is one verified upload and download. The clients, routes and acknowledgement semantics differ.

| Route | Upload | Download |
| --- | ---: | ---: |
| LintDrive, HQC1 disk over Tailscale | 1.84 s | 1.48 s |
| LintDrive, JuiceFS and R2 over Tailscale | 3.49 s | 3.93 s |
| FlashDrive CLI | 110.11 s | 20.21 s |

FlashDrive's single CLI run took 31.5 times as long to upload and 5.1 times as long to download as the median for the R2-backed LintDrive portal. A separate diagnostic run using the Cloudflare CLI directly from HQC1 took 11.64 s up and 5.35 s down. That diagnostic measures object storage access alone. The R2-backed LintDrive portal was tested over Tailscale. Public HTTPS through the production ingress was outside this transfer comparison.

## Filesystem workloads

Each LintDrive observer used a separate HQC1 mount. FlashDrive's numbers below use the writing mount and include local acknowledgements and cached data. Its separate read-only mount did see the earlier workload folder, then missed a fresh folder during a 120-second observation window. A remote API listing showed the earlier workload folder with a subfolder and no direct files at the time of inspection. Consequently the FlashDrive numbers below establish application responsiveness at the writing mount. Cross-client visibility and remote write completion remain unmeasured.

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
