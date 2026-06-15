#!/usr/bin/env bash
# Smoke test the REAL macOS clipboard backend both directions:
#   pbcopy -> daemon M (macos) -> relay -> daemon X (mock)  [macOS READ path]
#   daemon X (mock) -> relay -> daemon M (macos) -> pbpaste  [macOS WRITE path]
# Also asserts M does not echo its own write (loop guard): exactly 2 relay events.
set -uo pipefail

ROOT="$HOME/Projects/active/clipsync"
RELAY="$ROOT/clipsync-relay/clipsync-relay"
DAEMON="$ROOT/target/debug/clipsync-daemon"
GK="2b7e151628aed2a6abf7158809cf4f3c2b7e151628aed2a6abf7158809cf4f3c"
RLOG=/tmp/clipsync_smoke_relay.log
PASS=0; FAIL=0

BACKUP="$(pbpaste 2>/dev/null)"
cleanup(){ kill "${RELAY_PID:-}" "${M_PID:-}" "${X_PID:-}" 2>/dev/null; printf '%s' "$BACKUP" | pbcopy 2>/dev/null; }
trap cleanup EXIT

ctl(){ local port=$1; shift; printf '%s\n' "$*" | nc -w 2 127.0.0.1 "$port" | head -1; }
assert_eq(){ if [ "$2" = "$3" ]; then echo "  PASS: $1"; PASS=$((PASS+1)); else echo "  FAIL: $1 (expected '$2' got '$3')"; FAIL=$((FAIL+1)); fi; }

"$RELAY" -addr 127.0.0.1:9098 -token testtoken >"$RLOG" 2>&1 & RELAY_PID=$!
sleep 0.6
"$DAEMON" --account acctM --device M --relay ws://127.0.0.1:9098/ws --token testtoken --group-key "$GK" --clipboard macos >/tmp/clipsync_smoke_M.log 2>&1 & M_PID=$!
"$DAEMON" --account acctM --device X --relay ws://127.0.0.1:9098/ws --token testtoken --group-key "$GK" --clipboard mock --control 127.0.0.1:7011 >/tmp/clipsync_smoke_X.log 2>&1 & X_PID=$!
sleep 1.8

echo "== macOS READ path: pbcopy -> M -> X =="
printf 'real clip 真机' | pbcopy
sleep 1.5
assert_eq "real clipboard -> remote (mock X)" "real clip 真机" "$(ctl 7011 READ)"

echo "== macOS WRITE path: X -> M -> pbpaste =="
ctl 7011 COPY "写回 real-456" >/dev/null
sleep 1.5
assert_eq "remote -> real clipboard (pbpaste)" "写回 real-456" "$(pbpaste)"

echo "== loop guard: M did not echo its own write =="
EVTS=$(grep -c "event account=acctM" "$RLOG")
assert_eq "exactly 2 relay events (no echo storm)" "2" "$EVTS"

echo
echo "===== macOS smoke: $PASS passed, $FAIL failed ====="
[ "$FAIL" -eq 0 ]
