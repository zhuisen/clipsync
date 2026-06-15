#!/usr/bin/env bash
# Build a Windows clipsync.exe from macOS — the ONLY reliable cross path per
# Tauri (deep-research 2026-06-15): MSVC target via cargo-xwin, NOT windows-gnu.
#
# Prereqs (one-time):
#   cargo install cargo-xwin
#   rustup target add x86_64-pc-windows-msvc
#   brew install llvm            # provides llvm-lib / lld-link / clang-cl (cargo-xwin needs them)
#
# Output: dist/clipsync-windows-x64.{exe,zip} — a SELF-CONTAINED exe
#   - no WebView2Loader.dll (statically linked, MSVC only)
#   - no VC++ runtime (crt-static)
#   - needs only the WebView2 Runtime on the target (Win10/11 usually have it)
set -euo pipefail
export PATH="/opt/homebrew/opt/llvm/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
export RUSTFLAGS="-C target-feature=+crt-static"
cd "$(dirname "$0")"

echo "== cargo-xwin MSVC build (crt-static, self-contained) =="
cargo xwin build --release -p clipsync-tauri --target x86_64-pc-windows-msvc

EXE=target/x86_64-pc-windows-msvc/release/clipsync-tauri.exe
file "$EXE" | sed 's/.*: //'
echo "== import check (should show NO WebView2Loader.dll / VCRUNTIME) =="
llvm-readobj --coff-imports "$EXE" 2>/dev/null | grep -iE "Name:.*(vcruntime|WebView2Loader)" || echo "  ✓ self-contained"

mkdir -p dist
cp "$EXE" dist/clipsync-windows-x64.exe
WROOT="$(mktemp -d)/clipsync"; mkdir -p "$WROOT"
cp "$EXE" "$WROOT/clipsync.exe"
cat > "$WROOT/config.json" <<'CFG'
{
  "relay": "wss://clip.43-160-245-214.sslip.io/ws",
  "account": "me",
  "token": "<your-relay-token>",
  "group_key": "<same 64-hex group_key as your Mac>",
  "device": "My-PC",
  "clipboard": "windows",
  "epoch": 1
}
CFG
cat > "$WROOT/README.txt" <<'TXT'
clipsync (Windows, MSVC self-contained)

SETUP (required — sync won't work until you do this):
1) Edit config.json (in THIS folder, next to clipsync.exe — portable mode reads it
   here, NOT %USERPROFILE%/.config). Replace the two placeholders with the SAME
   values from your Mac's ~/.config/clipsync/config.json:
     - "token":     copy verbatim from the Mac config
     - "group_key": copy verbatim (the 64-hex string) — must match EXACTLY
   Keep "relay", "account" and "epoch" identical to the Mac too.
2) IMPORTANT: set "device" to a name DIFFERENT from your Mac's device name. The
   device id is derived from this name; if two machines share a name they get the
   same id and silently ignore each other's clips (no sync). e.g. "My-PC".
3) Double-click clipsync.exe. If the config panel still warns "尚未填好
   token/group_key", the placeholders weren't replaced or group_key is wrong.

RUNTIME:
4) Needs the WebView2 Runtime (Win10/11 usually have it). If the window does NOT
   open (process shows in Task Manager but no UI) install "Edge WebView2 Runtime".
   No WebView2Loader.dll and no VC++ runtime needed (statically linked).

UPDATING:
5) To update later, replace ONLY clipsync.exe and keep your filled-in config.json.
TXT
rm -f dist/clipsync-windows-x64.zip
( cd "$(dirname "$WROOT")" && zip -rq "$OLDPWD/dist/clipsync-windows-x64.zip" clipsync )
echo "== done =="; ls -lh dist/clipsync-windows-x64.* | awk '{print $5, $NF}'
