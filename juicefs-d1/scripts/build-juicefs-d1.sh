#!/usr/bin/env bash
set -euo pipefail

# Build and optionally test JuiceFS Community Edition v1.4.2 with LintDrive's
# Cloudflare D1 metadata engine (`d1://` and `d1+http://`).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
JUICEFS_VERSION="v1.4.2"
SRC_DIR="${JUICEFS_SRC_DIR:-/tmp/juicefs-v1.4.2}"
BUILD_DIR="${JUICEFS_BUILD_DIR:-/tmp/juicefs-d1-build}"
OUT_BIN="${1:-$BUILD_DIR/juicefs-d1}"
RUN_TESTS="${RUN_TESTS:-0}"

if [[ ! -d "$SRC_DIR/.git" ]]; then
  echo "Cloning JuiceFS $JUICEFS_VERSION into $SRC_DIR..."
  git clone --depth 1 --branch "$JUICEFS_VERSION" https://github.com/juicedata/juicefs.git "$SRC_DIR"
fi

rm -rf "$BUILD_DIR"
mkdir -p "$(dirname "$OUT_BIN")"
cp -a "$SRC_DIR" "$BUILD_DIR"

cp "$ROOT_DIR/pkg/meta/tkv_d1.go" "$BUILD_DIR/pkg/meta/tkv_d1.go"
cp "$ROOT_DIR/pkg/meta/tkv_d1_test.go" "$BUILD_DIR/pkg/meta/tkv_d1_test.go"

(
  cd "$BUILD_DIR"
  git apply "$ROOT_DIR/patches/juicefs-v1.4.2.patch"

  if [[ "$RUN_TESTS" == "1" ]]; then
    echo "Running JuiceFS D1 metadata engine tests..."
    go test -v -count=1 ./pkg/meta -run 'TestD1'
  fi

  echo "Building $OUT_BIN..."
  go build -tags "noetcd notikv nofdb" -o "$OUT_BIN" .
)

echo "Built: $OUT_BIN"
"$OUT_BIN" --version
