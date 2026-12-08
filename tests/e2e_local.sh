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
# ★ NOT "testtoken": the relay now refuses to start on that value (it was the old insecure
# compiled-in default). When it did, this script still reported "2 passed" — see the abort gate
# below for why that was the worst possible outcome. Fresh per run, which also exercises the
# token path instead of a constant the relay might one day blacklist too.
TOKEN="e2e-$(date +%s)-$RANDOM"
RELAY_LOG=/tmp/clipsync_e2e_relay.log
A_LOG=/tmp/clipsync_e2e_A.log
B_LOG=/tmp/clipsync_e2e_B.log
PASS=0; FAIL=0

cleanup(){ kill "${RELAY_PID:-}" "${A_PID:-}" "${B_PID:-}" 2>/dev/null; }
trap cleanup EXIT

ctl(){ local port=$1; shift; printf '%s\n' "$*" | nc -w 2 127.0.0.1 "$port" | head -1; }
assert_eq(){ if [ "$2" = "$3" ]; then echo "  PASS: $1"; PASS=$((PASS+1)); else echo "  FAIL: $1 (expected '$2' got '$3')"; FAIL=$((FAIL+1)); fi; }

# ★ Abort, do not "fail": with no relay, T4 ("the secret did NOT arrive") and T5 ("no plaintext in
# the relay log") are trivially true because NOTHING arrives and the log is empty. That is how a
# dead harness reported 2 passed / 3 failed for weeks — a partial pass reads like a flake, so
# nobody looked. A test suite whose inputs never arrived must refuse to grade itself.
abort(){ echo; echo "  ABORT: $1"; echo "  下面的断言会空跑假过，因此不出分。"; shift
         for f in "$@"; do echo "  --- $f ---"; sed 's/^/    /' "$f" | tail -5; done; exit 1; }

wait_port(){ for _ in $(seq 60); do nc -z 127.0.0.1 "$1" 2>/dev/null && return 0; sleep 0.25; done; return 1; }

# ★ Build both, every run. This script used to run whatever binaries happened to be sitting in
# the tree — the relay one was two months old — so a source change could be "verified" by a build
# that never contained it, and a mutation test could be "restored" without recompiling. Cargo and
# Go both no-op when nothing changed, so this costs nothing and removes the whole class.
echo "== building relay + daemon =="
go -C "$ROOT/clipsync-relay" build -o clipsync-relay . || { echo "  ABORT: relay 编译失败"; exit 1; }
cargo build -q -p clipsync-daemon || { echo "  ABORT: daemon 编译失败"; exit 1; }

echo "== starting relay =="
"$RELAY" -addr 127.0.0.1:9099 -token "$TOKEN" >"$RELAY_LOG" 2>&1 & RELAY_PID=$!
wait_port 9099 || abort "relay 没有在 9099 上监听" "$RELAY_LOG"

echo "== starting daemons A + B =="
# ★ Each daemon needs its OWN --config, and this is not a tidiness preference. Without it both
# fall back to ~/.config/clipsync/config.json and `ensure_device_uuid` hands them BOTH this
# machine's real device identity. Two devices sharing one identity see each other's events as
# self-origin and drop them via ApplyOutcome::Skipped — silently, with the cursor not advancing.
# That is what made all four sync assertions fail while the relay happily routed every frame.
# Same trap as the config-copying probe in memory.md, entered through a different door: there we
# copied the identity, here we inherited it.
WORK="$(mktemp -d /tmp/clipsync_e2e.XXXXXX)"
cleanup(){ kill "${RELAY_PID:-}" "${A_PID:-}" "${B_PID:-}" 2>/dev/null; rm -rf "$WORK"; }
"$DAEMON" --config "$WORK/A.json" --account acct1 --device A --relay ws://127.0.0.1:9099/ws --token "$TOKEN" --group-key "$GK" --clipboard mock --control 127.0.0.1:7001 >"$A_LOG" 2>&1 & A_PID=$!
"$DAEMON" --config "$WORK/B.json" --account acct1 --device B --relay ws://127.0.0.1:9099/ws --token "$TOKEN" --group-key "$GK" --clipboard mock --control 127.0.0.1:7002 >"$B_LOG" 2>&1 & B_PID=$!
wait_port 7001 || abort "daemon A 的控制端口没起来" "$A_LOG"
wait_port 7002 || abort "daemon B 的控制端口没起来" "$B_LOG"
# Listening is not connected: both devices must be in the relay's roster, or every sync assertion
# below measures an empty room.
for _ in $(seq 60); do
  [ "$(grep -c 'connect account=acct1' "$RELAY_LOG")" -ge 2 ] && break
  sleep 0.25
done
[ "$(grep -c 'connect account=acct1' "$RELAY_LOG")" -ge 2 ] \
  || abort "两台设备没有都连上 relay" "$RELAY_LOG" "$A_LOG" "$B_LOG"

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
# Wait out B's 3s local-copy grace from its T2 copy first. Without it the three copies below span
# exactly 3.0s, so the last one lands on B inside or just outside that window depending on poll
# jitter: B files it history-only and the READ shows B's own T2 text (seen 2026-12-08, 1 run in ~11,
# debug log "history_only because in_grace=true" for all three clips).
sleep 3.2
ctl 7001 COPY "dup-text" >/dev/null; sleep 0.9
ctl 7001 COPY "other-text" >/dev/null; sleep 0.9
ctl 7001 COPY "dup-text" >/dev/null; sleep 1.2
assert_eq "re-copy same text resyncs" "dup-text" "$(ctl 7002 READ)"

echo "== T4: concealed (password) content NOT synced =="
prev="$(ctl 7002 READ)"
ctl 7001 COPYSEC "SUPERSECRETPW123" >/dev/null
sleep 1.2
assert_eq "concealed content blocked on B" "$prev" "$(ctl 7002 READ)"
# ★ The above passes for two very different reasons: the secret was suppressed (what we want), or
# nothing syncs at all (what actually happened for weeks). A live-channel control after the secret
# is what separates them — it must arrive, through the same pipe, in the same run.
sleep 3.2
ctl 7001 COPY "post-secret-control" >/dev/null
sleep 1.2
assert_eq "★ 通道仍然活着(否则上一条是空跑假过)" "post-secret-control" "$(ctl 7002 READ)"

echo "== T5: relay is content-confidential (no plaintext in log) =="
# Same trap, one level down: "grep found no plaintext" is also true of an empty file. Count the
# routed events first — a confidentiality check that inspected zero events proves nothing.
EVENTS=$(grep -c ' event account=acct1' "$RELAY_LOG")
if [ "$EVENTS" -lt 1 ]; then
  echo "  FAIL: relay 日志里 0 条 event —— 保密性断言没有任何输入可查"; FAIL=$((FAIL+1))
elif grep -qE "你好世界|反向同步|SUPERSECRETPW123|dup-text|other-text|post-secret-control" "$RELAY_LOG"; then
  echo "  FAIL: plaintext leaked into relay log"; FAIL=$((FAIL+1))
  grep -E "你好世界|反向同步|SUPERSECRETPW123|dup-text|other-text|post-secret-control" "$RELAY_LOG"
else
  echo "  PASS: $EVENTS 条 event 全部只见 routing + ct_len，零明文"; PASS=$((PASS+1))
fi

echo
echo "===== E2E: $PASS passed, $FAIL failed ====="
echo "--- relay log (sample) ---"; grep -E "connect|event" "$RELAY_LOG" | head -8
[ "$FAIL" -eq 0 ]
