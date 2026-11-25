#!/usr/bin/env bash
set -euo pipefail
if [[ $# -ne 7 ]]; then
  echo "usage: META_PASSWORD=... $0 JUICEFS_BIN UPSTREAM_PORT COUNTER_PORT DBNAME WORKDIR LABEL WORKLOADS" >&2
  exit 2
fi
JFS="$1"; UP="$2"; CP="$3"; DB="$4"; WORK="$5"; LABEL="$6"; WL="$7"
HERE="$(cd "$(dirname "$0")" && pwd)"
N="${N:-20}"
Q="sslmode=disable&max_open_conns=${MAX_OPEN_CONNS:-1}"
direct="postgres://postgres@127.0.0.1:$UP/$DB?$Q"
counted="postgres://postgres@127.0.0.1:$CP/$DB?$Q"
mkdir -p "$WORK/results"
objs="$WORK/objects-$LABEL"; rm -rf "$objs"; mkdir -p "$objs"
echo "== $LABEL workloads=[$WL] $(date -u +%H:%M:%S)"
"$JFS" format --no-update --storage file --bucket "$objs/" --trash-days 0 "$direct" "$LABEL" >"$WORK/format-$LABEL.log" 2>&1
set +e
python3 "$HERE/cf-native-benchmark.py" --mode probe --single-mount --juicefs-bin "$JFS" --meta "$direct" \
  --corpus "$WORK/data/corpus" --repo "$WORK/data/flask.git" --label "$LABEL" --rt-samples 0 \
  --meta-samples "$N" --workloads "$WL" --out "$WORK/results/probe-$LABEL.json" >"$WORK/results/probe-$LABEL.log" 2>&1
rc=$?
stats="$WORK/counter-$LABEL.json"
python3 "$HERE/pg-wire-counter.py" "$CP" "$UP" "$stats" &
counter=$!
sleep 1
python3 "$HERE/cf-native-benchmark.py" --mode probe --single-mount --juicefs-bin "$JFS" --meta "$counted" \
  --stats-file "$stats" --corpus "$WORK/data/corpus" --label "$LABEL-rt" --rt-samples 3 \
  --meta-samples 3 --workloads "" --out "$WORK/results/probe-$LABEL-rt.json" >"$WORK/results/probe-$LABEL-rt.log" 2>&1
rc2=$?
kill "$counter"
set -e
echo "   timing exit $rc, round-trip exit $rc2 $(date -u +%H:%M:%S)"
sleep "${SINGLE_MOUNT_SETTLE_S:-10}"
uuid="$("$JFS" status "$direct" 2>/dev/null | python3 -c 'import sys,re; m=re.search(r"\"UUID\":\s*\"([0-9a-f-]{36})\"", sys.stdin.read()); print(m.group(1) if m else "")')"
[[ -n "$uuid" ]] && "$JFS" destroy --yes "$direct" "$uuid" >"$WORK/destroy-$LABEL.log" 2>&1 && echo "   destroyed $LABEL"
rm -rf "$objs"
