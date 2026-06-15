#!/usr/bin/env bash
# Build distributable binaries for all targets.
#   - macOS daemon (native arm64)
#   - Windows daemon (.exe, cross-compiled x86_64-pc-windows-gnu; needs mingw-w64)
#   - relay (native macOS + linux/amd64 for the VPS)
set -euo pipefail
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
cd "$(dirname "$0")"
mkdir -p dist

echo "== macOS daemon (native) =="
cargo build --release -p clipsync-daemon
cp target/release/clipsync-daemon "dist/clipsync-daemon-macos-$(uname -m)"

echo "== Windows daemon (.exe) =="
if command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
  cargo build --release -p clipsync-daemon --target x86_64-pc-windows-gnu
  cp target/x86_64-pc-windows-gnu/release/clipsync-daemon.exe dist/clipsync-daemon-windows-x64.exe
else
  echo "  (skip: mingw-w64 not installed — run: brew install mingw-w64)"
fi

echo "== relay =="
go -C clipsync-relay build -o "../dist/clipsync-relay-macos-$(uname -m)" .
GOOS=linux GOARCH=amd64 go -C clipsync-relay build -o ../dist/clipsync-relay-linux-amd64 .

echo "== artifacts =="
ls -lh dist/ | awk 'NR>1{print $5, $NF}'
