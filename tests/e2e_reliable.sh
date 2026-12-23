#!/usr/bin/env bash
# Protocol 2 (v0.10) end-to-end: one relay + mock daemons, plus one daemon built from the last
# pre-v0.10 tag to prove a mixed room still works.
#   T1 offline catch-up: a device that was off gets EVERY missed clip on rejoin (event ring)
#   T2 relay restart: the newest clip still reaches a device whose cursor predates the restart
#   T3 large image: streamed as clip chunks, arrives byte-identical, the event itself is small
#   T4 mixed room: a v0.9.6 daemon still syncs text both ways, and gets large images inline
set -uo pipefail

ROOT="$HOME/Projects/active/clipsync"
RELAY="$ROOT/clipsync-relay/clipsync-relay"
DAEMON="$ROOT/target/debug/clipsync-daemon"
LEGACY_TAG="${LEGACY_TAG:-v0.9.6}"
LEGACY_DIR="${LEGACY_DIR:-/tmp/clipsync-legacy-$LEGACY_TAG}"
GK="2b7e151628aed2a6abf7158809cf4f3c2b7e151628aed2a6abf7158809cf4f3c"
TOKEN="e2e-rel-$(date +%s)-$RANDOM"
PORT=9098
WORK="$(mktemp -d /tmp/clipsync_e2e_rel.XXXXXX)"
RELAY_LOG="$WORK/relay.log"
PASS=0; FAIL=0
PIDS=()

cleanup(){ for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null; done; kill "${RELAY_PID:-}" 2>/dev/null; rm -rf "$WORK"; }
trap cleanup EXIT
ctl(){ local port=$1; shift; printf '%s\n' "$*" | nc -w 2 127.0.0.1 "$port" | head -1; }
ok(){ echo "  PASS: $1"; PASS=$((PASS+1)); }
bad(){ echo "  FAIL: $1"; FAIL=$((FAIL+1)); }
abort(){ echo "  ABORT: $1 — 后面的断言没有输入，不出分"; shift; for f in "$@"; do echo "  --- $f"; tail -8 "$f" | sed 's/^/    /'; done; exit 1; }
wait_port(){ for _ in $(seq 80); do nc -z 127.0.0.1 "$1" 2>/dev/null && return 0; sleep 0.25; done; return 1; }
wait_for(){ # wait_for <seconds> <command...>: poll until the command succeeds
  local n=$(( $1 * 4 )); shift
  for _ in $(seq "$n"); do "$@" >/dev/null 2>&1 && return 0; sleep 0.25; done; return 1; }

start_relay(){ "$RELAY" -addr 127.0.0.1:$PORT -token "$TOKEN" >>"$RELAY_LOG" 2>&1 & RELAY_PID=$!; wait_port $PORT || abort "relay 没起来" "$RELAY_LOG"; }
# start_daemon <name> <ctlport> [binary]
start_daemon(){
  mkdir -p "$WORK/$1" # ★ own dir: watermark.json lives next to the config; a shared one made B resume from A's cursor
  local bin="${3:-$DAEMON}"
  RUST_LOG=clipsync_daemon=debug "$bin" --config "$WORK/$1/$1.json" --account acct --device "$1" \
    --relay ws://127.0.0.1:$PORT/ws --token "$TOKEN" --group-key "$GK" --clipboard mock \
    --control 127.0.0.1:"$2" >>"$WORK/$1.log" 2>&1 &
  eval "PID_$1=$!"; PIDS+=("$!")
  wait_port "$2" || abort "daemon $1 控制端口没起来" "$WORK/$1.log"
}
stop_daemon(){ local v="PID_$1"; kill "${!v}" 2>/dev/null; wait "${!v}" 2>/dev/null; }
connected(){ [ "$(grep -c " connect account=acct device=$(device_id "$1")" "$RELAY_LOG")" -ge "$2" ]; }
device_id(){ python3 -c "import json,sys;print(json.load(open(sys.argv[1]))['device_uuid'])" "$WORK/$1/$1.json" 2>/dev/null; }
reads(){ [ "$(ctl "$1" READ)" = "$2" ]; }

