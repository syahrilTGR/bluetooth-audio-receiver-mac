#!/bin/bash
# Build the release binary and package /Applications/BT Audio Receiver SYH.app
# (/Applications, not ~/Applications: Spotlight / the macOS 26 Apps launcher
# largely ignore the home folder. Writable without sudo for admin users.)
# (LSUIElement menu bar app, ad-hoc signed, no sudo).
set -euo pipefail

export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_DIR="/Applications/BT Audio Receiver SYH.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"
INFO_PLIST="$CONTENTS_DIR/Info.plist"
BINARY_SRC="$CARGO_TARGET_DIR/release/receiver"
BINARY_DST="$MACOS_DIR/syahril-mac-receiver"

cd "$REPO_ROOT"
cargo build --release -p receiver

mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"
# Remove stale AppleDouble files from previous packaging runs.
find "$APP_DIR" -name '._*' -delete 2>/dev/null || true

cp "$BINARY_SRC" "$BINARY_DST"
chmod 0755 "$BINARY_DST"

# AppIcon.icns generated from the same motif as the menu bar template icon.
python3 "$REPO_ROOT/scripts/generate-app-icon.py" "$RESOURCES_DIR/AppIcon.icns"

cat > "$INFO_PLIST" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>local.syahril.bt-audio-receiver</string>
    <key>CFBundleName</key>
    <string>BT Audio Receiver SYH</string>
    <key>CFBundleDisplayName</key>
    <string>BT Audio Receiver SYH</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleExecutable</key>
    <string>syahril-mac-receiver</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
</dict>
</plist>
PLIST

plutil -lint "$INFO_PLIST"
codesign --force --deep --sign - "$APP_DIR"
codesign --verify --verbose=2 "$APP_DIR"

# Register with LaunchServices + Spotlight so the Apps launcher finds it.
LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
"$LSREGISTER" -f "$APP_DIR"
mdimport "$APP_DIR" || true

echo "Packaged: $APP_DIR"
