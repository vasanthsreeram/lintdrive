#!/bin/sh
# Start or stop one LintDrive NFS client (server process + macOS NFS mount).
# Usage: bench/lintdrive-mount.sh up|down|fresh NAME PORT
# Env: LD_BIN (lintdrive-juicefs), LD_META (metadata URL), LD_WORK (state dir),
#      LD_FLAGS (extra JuiceFS flags), LD_NFS_OPTS (mount_nfs options),
#      LD_LOCAL_FIRST=1 (serve in local-first mode from $LD_WORK/lf/NAME; `fresh` empties it).
set -eu
cmd=$1 name=$2 port=$3
work=${LD_WORK:?}
mnt="$work/mnt/$name" cache="$work/cache/$name" lf="$work/lf/$name"
opts=${LD_NFS_OPTS:-tcp,vers=3,nolocks,locallocks,actimeo=1}
down() {
  umount "$mnt" 2>/dev/null || umount -f "$mnt" 2>/dev/null || true
  if [ -f "$work/run/$name.pid" ]; then
    pid=$(cat "$work/run/$name.pid")
    kill -TERM "$pid" 2>/dev/null || true
    i=0; while kill -0 "$pid" 2>/dev/null && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
    rm -f "$work/run/$name.pid"
  fi
}
up() {
  mkdir -p "$mnt" "$cache" "$work/run" "$work/log"
  lfflags=""
  [ -z "${LD_LOCAL_FIRST:-}" ] || lfflags="--local-first $lf"
  "$LD_BIN" nfs --no-usage-report --backup-meta 0 --cache-dir "$cache" --cache-size 2048 --open-cache=1s \
    --log "$work/log/$name.log" ${LD_FLAGS:-} $lfflags "$LD_META" "127.0.0.1:$port" >>"$work/log/$name.out" 2>&1 &
  echo $! >"$work/run/$name.pid"
  i=0; until nc -z 127.0.0.1 "$port" 2>/dev/null; do sleep 0.02; i=$((i+1)); [ $i -lt 1500 ] || { echo "server $name did not start" >&2; exit 1; }; done
  mount_nfs -o "port=$port,mountport=$port,$opts" 127.0.0.1:/ "$mnt"
}
case $cmd in
  up) up ;;
  down) down ;;
  fresh) down; rm -rf "$cache" "$lf"; up ;;
esac
