# LintDrive storage benchmark

## Metadata server: one request per operation (21 Nov 2026)

The NVMe rerun below showed LintDrive's remaining losses came from 16-45 sequential Postgres statements per file operation, each a ~1 ms round trip from the Mac. This run moves JuiceFS's SQL engine next to Postgres (`lintdrive-juicefs meta-serve`, see `nfs/README.md`) and has the Mac's NFS server send each metadata call as one request (`ldrpc://`), with a client cache kept coherent by the server's change notices. Every operation still returns only after its metadata commits on HQC1. Same Mac mini, datasets, mount options and FlashDrive results as below; a fresh throwaway PostgreSQL 15 cluster on HQC1's NVMe (`synchronous_commit` on, `fsync` on), objects in versitygw on the same NVMe, both reached through an SSH tunnel. JuiceFS's Redis engine (AOF, `appendfsync always`) was measured too.

### Round trips per file operation

Counted with `bench/latency-proxy.py ... COUNT_FILE` and `bench/rt-probe.py` (each operation alone after 0.3 s idle; the metadata-server columns were probed with 20 ms added):

| Operation | Postgres direct | Redis | Metadata server, notices off | Metadata server |
| --- | ---: | ---: | ---: | ---: |
| create, write 4 KiB, close | 24 | 15 | 5 | 2 |
| create, write 4 KiB, fsync | 24 | 17 | 5 | 3 |
| rename | 20 | 15 | 5 | 2 |
| editor save (temp file, fsync, rename) | 49 | 29 | 6 | 4 |
| mkdir | 23 | 18 | 4 | 2 |
| unlink | 16 | 10 | 4 | 2 |
| stat after the caches expire | 4 | 3 | 3 | 1 |
| write 1 MiB, fsync | 24 | 17 | 5 | 3 |

A create is two requests: the create, then the data commit when the file is closed or fsynced. In back-to-back runs at 200 ms (below), rename, unlink and mkdir took one round trip each.

### Scorecard

**Verdict: the metadata server cut LintDrive's losses to FlashDrive from 14 to 8 with durable acknowledgement (two runs, 8 each), but did not reach parity.** It now beats FlashDrive copying 472 files (9.2-9.5 s against 13.0 s) and with 16 parallel writers, ties rename (5.7-6.0 ms against 4.1), `git clone` (8.0 s in one run, 11.2 s in the other) and writing 500 build files (9.7-11.4 s). Still losing: deleting 500 files (5.6-5.9 s against 2.8), editor save (37-50 ms against 26), `git status` in one of two runs (48 ms; 39.0 in the other), rename p95, one-writer 1 MiB writes, killed-writer recovery, the writer re-reading 161 MB and a second client's first listing. Redis did not help (13 losses).

Columns: "Postgres direct" is NVMe run 2 below; "Notices off" is the metadata server with `LDRPC_NO_WATCH=1`; "Final" is the default build (change notices on), run twice. In Final A two of the three 161 MB writes took 22-25 s (the first 1.9 s), which looks like interference on the shared Mac or link; Final B's three took 1.9-2.0 s. A tie is within 10%, or within 2 ms for times. Another device's new file still shows up in 31-42 ms and a rename in 3-4 ms.

