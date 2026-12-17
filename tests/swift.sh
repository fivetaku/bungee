#!/bin/sh
# Swift 단위 테스트 실행기 (macOS 전용). 실계정·실화면 없이 합성 데이터만 쓴다.
#   sh tests/swift.sh
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
SRC="$ROOT/rust/crates/bungee-cli/src"
TESTS="$ROOT/rust/crates/bungee-cli/tests"

if [ "$(uname -s)" != "Darwin" ]; then
  echo "swift tests need macOS" >&2
  exit 3
fi
if ! command -v xcrun >/dev/null 2>&1; then
  echo "xcrun not found (Xcode command line tools required)" >&2
  exit 3
fi

OUT=$(mktemp -d "${TMPDIR:-/tmp}/bungee-swift.XXXXXX")
trap 'rm -rf "$OUT"' EXIT INT TERM

run() {
  name=$1
  shift
  echo "== $name"
  xcrun --sdk macosx swiftc -parse-as-library -O -module-name "$name" "$@" -o "$OUT/$name"
  "$OUT/$name"
}

run AppChecksTests "$SRC/AppChecks.swift" "$TESTS/AppChecksTests.swift"
run AppReceiptTests "$SRC/AppReceipt.swift" "$TESTS/AppReceiptTests.swift"
echo "swift tests passed"