echo "== build relay + daemon + legacy $LEGACY_TAG daemon =="
go -C "$ROOT/clipsync-relay" build -o clipsync-relay . || abort "relay 编译失败"
cargo build -q -p clipsync-daemon || abort "daemon 编译失败"
if [ ! -x "$LEGACY_DIR/target/debug/clipsync-daemon" ]; then
  rm -rf "$LEGACY_DIR"
  # /tmp is emptied now and then; git keeps the record of the lost worktree and refuses to add it again.
  git -C "$ROOT" worktree prune
  git -C "$ROOT" worktree add --detach "$LEGACY_DIR" "$LEGACY_TAG" >/dev/null 2>&1 || abort "无法检出 $LEGACY_TAG"
  (cd "$LEGACY_DIR" && cargo build -q -p clipsync-daemon) || abort "$LEGACY_TAG daemon 编译失败"
fi
LEGACY="$LEGACY_DIR/target/debug/clipsync-daemon"

start_relay
start_daemon A 7101; start_daemon B 7102
wait_for 15 connected A 1 && wait_for 15 connected B 1 || abort "A/B 没连上 relay" "$RELAY_LOG"

echo "== T1 offline catch-up =="
ctl 7101 COPY "warm-up" >/dev/null
wait_for 10 reads 7102 "warm-up" || abort "基础同步不通" "$WORK/A.log" "$WORK/B.log"
sleep 4.5 # let B persist its cursor (4s watermark cadence)
stop_daemon B
for i in 1 2 3; do ctl 7101 COPY "missed-$i" >/dev/null; sleep 0.4; done
start_daemon B 7102
wait_for 15 connected B 2 || abort "B 没重连" "$RELAY_LOG"
line=$(grep "device=$(device_id B)" "$RELAY_LOG" | grep 'proto=2' | tail -1)
case "$line" in *" ring=3 "*) ok "rejoin replays exactly the 3 missed clips ($line)";; *) bad "rejoin ring replay: $line";; esac
sleep 1
[ "$(grep -c 'recv event cursor=' "$WORK/B.log")" -ge 4 ] && ok "B received the missed events" || bad "B saw $(grep -c 'recv event cursor=' "$WORK/B.log") events"

echo "== T2 relay restart =="
sleep 4.5; stop_daemon B
kill "$RELAY_PID"; wait "$RELAY_PID" 2>/dev/null
start_relay
wait_for 30 connected A 2 || abort "A 没重连到重启后的 relay" "$RELAY_LOG" "$WORK/A.log"
ctl 7101 COPY "after-restart" >/dev/null
sleep 1
before=$(grep -c 'recv event cursor=' "$WORK/B.log")
start_daemon B 7102
wait_for 20 connected B 3 || abort "B 没连上重启后的 relay" "$RELAY_LOG"
sleep 1.5
line=$(grep "device=$(device_id B)" "$RELAY_LOG" | tail -1)
after=$(grep -c 'recv event cursor=' "$WORK/B.log")
case "$line" in *" ring=1 "*) ok "a cursor from before the restart still gets the newest clip";; *) bad "post-restart join: $line";; esac
[ "$after" -gt "$before" ] && ok "B received it" || bad "B received nothing after the restart"

echo "== T3 large image as clip chunks =="
python3 - "$WORK/big.png" <<'PY'
import sys, zlib, struct, random
w, h = 700, 500
random.seed(7)
raw = b"".join(b"\x00" + bytes(random.getrandbits(8) for _ in range(w * 3)) for _ in range(h))
def chunk(t, d): return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")
open(sys.argv[1], "wb").write(png)
PY
sleep 1
ctl 7101 IMGADD "$WORK/big.png" >/dev/null
want=$(ctl 7101 IMG)
img_matches(){ [ "$(ctl 7102 IMG)" = "$want" ]; }
wait_for 20 img_matches && ok "B got the image byte-identical ($want)" || bad "B image: $(ctl 7102 IMG) want $want"
nchunks=$(grep -c 'clip_chunk account=acct' "$RELAY_LOG")
ctlen=$(grep 'event account=acct' "$RELAY_LOG" | tail -1 | sed -E 's/.*ct_len=([0-9]+).*/\1/')
[ "$nchunks" -ge 1 ] && ok "image travelled as clip chunks" || bad "no clip_chunk frames in the relay log"
[ "${ctlen:-999999}" -lt 4096 ] && ok "the event carried only a reference (ct_len=$ctlen)" || bad "event ct_len=$ctlen (inline image?)"

