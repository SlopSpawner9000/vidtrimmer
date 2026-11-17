#!/usr/bin/env bash
# Build vidtrimmer on macOS and wrap it in dist/vidtrimmer.app.
#
# UNTESTED: written without access to a Mac. Expected setup:
#   xcode-select --install
#   brew install rust mpv ffmpeg            (or rustup for rust)
#   brew install librsvg                    (optional, for the app icon)
#
# The .app links against Homebrew's libmpv, so mpv + ffmpeg must stay installed via brew.
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT="$PWD"

if [[ "$(uname -s)" != Darwin ]]; then
    echo "this script is for macOS; use scripts/build-linux.sh or scripts/build-windows.ps1" >&2
    exit 1
fi

scripts/check-deps.sh || { echo; echo "fix the missing dependencies above, then rerun" >&2; exit 1; }
echo

# libmpv lives in Homebrew's prefix, which the linker doesn't search by default on Apple Silicon
for prefix in "$(command -v brew >/dev/null && brew --prefix || true)" /opt/homebrew /usr/local /opt/local; do
    if [[ -n "$prefix" && -e "$prefix/lib/libmpv.dylib" ]]; then
        export LIBRARY_PATH="$prefix/lib${LIBRARY_PATH:+:$LIBRARY_PATH}"
        break
    fi
done

cargo build --release

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
APP="$ROOT/dist/vidtrimmer.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/vidtrimmer "$APP/Contents/MacOS/vidtrimmer"

icon_key=""
if command -v rsvg-convert >/dev/null && command -v iconutil >/dev/null; then
    ICONSET="$ROOT/dist/vidtrimmer.iconset"
    rm -rf "$ICONSET"
    mkdir -p "$ICONSET"
    for s in 16 32 128 256 512; do
        rsvg-convert -w "$s" -h "$s" assets/vidtrimmer.svg -o "$ICONSET/icon_${s}x${s}.png"
        rsvg-convert -w $((s * 2)) -h $((s * 2)) assets/vidtrimmer.svg -o "$ICONSET/icon_${s}x${s}@2x.png"
    done
    iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/vidtrimmer.icns"
    rm -rf "$ICONSET"
    icon_key="<key>CFBundleIconFile</key><string>vidtrimmer</string>"
else
    echo "note: rsvg-convert not found (brew install librsvg); building the .app without an icon" >&2
fi

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>vidtrimmer</string>
    <key>CFBundleDisplayName</key><string>vidtrimmer</string>
    <key>CFBundleIdentifier</key><string>io.github.vidtrimmer</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleExecutable</key><string>vidtrimmer</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
    $icon_key
</dict>
</plist>
EOF

# local, unsigned build: ad-hoc sign so Gatekeeper on Apple Silicon lets it run
command -v codesign >/dev/null && codesign --force --deep --sign - "$APP" >/dev/null 2>&1 || true

echo
echo "built: dist/vidtrimmer.app"
echo "       copy it to /Applications, or run: open dist/vidtrimmer.app"
echo "       note: opening files by double-click in Finder isn't wired up yet; use drag & drop or Cmd+O"
