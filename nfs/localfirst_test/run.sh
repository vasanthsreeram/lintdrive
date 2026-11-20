#!/bin/sh
# Unit tests for local-first mode (nfs/lintdrive_nfs_localfirst.go) without
# building JuiceFS: the shared volume is a plain directory.
# Usage: nfs/localfirst_test/run.sh [go test flags]
set -eu
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$here/../lintdrive_nfs_localfirst.go" "$here/shim.go" "$here/localfirst_test.go" "$work/"
cd "$work"
cat >go.mod <<'MOD'
module lintdrive/localfirst

go 1.21

require (
	github.com/go-git/go-billy/v5 v5.6.0
	github.com/willscott/go-nfs v0.0.4
)
MOD
GOFLAGS=-mod=mod go mod tidy >/dev/null 2>&1 || true
go test "$@" .
