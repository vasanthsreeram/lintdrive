#!/bin/sh
# Builds lintdrive-juicefs: JuiceFS 1.4.2 with an added `nfs` command that
# serves a volume over NFSv3. Needs Go 1.25 or later and a C compiler (for the
# SQLite driver). Usage: nfs/build.sh [output-path]
set -eu

here=$(cd "$(dirname "$0")" && pwd)
out=${1:-"$here/lintdrive-juicefs"}
work=${LINTDRIVE_NFS_WORK:-"$here/.build"}
juicefs_version=v1.4.2
go_nfs_version=v0.0.4

if [ ! -d "$work/juicefs/.git" ]; then
  rm -rf "$work/juicefs"
  mkdir -p "$work"
  git clone --quiet --depth 1 --branch "$juicefs_version" https://github.com/juicedata/juicefs.git "$work/juicefs"
fi
cd "$work/juicefs"
git checkout --quiet -- cmd/main.go go.mod go.sum
cp "$here"/lintdrive_nfs_*.go cmd/
grep -q 'cmdNFS(),' cmd/main.go || sed -i.orig 's/^\([[:space:]]*\)cmdWebDav(),$/&\
\1cmdNFS(),/' cmd/main.go
rm -f cmd/main.go.orig
grep -q 'cmdNFS(),' cmd/main.go || { echo "could not register cmdNFS in cmd/main.go" >&2; exit 1; }
go get "github.com/willscott/go-nfs@$go_nfs_version"
go mod tidy
go build -trimpath -ldflags "-s -w" -o "$out" .
echo "built $out"
