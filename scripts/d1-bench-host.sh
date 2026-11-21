#!/usr/bin/env bash
# Run the D1 op probe from this host against each named database on the bench Worker.
#   META_PASSWORD_FILE=token scripts/d1-bench-host.sh JUICEFS_BIN WORKER_HOST WORKDIR LABEL "db1:workloads db2:workloads"
# Each database gets a fresh volume (prefix LABEL-db) with a local file object store, so the
# numbers isolate metadata; the volume is destroyed afterwards.
set -euo pipefail
JFS="$1"; HOST="$2"; WORK="$3"; LABEL="$4"; PLAN="$5"
HERE="$(cd "$(dirname "$0")" && pwd)"
: "${META_PASSWORD_FILE:?}"
N="${N:-20}"
mkdir -p "$WORK/results"
for item in $PLAN; do
  db="${item%%:*}"; wl="${item#*:}"; [[ "$wl" == "$item" ]] && wl=""
  vol="$LABEL-$db"; meta="d1://$HOST/db/$db/$vol"
  objs="$WORK/objects-$vol"; rm -rf "$objs"; mkdir -p "$objs"
  echo "== $vol workloads=[$wl] $(date -u +%H:%M:%S)"
  "$JFS" format --storage file --bucket "$objs/" --trash-days 0 "$meta" "$vol" >"$WORK/format-$vol.log" 2>&1
  # A new process starts without a D1 bookmark and may read a replica that has not seen
  # the format yet ("database is not formatted"); give replication a moment.
  sleep "${FORMAT_SETTLE_S:-10}"
  set +e
  PROBE_RMTREE="${RMTREE:-0}" python3 "$HERE/cf-native-benchmark.py" --mode probe --juicefs-bin "$JFS" --meta "$meta" \
    --corpus "$WORK/data/corpus" --repo "$WORK/data/flask.git" --label "$vol" \
    --meta-samples "$N" --workloads "$wl" --out "$WORK/results/probe-$vol.json" \
    >"$WORK/results/probe-$vol.log" 2>&1
  rc=$?
  # Second pass, reads only, with the reader on eventual consistency (nearest replica, no bookmark).
  python3 "$HERE/cf-native-benchmark.py" --mode probe --juicefs-bin "$JFS" --meta "$meta" \
    --reader-meta "$meta?consistency=eventual" --reads-only --corpus "$WORK/data/corpus" \
    --label "$vol-eventual" --meta-samples "$N" --workloads "" \
    --out "$WORK/results/probe-$vol-eventual.json" >"$WORK/results/probe-$vol-eventual.log" 2>&1
  rc2=$?
  set -e
  echo "   probe exit $rc, eventual reads exit $rc2 $(date -u +%H:%M:%S)"
  uuid="$("$JFS" status "$meta" 2>/dev/null | python3 -c 'import sys,re; m=re.search(r"\"UUID\":\s*\"([0-9a-f-]{36})\"", sys.stdin.read()); print(m.group(1) if m else "")')"
  [[ -n "$uuid" ]] && "$JFS" destroy --yes "$meta" "$uuid" >"$WORK/destroy-$vol.log" 2>&1 && echo "   destroyed $vol"
  rm -rf "$objs"
done
