#!/usr/bin/env bash
set -euo pipefail

# End-to-end local integration test:
# Runs workers/d1-meta on real Cloudflare workerd + local D1 via `wrangler dev --local`,
# formats a JuiceFS volume with juicefs-d1, mounts independent writer & reader FUSE
# mounts, exercises POSIX ops & cross-mount visibility, checks D1 fast-path telemetry,
# and cleanly destroys the volume.

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
JFS_BIN="${1:-/tmp/juicefs-d1-bin/juicefs-d1}"
read -r PORT INSPECTOR_PORT < <(python3 -c '
import socket
s1 = socket.socket(); s1.bind(("127.0.0.1", 0)); p1 = s1.getsockname()[1]
s2 = socket.socket(); s2.bind(("127.0.0.1", 0)); p2 = s2.getsockname()[1]
s1.close(); s2.close()
print(p1, p2)
')
PORT="${D1_E2E_PORT:-$PORT}"
TOKEN="local-e2e-synthetic-token"

if [[ ! -x "$JFS_BIN" ]]; then
  echo "ERROR: juicefs-d1 binary not found at $JFS_BIN" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d /tmp/lintdrive-d1-e2e.XXXXXX)"
WORKER_PID=""
MOUNTED=()

cleanup() {
  set +e
  for mp in "${MOUNTED[@]:-}"; do
    if [[ -n "$mp" ]]; then
      "$JFS_BIN" umount "$mp" >/dev/null 2>&1 || fusermount3 -u "$mp" >/dev/null 2>&1 || true
    fi
  done
  if [[ -n "$WORKER_PID" ]]; then
    kill "$WORKER_PID" >/dev/null 2>&1 || true
    wait "$WORKER_PID" >/dev/null 2>&1 || true
  fi
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

export XDG_CONFIG_HOME="$TMP_DIR/xdg"
export HOME="$TMP_DIR/home"
mkdir -p "$XDG_CONFIG_HOME" "$HOME" "$TMP_DIR/objects" "$TMP_DIR/writer" "$TMP_DIR/reader"

echo "Starting local Cloudflare Worker + D1 via wrangler dev --local on 127.0.0.1:$PORT (inspector $INSPECTOR_PORT)..."
(
  cd "$ROOT_DIR/workers/d1-meta"
  wrangler dev --local --ip 127.0.0.1 --port "$PORT" \
    --inspector-port "$INSPECTOR_PORT" \
    --persist-to "$TMP_DIR/wrangler-state" \
    --var "META_AUTH_TOKEN:$TOKEN" \
    --show-interactive-dev-session=false \
    >"$TMP_DIR/worker.log" 2>&1
) &
WORKER_PID=$!

for _ in $(seq 1 120); do
  if ! kill -0 "$WORKER_PID" 2>/dev/null; then
    echo "Worker exited prematurely. Log:" >&2
    cat "$TMP_DIR/worker.log" >&2
    exit 1
  fi
  if curl -sf -H "Authorization: Bearer $TOKEN" "http://127.0.0.1:$PORT/health" >"$TMP_DIR/health.json" 2>/dev/null; then
    break
  fi
  sleep 0.5
done

if [[ ! -s "$TMP_DIR/health.json" ]]; then
  echo "Worker failed to start. Log:" >&2
  cat "$TMP_DIR/worker.log" >&2
  exit 1
fi
echo "Worker health: $(cat "$TMP_DIR/health.json")"

export META_PASSWORD="$TOKEN"
META_URL="d1+http://127.0.0.1:$PORT/e2e-vol"

echo "Formatting JuiceFS volume on local D1..."
"$JFS_BIN" format --storage file --bucket "$TMP_DIR/objects" --trash-days 0 "$META_URL" lintdrive-e2e

echo "Mounting independent writer and reader FUSE mounts..."
JFS_D1_STATS_FILE="$TMP_DIR/writer-stats.json" \
  "$JFS_BIN" mount --background --backup-meta 0 --no-usage-report \
  --open-cache=1s --readdir-cache --skip-dir-mtime=0s \
  --cache-dir "$TMP_DIR/cache-w" --cache-size 128 \
  --log "$TMP_DIR/writer.log" "$META_URL" "$TMP_DIR/writer"
MOUNTED+=("$TMP_DIR/writer")

JFS_D1_STATS_FILE="$TMP_DIR/reader-stats.json" \
  "$JFS_BIN" mount --background --backup-meta 0 --no-usage-report \
  --open-cache=1s --readdir-cache --skip-dir-mtime=0s \
  --cache-dir "$TMP_DIR/cache-r" --cache-size 128 \
  --log "$TMP_DIR/reader.log" "$META_URL" "$TMP_DIR/reader"
MOUNTED+=("$TMP_DIR/reader")

echo "Running POSIX filesystem verification across writer and reader mounts..."
python3 - "$TMP_DIR/writer" "$TMP_DIR/reader" <<'PY'
import hashlib, os, sys, time
from pathlib import Path

w = Path(sys.argv[1])
r = Path(sys.argv[2])

# 1. Nested directory creation and file writes with fsync
(w / "a" / "b" / "c").mkdir(parents=True)
payloads = {}
for i in range(25):
    rel = Path("a/b/c") / f"file-{i:02d}.bin"
    data = os.urandom(4096 + i * 137)
    payloads[rel] = hashlib.sha256(data).hexdigest()
    with (w / rel).open("xb") as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())