| Workload | Postgres direct | Redis | Notices off A | Notices off B | Final A | Final B | FlashDrive | Postgres direct vs FlashDrive | Redis vs FlashDrive | Notices off A vs FlashDrive | Notices off B vs FlashDrive | Final A vs FlashDrive | Final B vs FlashDrive |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- | --- | --- | --- | --- |
| Copy 472 files, writer acknowledges | 19.24 s | 20.26 s | 10.33 s | 11.59 s | 9.54 s | 9.18 s | 13.03 s | lose (1.5x) | lose (1.6x) | win (1.3x) | win (1.1x) | win (1.4x) | win (1.4x) |
| Copy 472 files, all verified on second client | 25.42 s | 27.54 s | 16.17 s | 18.29 s | 14.95 s | 14.34 s | not measured | not compared | not compared | not compared | not compared | not compared | not compared |
| Warm walk (scandir), median | 1.8 ms | 2.4 ms | 1.7 ms | 1.9 ms | 1.4 ms | 0.800 ms | 1.8 ms | tie | tie | tie | tie | tie | tie |
| Warm recursive listing with stat, median | 2.7 ms | 2.7 ms | 2.7 ms | 2.7 ms | 2.6 ms | 2.5 ms | 2.5 ms | tie | tie | tie | tie | tie | tie |
| Warm recursive listing with stat, p95 | 4.1 ms | 4.0 ms | 3.4 ms | 4.0 ms | 3.6 ms | 3.6 ms | 3.3 ms | tie | tie | tie | tie | tie | tie |
| Warm search, 224 files (Python), median | 4.5 ms | 4.5 ms | 4.4 ms | 4.4 ms | 4.3 ms | 4.4 ms | 4.5 ms | tie | tie | tie | tie | tie | tie |
| Warm search, rg, median | 8.8 ms | 9.0 ms | 9.0 ms | 9.0 ms | 9.0 ms | 9.2 ms | 9.0 ms | tie | tie | tie | tie | tie | tie |
| First small read after writing, median | 0.017 ms | 0.017 ms | 0.017 ms | 0.016 ms | 0.017 ms | 0.015 ms | 0.017 ms | tie | tie | tie | tie | tie | tie |
| Repeat small read, median | 0.014 ms | 0.017 ms | 0.014 ms | 0.014 ms | 0.014 ms | 0.014 ms | 0.015 ms | tie | tie | tie | tie | tie | tie |
| Second client: first recursive listing, per file | 0.036 ms/file | 0.027 ms/file | 0.025 ms/file | 0.337 ms/file | 0.023 ms/file | 0.025 ms/file | 0.016 ms/file | lose (2.3x) | lose (1.7x) | lose (1.6x) | lose (21.7x) | lose (1.5x) | lose (1.6x) |
| Second client: first small read, median | 8.1 ms | 9.3 ms | 6.0 ms | 7.7 ms | 5.8 ms | 7.0 ms | 1,227.7 ms | win (150.8x) | win (131.9x) | win (203.6x) | win (160.5x) | win (213.5x) | win (174.8x) |
| Second client: first search, per file searched | 7.9 ms/file | 9.5 ms/file | 6.6 ms/file | 7.7 ms/file | 6.5 ms/file | 5.8 ms/file | 766.1 ms/file | win (97.5x) | win (80.6x) | win (116.3x) | win (99.6x) | win (118.3x) | win (131.1x) |
| Second client: warm search, median, per file searched | 0.020 ms/file | 0.022 ms/file | 0.021 ms/file | 0.022 ms/file | 0.021 ms/file | 0.020 ms/file | 0.041 ms/file | win (2.1x) | win (1.9x) | win (2.0x) | win (1.9x) | win (1.9x) | win (2.1x) |
| Rename, median | 17.4 ms | 18.8 ms | 8.8 ms | 8.6 ms | 6.0 ms | 5.7 ms | 4.1 ms | lose (4.3x) | lose (4.6x) | lose (2.1x) | lose (2.1x) | tie | tie |
| Rename, p95 | 19.7 ms | 20.5 ms | 13.8 ms | 9.6 ms | 7.8 ms | 7.3 ms | 5.1 ms | lose (3.9x) | lose (4.0x) | lose (2.7x) | lose (1.9x) | lose (1.5x) | lose (1.4x) |
| Rename visible on second client, median | 2.0 ms | 2.1 ms | 3.3 ms | 3.5 ms | 3.5 ms | 3.2 ms | not measured | not compared | not compared | not compared | not compared | not compared | not compared |
| Write and fsync 161 MB, median | 2.23 s | 2.70 s | 1.69 s | 1.88 s | 21.75 s | 1.98 s | 29.72 s | win (13.3x) | win (11.0x) | win (17.6x) | win (15.8x) | win (1.4x) | win (15.0x) |
| 161 MB readable on second client (from write start) | 2.24 s | 2.71 s | 1.69 s | 1.89 s | 21.76 s | 1.98 s | not measured | not compared | not compared | not compared | not compared | not compared | not compared |
| 161 MB first read + checksum, second client | 2.45 s | 2.55 s | 2.46 s | 3.36 s | 2.19 s | 2.35 s | not measured | not compared | not compared | not compared | not compared | not compared | not compared |
| 161 MB repeat read + checksum, writer | 2.80 s | 2.61 s | 2.66 s | 3.97 s | 3.37 s | 2.73 s | 0.30 s | lose (9.2x) | lose (8.5x) | lose (8.7x) | lose (13.0x) | lose (11.1x) | lose (9.0x) |
| Parallel 1 MiB writes, 1 worker (MB/s, higher wins) | 9.30 MB/s | 24.30 MB/s | 19.60 MB/s | 7.80 MB/s | 10.60 MB/s | 17.80 MB/s | 33.90 MB/s | lose (3.6x) | lose (1.4x) | lose (1.7x) | lose (4.3x) | lose (3.2x) | lose (1.9x) |
| Parallel 1 MiB writes, 4 workers (MB/s) | 29.00 MB/s | 40.30 MB/s | 52.20 MB/s | 52.40 MB/s | 50.80 MB/s | 46.10 MB/s | 45.00 MB/s | lose (1.6x) | lose (1.1x) | win (1.2x) | win (1.2x) | win (1.1x) | tie |
| Parallel 1 MiB writes, 16 workers (MB/s) | 33.20 MB/s | 48.00 MB/s | 71.60 MB/s | 72.30 MB/s | 74.80 MB/s | 59.90 MB/s | 45.50 MB/s | lose (1.4x) | tie | win (1.6x) | win (1.6x) | win (1.6x) | win (1.3x) |
| New file visible on second client, median | 51.2 ms | 43.1 ms | 44.5 ms | 44.2 ms | 41.5 ms | 30.6 ms | not measured | not compared | not compared | not compared | not compared | not compared | not compared |
| Edit visible on second client, median | 1,940.9 ms | 1,947.9 ms | 1,950.5 ms | 1,948.7 ms | 1,948.1 ms | 1,959.7 ms | not measured | not compared | not compared | not compared | not compared | not compared | not compared |
| Killed writer: resume and verify 8 MiB, median | 188.8 ms | 177.3 ms | 179.5 ms | 254.8 ms | 190.4 ms | 182.5 ms | 142.5 ms | lose (1.3x) | lose (1.2x) | lose (1.3x) | lose (1.8x) | lose (1.3x) | lose (1.3x) |
| Agent: git clone (flask, 236 files) | 17.07 s | 15.62 s | 10.32 s | 9.88 s | 11.22 s | 7.96 s | 7.87 s | lose (2.2x) | lose (2.0x) | lose (1.3x) | lose (1.3x) | lose (1.4x) | tie |
| Agent: git status, median | 115.0 ms | 133.0 ms | 104.0 ms | 100.8 ms | 39.0 ms | 48.1 ms | 39.0 ms | lose (2.9x) | lose (3.4x) | lose (2.7x) | lose (2.6x) | tie | lose (1.2x) |
| Agent: rg over repo, median | 10.9 ms | 10.8 ms | 10.8 ms | 10.8 ms | 9.8 ms | 9.9 ms | 10.2 ms | tie | tie | tie | tie | tie | tie |
| Agent: editor save (tmp+fsync+rename), median | 72.7 ms | 63.0 ms | 51.5 ms | 53.5 ms | 50.3 ms | 36.7 ms | 26.1 ms | lose (2.8x) | lose (2.4x) | lose (2.0x) | lose (2.1x) | lose (1.9x) | lose (1.4x) |
| Agent: edit visible on second client, median | 1,440.8 ms | 1,936.9 ms | 1,988.8 ms | 1,991.9 ms | 1,871.4 ms | 1,981.6 ms | not measured | not compared | not compared | not compared | not compared | not compared | not compared |
| Agent: write 500 build files, acknowledged | 20.06 s | 17.64 s | 11.50 s | 11.80 s | 11.39 s | 9.70 s | 11.08 s | lose (1.8x) | lose (1.6x) | tie | tie | tie | win (1.1x) |
| Agent: 500 build files on second client | 28.39 s | 25.53 s | 21.24 s | 21.38 s | 19.10 s | 16.18 s | not measured | not compared | not compared | not compared | not compared | not compared | not compared |
| Agent: delete 500 build files | 10,898.1 ms | 14,958.6 ms | 4,728.4 ms | 5,892.1 ms | 5,944.9 ms | 5,559.8 ms | 2,756.8 ms | lose (4.0x) | lose (5.4x) | lose (1.7x) | lose (2.1x) | lose (2.2x) | lose (2.0x) |

Postgres direct: lose 14, not compared 8, tie 8, win 4

Redis: lose 13, not compared 8, tie 9, win 4

Notices off A: lose 10, not compared 8, tie 9, win 7

Notices off B: lose 10, not compared 8, tie 9, win 7

Final A: lose 8, not compared 8, tie 11, win 7

Final B: lose 8, not compared 8, tie 11, win 7

### A far client

`bench/eu-probe.py` with 200 ms added between the Mac and the metadata server (`bench/latency-proxy.py`; objects not delayed), against the same probe through Postgres directly (207 ms) on 20 Nov:

