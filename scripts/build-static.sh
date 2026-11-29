#!/usr/bin/env bash
# Build odm for a release target (fully static on Linux).
# Usage: scripts/build-static.sh <rust-target-triple>
set -euo pipefail

TARGET="${1:-x86_64-unknown-linux-musl}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

case "$TARGET" in
  x86_64-unknown-linux-musl)          LINUX=1 ;;
  aarch64-unknown-linux-musl)         LINUX=1 ;;
  armv7-unknown-linux-musleabihf)     LINUX=1 ;;
  i686-unknown-linux-musl)            LINUX=1 ;;
  x86_64-apple-darwin)                LINUX=0 ;;
  aarch64-apple-darwin)               LINUX=0 ;;
  *) echo "unsupported target: $TARGET" >&2; exit 2 ;;
esac

echo "[1/2] Rust binary ($TARGET)"
if [ "$LINUX" = 1 ]; then
  export RUSTFLAGS="-C relocation-model=static -C link-arg=-no-pie"
fi
if [ "$TARGET" = "x86_64-unknown-linux-musl" ]; then
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc \
    CC_x86_64_unknown_linux_musl=musl-gcc \
    cargo build --release --locked --target "$TARGET" -p odm
else
  cargo zigbuild --release --locked --target "$TARGET" -p odm
fi

BIN="target/$TARGET/release/odm"
echo "[2/2] Verify $BIN"
file "$BIN"
echo "OK: $BIN"