# 2. Verify all 25 files on independent reader mount
for rel, expected_sha in payloads.items():
    deadline = time.monotonic() + 10
    while True:
        try:
            got = (r / rel).read_bytes()
            assert hashlib.sha256(got).hexdigest() == expected_sha, f"sha mismatch on {rel}"
            break
        except FileNotFoundError:
            if time.monotonic() > deadline:
                raise
            time.sleep(0.05)

# 3. Directory walk on reader matches writer
listed = sorted(p.name for p in (r / "a/b/c").iterdir())
assert len(listed) == 25, f"expected 25 files, got {len(listed)}"

# 4. Rename, overwrite, symlink, hardlink, unlink
src = w / "a/b/c/file-00.bin"
dst = w / "a/b/c/renamed-00.bin"
src.rename(dst)
assert (r / "a/b/c/renamed-00.bin").exists()
# Reader has default 1s entry cache; poll briefly for cached old dentry to expire.
deadline = time.monotonic() + 3
while (r / "a/b/c/file-00.bin").exists():
    if time.monotonic() > deadline:
        raise AssertionError("old name still visible on reader after entry-cache TTL")
    time.sleep(0.05)

(w / "a/link.bin").symlink_to("b/c/renamed-00.bin")
assert os.readlink(r / "a/link.bin") == "b/c/renamed-00.bin"

os.link(dst, w / "a/hardlink.bin")
deadline = time.monotonic() + 3
while (r / "a/hardlink.bin").stat().st_nlink != 2:
    if time.monotonic() > deadline:
        raise AssertionError("hardlink nlink did not update to 2")
    time.sleep(0.05)

(w / "a/hardlink.bin").unlink()
deadline = time.monotonic() + 3
while (r / "a/b/c/renamed-00.bin").stat().st_nlink != 1:
    if time.monotonic() > deadline:
        raise AssertionError("nlink did not drop back to 1 after unlink")
    time.sleep(0.05)

# 5. Large 6 MiB multi-block write & SHA-256 read verification
big = os.urandom(6 * 1024 * 1024)
big_sha = hashlib.sha256(big).hexdigest()
with (w / "big.dat").open("xb") as f:
    f.write(big)
    f.flush()
    os.fsync(f.fileno())
assert hashlib.sha256((r / "big.dat").read_bytes()).hexdigest() == big_sha

print("ALL POSIX E2E CHECKS PASSED (25 files, nested dirs, rename, symlink, hardlink, 6 MiB multi-block)")
PY

echo "Checking juicefs-d1 status..."
STATUS_JSON="$("$JFS_BIN" status "$META_URL")"
UUID="$(python3 -c 'import json,sys,re; m=re.search(r"\"UUID\":\s*\"([0-9a-f-]{36})\"", sys.stdin.read()); assert m; print(m.group(1))' <<<"$STATUS_JSON")"
echo "Volume UUID: $UUID"

echo "Unmounting and inspecting D1 telemetry..."
"$JFS_BIN" umount "$TMP_DIR/reader"
"$JFS_BIN" umount "$TMP_DIR/writer"
MOUNTED=()

for _ in $(seq 1 40); do
  if [[ -s "$TMP_DIR/reader-stats.json" && -s "$TMP_DIR/writer-stats.json" ]]; then
    break
  fi
  sleep 0.1
done

echo "Reader D1 stats: $(cat "$TMP_DIR/reader-stats.json")"
echo "Writer D1 stats: $(cat "$TMP_DIR/writer-stats.json")"

python3 - "$TMP_DIR/reader-stats.json" "$TMP_DIR/writer-stats.json" <<'PY'
import json, sys
r = json.loads(open(sys.argv[1]).read())
w = json.loads(open(sys.argv[2]).read())
assert r["fast_lookups"] > 0, f"expected fast_lookups > 0: {r}"
assert r["fast_readdirs"] > 0, f"expected fast_readdirs > 0: {r}"
assert r["reads"] > 0 and w["writes"] > 0
print("D1 TELEMETRY VERIFIED OK")
PY

echo "Destroying test volume..."
"$JFS_BIN" destroy --yes "$META_URL" "$UUID"
echo "E2E TEST COMPLETE!"