| Operation (ms) | Postgres direct | Metadata server, notices off | Metadata server |
| --- | ---: | ---: | ---: |
| create, write 4 KiB, close | 5,983 | 1,061 | 637 |
| create, write 4 KiB, fsync | 5,779 | 1,058 | 431 |
| rename | 4,997 | 1,051 | 214 |
| editor save | 9,917 | 1,483 | 853 |
| mkdir | 5,798 | 629 | 213 |
| unlink | 3,904 | 631 | 214 |
| write 1 MiB, fsync | 6,042 | 1,092 | 672 |

At 20 ms: `git clone` of flask took 288 s directly and 37 s through the metadata server; `git status` 16.8 s and 0.23 s. Each change still waits for one round trip to HQC1, so a far client pays its distance once per operation; only local-first metadata hides that.

### What is left

- **Every change still waits for a commit on HQC1.** Postgres's commit on this NVMe takes 2.2-2.6 ms (`pg_test_fsync`: 2.1 ms per flush), so an unlink costs one network round trip (1.2 ms LAN plus the SSH tunnel) plus 3.5-4 ms on the server plus ~1.4 ms in macOS's NFS client and go-nfs. That is the floor for deleting 500 files (FlashDrive answers locally) and for each create, data commit and rename in an editor save.
- **Data path.** Small files upload their block before the data commit; this run's object store is on HQC1 behind the same tunnel. R2 will be slower per upload.
- **Change notices cover changes made through the server.** Anything that writes the database directly is not announced; clients then see it after their 10 s cache time.

## Postgres on NVMe, same Mac, and a far client (20 Nov 2026, evening)

The same benchmark as the section below, rerun after HQC1's metadata database moved from its full SATA disk to NVMe. Everything else matched: the same Mac mini, the `benchmark-parity` build (`lintdrive-juicefs`, JuiceFS 1.4.2), the same datasets, both mounts through macOS NFS, `--free-space-ratio=0.02`, and FlashDrive's results from the earlier run (FlashDrive was not rerun). Metadata was a throwaway PostgreSQL 15 cluster with its data on HQC1's NVMe and durable commits (`synchronous_commit` on), reached over Tailscale through an SSH tunnel. Objects were in an S3-compatible gateway (versitygw 1.11.0) on the same NVMe; the earlier run's store was also on HQC1, but on the SATA disk. The flask mirror was fetched again on 20 Nov (236 files, as before).

- **Commit latency** (pgbench, one client, one-row durable insert, every 30 s during the runs): median 2.6 ms, maximum 4.4 ms over 21 samples. During the SATA run it was 124 ms.
- **Round trip from the Mac's NFS server to Postgres** (`bench/pg-ping.py`): `select 1` 1.05 ms, one-row insert and commit 3.5 ms.

### Scorecard

**Verdict: Postgres on NVMe did not flip a single loss. LintDrive still loses 14 rows to FlashDrive with durable acknowledgement and 11 with background uploads.** NVMe removed the slow commits and cut every loss's margin (`git status` 231 ms to 115-119 ms, `git clone` 26.8 s to 17.1 s, deleting 500 files 17.4 s to 10.4-10.9 s, one-worker 1 MiB writes from 1.8 MB/s to 9-19 MB/s). What remains is the number of round trips to Postgres per file operation, not the disk.

LintDrive was run twice with default settings (durable) and once with background uploads (`--writeback`). A tie is within 10%, or within 2 ms for times.

