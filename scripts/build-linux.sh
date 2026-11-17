#!/usr/bin/env bash
# Build vidtrimmer on Linux and package it into dist/.
#
#   scripts/build-linux.sh             check deps, build, make dist/vidtrimmer-<ver>-linux-<arch>.tar.gz
#   scripts/build-linux.sh --install   same, then install for the current user (see install.sh)
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT="$PWD"

if [[ "$(uname -s)" != Linux ]]; then
    echo "this script is for Linux; use scripts/build-macos.sh or scripts/build-windows.ps1" >&2
    exit 1
fi

scripts/check-deps.sh || { echo; echo "fix the missing dependencies above, then rerun" >&2; exit 1; }
echo

cargo build --release

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
ARCH="$(uname -m)"
NAME="vidtrimmer-$VERSION-linux-$ARCH"
OUT="$ROOT/dist/$NAME"

rm -rf "$OUT"
mkdir -p "$OUT/assets"
cp target/release/vidtrimmer "$OUT/"
cp assets/vidtrimmer.svg assets/vidtrimmer.desktop assets/icon-64.rgba "$OUT/assets/"
cp install.sh "$OUT/"
tar -C "$ROOT/dist" -czf "$ROOT/dist/$NAME.tar.gz" "$NAME"

echo
echo "built:    target/release/vidtrimmer"
echo "packaged: dist/$NAME.tar.gz"
echo "          (unpack and run ./install.sh with SKIP_BUILD=1 to install on another machine;"
echo "           it still needs libmpv + ffmpeg installed there)"

if [[ "${1:-}" == "--install" ]]; then
    echo
    SKIP_BUILD=1 ./install.sh
fi
