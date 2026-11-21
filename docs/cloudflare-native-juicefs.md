# Cloudflare-native JuiceFS: D1 metadata + R2 objects

## 1. Problem and goal

Today LintDrive mounts a [JuiceFS Community Edition 1.4.2](https://github.com/juicedata/juicefs/releases/tag/v1.4.2) volume with file blocks in Cloudflare R2 and filesystem metadata in PostgreSQL 15 hosted on HQC1 in Singapore (`lintlabs-1`).

Measured network RTTs from our test hosts explain why a single-region Postgres metadata server does not scale globally:

| Host | Region | Cloudflare edge colo | RTT to HQC1 (Singapore) |
| --- | --- | --- | ---: |
| `lintlabs-1` (HQC1) | Singapore | `SIN` | < 1 ms (local socket) |
| `lint-cc-sg01` | Singapore | `SIN` | 5.1 ms |
| `lint-cc-eu01` | Europe (Frankfurt) | `FRA` | 246.6 ms |

Every uncached JuiceFS metadata operation from Europe against Postgres in Singapore pays ~247 ms per SQL round trip. Worse, mutating operations in JuiceFS's SQL engine (`pkg/meta/sql.go`) execute 5–7 sequential round trips inside an interactive transaction (`BEGIN`, `SELECT ... FOR UPDATE`, `INSERT`/`UPDATE`, `COMMIT`), turning a single file creation or slice commit into ~1.2–1.7 s of pure metadata wait.

Our goal is to make LintDrive's JuiceFS stack fully Cloudflare-native—keeping file data in Cloudflare R2 as today while moving metadata to **Cloudflare D1**—so that:

1. `juicefs format`, `juicefs mount`, `juicefs status`, and `juicefs destroy` work with D1 metadata and R2 objects.
2. LintDrive's desktop app (`lintdrive-core` / `lintdrive-desktop`) accepts the D1 metadata endpoint without putting credentials in URLs.
3. Metadata performance from Europe approaches Singapore by taking advantage of **D1 Read Replication** and edge execution.

---

## 2. JuiceFS 1.4.2 metadata architecture

Inspecting JuiceFS v1.4.2 (`pkg/meta/`) shows three core engine families behind the unified `Meta` / `engine` interfaces:

| Family | Drivers registered | Implementation | Concurrency & transaction model |
| --- | --- | --- | --- |
| **Relational SQL** (`sql.go`) | `postgres`, `mysql`, `sqlite3` | XORM + `database/sql` over TCP or local file | Interactive transactions: `BEGIN`, row locks (`SELECT ... FOR UPDATE`), application logic in Go, multiple `INSERT`/`UPDATE`/`DELETE` statements, `COMMIT`. |
| **Redis** (`redis.go`) | `redis`, `rediss`, `unix` | `go-redis` over TCP/RESP | 60+ Redis commands including Lua scripts (`EVAL`/`EVALSHA`), hashes, sorted sets, sets, `WATCH`/`MULTI`/`EXEC`. |
| **Transactional KV** (`tkv.go`) | `tikv`, `etcd`, `fdb`, `badger`, `memkv` | Sorted byte-key KV store (`tkvClient`) | Serializable or optimistic transactions: read keys (`get`, `gets`, `scan`, `exist`) while tracking versions, buffer writes (`set`, `delete`), commit atomically with conflict check + automatic retry in `kvMeta.txn()`. |

None of the built-in remote metadata drivers speak HTTP/HTTPS natively. Every remote driver uses raw TCP (`postgres`, `mysql`, `redis`), gRPC (`etcd`, `tikv`), or a native C library (`fdb`).

---

## 3. Cloudflare D1 capabilities and hard limits

Cloudflare D1 is a serverless SQLite database backed by Durable Objects. Its architectural limits directly constrain how JuiceFS can use it:

| Property | Workers Paid ($5/mo base) | Workers Free | Impact on JuiceFS metadata |
| --- | --- | --- | --- |
| **Max database size** | 10 GB per DB (1 TB account) | 500 MB per DB | ~10–30 million files/inodes per DB (~300–800 B metadata/file). Sufficient for individual and team volumes; not a single multi-billion-file global cluster. |
| **Databases per account** | 100,000 included ($0.10/mo above) | 10 | **Per-volume / per-tenant D1 databases** are effectively free and isolate size and write throughput per customer. |
| **Write throughput (per DB)** | Single-threaded primary (~200 writes/s realistic ceiling) | Same, plus 100k rows written/day cap | A single volume's writes serialize at its primary Durable Object. Concurrent writers on one volume must minimize round trips and avoid hot-key contention; multi-tenant workloads scale horizontally across DBs. |
| **Interactive transactions** | **Unsupported** (`BEGIN TRANSACTION` rejected) | **Unsupported** | Interactive SQL engines (`sql.go`) cannot run directly against D1. Only single-shot `db.batch([...])` runs inside an implicit atomic SQLite transaction (all-or-nothing rollback on constraint failure). |
| **Bound parameters / statement** | 100 | 100 | Batch reads (`WHERE k IN (...)`), OCC checks, and multi-row upserts must be chunked to <= 90 parameters per SQL statement. |
| **SQL length / value size** | 100 KB SQL; 2 MB per row/BLOB | Same | JuiceFS values are small (~9 B dentries, ~72–81 B attrs, ~24 B per slice; chunk values stay well under 100 KB with compaction). |
| **Query result / duration** | 50 MB max response; 30 s max duration | Same | Large directory scans or `dump`/`gc` scans must be paginated. |
| **Queries per Worker invocation** | 1,000 (`db.batch()` counts as 1) | 50 | Packing OCC checks + writes into a single `db.batch()` keeps every transaction to 1 subrequest. |
| **Read replication & Sessions API** | `read_replication.mode = "auto"` via **Worker binding** `env.DB.withSession(...)` | Same | **Only available through Workers bindings**, not the D1 REST API. Uses session bookmarks (`first-unconstrained`, `first-primary`, or a returned bookmark string) for sequential consistency / read-your-own-writes. Writes always route to the primary. |
| **Included usage / billing** | 25B rows read/mo, 50M rows written/mo, 5 GB storage; overage $0.001/M read, $1/M write, $0.75/GB-mo | 5M reads/day, 100k writes/day | Secondary indexes double billed rows written on every insert/delete. A single `WITHOUT ROWID` clustered table cuts write billing in half and eliminates extra B-tree lookups. |
| **REST API rate limit** | 1,200 req / 5 min (4 req/s) per token | Same | Direct D1 HTTP REST API is unusable for live filesystem metadata. |

---

## 4. Architecture options evaluated

### Option A: Direct D1 REST API from a JuiceFS Go driver

JuiceFS calls `https://api.cloudflare.com/client/v4/accounts/{acct}/d1/database/{db}/query` directly.

- **Pros:** No Cloudflare Worker to deploy.
- **Cons:**
  1. **No D1 Read Replication:** The D1 REST API does not expose the Sessions API; every read hits the primary database. Europe remains ~200+ ms behind Singapore.
  2. **Rate limits:** Cloudflare's control-plane API is rate-limited to 1,200 requests per 5 minutes (4 req/s). A single 472-file repository copy requires >1,500 metadata calls and trips HTTP 429 immediately.
  3. **Security:** Every desktop client would need a Cloudflare API token with D1 privileges.
- **Verdict:** **Rejected.**

### Option B: Cloudflare Worker exposing a protocol stock JuiceFS already speaks

Keep the stock JuiceFS 1.4.2 binary unmodified and put a Cloudflare Worker (plus local proxy if TCP is required) in front of D1 speaking Postgres, MySQL, Redis, or etcd.

- **Postgres / MySQL (`sql.go`):**
  - Cloudflare Workers cannot terminate raw TCP connections, requiring a local TCP-to-HTTPS sidecar daemon on every desktop/host.
  - `pkg/meta/sql.go` relies on interactive transactions (`BEGIN`, `SELECT ... FOR UPDATE`, 5–7 sequential SQL queries per write, `COMMIT`) and XORM DDL introspection (`Sync2`). D1 forbids `BEGIN TRANSACTION`. Emulating interactive locks over stateless HTTP breaks atomicity or requires a stateful coordinator, and still pays 5–7 network RTTs per write (~1.2–1.7 s from Europe to an APAC primary).
- **Redis (`redis.go`):**
  - Also requires a local TCP-to-HTTPS proxy.
  - `pkg/meta/redis.go` uses 60+ Redis commands including Lua scripts (`EVAL`/`EVALSHA`), hashes, sorted sets, sets, and `WATCH`/`MULTI`/`EXEC`. Emulating a Redis + Lua engine on D1 SQLite is complex, fragile, and high-latency.
- **etcd v3 (`tkv_etcd.go`):**
  - Avoids interactive SQL transactions (uses optimistic `ModRevision` `Txn(If/Then)`), but requires full protobuf + gRPC-over-HTTP/2 framing with trailers (awkward in Workers and incompatible with standard HTTP/1.1 proxies), has no native hook for D1 Sessions API bookmarks, and incurs 2 RTTs on every `Lookup` and `Readdir(plus)` plus 3–4 RTTs on `Unlink`/`Rename`.
- **Verdict:** **Rejected.** Emulating legacy TCP/gRPC protocols sacrifices both latency and D1 Read Replication semantics while adding sidecar complexity to the desktop app.

### Option C: Custom SQL driver (`database/sql`) in a JuiceFS fork over a Worker

Implement a Go `database/sql/driver` speaking HTTPS to a D1 Worker and register it with `newSQLMeta`.

- **Pros:** Reuses `pkg/meta/sql.go`.
- **Cons:** Same fatal mismatch with `sql.go`'s interactive transaction model (`BEGIN` / `SELECT ... FOR UPDATE` / 5–7 sequential round trips per mutation). Buffering mutations in Go without server-side locks would break concurrent writes and rename/unlink safety; sending each SQL query individually over HTTPS makes write latency unacceptable across regions.
- **Verdict:** **Rejected.**

### Option D (Selected): Cloudflare Worker (`workers/d1-meta`) + `d1://` Transactional KV engine (`tkv_d1.go`) in JuiceFS 1.4.2

Add a compact `tkvClient` implementation (`pkg/meta/tkv_d1.go`, ~450 LOC) to JuiceFS 1.4.2 that talks HTTP/2 + TLS to a Cloudflare Worker bound directly to D1 (`env.DB`), plus two lightweight 1-RTT compound read endpoints (`/v1/lookup` and `/v1/readdir`).

- **Pros:**
  1. **Reuses all 5,130 lines of battle-tested `pkg/meta/tkv.go`:** Permissions, ACLs, symlinks, hardlinks, POSIX/flock locks, xattrs, trash, quotas, slice compaction, sessions, dump/load, `format`, `mount`, `status`, and `destroy` all work with full POSIX semantics and pass JuiceFS's own `testTKV` and `testMeta` suites.
  2. **Native fit for D1's `db.batch()`:** JuiceFS's TKV layer already uses optimistic concurrency control (just like `tkv_etcd.go` and `tkv_mem.go`). Every read records `(key, ver)`; every write buffers mutations locally and commits in **one atomic `session.batch([...])`** with conflict detection and automatic retry in `kvMeta.txn()`.
  3. **First-class D1 Read Replication:** The Worker runs at the user's nearest Cloudflare edge colo (`SIN` for Singapore, `FRA` for Europe) and uses `env.DB.withSession(bookmark)` so read-only metadata operations hit the nearest D1 read replica in ~10–25 ms globally.
  4. **Minimal round trips:** Compound `/v1/lookup` and `/v1/readdir` execute both the dentry lookup/scan and the inode attribute fetch inside the same Worker invocation against the same local D1 replica—cutting cold walks and uncached lookups from 2 RTTs to **1 RTT**.
  5. **Clean desktop UX:** Zero local proxy daemons. `lintdrive-desktop` passes a credential-free `d1://...` endpoint directly to `juicefs`, with authentication inherited via `META_PASSWORD`.
  6. **Minimal fork surface:** One standalone Go file (`pkg/meta/tkv_d1.go`) plus a ~45-line patch to `pkg/meta/tkv.go` (tagging write transactions vs read-only transactions and wiring the optional 1-RTT lookup/readdir hooks).
- **Cons:**
  1. Requires building/shipping the patched `juicefs-d1` binary (set via `LINTDRIVE_JUICEFS_BIN` in the desktop app) instead of upstream stock JuiceFS.
  2. Cross-region **writes** still travel to the single D1 primary (2 RTTs for OCC `gets` + `txn` commit), though that is still ~3–4× fewer round trips than Postgres's 5–7 interactive SQL RTTs and is hidden completely when LintDrive's optional `--writeback` mode is enabled.

### Note on Durable Objects SQLite

Durable Objects with embedded SQLite offer even lower single-region write latency (no separate D1 hop and full interactive synchronous SQLite transactions inside the DO) and a 10 GB limit per DO, **but** a single Durable Object has no automatic global read replicas. Without manual multi-region caching/replication, Europe reads would still cross the globe to Singapore (~200+ ms). Because our primary bar is making Europe comparable to Singapore using D1 and its built-in read replication, D1 + Workers is the right choice for this evaluation.

---

## 5. Latency per metadata operation (expected vs Postgres)

> **Measured 21 Nov 2026: the estimates below did not hold.** Each file operation sent 6–37 D1 requests
> (not 2–4), and a D1 commit took 75–101 ms inside the Worker from Singapore to the APAC primary
> (20–28 ms when Worker and primary share a region, Frankfurt to WEUR). From HQC1, create+close took
> 493 ms and copying 472 files 300 s (meta-serve: 12.5 ms and 9.2 s). From eu01 with an APAC primary,
> create+close took 1.19 s (Postgres direct at 200 ms: 6.0 s; meta-serve: 0.64 s); uncached GetAttr took
> 33 ms through a European replica. Several eu01 runs failed with EIO/ETIMEDOUT. Full results, method and
> caveats: `coordination/2026-11-21-lintdrive/d1-bench/REPORT.md` in Vas's Master folder;
> reproduce with `scripts/d1-raw-latency.py` and `scripts/d1-bench-host.sh`.

Let $R_{\text{edge}}$ be client-to-nearest-Cloudflare-colo + local D1 replica latency (~10–25 ms in both Singapore and Europe), $R_{\text{primary}}$ be client-to-D1-primary latency (~15 ms same-region, ~180–210 ms cross-region EU↔SG), and $R_{\text{pg}}$ be client-to-HQC1 Postgres RTT (~5 ms from SG01, ~247 ms from EU01).

| Metadata operation | Postgres in SG (`sql.go`) — RTTs | Postgres in SG (EU01 est.) | Naive TKV on D1 — RTTs | Selected `d1://` + fast paths — RTTs | Selected `d1://` APAC primary + auto replicas (SG01 / EU01 est.) |
| --- | --- | ---: | --- | --- | ---: |
| `GetAttr` | 1 SQL | ~247 ms | 1 replica | **1 replica** | ~12 ms / ~15 ms |
| `Read` (chunk slices) | 1 SQL | ~247 ms | 1 replica | **1 replica** | ~12 ms / ~15 ms |
| `Lookup` (entry + attr) | 1 SQL (`JOIN`) | ~247 ms | 2 replica | **1 replica** (`/v1/lookup`) | ~12 ms / ~15 ms |
| `Readdir(plus=1)` | 1 SQL (`JOIN`) | ~247 ms | 2 replica | **1 replica** (`/v1/readdir`) | ~15 ms / ~20 ms |
| `Mknod` / `Create` | 6–7 SQL (`BEGIN`…`COMMIT`) | ~1,500 ms | 2 primary | **2 primary** (`gets` + `txn`) | ~25 ms / ~380 ms |
| `Write` (commit slice) | 5 SQL (`BEGIN`…`COMMIT`) | ~1,235 ms | 2 primary | **2 primary** (`gets` + `txn`) | ~25 ms / ~380 ms |
| `Unlink` | 6–7 SQL | ~1,500 ms | 3 primary | **3 primary** | ~38 ms / ~570 ms |
| `Rename` | 7–9 SQL | ~1,800 ms | 3–4 primary | **3–4 primary** | ~45 ms / ~700 ms |

Key takeaways:
- **Uncached reads and cold directory walks from Europe** drop by **~12–16×** (from ~247 ms/op to ~15–20 ms/op), matching Singapore closely once D1 read replicas warm in Europe.
- **Warm walks and searches** with LintDrive's default mount cache (`--open-cache=1s --readdir-cache --skip-dir-mtime=0s`) are served locally by FUSE/kernel caches in ~5–15 ms in both regions.
- **Metadata writes from Europe** to an APAC primary still cross the WAN, so uncached synchronous writes remain slower from Europe than from Singapore (though still 3–4× faster in metadata RTTs than Postgres in Singapore). Changing D1 primary placement to `weur` flips the write advantage to Europe while keeping Singapore reads fast via APAC replicas.

---

## 6. Detailed design of the selected solution

### 6.1 D1 schema and key/value encoding

```sql
CREATE TABLE IF NOT EXISTS jfs_kv (
  k TEXT PRIMARY KEY,
  v TEXT NOT NULL,
  ver INTEGER NOT NULL DEFAULT 1
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS jfs_occ (
  id INTEGER PRIMARY KEY CHECK (id = 0)
);
```

Why `TEXT` uppercase hex keys + `TEXT` Base64 values + `WITHOUT ROWID`:

1. **Exact lexicographical ordering for arbitrary binary keys:** JuiceFS TKV keys contain binary little-endian inodes, big-endian timestamps/IDs, and arbitrary filenames (including `\x00` and `\xFF`). Mapping each byte to two uppercase hex characters (`0–9`, `A–F`) is a strict order-preserving bijection: for any byte slices $A, B$, `bytes.Compare(A, B) < 0` iff `hexUpper(A) < hexUpper(B)` in SQLite `BINARY` collation. Prefix range scans `WHERE k >= ? AND k < ? ORDER BY k ASC` behave identically to raw byte scans with zero NUL-byte pitfalls.
2. **No D1 BLOB serialization penalty:** D1's Workers binding currently marshals SQLite `BLOB` results through JS number arrays (`number[]`), which expands payloads 3–4× and adds CPU overhead. Storing `v` as Base64 `TEXT` lets the Worker pass values straight between D1 and the HTTP JSON wire format with zero encode/decode work on generic KV operations.
3. **Clustered storage and half the write billing:** `WITHOUT ROWID` stores `(k, v, ver)` directly in the primary B-tree sorted by `k`, eliminating double lookups on point/range reads and avoiding the extra billed row-write per insert/delete that a secondary index on a rowid table incurs in D1.

### 6.2 Atomic OCC transactions over `db.batch()`

Because D1 rejects interactive `BEGIN TRANSACTION`, every mutating transaction runs in two phases matching JuiceFS's `tkv_etcd.go` / `tkv_mem.go` pattern:

1. **Read phase (on primary):** Reads inside `kvMeta.txn()` send `X-D1-Mode: write`, causing the Worker to open `env.DB.withSession("first-primary")`. Every `get`, `gets`, `scan`, and `exist` records the observed `(key -> ver)` in `tx.observed` (recording `ver = 0` when a key is absent).
2. **Atomic commit phase (`POST /v1/txn`):** The client sends all `observed` pairs and buffered `ops` (`set` / `del`). The Worker constructs a single `session.batch([...])` (which D1 executes inside one atomic SQLite transaction):
   - **Absence checks (`ver == 0`)**, chunked <= 90 keys/statement:
     ```sql
     INSERT INTO jfs_occ (id)
     SELECT 1 FROM jfs_kv WHERE k IN (?, ?, ...) LIMIT 1;
     ```
     If any absent key was created concurrently, `SELECT 1` produces a row, inserting `1` violates `CHECK (id = 0)`, and SQLite rolls back the entire batch.
   - **Version checks (`ver > 0`)**, chunked <= 45 keys/statement (91 bound params <= 100):
     ```sql
     INSERT INTO jfs_occ (id)
     SELECT 1 WHERE (
       SELECT COUNT(*) FROM jfs_kv WHERE (k = ? AND ver = ?) OR ...
     ) != ?;
     ```
     If any observed key was updated or deleted concurrently, the count mismatches and `CHECK (id = 0)` aborts and rolls back the entire batch.
   - **Upserts**, chunked <= 30 rows/statement (60 bound params <= 100):
     ```sql
     INSERT INTO jfs_kv (k, v, ver) VALUES (?, ?, 1), ...
     ON CONFLICT(k) DO UPDATE SET v = excluded.v, ver = ver + 1;
     ```
   - **Deletes**, chunked <= 90 keys/statement:
     ```sql
     DELETE FROM jfs_kv WHERE k IN (?, ?, ...);
     ```
   - If the `jfs_occ` constraint triggers, the Worker returns `HTTP 409 Conflict`, which `tkv_d1.go` maps to `errD1Conflict` (`shouldRetry == true`) so JuiceFS's built-in exponential-backoff retry loop cleanly restarts the transaction.

### 6.3 Read replication, Sessions API, and heartbeat isolation

D1 Read Replication requires care to preserve both **read-your-own-writes** and **local replica speed**:

- **Consistency modes** (selectable via URI query `?consistency=session|eventual|strong`):
  - `session` (default): Reads pass the client's `X-D1-Bookmark` header (or `first-unconstrained` before any local write). The Worker calls `env.DB.withSession(bookmark || "first-unconstrained")`, guaranteeing sequential consistency and read-your-own-writes while serving reads from the nearest replica once caught up.
  - `eventual`: Reads always pass `first-unconstrained` (useful in benchmarks to measure raw local replica latency without waiting for a writer's own bookmark to replicate).
  - `strong`: All operations pass `first-primary` (disables replica routing; useful as a benchmark control).
- **Mutating transactions** (`m.txn()` in `pkg/meta/tkv.go`): Tagged via context (`tkvWriteTxnKey`) so their read phase always uses `first-primary`, preventing spurious OCC conflicts caused by read-replica lag.
- **Avoiding heartbeat bookmark pollution:** JuiceFS refreshes its client session (`SE<sid>`, `SH<sid>`, `SI<sid>`) and flushes volume counters (`CusedSpace`, `CtotalInodes`) in the background every ~12 seconds. If a reader mount in Europe advanced its read-path bookmark on its own session heartbeat write to an APAC primary, subsequent reads would stall/redirect to APAC until the heartbeat replicated back to Europe. Therefore `tkv_d1.go` only advances the read-path bookmark when a committed transaction mutates filesystem keys (anything outside `SE`/`SH`/`SI` session keys). Pure reader mounts stay pinned to their local European read replica 100% of the time.
- **Observability headers:** Every Worker response includes `X-D1-Bookmark`, `X-D1-Served-By-Primary`, `X-D1-Served-By-Region`, and `X-Worker-Colo`, enabling deterministic verification of replica hits during regional benchmarks.

### 6.4 Single-RTT compound read fast paths

Two optional interfaces on `tkvClient` eliminate the extra client-to-Worker RTT in `pkg/meta/tkv.go`:

- `POST /v1/lookup`: Given `entryKey` (hex) and `keyPrefix` (hex), reads the dentry row, decodes the 9-byte `[type:1][ino:8 BE]` payload, builds `keyPrefix + "A" + le64(ino) + "I"`, and reads the inode attribute row in the same Worker invocation and D1 session.
- `POST /v1/readdir`: Given `entryPrefix` (hex), `keyPrefix` (hex), `wantAttr`, and `limit`, scans all dentries under `entryPrefix` (paginated internally if needed) and fetches all matching inode attribute rows in a single `session.batch()` inside the same Worker invocation.

Both endpoints fall back seamlessly to standard `tkv` semantics and never bypass permission or cache checks in `kvMeta`.

### 6.5 Endpoint format, authentication, and desktop app integration

- **URI format:**
  - Production / LintDrive desktop: `d1://<worker-host>[/<volume-prefix>][?consistency=session|eventual|strong]`
    - Implies **HTTPS** with full system TLS certificate and hostname verification.
    - Optional path segment namespaces multiple volumes cleanly inside one D1 database (or `/` for a dedicated per-volume database).
  - Local development/testing only (in `juicefs-d1`): `d1+http://127.0.0.1:<port>[/<volume-prefix>]` (rejected by `lintdrive-core` so the desktop app never mounts an unencrypted remote metadata endpoint).
- **Authentication:**
  - Never placed in the URL, query string, or `.env` files.
  - Read by `tkv_d1.go` from `META_PASSWORD` or `META_PASSWORD_FILE` and sent as `Authorization: Bearer <token>`.
  - Verified in the Worker via constant-time HMAC/byte comparison against the Worker secret `META_AUTH_TOKEN`. (Because JuiceFS's `setting` key contains the volume's encrypted R2 format record, the Worker must **never** be deployed unauthenticated on a public `workers.dev` route.)
- **Desktop app (`crates/core` and `crates/desktop`):**
  - `validate_metadata_endpoint` in `crates/core/src/lib.rs` accepts credential-free `d1://` URLs with a non-empty host, no userinfo/password/fragment, and only allowed query parameters (`consistency=session|eventual|strong`).
  - Users point `LINTDRIVE_JUICEFS_BIN` to the `juicefs-d1` binary and `LINTDRIVE_METADATA_ENDPOINT` to `d1://...` with `META_PASSWORD` injected by their Keyholder/runtime binding.

### 6.6 Repository layout

To keep the LintDrive repository lean and reviewable without vendoring upstream JuiceFS:

- `workers/d1-meta/` — TypeScript Cloudflare Worker, D1 schema (`schema.sql`), Wrangler config, and automated Worker unit/integration tests.
- `juicefs-d1/` — Standalone Go files (`pkg/meta/tkv_d1.go`, `pkg/meta/tkv_d1_test.go`), minimal patch against JuiceFS v1.4.2 (`patches/juicefs-v1.4.2.patch`), and reproducible build/test script (`scripts/build-juicefs-d1.sh`).
- `crates/core/` — Endpoint validation and unit tests for `d1://`.
- `scripts/cf-native-benchmark.py` — Cross-region benchmark harness matching `docs/storage-benchmark.md`.
