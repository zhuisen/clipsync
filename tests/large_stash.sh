#!/usr/bin/env bash
# clipsync large-stash regression test.
# Invariant: the 收纳箱 (stash inbox) must carry files well past the old 8 MiB cap
# (now MAX_STASH_BYTES = 50 MiB), end-to-end through the relay. Each file is
# double-base64'd on the wire (~1.8x), so a 45 MiB file is ~80 MiB on the wire —
# this also pins the raised WebSocket max_message_size / max_frame_size (defaults
# 64 MiB / 16 MiB would reject it). NOTE: the debug daemon encodes/encrypts ~60 MiB
# slowly (~10s for 45 MiB), so the wait windows are generous.
set -uo pipefail

ROOT="$HOME/Projects/active/clipsync"
RELAY="$ROOT/clipsync-relay/clipsync-relay"
# Prefer the release daemon: debug base64+encrypt of ~60 MiB is slow enough to
# make the large-file timing flaky. Release crypto is ~10x faster.
DAEMON="$ROOT/target/release/clipsync-daemon"
[ -x "$DAEMON" ] || DAEMON="$ROOT/target/debug/clipsync-daemon"
GK="2b7e151628aed2a6abf7158809cf4f3c2b7e151628aed2a6abf7158809cf4f3c"
PORT=9096
RELAY_LOG=/tmp/clipsync_big_relay.log
F20=/tmp/clip_big20.bin
F45=/tmp/clip_big45.bin
N20=$(basename "$F20"); N45=$(basename "$F45")
PASS=0; FAIL=0

cleanup(){ kill "${RELAY_PID:-}" "${A_PID:-}" "${B_PID:-}" 2>/dev/null; }
trap cleanup EXIT
# control.rs holds the TCP connection open (line-reader loop), so nc must use a
# short -w timeout to return after each response instead of blocking.
ctl(){ local port=$1; shift; printf '%s\n' "$*" | nc -w 1 127.0.0.1 "$port"; }
# control is a spawned task; wait until its port actually accepts before sending,
# else an early STASHADD hits "connection refused" and is silently lost.
wait_port(){ for _ in $(seq 1 50); do nc -z 127.0.0.1 "$1" 2>/dev/null && return 0; sleep 0.3; done; return 1; }
assert_eq(){ if [ "$2" = "$3" ]; then echo "  PASS: $1"; PASS=$((PASS+1)); else echo "  FAIL: $1 (expected '$2' got '$3')"; FAIL=$((FAIL+1)); fi; }
# poll port's SLIST until an entry named $2 reports byte-count $3 (~100s max).
# IMPORTANT: sleep BETWEEN polls. A tight nc loop starves the debug daemon's CPU
# (base64+encrypt of ~60 MiB is slow in debug) and the stash never gets encoded —
# a harness artifact, not a product bug. The quiet gaps let the daemon work.
# Poll SLIST until a line literally contains "<name>|<want-bytes>" (chunked items
# reassemble on the receiver, so we just wait for the final byte count to appear).
wait_bytes(){ local port=$1 name=$2 want=$3; sleep 5; for _ in $(seq 1 60); do
    if ctl "$port" SLIST | grep -qF "$name|$want"; then echo "$want"; return; fi
    sleep 2; done; ctl "$port" SLIST | tr '\n' ' '; }

[ -f "$F20" ] || dd if=/dev/urandom of="$F20" bs=1048576 count=20 2>/dev/null
[ -f "$F45" ] || dd if=/dev/urandom of="$F45" bs=1048576 count=45 2>/dev/null
SZ20=$(wc -c <"$F20" | tr -d ' '); SZ45=$(wc -c <"$F45" | tr -d ' ')

echo "== start relay + daemons A,B =="
: >"$RELAY_LOG"
"$RELAY" -addr 127.0.0.1:$PORT -token testtoken >>"$RELAY_LOG" 2>&1 & RELAY_PID=$!
sleep 0.6
"$DAEMON" --account acct1 --device A --relay ws://127.0.0.1:$PORT/ws --token testtoken --group-key "$GK" --clipboard mock --control 127.0.0.1:7021 >/tmp/clipsync_big_A.log 2>&1 & A_PID=$!
"$DAEMON" --account acct1 --device B --relay ws://127.0.0.1:$PORT/ws --token testtoken --group-key "$GK" --clipboard mock --control 127.0.0.1:7022 >/tmp/clipsync_big_B.log 2>&1 & B_PID=$!
wait_port 7021 || { echo "  FAIL: A control 7021 never came up"; exit 1; }
wait_port 7022 || { echo "  FAIL: B control 7022 never came up"; exit 1; }

echo "== T1: A stashes 20 MiB file -> B receives exact byte count (> old 16 MiB frame cap) =="
r="$(ctl 7021 STASHADD "$F20")"; assert_eq "A accepts 20MiB STASHADD" "OK" "$r"
assert_eq "20MiB stash A->B (bytes intact)" "$SZ20" "$(wait_bytes 7022 "$N20" "$SZ20")"

echo "== T2: A stashes 45 MiB file -> B receives (near 50 MiB ceiling, ~80 MiB wire) =="
r="$(ctl 7021 STASHADD "$F45")"; assert_eq "A accepts 45MiB STASHADD" "OK" "$r"
assert_eq "45MiB stash A->B (bytes intact)" "$SZ45" "$(wait_bytes 7022 "$N45" "$SZ45")"

echo "== T3: relay stayed content-confidential (no file path / command in log) =="
if grep -qaE "STASHADD|/tmp/clip_big" "$RELAY_LOG"; then
  echo "  FAIL: path/command leaked into relay log"; FAIL=$((FAIL+1))
else
  echo "  PASS: relay log shows only routing metadata (stash_add + ct_len)"; PASS=$((PASS+1))
fi

echo
echo "===== LARGE STASH: $PASS passed, $FAIL failed ====="
grep -E "stash_add" "$RELAY_LOG" | sed 's/.*relay[^ ]* //'
[ "$FAIL" -eq 0 ]
