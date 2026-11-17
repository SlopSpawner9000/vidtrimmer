#!/usr/bin/env bash
# Build and install vidtrimmer for the current user (no root needed).
#
#   ./install.sh               build + install into ~/.local
#   PREFIX=/usr/local SKIP_BUILD=1 sudo -E ./install.sh   system-wide (build as your user first)
#   ./install.sh --uninstall   remove the installed files
set -euo pipefail

cd "$(dirname "$0")"
PREFIX="${PREFIX:-$HOME/.local}"
BIN="$PREFIX/bin/vidtrimmer"
APPS="$PREFIX/share/applications"
ICONS="$PREFIX/share/icons/hicolor"
SIZES=(16 24 32 48 64 128 256)

refresh_caches() {
    command -v update-desktop-database >/dev/null && update-desktop-database -q "$APPS" || true
    command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -q -t -f "$ICONS" || true
}

if [[ "${1:-}" == "--uninstall" ]]; then
    rm -fv "$BIN" "$APPS/vidtrimmer.desktop" "$ICONS/scalable/apps/vidtrimmer.svg"
    for s in "${SIZES[@]}"; do rm -fv "$ICONS/${s}x${s}/apps/vidtrimmer.png"; done
    refresh_caches
    echo "vidtrimmer uninstalled (settings kept in ~/.config/vidtrimmer)"
    exit 0
fi

for dep in mpv ffmpeg ffprobe; do
    command -v "$dep" >/dev/null || echo "warning: '$dep' not found; vidtrimmer needs libmpv, ffmpeg and ffprobe" >&2
done

if [[ -f Cargo.toml ]]; then
    # source checkout: (re)build
    # refresh the embedded window icon from the SVG when the tools are around
    if command -v rsvg-convert >/dev/null && command -v magick >/dev/null; then
        rsvg-convert -w 64 -h 64 assets/vidtrimmer.svg | magick png:- -depth 8 rgba:assets/icon-64.rgba
    fi
    # SKIP_BUILD=1 reuses an existing release build (e.g. when installing system-wide with sudo)
    if [[ "${SKIP_BUILD:-}" != 1 || ! -x target/release/vidtrimmer ]]; then
        cargo build --release
    fi
    SRC_BIN=target/release/vidtrimmer
else
    # unpacked release tarball: prebuilt binary next to this script
    SRC_BIN=./vidtrimmer
fi
[[ -x "$SRC_BIN" ]] || { echo "error: $SRC_BIN not found" >&2; exit 1; }

install -Dm755 "$SRC_BIN" "$BIN"

install -Dm644 assets/vidtrimmer.svg "$ICONS/scalable/apps/vidtrimmer.svg"
if command -v rsvg-convert >/dev/null; then
    for s in "${SIZES[@]}"; do
        mkdir -p "$ICONS/${s}x${s}/apps"
        rsvg-convert -w "$s" -h "$s" assets/vidtrimmer.svg -o "$ICONS/${s}x${s}/apps/vidtrimmer.png"
    done
else
    echo "note: rsvg-convert not found, installing the scalable icon only" >&2
fi

# absolute Exec path so launchers work even when $PREFIX/bin isn't on their PATH
mkdir -p "$APPS"
sed "s|^Exec=vidtrimmer|Exec=$BIN|" assets/vidtrimmer.desktop > "$APPS/vidtrimmer.desktop"
chmod 644 "$APPS/vidtrimmer.desktop"

refresh_caches
echo "installed: $BIN"
echo "           $APPS/vidtrimmer.desktop"
