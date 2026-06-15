#!/usr/bin/env bash
# Live demo on a single Mac: copy text in ANY app, watch it sync (E2EE, via relay)
# to a simulated second device ("otherDevice"). Usage: bash demo.sh [seconds]
set -uo pipefail
ROOT="$HOME/Projects/active/clipsync"
RELAY="$ROOT/clipsync-relay/clipsync-relay"
DAEMON="$ROOT/target/release/clipsync-daemon"
GK=2b7e151628aed2a6abf7158809cf4f3c2b7e151628aed2a6abf7158809cf4f3c
DUR=${1:-30}

cleanup(){ kill "${RP:-}" "${A:-}" "${B:-}" 2>/dev/null; }
trap cleanup EXIT

"$RELAY" -addr 127.0.0.1:9099 >/tmp/clipsync_demo_relay.log 2>&1 & RP=$!
sleep 0.5
"$DAEMON" --account demo --device thisMac     --relay ws://127.0.0.1:9099/ws --group-key $GK --clipboard macos >/tmp/clipsync_demo_A.log 2>&1 & A=$!
"$DAEMON" --account demo --device otherDevice --relay ws://127.0.0.1:9099/ws --group-key $GK --clipboard mock --control 127.0.0.1:7021 >/tmp/clipsync_demo_B.log 2>&1 & B=$!
sleep 1.6

echo "🔗 clipsync running — copy text in ANY app on this Mac for ${DUR}s."
echo "   Each copy is XChaCha20-encrypted, routed through the relay (which sees only ciphertext),"
echo "   and shows up on the simulated 'otherDevice':"
echo
ctl(){ printf 'READ\n' | nc -w 1 127.0.0.1 7021 | head -1; }
last=""
end=$((SECONDS+DUR))
while [ $SECONDS -lt $end ]; do
  cur="$(ctl)"
  if [ -n "$cur" ] && [ "$cur" != "$last" ] && [ "$cur" != "<none>" ]; then
    printf '  📋 [%s] otherDevice received: %s\n' "$(date +%H:%M:%S)" "$cur"
    last="$cur"
  fi
  sleep 0.4
done
echo "demo ended (clipboard untouched)."
