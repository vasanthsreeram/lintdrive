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
git checkout --quiet -- cmd/main.go go.mod go.sum pkg/meta/sql.go
cp "$here"/lintdrive_nfs_*.go "$here"/lintdrive_metaserve_cmd.go cmd/
for c in cmdNFS cmdMetaServe; do
  grep -q "$c()," cmd/main.go || sed -i.orig "s/^\([[:space:]]*\)cmdWebDav(),\$/&\\
\1$c(),/" cmd/main.go
  rm -f cmd/main.go.orig
  grep -q "$c()," cmd/main.go || { echo "could not register $c in cmd/main.go" >&2; exit 1; }
done
# Metadata RPC (see meta_rpc.go): an ldrpc:// client engine and the server
# side of meta-serve. The SQL engine decides whether a removed file is still
# open, and records it for later deletion, with its own session and open
# files; on the server those belong to the client that sent the request.
cp "$here/meta_rpc.go" pkg/meta/lintdrive_meta_rpc.go
cp "$here/meta_rpc_auth.go" pkg/meta/lintdrive_meta_rpc_auth.go
cp "$here/meta_rpc_test.go" pkg/meta/lintdrive_meta_rpc_test.go
cp "$here/meta_rpc_auth_test.go" pkg/meta/lintdrive_meta_rpc_auth_test.go
perl -0pi -e 's/(Nlink == 0 && )m\.sid > 0 \{\n(\s*)opened = m\.of\.IsOpen\(/$1m.ctxSid(ctx) > 0 {\n$2opened = m.ctxIsOpen(ctx, /g == 2 or die "unlink/rename open anchor"' pkg/meta/sql.go
perl -0pi -e 's/if m\.sid > 0 \{\n(\s*)opened = m\.of\.IsOpen\(/if m.ctxSid(ctx) > 0 {\n$1opened = m.ctxIsOpen(ctx, /g == 1 or die "batch unlink open anchor"' pkg/meta/sql.go
perl -0pi -e 's/sustained\{Sid: m\.sid, Inode:/sustained{Sid: m.ctxSid(ctx), Inode:/g == 3 or die "sustained anchor"' pkg/meta/sql.go
go get "github.com/willscott/go-nfs@$go_nfs_version"
# go-nfs answers every WRITE as FILE_SYNC and ignores COMMIT. The adapter
# buffers writes, so patch a copy: a filesystem that buffers answers UNSTABLE,
# and COMMIT flushes the file, which makes fsync() and close() wait until the
# data is stored.
gonfs="$work/go-nfs"
rm -rf "$gonfs"
cp -R "$(go env GOMODCACHE)/github.com/willscott/go-nfs@$go_nfs_version" "$gonfs"
chmod -R u+w "$gonfs"
perl -0pi -e 's/xdr\.Write\(writer, fileSync\)/xdr.Write(writer, writeStabilityFor(fs))/ or die "write anchor"' "$gonfs/nfs_onwrite.go"
cat >>"$gonfs/nfs_onwrite.go" <<'GO'

// writeStabilityFor (added by LintDrive's nfs/build.sh): a filesystem that
// buffers writes answers UNSTABLE, so the client sends COMMIT before it
// treats the data as stored.
func writeStabilityFor(fs billy.Filesystem) writeStability {
	if b, ok := fs.(interface{ BuffersWrites() bool }); ok && b.BuffersWrites() {
		return unstable
	}
	return fileSync
}
GO
perl -0pi -e 's/(\tif !billy\.CapabilityCheck\(fs, billy\.WriteCapability\) \{\n\t\treturn &NFSStatusError\{NFSStatusServerFault, os\.ErrPermission\}\n\t\}\n)/$1\tif c, ok := fs.(interface{ Commit(string) error }); ok {\n\t\tif err := c.Commit(fs.Join(path...)); err != nil {\n\t\t\treturn &NFSStatusError{NFSStatusIO, err}\n\t\t}\n\t}\n/ or die "commit anchor"' "$gonfs/nfs_oncommit.go"
# A CREATE carries size 0; truncating a new, empty file costs a metadata
# transaction and changes nothing.
perl -0pi -e 's/\tif s\.SetSize != nil \{\n/\tif s.SetSize != nil && (curr.Filesize != *s.SetSize || curr.Mode()&os.ModeSymlink != 0) {\n/ or die "setsize anchor"' "$gonfs/file.go"
# Create the file with the requested mode instead of 0666 and a CHMOD after.
perl -0pi -e 's/file, err := fs\.Create\(newFilePath\)/createMode := os.FileMode(0o666)\n\tif attrs.SetMode != nil {\n\t\tcreateMode = os.FileMode(*attrs.SetMode) & os.ModePerm\n\t}\n\tfile, err := fs.OpenFile(newFilePath, os.O_RDWR|os.O_CREATE|os.O_TRUNC, createMode)/ or die "create anchor"' "$gonfs/nfs_oncreate.go"
# Handle a connection's requests concurrently (see go-nfs/conn_concurrent.go).
cp "$here/go-nfs/conn_concurrent.go" "$gonfs/"
perl -0pi -e 's/go c\.serve\(baseCtx\)/go c.serveConcurrent(baseCtx)/ or die "serve anchor"' "$gonfs/server.go"
go mod edit -replace "github.com/willscott/go-nfs=$gonfs"
go mod tidy
go build -trimpath -ldflags "-s -w" -o "$out" .
echo "built $out"
