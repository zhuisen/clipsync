#!/usr/bin/env bash
# Build a proper, installable macOS app + .dmg for clipsync — no tauri-cli needed,
# uses only system tools (sips / iconutil / hdiutil / codesign).
# Output: dist/clipsync.app  +  dist/clipsync-macos.dmg
# Also (re)installs the bundle to /Applications so the running app is the real bundle.
set -euo pipefail
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
cd "$(dirname "$0")"

VERSION="$(grep -m1 '"version"' clipsync-tauri/tauri.conf.json | sed -E 's/.*"version": *"([^"]+)".*/\1/')"
BIN="target/release/clipsync-tauri"
ICON_SRC="clipsync-tauri/icons/icon-source.png"
APP="dist/Clipsync.app"
DMG="dist/clipsync-macos.dmg"
mkdir -p dist

echo "== build release binary (v$VERSION) =="
cargo build --release -p clipsync-tauri 2>&1 | tail -1

echo "== generate clipsync.icns from $ICON_SRC =="
ICONSET="$(mktemp -d)/clipsync.iconset"; mkdir -p "$ICONSET"
for s in 16 32 128 256 512; do
  sips -z "$s" "$s"     "$ICON_SRC" --out "$ICONSET/icon_${s}x${s}.png"    >/dev/null
  d=$((s*2)); sips -z "$d" "$d" "$ICON_SRC" --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o /tmp/clipsync.icns

echo "== assemble $APP =="
rm -rf "$APP"; mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/clipsync"
cp /tmp/clipsync.icns "$APP/Contents/Resources/clipsync.icns"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>clipsync</string>
  <key>CFBundleIdentifier</key><string>com.clipsync.app</string>
  <key>CFBundleName</key><string>Clipsync</string>
  <key>CFBundleDisplayName</key><string>Clipsync</string>
  <key>CFBundleIconFile</key><string>clipsync</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>10.15</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSUIElement</key><true/>
</dict></plist>
PLIST
codesign --force --deep -s - "$APP" 2>&1 | tail -1

echo "== build $DMG =="
STAGE="$(mktemp -d)/dmg"; mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
rm -f "$DMG"
hdiutil create -volname "Clipsync" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null

echo "== install to /Applications + relaunch =="
pkill -f "Contents/MacOS/clipsync" 2>/dev/null || true; sleep 1
rm -rf /Applications/clipsync.app /Applications/Clipsync.app
cp -R "$APP" /Applications/Clipsync.app
open /Applications/Clipsync.app || true

echo "== done =="
ls -lh "$DMG" | awk '{print "DMG:", $5, $NF}'
du -sh "$APP" | awk '{print "APP:", $1}'