echo "== T4 mixed room with a $LEGACY_TAG daemon =="
start_daemon C 7103 "$LEGACY"
wait_for 15 connected C 1 || abort "旧版 C 没连上" "$RELAY_LOG" "$WORK/C.log"
sleep 6 # roster resync: A learns C is proto 0
ctl 7101 COPY "to-legacy" >/dev/null
wait_for 10 reads 7103 "to-legacy" && ok "v0.10 -> $LEGACY_TAG text" || bad "C reads $(ctl 7103 READ)"
sleep 3.5 # outside the 3s local-copy grace window
ctl 7103 COPY "from-legacy" >/dev/null
wait_for 10 reads 7101 "from-legacy" && ok "$LEGACY_TAG -> v0.10 text" || bad "A reads $(ctl 7101 READ)"
sleep 3.5
# a second, different large image
python3 - "$WORK/big2.png" <<'PY'
import sys, zlib, struct, random
w, h = 640, 480
random.seed(11)
raw = b"".join(b"\x00" + bytes(random.getrandbits(8) for _ in range(w * 3)) for _ in range(h))
def chunk(t, d): return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
open(sys.argv[1], "wb").write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))
PY
chunks_before=$(grep -c 'clip_chunk account=acct' "$RELAY_LOG")
ctl 7101 IMGADD "$WORK/big2.png" >/dev/null
want=$(ctl 7101 IMG)
legacy_img(){ [ "$(ctl 7103 IMG)" = "$want" ]; }
wait_for 20 legacy_img && ok "$LEGACY_TAG device got the large image (inline fallback)" || bad "C image: $(ctl 7103 IMG)"
[ "$(grep -c 'clip_chunk account=acct' "$RELAY_LOG")" -eq "$chunks_before" ] && ok "no clip chunks while an old device is in the room" || bad "clip chunks sent despite an old peer"

echo "== T5 remove a device: A switches to a fresh key; B pairs again; D is out =="
stop_daemon C
start_daemon D 7104
wait_for 15 connected D 1 || abort "D 没连上" "$RELAY_LOG" "$WORK/D.log"
D_ID=$(device_id D)
[ "$(ctl 7101 "RMDEV $D_ID")" = "SENT" ] || abort "RMDEV 没被接受" "$WORK/A.log"
wait_for 10 grep -q "group key replaced; the other devices must pair again" "$WORK/A.log" && ok "A replaced the key to remove D" || bad "A did not replace the key: $(grep -E 'RMDEV' "$WORK/A.log" | tail -2)"
a_epoch(){ python3 -c "import json,sys;print(json.load(open(sys.argv[1])).get('epoch',1))" "$WORK/A/A.json"; }
[ "$(a_epoch)" = "2" ] && ok "A persisted epoch 2 before switching" || bad "A.json epoch is $(a_epoch)"
ctl 7101 COPY "after-removal" >/dev/null
wait_for 10 grep -q "another device replaced the group key" "$WORK/B.log" && ok "B (not paired again yet) is told to pair again" || bad "B was not told"
wait_for 10 grep -q "another device replaced the group key" "$WORK/D.log" && ok "D is told too" || bad "D was not told"
[ "$(ctl 7102 READ)" != "after-removal" ] && ok "B cannot read the new key's clips before pairing again" || bad "B read it without pairing"
# B pairs again: what a short-code pairing writes (A's group_key + epoch).
stop_daemon B
B_CONNS=$(grep -c " connect account=acct device=$(device_id B)" "$RELAY_LOG")
python3 - "$WORK/A/A.json" "$WORK/B/B.json" <<'PY'
import json, sys
a = json.load(open(sys.argv[1]))
b = json.load(open(sys.argv[2]))
b["group_key"], b["epoch"] = a["group_key"], a["epoch"]
json.dump(b, open(sys.argv[2], "w"))
PY
OLD_GK=$GK; GK=$(python3 -c "import json,sys;print(json.load(open(sys.argv[1]))['group_key'])" "$WORK/A/A.json")
start_daemon B 7102
GK=$OLD_GK
wait_for 15 connected B $((B_CONNS + 1)) || abort "B 没重连" "$RELAY_LOG" "$WORK/B.log"
sleep 1
ctl 7101 COPY "after-repair" >/dev/null
wait_for 10 reads 7102 "after-repair" && ok "A -> B syncs again after B paired again" || bad "B reads $(ctl 7102 READ)"
sleep 2
[ "$(ctl 7104 READ)" != "after-repair" ] && ok "D cannot read clips sent after its removal" || bad "D read the post-removal clip"
grep -q "epoch mismatch" "$WORK/D.log" && ok "D rejects them (epoch mismatch)" || bad "no epoch rejection logged on D"

echo "===== E2E reliable: $PASS passed, $FAIL failed ====="
[ "$FAIL" -eq 0 ]
