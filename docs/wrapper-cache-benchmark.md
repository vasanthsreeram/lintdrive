# LintDrive Rust and Zig benchmark

The comparison used the same 472-file public source tree and one 161,393,408-byte model. The search read 224 source files totaling 1,579,567 bytes and verified all 27 matches.

## Matched filesystem test on HQC1

Both wrappers launched JuiceFS 1.4.2 on the same Linux server with SQLite metadata and local disk object storage. Each trial used independent writer and reader mounts with separate disk caches. Standard mode used JuiceFS defaults. Combined mode reused opened-file metadata for one second and enabled Linux kernel directory-list caching. Each path walk and search reports the median of 30 warm samples. Each bulk transfer reports the median of three samples. The first read from the independent mount included a SHA-256 check and all 12 checks matched.

| Median operation | Rust standard | Zig standard | Rust combined | Zig combined |
| --- | ---: | ---: | ---: | ---: |
| Original recursive walk | 120.59 ms | 122.53 ms | 15.25 ms | 15.25 ms |
| Walk using directory entry types | 52.95 ms | 50.75 ms | 4.52 ms | 4.54 ms |
| Source-text search | 32.52 ms | 32.26 ms | 14.44 ms | 14.92 ms |
| Write and flush 161 MB | 139.08 ms | 141.14 ms | 166.34 ms | 123.45 ms |
| Read 161 MB and verify SHA-256 | 480.81 ms | 469.56 ms | 613.02 ms | 465.54 ms |

Matched cache settings produced nearly identical interactive read timings. Both wrappers hand mounted filesystem operations to JuiceFS. The bulk timings varied across three samples per configuration, so they do not establish a sustained transfer-rate difference. The test kept normal JuiceFS flush behavior and did not enable writeback. R2 and Tailscale were outside this matched filesystem test.

## Path-only caching

A separate check on HQC1 tested directory-list caching on its own. The original walk uses an explicit file-type lookup for each entry. The second walk reuses the type returned by directory enumeration when available. Every timed walk checked that its complete sorted file list matched the fixture.

| Warm median | Mac mini local SSD | HQC1 local disk | JuiceFS standard | Directory cache only | Both metadata caches |
| --- | ---: | ---: | ---: | ---: | ---: |
| Original recursive walk | 13.57 ms | 12.19 ms | 110.77 ms | 13.13 ms | 13.77 ms |
| Walk using directory entry types | 3.15 ms | 3.49 ms | 46.28 ms | 3.95 ms | 4.09 ms |
| Source-text search | 4.36 ms | 5.40 ms | 29.08 ms | 27.39 ms | 12.90 ms |

Directory caching brought warm path walks close to the local-disk baseline. Search also needs file opens and file bytes, so the file-open cache provided most of its improvement. In the cross-client visibility check, a new file appeared on the standard mount in a median of 0.71 ms. The already-warm directory listings with caching enabled did not see a new file within the five-second observation window. A separate test saw one remote edit become readable after 345 ms with both settings enabled. A later run with Postgres metadata and both mounts on the same settings saw new files appear in 0.6 to 0.7 s, and the app now turns both settings on by default. [Cached mounts on Postgres and R2](storage-benchmark.md#cached-mounts-on-postgres-and-r2) [JuiceFS cache behavior](https://juicefs.com/docs/community/guide/cache/)

### Native sorted path walkers

We also ran release-mode Rust and Zig programs that enumerated the same files, sorted their paths, and verified the same inventory checksum after each timing. These programs used their respective standard library iterators. This measures both implementation and runtime costs.

| Host and mount | Rust walker | Zig walker |
| --- | ---: | ---: |
| Mac mini local SSD | 1.31 ms | 0.97 ms |
| HQC1 standard mount started by Rust | 55.75 ms | 44.31 ms |
| HQC1 standard mount started by Zig | 46.55 ms | 42.45 ms |
| HQC1 combined-cache mount started by Rust | 1.75 ms | 1.87 ms |
| HQC1 combined-cache mount started by Zig | 1.86 ms | 1.50 ms |

## Native desktop on the Mac mini

We alternated eight release-build launches per app. The startup median excludes the first launch of each app. Startup stops when macOS reports the first visible window. Resident memory was sampled about 150 ms later. This Mac lacked macFUSE at test time, so these measurements cover desktop startup without a mount.

| Build | Median warm startup | Median resident memory | Executable size |
| --- | ---: | ---: | ---: |
| Rust with egui | 122.5 ms | 75.8 MiB | 5.86 MiB |
| Zig with NanoUI | 113.5 ms | 61.9 MiB | 1.62 MiB |

## Earlier FlashDrive and R2 measurements

| Route | Upload | Download | Samples |
| --- | ---: | ---: | --- |
| LintDrive portal from Mac mini to HQC1 disk over Tailscale | 1.84 s | 1.48 s | 3 each |
| LintDrive portal from Mac mini to JuiceFS and R2 over Tailscale | 3.49 s | 3.93 s | 3 each |
| FlashDrive CLI from Mac mini | 110.11 s | 20.21 s | 1 each |

The prior FlashDrive Mac mount measured 17.91 ms for a warm directory walk and 17.97 ms for one small text search. Both used the same mount that had just written the files. A second FlashDrive mount missed a new work folder during a 120-second observation window. Those warm timings describe the responsiveness of one Mac client. The mounted cache test here used an independent reader on HQC1. More details, including prior R2 mount and transfer timings, are in the [storage benchmark](storage-benchmark.md).
