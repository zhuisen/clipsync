#!/usr/bin/env bash
# clipsync P0 end-to-end local test:
# one Go relay + two Rust daemons (mock clipboards) = two simulated devices.
# Verifies: text sync (CJK), bidirectional, re-copy resync (no permanent dedup),
# concealed skip, and that the relay log is content-confidential (no plaintext).
set -uo pipefail

ROOT="$HOME/Projects/active/clipsync"
RELAY="$ROOT/clipsync-relay/clipsync-relay"
DAEMON="$ROOT/target/debug/clipsync-daemon"
GK="2b7e151628aed2a6abf7158809cf4f3c2b7e151628aed2a6abf7158809cf4f3c"
RELAY_LOG=/tmp/clipsync_e2e_relay.log
A_LOG=/tmp/clipsync_e2e_A.log
B_LOG=/tmp/clipsync_e2e_B.log
PASS=0; FAIL=0

cleanup(){ kill "${RELAY_PID:-}" "${A_PID:-}" "${B_PID:-}" 2>/dev/null; }
trap cleanup EXIT

ctl(){ local port=$1; shift; printf '%s\n' "$*" | nc -w 2 127.0.0.1 "$port" | head -1; }
assert_eq(){ if [ "$2" = "$3" ]; then echo "  PASS: $1"; PASS=$((PASS+1)); else echo "  FAIL: $1 (expected '$2' got '$3')"; FAIL=$((FAIL+1)); fi; }

echo "== starting relay =="
"$RELAY" -addr 127.0.0.1:9099 -token testtoken >"$RELAY_LOG" 2>&1 & RELAY_PID=$!
sleep 0.6

echo "== starting daemons A + B =="
"$DAEMON" --account acct1 --device A --relay ws://127.0.0.1:9099/ws --token testtoken --group-key "$GK" --clipboard mock --control 127.0.0.1:7001 >"$A_LOG" 2>&1 & A_PID=$!
"$DAEMON" --account acct1 --device B --relay ws://127.0.0.1:9099/ws --token testtoken --group-key "$GK" --clipboard mock --control 127.0.0.1:7002 >"$B_LOG" 2>&1 & B_PID=$!
sleep 1.8

echo "== T1: A copies -> B receives (CJK) =="
ctl 7001 COPY "hello 你好世界" >/dev/null
sleep 1.2
assert_eq "A->B text sync (CJK preserved)" "hello 你好世界" "$(ctl 7002 READ)"

echo "== T2: bidirectional B -> A =="
# Wait out A's 3s local-copy grace window from T1's copy — otherwise B's clip
# correctly lands in A's history (not its live clipboard) by the clipboard-theft
# guard, and a clipboard READ would still show A's own T1 text.
sleep 3.2
ctl 7002 COPY "from B 反向同步" >/dev/null
sleep 1.2
assert_eq "B->A text sync" "from B 反向同步" "$(ctl 7001 READ)"

echo "== T3: re-copy same text still syncs (no permanent dedup) =="
ctl 7001 COPY "dup-text" >/dev/null; sleep 0.9
ctl 7001 COPY "other-text" >/dev/null; sleep 0.9
ctl 7001 COPY "dup-text" >/dev/null; sleep 1.2
assert_eq "re-copy same text resyncs" "dup-text" "$(ctl 7002 READ)"

echo "== T4: concealed (password) content NOT synced =="
prev="$(ctl 7002 READ)"
ctl 7001 COPYSEC "SUPERSECRETPW123" >/dev/null
sleep 1.2
assert_eq "concealed content blocked on B" "$prev" "$(ctl 7002 READ)"

echo "== T5: relay is content-confidential (no plaintext in log) =="
if grep -qE "你好世界|反向同步|SUPERSECRETPW123|dup-text|other-text" "$RELAY_LOG"; then
  echo "  FAIL: plaintext leaked into relay log"; FAIL=$((FAIL+1))
  grep -E "你好世界|反向同步|SUPERSECRETPW123|dup-text|other-text" "$RELAY_LOG"
else
  echo "  PASS: relay log shows only routing + ct_len, zero plaintext"; PASS=$((PASS+1))
fi

echo
echo "===== E2E: $PASS passed, $FAIL failed ====="
echo "--- relay log (sample) ---"; grep -E "connect|event" "$RELAY_LOG" | head -8
[ "$FAIL" -eq 0 ]
