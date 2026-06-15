#!/usr/bin/env bash
# Package downloadable artifacts: macOS .app + .dmg, Windows .zip, launchd plist.
# (Unsigned — see DELIVERY.md §5c about Gatekeeper/SmartScreen + code signing.)
set -euo pipefail
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
cd "$(dirname "$0")"
mkdir -p dist
cargo build --release -p clipsync-daemon
cargo build --release -p clipsync-app
ARCH=$(uname -m)

# ---------- macOS .app (menu-bar tray app: LSUIElement = no Dock icon) ----------
APP="dist/clipsync.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/clipsync-app "$APP/Contents/MacOS/clipsync"
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>clipsync</string>
  <key>CFBundleDisplayName</key><string>clipsync</string>
  <key>CFBundleIdentifier</key><string>com.clipsync.daemon</string>
  <key>CFBundleVersion</key><string>0.1.0</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleExecutable</key><string>clipsync</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSUIElement</key><true/>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
</dict></plist>
PLIST
echo "built $APP"

# ---------- .dmg ----------
DMG="dist/clipsync-macos-$ARCH.dmg"
rm -f "$DMG"
STAGE="$(mktemp -d)"
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
hdiutil create -volname "clipsync" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null
rm -rf "$STAGE"
echo "built $DMG"

# ---------- launchd autostart agent ----------
cat > dist/com.clipsync.daemon.plist <<'PL'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.clipsync.daemon</string>
  <key>ProgramArguments</key>
  <array><string>/Applications/clipsync.app/Contents/MacOS/clipsync</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>/tmp/clipsync.out.log</string>
  <key>StandardErrorPath</key><string>/tmp/clipsync.err.log</string>
</dict></plist>
PL
echo "built dist/com.clipsync.daemon.plist"

# ---------- Windows .zip ----------
if [ -f dist/clipsync-daemon-windows-x64.exe ]; then
  WZIP="$PWD/dist/clipsync-windows-x64.zip"
  rm -f "$WZIP"
  WROOT="$(mktemp -d)"; WDIR="$WROOT/clipsync"; mkdir -p "$WDIR"
  cp dist/clipsync-daemon-windows-x64.exe "$WDIR/clipsync.exe"
  cat > "$WDIR/config.json" <<'CFG'
{
  "relay": "wss://clip.43-160-245-214.sslip.io/ws",
  "account": "me",
  "device": "my-windows",
  "token": "<your-relay-token>",
  "group_key": "<same 64-hex group_key as your Mac>",
  "clipboard": "windows",
  "epoch": 1
}
CFG
  cat > "$WDIR/README.txt" <<'TXT'
clipsync (Windows) — E2EE clipboard sync
1) Edit config.json: set token + group_key identical to your Mac.
2) Run:  clipsync.exe --config config.json
3) Copy text anywhere; it syncs to your other devices via the relay.
TXT
  ( cd "$WROOT" && zip -rq "$WZIP" clipsync )
  rm -rf "$WROOT"
  echo "built dist/clipsync-windows-x64.zip"
fi

echo "== packages =="
ls -lh dist/*.dmg dist/*.zip dist/*.plist 2>/dev/null | awk '{print $5, $NF}'
