#!/usr/bin/env bash
# Build a real Windows installer (NSIS .exe) from macOS: cross-compile the exe with
# cargo-xwin, then package it with makensis (brew install makensis).
# Output: dist/clipsync-setup.exe  (per-user install, Start Menu shortcut, uninstaller)
set -euo pipefail
export PATH="/opt/homebrew/opt/llvm/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
cd "$(dirname "$0")"

echo "== cross-compile Windows exe (cargo-xwin, crt-static) =="
export RUSTFLAGS="-C target-feature=+crt-static"
cargo xwin build --release -p clipsync-tauri --target x86_64-pc-windows-msvc 2>&1 | tail -2

echo "== package NSIS installer (makensis) =="
mkdir -p dist
makensis -DROOT="$(pwd)" clipsync-tauri/installer/clipsync.nsi 2>&1 | tail -10

echo "== done =="
ls -lh dist/clipsync-setup.exe 2>/dev/null | awk '{print "INSTALLER:", $5, $NF}' || echo "installer not produced"