| Workload | 20 Nov SATA | NVMe run 1 | NVMe run 2 | NVMe, background uploads | FlashDrive | 20 Nov SATA vs FlashDrive | NVMe run 1 vs FlashDrive | NVMe run 2 vs FlashDrive | NVMe, background uploads vs FlashDrive |
| --- | ---: | ---: | ---: | ---: | ---: | --- | --- | --- | --- |
| Copy 472 files, writer acknowledges | 23.03 s | 24.32 s | 19.24 s | 19.93 s | 13.03 s | lose (1.8x) | lose (1.9x) | lose (1.5x) | lose (1.5x) |
| Copy 472 files, all verified on second client | 29.39 s | 31.97 s | 25.42 s | 27.33 s | not measured | not compared | not compared | not compared | not compared |
| Warm walk (scandir), median | 1.3 ms | 1.8 ms | 1.8 ms | 2.0 ms | 1.8 ms | tie | tie | tie | tie |
| Warm recursive listing with stat, median | 2.8 ms | 3.5 ms | 2.7 ms | 2.7 ms | 2.5 ms | tie | tie | tie | tie |
| Warm recursive listing with stat, p95 | 3.3 ms | 59.9 ms | 4.1 ms | 4.1 ms | 3.3 ms | tie | lose (17.9x) | tie | tie |
| Warm search, 224 files (Python), median | 4.4 ms | 4.4 ms | 4.5 ms | 4.4 ms | 4.5 ms | tie | tie | tie | tie |
| Warm search, rg, median | 9.0 ms | 9.0 ms | 8.8 ms | 8.9 ms | 9.0 ms | tie | tie | tie | tie |
| First small read after writing, median | 0.017 ms | 0.016 ms | 0.017 ms | 0.015 ms | 0.017 ms | tie | tie | tie | tie |
| Repeat small read, median | 0.015 ms | 0.014 ms | 0.014 ms | 0.014 ms | 0.015 ms | tie | tie | tie | tie |
| Second client: first recursive listing, per file | 0.028 ms/file | 0.030 ms/file | 0.036 ms/file | 0.030 ms/file | 0.016 ms/file | lose (1.8x) | lose (1.9x) | lose (2.3x) | lose (1.9x) |
| Second client: first small read, median | 8.1 ms | 9.0 ms | 8.1 ms | 7.4 ms | 1,227.7 ms | win (152.1x) | win (136.6x) | win (150.8x) | win (166.7x) |
| Second client: first search, per file searched | 7.7 ms/file | 8.8 ms/file | 7.9 ms/file | 8.0 ms/file | 766.1 ms/file | win (99.7x) | win (86.7x) | win (97.5x) | win (96.2x) |
| Second client: warm search, median, per file searched | 0.022 ms/file | 0.020 ms/file | 0.020 ms/file | 0.020 ms/file | 0.041 ms/file | win (1.9x) | win (2.0x) | win (2.1x) | win (2.0x) |
| Rename, median | 17.2 ms | 23.7 ms | 17.4 ms | 20.0 ms | 4.1 ms | lose (4.2x) | lose (5.8x) | lose (4.3x) | lose (4.9x) |
| Rename, p95 | 20.3 ms | 35.9 ms | 19.7 ms | 25.6 ms | 5.1 ms | lose (4.0x) | lose (7.0x) | lose (3.9x) | lose (5.0x) |
| Rename visible on second client, median | 2.0 ms | 2.7 ms | 2.0 ms | 2.4 ms | not measured | not compared | not compared | not compared | not compared |
| Write and fsync 161 MB, median | 12.87 s | 2.09 s | 2.23 s | 2.51 s | 29.72 s | win (2.3x) | win (14.2x) | win (13.3x) | win (11.9x) |
| 161 MB readable on second client (from write start) | 12.89 s | 2.10 s | 2.24 s | 2.52 s | not measured | not compared | not compared | not compared | not compared |
| 161 MB first read + checksum, second client | 2.32 s | 2.33 s | 2.45 s | 2.50 s | not measured | not compared | not compared | not compared | not compared |
| 161 MB repeat read + checksum, writer | 1.85 s | 2.49 s | 2.80 s | 1.27 s | 0.30 s | lose (6.1x) | lose (8.2x) | lose (9.2x) | lose (4.2x) |
| Parallel 1 MiB writes, 1 worker (MB/s, higher wins) | 1.80 MB/s | 19.30 MB/s | 9.30 MB/s | 4.80 MB/s | 33.90 MB/s | lose (18.8x) | lose (1.8x) | lose (3.6x) | lose (7.1x) |
| Parallel 1 MiB writes, 4 workers (MB/s) | 1.50 MB/s | 35.50 MB/s | 29.00 MB/s | 44.20 MB/s | 45.00 MB/s | lose (30.0x) | lose (1.3x) | lose (1.6x) | tie |
| Parallel 1 MiB writes, 16 workers (MB/s) | 4.10 MB/s | 42.70 MB/s | 33.20 MB/s | 52.30 MB/s | 45.50 MB/s | lose (11.1x) | tie | lose (1.4x) | win (1.1x) |
| New file visible on second client, median | 68.0 ms | 48.6 ms | 51.2 ms | 46.3 ms | not measured | not compared | not compared | not compared | not compared |
| Edit visible on second client, median | 1,916.9 ms | 1,940.6 ms | 1,940.9 ms | 1,946.2 ms | not measured | not compared | not compared | not compared | not compared |
| Killed writer: resume and verify 8 MiB, median | 209.7 ms | 203.9 ms | 188.8 ms | 126.3 ms | 142.5 ms | lose (1.5x) | lose (1.4x) | lose (1.3x) | win (1.1x) |
| Agent: git clone (flask, 236 files) | 26.80 s | 17.25 s | 17.07 s | 16.57 s | 7.87 s | lose (3.4x) | lose (2.2x) | lose (2.2x) | lose (2.1x) |
| Agent: git status, median | 230.6 ms | 118.6 ms | 115.0 ms | 119.0 ms | 39.0 ms | lose (5.9x) | lose (3.0x) | lose (2.9x) | lose (3.1x) |
| Agent: rg over repo, median | 10.7 ms | 10.3 ms | 10.9 ms | 11.2 ms | 10.2 ms | tie | tie | tie | tie |
| Agent: editor save (tmp+fsync+rename), median | 98.5 ms | 77.6 ms | 72.7 ms | 67.5 ms | 26.1 ms | lose (3.8x) | lose (3.0x) | lose (2.8x) | lose (2.6x) |
| Agent: edit visible on second client, median | 1,990.3 ms | 1,017.5 ms | 1,440.8 ms | 1,983.7 ms | not measured | not compared | not compared | not compared | not compared |
| Agent: write 500 build files, acknowledged | 30.53 s | 20.25 s | 20.06 s | 17.41 s | 11.08 s | lose (2.8x) | lose (1.8x) | lose (1.8x) | lose (1.6x) |
| Agent: 500 build files on second client | 40.67 s | 29.71 s | 28.39 s | 25.90 s | not measured | not compared | not compared | not compared | not compared |
| Agent: delete 500 build files | 17,371.3 ms | 10,445.7 ms | 10,898.1 ms | 10,860.1 ms | 2,756.8 ms | lose (6.3x) | lose (3.8x) | lose (4.0x) | lose (3.9x) |

With background uploads, killed-writer recovery (126 ms against 143 ms) and 16 parallel writers (52 against 46 MB/s) became wins and 4 parallel writers a tie. On the 20 Nov SATA disk the background-upload run lost 13 rows.

### Why the remaining rows lose

Each single file operation sends 16 to 45 SQL statements to Postgres one after another (`log_statement` on the throwaway cluster, one operation at a time, cold caches):

| Operation | SQL statements | Transactions |
| --- | ---: | ---: |
| Create, write 4 KiB, close | 25 | 3 |
| Create, write 4 KiB, fsync | 22 | 2 |
| Rename | 21 | 1 |
| Editor save (temp file, fsync, rename) | 45 | 3 |
| mkdir | 30 | 4 |
| unlink | 16 | 1 |
| Write 1 MiB and fsync | 38 | 6 |
| stat after the 1 s caches expire | 3 | 0 |

