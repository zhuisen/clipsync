#!/usr/bin/env bash
# clipsync reconnect regression test.
# Invariant: a clip daemon MUST survive a transient relay outage and resume
# syncing automatically (no manual restart). Reproduces the "devices stop seeing
# each other after a network flap" bug — with the old single-shot run() this
# FAILS (daemons die on relay close and never reconnect); with the outer
# reconnect loop it PASSES.
set -uo pipefail

ROOT="$HOME/Projects/active/clipsync"
RELAY="$ROOT/clipsync-relay/clipsync-relay"
DAEMON="$ROOT/target/debug/clipsync-daemon"
GK="2b7e151628aed2a6abf7158809cf4f3c2b7e151628aed2a6abf7158809cf4f3c"
PORT=9097
RELAY_LOG=/tmp/clipsync_recon_relay.log
A_LOG=/tmp/clipsync_recon_A.log
B_LOG=/tmp/clipsync_recon_B.log
PASS=0; FAIL=0

cleanup(){ kill "${RELAY_PID:-}" "${A_PID:-}" "${B_PID:-}" 2>/dev/null; }
trap cleanup EXIT
ctl(){ local port=$1; shift; printf '%s\n' "$*" | nc -w 2 127.0.0.1 "$port" | head -1; }
assert_eq(){ if [ "$2" = "$3" ]; then echo "  PASS: $1"; PASS=$((PASS+1)); else echo "  FAIL: $1 (expected '$2' got '$3')"; FAIL=$((FAIL+1)); fi; }

start_relay(){ "$RELAY" -addr 127.0.0.1:$PORT -token testtoken >>"$RELAY_LOG" 2>&1 & RELAY_PID=$!; }

echo "== start relay + daemons A,B =="
: >"$RELAY_LOG"
start_relay
sleep 0.6
"$DAEMON" --account acct1 --device A --relay ws://127.0.0.1:$PORT/ws --token testtoken --group-key "$GK" --clipboard mock --control 127.0.0.1:7011 >"$A_LOG" 2>&1 & A_PID=$!
"$DAEMON" --account acct1 --device B --relay ws://127.0.0.1:$PORT/ws --token testtoken --group-key "$GK" --clipboard mock --control 127.0.0.1:7012 >"$B_LOG" 2>&1 & B_PID=$!
sleep 1.8

echo "== T1: baseline sync works (A -> B) =="
ctl 7011 COPY "before-outage 断网前" >/dev/null
sleep 1.2
assert_eq "baseline A->B" "before-outage 断网前" "$(ctl 7012 READ)"

echo "== T2: kill relay (simulate outage) =="
kill "$RELAY_PID" 2>/dev/null
wait "$RELAY_PID" 2>/dev/null
sleep 2.0
echo "  relay down; daemons should be retrying with backoff"

echo "== T3: copy DURING outage (must be delivered after reconnect) =="
ctl 7011 COPY "during-outage 断网中复制" >/dev/null

echo "== T4: restart relay on same port =="
start_relay
echo "  relay back up; waiting for auto-reconnect (backoff up to ~10s)..."
# poll B for up to 15s for the post-restart value to arrive
got=""
for _ in $(seq 1 30); do
  sleep 0.5
  got="$(ctl 7012 READ)"
  [ "$got" = "during-outage 断网中复制" ] && break
done
assert_eq "A->B resumes after relay restart (auto-reconnect)" "during-outage 断网中复制" "$got"

# T3 fired right before the relay restarted. Device A's local-copy grace window
# (LOCAL_COPY_PROTECT_MS = 3s) prevents remote clipboard writes for 3s after a
# local copy — which is the right behaviour for real use. Wait it out so T5 can
# test the normal B→A direction without the grace window interfering.
sleep 4

echo "== T5: fresh copy post-reconnect still bidirectional (B -> A) =="
ctl 7012 COPY "after-reconnect 重连后反向" >/dev/null
got=""
for _ in $(seq 1 20); do sleep 0.5; got="$(ctl 7011 READ)"; [ "$got" = "after-reconnect 重连后反向" ] && break; done
assert_eq "B->A after reconnect" "after-reconnect 重连后反向" "$got"

echo "== T6: relay log shows a SECOND connect per device (proof of reconnect) =="
conns=$(grep -c "connect account=acct1" "$RELAY_LOG")
if [ "$conns" -ge 3 ]; then
  echo "  PASS: $conns connect events logged (>=2 initial + reconnects)"; PASS=$((PASS+1))
else
  echo "  FAIL: only $conns connect events (expected >=3 with reconnect)"; FAIL=$((FAIL+1))
fi

echo
echo "===== RECONNECT: $PASS passed, $FAIL failed ====="
echo "--- relay connect/disconnect log ---"; grep -E "connect|disconnect" "$RELAY_LOG" | sed 's/.*relay[^ ]* //' | head -12
[ "$FAIL" -eq 0 ]
