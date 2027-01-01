#!/bin/bash
# Build uast4rs release binary for the current platform and create a tarball + sha256.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR"
export PATH="$HOME/.cargo/bin:$PATH"

if ! command -v cargo >/dev/null 2>&1; then
  echo "cargo not found" >&2
  exit 1
fi

VERSION="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' Cargo.toml | head -1)"
TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/uast4rs-target}"
DIST_DIR="${DIST_DIR:-$ROOT_DIR/dist}"
OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
ARCH="$(uname -m)"
case "$ARCH" in
  x86_64) ARCH="x64" ;;
  aarch64|arm64) ARCH="arm64" ;;
esac

mkdir -p "$DIST_DIR"
CARGO_TARGET_DIR="$TARGET_DIR" cargo build --release --offline --locked
BIN="$TARGET_DIR/release/uast4rs"
if [ ! -f "$BIN" ]; then
  echo "release binary not found: $BIN" >&2
  exit 1
fi

PACKAGE="uast4rs-${VERSION}-${OS}-${ARCH}"
STAGE="$(mktemp -d /tmp/${PACKAGE}.XXXXXX)"
mkdir -p "$STAGE/$PACKAGE"
cp "$BIN" "$STAGE/$PACKAGE/uast4rs"
cp README.md "$STAGE/$PACKAGE/README.md"
if [ -f Cargo.toml ]; then cp Cargo.toml "$STAGE/$PACKAGE/Cargo.toml"; fi
tar -C "$STAGE" -czf "$DIST_DIR/${PACKAGE}.tar.gz" "$PACKAGE"
rm -rf "$STAGE"
if command -v sha256sum >/dev/null 2>&1; then
  (cd "$DIST_DIR" && sha256sum "${PACKAGE}.tar.gz" > "${PACKAGE}.tar.gz.sha256")
else
  (cd "$DIST_DIR" && shasum -a 256 "${PACKAGE}.tar.gz" > "${PACKAGE}.tar.gz.sha256")
fi
echo "artifact: $DIST_DIR/${PACKAGE}.tar.gz"
echo "checksum: $DIST_DIR/${PACKAGE}.tar.gz.sha256"