A rename does eight lookups (path resolution through JuiceFS's path API, and the NFS LOOKUP and GETATTR calls around it), then a transaction of eleven statements. At about 1 ms per round trip, that is the 17-24 ms rename. Only the commit used to depend on the disk, so moving to NVMe saved one slow flush per transaction and left the round trips.

| Row still lost | Measured cause | What fixes it |
| --- | --- | --- |
| Copy 472 files; write 500 build files; `git clone` | about 25 round trips per created file | Fewer round trips: a metadata service next to Postgres that runs each operation in one request |
| Rename (median and p95); editor save | 21 and 45 statements | Same |
| Delete 500 files | 16 statements per unlink | Same |
| `git status` | `lstat` of 236 files; each attribute lookup after the 1 s caches expire costs about three statements | Longer attribute caches (a consistency trade-off), or the same service |
| Parallel 1 MiB writes, 1 and 4 workers (durable) | 38 statements per file plus the upload before fsync returns | Same; background uploads already tie at 4 workers and win at 16 |
| Killed-writer recovery (durable) | upload before fsync returns, plus round trips | Background uploads already win |
| Second client: first recursive listing | 14-17 ms for 472 files against 7.5 ms; per-directory lookups | Small; a readdir that returns attributes in one query per directory |
| Writer re-reading the 161 MB file it just wrote | uploaded blocks are not kept in the writer's cache | `--cache-large-write` (below); not reliable yet |

None of these is fixed by faster storage. The ones marked "Same" are FlashDrive's local-first advantage unless LintDrive's metadata path changes: FlashDrive answers from the Mac and uploads later.

### A client far from the metadata server (EU projection)

A LintDrive client on the EU VPS talking to Postgres on HQC1 would see a 167-247 ms round trip. `bench/latency-proxy.py` added a fixed delay between the Mac's NFS server process and Postgres (nothing was installed on eu01), and `bench/eu-probe.py` timed each operation (median of 5). Measured round trips through the proxy: 1.1 ms, 26.3 ms and 206.9 ms.

| Operation | 1.1 ms | 26.3 ms | 206.9 ms | Round trips per operation at 206.9 ms |
| --- | ---: | ---: | ---: | ---: |
| Create, write 4 KiB, close | 39 ms | 484 ms | 5,983 ms | 29 |
| Create, write 4 KiB, fsync | 41 ms | 475 ms | 5,779 ms | 28 |
| Write 1 MiB and fsync | 55 ms | 508 ms | 6,042 ms | 29 |
| Rename | 25 ms | 474 ms | 4,997 ms | 24 |
| Editor save | 64 ms | 1,018 ms | 9,917 ms | 48 |
| mkdir | 37 ms | 522 ms | 5,798 ms | 28 |
| Delete | 16 ms | 322 ms | 3,904 ms | 19 |
| stat after the caches expire | 9 ms | 107 ms | 830 ms | 4 |
| Small read after the caches expire | 10 ms | 137 ms | 1,237 ms | 6 |
| `git clone` flask (236 files) | 21.2 s | 288.0 s | not run | |
| `git status`, median | 121 ms | 16,804 ms | not run | |

Every row LintDrive still loses is round-trip bound. Projected from those per-operation counts (inferred, not run end to end; the clone and status rows scale from the 26.3 ms run and are lower bounds, because 1 s caches expire during slow operations):

| Row still lost | FlashDrive | LintDrive, Mac to HQC1 | LintDrive at 167 ms | LintDrive at 247 ms |
| --- | ---: | ---: | ---: | ---: |
| Copy 472 files | 13.0 s | 19-24 s | about 38 min | about 56 min |
| Rename, median | 4.1 ms | 17-24 ms | 4.0 s | 6.0 s |
| Editor save | 26 ms | 68-78 ms | 8.0 s | 11.8 s |
| `git clone` flask | 7.9 s | 17 s | at least 30 min | at least 44 min |
| `git status` | 39 ms | 115-119 ms | at least 110 s | at least 164 s |
| Write 500 build files | 11.1 s | 17-20 s | about 42 min | about 62 min |
| Delete 500 files | 2.8 s | 10.4-10.9 s | about 27 min | about 40 min |
| Parallel 1 MiB writes, 1 worker | 33.9 MB/s | 5-19 MB/s | about 0.2 MB/s | about 0.15 MB/s |
| Killed-writer recovery | 143 ms | 126-204 ms | about 5 s | about 7 s |
| Second client: first small read | 1,228 ms | 8 ms (win) | about 1.0 s (win, 1.2x) | about 1.5 s (lose, 1.2x) |

FlashDrive's numbers do not change with distance because it acknowledges locally. Warm reads stay local for LintDrive too, but only for one second: after its attribute and entry caches expire, each `stat` costs about four round trips (0.8 s at 207 ms).

To beat FlashDrive on every row from the EU server, the round trips per operation have to leave the critical path. Two designs, in order (proposed, not built in this job):

1. **One request per operation.** Run JuiceFS's metadata engine as a small service next to Postgres and have clients send each file operation as one request. On the Mac to HQC1 link that would make a rename about one 1 ms round trip plus about 21 local statements (0.05 ms each on HQC1) plus a 2.5 ms commit: roughly 4-5 ms, a tie with FlashDrive's 4.1 ms. It keeps durable acknowledgement. From the EU server it is still one 167-247 ms round trip per operation, so it is not enough there.
2. **Local-first metadata.** Acknowledge creates, renames and deletes from a journal on the client and replay it to Postgres in the background, as background uploads already do for data. This is what FlashDrive does, and the only design that wins from the EU server. Trade-off: changes acknowledged but not yet replayed are lost if the client machine dies, and conflicting edits from two clients need resolving. Combined with design 1, the replay stays fast. A regional metadata database helps only the clients in its own region.

### Fix tried

- `--cache-large-write` (keeps uploaded blocks in the writer's cache; no durability change). In separate tests the writer's first read of the 161 MB file fell from 2.06 s to 0.22-0.29 s, against FlashDrive's 0.30 s, in 3 of 4 reads. In the full benchmark phase it stayed at 1.2-2.5 s in all three runs. The Mac's disk was 94% full (13 GiB free). Not made a default on this evidence.

## Same Mac, LintDrive against FlashDrive (20 Nov 2026)

Both drives ran on one Mac mini (Apple M4, 16 GB, macOS 15.5) and were mounted through macOS's own NFS client on 127.0.0.1. Each product had a writing mount and a second, independent mount of the same drive on the same Mac. The datasets were the 161,393,408-byte public model and 472 source files from three public repositories (32,347,956 bytes), plus a clone of [pallets/flask](https://github.com/pallets/flask) (236 files) from a local mirror for the agent workload. Every read-back was checksummed. Fast operations are the median of 20 samples with the 95th percentile; large transfers and killed-writer recovery are the median of three; copies, clones and first reads after mounting are single runs. `bench/parity.py` runs every workload and `bench/scorecard.py` and `bench/profiles.py` print the tables.

- **FlashDrive**: CLI 1.2.2 with its `wd-fs` helper 0.2.0, as installed on the Mac. Its mounts use `actimeo=30`, 1 MiB reads and writes and a soft mount.
- **LintDrive**: the `benchmark-parity` build of `lintdrive-juicefs nfs` (JuiceFS 1.4.2), `--open-cache=1s`, a 2 GiB block cache per client, mounted with `actimeo=1`, 1 MiB reads and writes and a hard mount. Each client is its own server process with its own cache. Metadata is PostgreSQL 15 on HQC1, reached from the Mac over Tailscale (1.9 ms round trip) through an SSH tunnel. Objects are in an S3-compatible store on HQC1, not Cloudflare R2: the R2 credential is bound only to two fixed HQC1 benchmark programs, so this job could not use it from the Mac. Small object writes to that store took about 9 ms; R2 from Singapore is slower, so LintDrive's upload-bound rows would be slower on R2.
- The Mac's disk was 94% full. JuiceFS turns its block cache off below 10% free space, so the final LintDrive runs set `--free-space-ratio=0.02`, which a Mac with more free space does not need.

### What an acknowledgement means

| | LintDrive, default | LintDrive, background uploads | FlashDrive |
| --- | --- | --- | --- |
| `fsync()` or `close()` returns | Data is in the object store and the file's metadata is committed in Postgres | Data is on the Mac's disk, metadata committed in Postgres; upload follows | Data is on the Mac's disk; upload and metadata follow |
| Another device can read it | At once (within its 1 s attribute cache) | After the upload | After the upload |
| The Mac dies right after | Nothing acknowledged is lost | Unuploaded data is lost | Unsaved data is lost |

FlashDrive's writing mount did not upload anything during this job. It reported `saving changes: The upload is retained and waiting for write access`, with its oldest change waiting since 19 Nov (65,792 s), and the waiting count grew from 429 to 1,245 files as this job wrote. Its second mount never showed a file written here. Its CLI could not read its saved session from an SSH shell (`credential_store_unavailable`), and this job did not sign it in or change its account. FlashDrive's second-client and durability rows are therefore missing, and its write timings measure local acknowledgement only.

### Scorecard

**Verdict: LintDrive is not better than FlashDrive on every workload.** On the same Mac it ties FlashDrive on warm reads, walks and searches, is about 100 times faster at reading files another device wrote, writes and fsyncs a 161 MB file 2.3 times faster with the data already stored off the Mac, and survives a killed server without losing acknowledged data. It is two to six times slower at anything that creates, renames or deletes many files (copies, `git clone`, `git status`, editor saves, build output), because each of those waits for a metadata commit in Postgres on HQC1 where FlashDrive answers from the Mac. FlashDrive's speed there comes with its uploads never completing on this Mac.

`LintDrive` is the default settings with durable acknowledgement. `fast commit` is the same build with Postgres not waiting for its disk on each commit, a stand-in for a database on faster storage; it is a projection, not a recommended setting. A tie is within 10%, or within 2 ms for times.

| Workload | LintDrive | fast commit | FlashDrive | LintDrive vs FlashDrive | fast commit vs FlashDrive |
| --- | ---: | ---: | ---: | --- | --- |
| Copy 472 files, writer acknowledges | 23.03 s | 24.94 s | 13.03 s | lose (1.8x) | lose (1.9x) |
| Copy 472 files, all verified on second client | 29.39 s | 33.34 s | not measured | not compared | not compared |
| Warm walk (scandir), median | 1.3 ms | 2.5 ms | 1.8 ms | tie | tie |
| Warm recursive listing with stat, median | 2.8 ms | 2.6 ms | 2.5 ms | tie | tie |
| Warm recursive listing with stat, p95 | 3.3 ms | 3.7 ms | 3.3 ms | tie | tie |
| Warm search, 224 files (Python), median | 4.4 ms | 4.4 ms | 4.5 ms | tie | tie |
| Warm search, rg, median | 9.0 ms | 9.2 ms | 9.0 ms | tie | tie |
| First small read after writing, median | 0.017 ms | 0.019 ms | 0.017 ms | tie | tie |
| Repeat small read, median | 0.015 ms | 0.017 ms | 0.015 ms | tie | tie |
| Second client: first recursive listing, per file | 0.028 ms/file | 0.639 ms/file | 0.016 ms/file | lose (1.8x) | lose (41.1x) |
| Second client: first small read, median | 8.1 ms | 10.5 ms | 1,227.7 ms | win (152.1x) | win (116.5x) |
| Second client: first search, per file searched | 7.7 ms/file | 9.9 ms/file | 766.1 ms/file | win (99.7x) | win (77.3x) |
| Second client: warm search, median, per file searched | 0.022 ms/file | 0.022 ms/file | 0.041 ms/file | win (1.9x) | win (1.9x) |
| Rename, median | 17.2 ms | 23.8 ms | 4.1 ms | lose (4.2x) | lose (5.8x) |
| Rename, p95 | 20.3 ms | 25.8 ms | 5.1 ms | lose (4.0x) | lose (5.1x) |
| Rename visible on second client, median | 2.0 ms | 2.7 ms | not measured | not compared | not compared |
| Write and fsync 161 MB, median | 12.87 s | 2.18 s | 29.72 s | win (2.3x) | win (13.7x) |
| 161 MB readable on second client (from write start) | 12.89 s | 2.19 s | not measured | not compared | not compared |
| 161 MB first read + checksum, second client | 2.32 s | 2.20 s | not measured | not compared | not compared |
| 161 MB repeat read + checksum, writer | 1.85 s | 1.84 s | 0.30 s | lose (6.1x) | lose (6.0x) |
| Parallel 1 MiB writes, 1 worker (MB/s, higher wins) | 1.80 MB/s | 17.10 MB/s | 33.90 MB/s | lose (18.8x) | lose (2.0x) |
| Parallel 1 MiB writes, 4 workers (MB/s) | 1.50 MB/s | 37.90 MB/s | 45.00 MB/s | lose (30.0x) | lose (1.2x) |
| Parallel 1 MiB writes, 16 workers (MB/s) | 4.10 MB/s | 45.50 MB/s | 45.50 MB/s | lose (11.1x) | tie |
| New file visible on second client, median | 68.0 ms | 56.9 ms | not measured | not compared | not compared |
| Edit visible on second client, median | 1,916.9 ms | 1,933.7 ms | not measured | not compared | not compared |
| Killed writer: resume and verify 8 MiB, median | 209.7 ms | 193.2 ms | 142.5 ms | lose (1.5x) | lose (1.4x) |
| Agent: git clone (flask, 236 files) | 26.80 s | 19.91 s | 7.87 s | lose (3.4x) | lose (2.5x) |
| Agent: git status, median | 230.6 ms | 130.8 ms | 39.0 ms | lose (5.9x) | lose (3.4x) |
| Agent: rg over repo, median | 10.7 ms | 10.7 ms | 10.2 ms | tie | tie |
| Agent: editor save (tmp+fsync+rename), median | 98.5 ms | 87.3 ms | 26.1 ms | lose (3.8x) | lose (3.3x) |
| Agent: edit visible on second client, median | 1,990.3 ms | 1,705.9 ms | not measured | not compared | not compared |
| Agent: write 500 build files, acknowledged | 30.53 s | 23.25 s | 11.08 s | lose (2.8x) | lose (2.1x) |
| Agent: 500 build files on second client | 40.67 s | 34.21 s | not measured | not compared | not compared |
| Agent: delete 500 build files | 17,371.3 ms | 12,160.1 ms | 2,756.8 ms | lose (6.3x) | lose (4.4x) |

Counted over the rows above: LintDrive — lose 14, not compared 8, tie 8, win 4; fast commit — lose 13, not compared 8, tie 9, win 4. "Not compared" rows are those FlashDrive could not produce because its uploads never completed.

FlashDrive's cold rows are from its read-only second mount over 99 files it had uploaded earlier, of which 50 are searched, because files written in this job never reached it; LintDrive's cover all 472 files and 224 searched. First search is shown per file searched for that reason.

### LintDrive settings and fixes

`before` is the `nfs-mount` build as it was; the others are this branch. `fast commit` runs the same build against the same Postgres with `synchronous_commit = off`, which stands in for a database on storage with fast flushes (see below); it is not a recommended setting.

| Workload | before | after, block cache off | after | after, background uploads | after, fast commit |
| --- | ---: | ---: | ---: | ---: | ---: |
| Copy 472 files, writer acknowledges | 39.77 s | 37.96 s | 23.03 s | 23.46 s | 24.94 s |
| Copy 472 files, all verified on second client | 54.94 s | 46.37 s | 29.39 s | 30.74 s | 33.34 s |
| Warm walk (scandir), median | 2.2 ms | 1.4 ms | 1.3 ms | 2.3 ms | 2.5 ms |
| Warm recursive listing with stat, median | 2.7 ms | 2.7 ms | 2.8 ms | 2.9 ms | 2.6 ms |
| Warm recursive listing with stat, p95 | 9.9 ms | 3.7 ms | 3.3 ms | 3.6 ms | 3.7 ms |
| Warm search, 224 files (Python), median | 4.5 ms | 4.5 ms | 4.4 ms | 4.6 ms | 4.4 ms |
| Warm search, rg, median | 9.0 ms | 9.0 ms | 9.0 ms | 8.8 ms | 9.2 ms |
| First small read after writing, median | 0.016 ms | 0.016 ms | 0.017 ms | 0.018 ms | 0.019 ms |
| Repeat small read, median | 0.014 ms | 0.017 ms | 0.015 ms | 0.014 ms | 0.017 ms |
| Second client: first recursive listing, per file | 0.136 ms/file | 0.026 ms/file | 0.028 ms/file | 0.035 ms/file | 0.639 ms/file |
| Second client: first small read, median | 9.9 ms | 7.5 ms | 8.1 ms | 9.7 ms | 10.5 ms |
| Second client: first search, per file searched | 9.4 ms/file | 6.9 ms/file | 7.7 ms/file | 8.8 ms/file | 9.9 ms/file |
| Second client: warm search, median, per file searched | 0.024 ms/file | 0.022 ms/file | 0.022 ms/file | 0.023 ms/file | 0.022 ms/file |
| Rename, median | 35.1 ms | 17.3 ms | 17.2 ms | 21.0 ms | 23.8 ms |
| Rename, p95 | 54.5 ms | 24.2 ms | 20.3 ms | 33.9 ms | 25.8 ms |
| Rename visible on second client, median | 3.5 ms | 2.2 ms | 2.0 ms | 2.5 ms | 2.7 ms |
| Write and fsync 161 MB, median | 11.24 s | 2.20 s | 12.87 s | 16.09 s | 2.18 s |
| 161 MB readable on second client (from write start) | 12.59 s | 2.21 s | 12.89 s | 16.11 s | 2.19 s |
| 161 MB first read + checksum, second client | 12.16 s | 2.34 s | 2.32 s | 2.21 s | 2.20 s |
| 161 MB repeat read + checksum, writer | 12.20 s | 2.49 s | 1.85 s | 0.36 s | 1.84 s |
| Parallel 1 MiB writes, 1 worker (MB/s, higher wins) | 10.60 MB/s | 8.10 MB/s | 1.80 MB/s | 0.40 MB/s | 17.10 MB/s |
| Parallel 1 MiB writes, 4 workers (MB/s) | 10.10 MB/s | 22.10 MB/s | 1.50 MB/s | 1.50 MB/s | 37.90 MB/s |
| Parallel 1 MiB writes, 16 workers (MB/s) | 10.30 MB/s | 41.40 MB/s | 4.10 MB/s | 4.30 MB/s | 45.50 MB/s |
| New file visible on second client, median | 1,992.8 ms | 1,000.1 ms | 68.0 ms | 499.1 ms | 56.9 ms |
| Edit visible on second client, median | 1,995.9 ms | 1,570.2 ms | 1,916.9 ms | 1,597.2 ms | 1,933.7 ms |
| Killed writer: resume and verify 8 MiB, median | 1,258.9 ms | 1,527.9 ms | 209.7 ms | 139.8 ms | 193.2 ms |
| Agent: git clone (flask, 236 files) | 18.74 s | 37.61 s | 26.80 s | 31.51 s | 19.91 s |
| Agent: git status, median | 160.2 ms | 148.6 ms | 230.6 ms | 404.4 ms | 130.8 ms |
| Agent: rg over repo, median | 11.3 ms | 10.7 ms | 10.7 ms | 11.1 ms | 10.7 ms |
| Agent: editor save (tmp+fsync+rename), median | 87.7 ms | 86.5 ms | 98.5 ms | 106.0 ms | 87.3 ms |
| Agent: edit visible on second client, median | 1,000.7 ms | 1,991.2 ms | 1,990.3 ms | 1,982.8 ms | 1,705.9 ms |
| Agent: write 500 build files, acknowledged | 18.55 s | 22.31 s | 30.53 s | 26.63 s | 23.25 s |
| Agent: 500 build files on second client | 32.42 s | 33.12 s | 40.67 s | 38.24 s | 34.21 s |
| Agent: delete 500 build files | 14,254.0 ms | 11,083.3 ms | 17,371.3 ms | 17,527.9 ms | 12,160.1 ms |

The large-file and parallel-write rows varied by up to ten times between runs of the same build, with outliers in every LintDrive column, including a 30.2 s write in the fast-commit run whose other two writes took 1.9 and 2.2 s. The Postgres server and the object store share HQC1's system SSD, which was 97% full and used by other work during this job; while this benchmark ran, a single-row Postgres commit took a median of 124 ms and an 8 KiB synchronous write 277 ms. The same LintDrive build wrote the 161 MB file in 2.1 to 2.6 s in an earlier run that hour. Treat differences under about two times in those rows as noise.

### Crash safety, first file and offline behaviour

| Check | Before | After |
| --- | --- | --- |
| Write 3 MiB, `fsync()`, `close()`, then `kill -9` the server; the second client reads identical bytes (3 tries) | 0 of 3 | 3 of 3 |
| `nfs/bench/safety.py` (64 MB write, rename and delete right after writing, growing file, four writers, overwrite) | All pass | All pass |
| Start the server with an empty cache, mount, and read a file with the right checksum (20 runs) | | 274 ms median, 289 ms p95 |
| Network to HQC1 cut: cached read, listing, stat and new write | | All wait (hard mount); none answered within 10 s |
| Network restored: write and read back | | 1.2 s; the write made while offline completed |

FlashDrive's start-to-first-file time and offline behaviour were not measured: starting a new FlashDrive mount needs its saved session, which the CLI could not read, and cutting its network would have disturbed the other job's FlashDrive mounts.

### Why LintDrive still loses

Measured costs, from JuiceFS's metrics on the server and timings on HQC1:

- **Every file create, rename, delete and close is a Postgres write transaction on HQC1** (copies, renames, editor saves, `git clone`, build output, deletes, killed-writer recovery). LintDrive acknowledges a write only once its metadata is committed in Postgres and, by default, its data is in the object store. FlashDrive acknowledges on the Mac and uploads later. Two things set LintDrive's cost: the network round trip to HQC1 (1.9 ms, several per operation) and the commit itself, which flushes Postgres's log to HQC1's SSD. With commit flushes turned off (`fast commit`) parallel writes caught up with FlashDrive at 16 workers and `git status` fell from 231 to 131 ms. Small-file workloads stayed two to five times slower, which is the round trips. *Partly fixable*: put Postgres on storage with fast flushes (HQC1 has an unmounted 238 GB NVMe drive) — an infrastructure change outside this job. The rest is *FlashDrive's architectural advantage* of local-first metadata, which is also why its writes on this Mac never reached its server.
- **A writer's repeat read of a 161 MB file it just wrote** (1.85 s against 0.30 s). JuiceFS does not keep blocks it uploads in its local cache unless `--cache-large-write` is set, so the read comes back from the object store. One try with that flag made the 161 MB write 13.5 s instead of 3.9 s on the Mac's nearly full disk; with this much run-to-run noise that is not conclusive. *Fixable*, needs a test on a Mac with free disk space.
- **Parallel 1 MiB writes with 1 and 4 workers.** Each file's `close()` waits for its upload and its metadata commit. *Product trade-off* (durable acknowledgement); background uploads did not help here because the commit still waits for Postgres.
- **First listing on the second client, per file** (0.028 against 0.016 ms). FlashDrive's second mount had listed that tree before, so its number is not a cold listing. *Not like for like.*
- **Offline**: with HQC1 unreachable, even a cached file cannot be opened, because the server checks metadata with Postgres. *Fixable* in principle (serve cached attributes while offline), not attempted.

Tried and rejected:

- `acregmin=30,acregmax=30` (FlashDrive's attribute cache time): another client's edits took 28 to 30 s to appear and `git status` did not get faster.
- `--cache-large-write`: see above.

### Not measured

- **Cloudflare R2.** LintDrive's objects were on HQC1, not R2 (no usable R2 binding from the Mac). R2 adds tens of milliseconds to each upload, which would slow LintDrive's upload-bound rows.
- **Web upload and download over public HTTPS** (drive.lintlabs.org against FlashDrive's web app). Both need a signed-in session: a LintDrive device connection approved by an account holder and a FlashDrive sign-in. Not done.
- **FlashDrive's second client, remote durability, start-to-first-file and offline behaviour**, for the reasons above.
- **More than one run of each suite.** Each LintDrive profile and FlashDrive ran the whole suite once; the medians are within a run.

## Earlier runs (19 and 20 Nov)

The sections below mixed hosts (HQC1 Linux FUSE mounts against FlashDrive on the Mac), mount types and acknowledgement semantics. They are kept for history; the same-Mac comparison above supersedes them where they overlap.

The tests used a 161,393,408-byte public model and 472 source files from public repositories totaling 32,347,956 bytes. Content checksums matched where reported. LintDrive used the same JuiceFS and Postgres setup on HQC1 with either local disk or Cloudflare R2 for objects. FlashDrive's macOS CLI and its NFS mount ran on the Mac mini. No USB drive was attached.

### Cached mounts on Postgres and R2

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

### Network transfer from the Mac mini

The LintDrive client used the portal over an SSH tunnel on Tailscale. Each result is the median of three runs. The FlashDrive CLI result is one verified upload and download. The clients, routes and acknowledgement semantics differ.

| Route | Upload | Download |
| --- | ---: | ---: |
| LintDrive, HQC1 disk over Tailscale | 1.84 s | 1.48 s |
| LintDrive, JuiceFS and R2 over Tailscale | 3.49 s | 3.93 s |
| FlashDrive CLI | 110.11 s | 20.21 s |

FlashDrive's single CLI run took 31.5 times as long to upload and 5.1 times as long to download as the median for the R2-backed LintDrive portal. A separate diagnostic run using the Cloudflare CLI directly from HQC1 took 11.64 s up and 5.35 s down. That diagnostic measures object storage access alone. The R2-backed LintDrive portal was tested over Tailscale. Public HTTPS through the production ingress was outside this transfer comparison.

### Filesystem workloads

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

### Cross-host visibility and recovery

An HQC1 writer created and edited files on its write mount. A Mac mini reader polled the LintDrive portal on Tailscale, which read through a separate HQC1 mount. Times include the remote write and 50 ms polling cadence. Each operation had 20 samples per backend.

| Operation | LintDrive disk median / p95 | LintDrive R2 median / p95 |
| --- | ---: | ---: |
| New file becomes readable to the Mac | 70 / 75 ms | 605 / 683 ms |
| Edited bytes become readable to the Mac | 70 / 72 ms | 567 / 639 ms |

The R2 reader retried 20 incomplete HTTP responses while the underlying files were being overwritten in place. All 40 observations eventually returned the expected bytes. A dropped HTTP upload hid the partially received object on both backends. A fresh 8 MiB retry and checksum took 0.26 s on disk and 1.61 s on R2. These retry timings start after the failed connection closes. They do not measure Tailscale relaying or reconnection after a network outage.

### Local read caching on HQC1

An A/B test used three fresh JuiceFS mounts on HQC1 with SQLite metadata, a local object store, and a separate disk cache for each mount. The writer copied the same 472 files once. One reader used standard mount settings and the other used the desktop app's **Cache repeated reads** settings. Search checked the same 224 text files and verified all 27 matches.

| Operation | Standard | Cache repeated reads |
| --- | ---: | ---: |
| First recursive listing | 136.28 ms | 97.35 ms |
| Warm recursive listing, median of 20 | 107.08 ms | 12.74 ms |
| First text search | 73.36 ms | 64.83 ms |
| Warm text search, median of 20 | 31.22 ms | 13.04 ms |
| One edit from another mount became readable | 0.52 ms | 345.43 ms |

The repeat results measure a warm working set on this Linux host. This run used local object storage and did not exercise macOS or R2. The edit timings illustrate the consistency trade-off for a short metadata cache. They are single observations, not a latency distribution. Write-behind was disabled on both mounts.
