#!/usr/bin/env bash
# Verify the config-panel's functional core: the engine flags it drives
# (sync pause, image-sync toggle) actually change sync behavior. Runs two mock
# daemons over the live wss relay.
set -uo pipefail
ROOT="$HOME/Projects/active/clipsync"
D="$ROOT/dist/clipsync-daemon-macos-arm64"
CFG="$HOME/.config/clipsync/config.json"
GK=$(python3 -c "import json,os;print(json.load(open('$CFG'))['group_key'])")
TOKEN=$(python3 -c "import json,os;print(json.load(open('$CFG'))['token'])")
R="$(python3 -c "import json,os;print(json.load(open('$CFG'))['relay'])")"
PASS=0; FAIL=0
TS=$(date +%s)   # unique account suffix so the relay's cached last-clip never leaks across runs
ctl(){ printf '%s\n' "$2" | nc -w 2 127.0.0.1 "$1" | head -1; }
chk(){ [ "$2" = "$3" ] && { echo "  PASS: $1"; PASS=$((PASS+1)); } || { echo "  FAIL: $1 (want '$2' got '$3')"; FAIL=$((FAIL+1)); }; }
cleanup(){ kill $(jobs -p) 2>/dev/null; }
trap cleanup EXIT
python3 -c "import struct,zlib;w=h=8;raw=b''.join(b'\x00'+bytes([0,150,200])*w for _ in range(h));c=lambda t,d:struct.pack('>I',len(d))+t+d+struct.pack('>I',zlib.crc32(t+d)&0xffffffff);open('/tmp/t.png','wb').write(b'\x89PNG\r\n\x1a\n'+c(b'IHDR',struct.pack('>IIBBBBB',w,h,8,2,0,0,0))+c(b'IDAT',zlib.compress(raw))+c(b'IEND',b''))"

echo "== T1: paused → no text sync =="
$D --account ft1-$TS --device A --relay "$R" --token "$TOKEN" --group-key "$GK" --clipboard mock --control 127.0.0.1:7301 --paused >/dev/null 2>&1 &
$D --account ft1-$TS --device B --relay "$R" --token "$TOKEN" --group-key "$GK" --clipboard mock --control 127.0.0.1:7302 >/dev/null 2>&1 &
sleep 5; ctl 7301 "COPY paused-no-sync" >/dev/null; sleep 2.5
chk "paused blocks text" "<none>" "$(ctl 7302 READ)"; kill %1 %2 2>/dev/null; sleep 1

echo "== T2: --no-image-sync → image blocked, text ok =="
$D --account ft2-$TS --device A --relay "$R" --token "$TOKEN" --group-key "$GK" --clipboard mock --control 127.0.0.1:7303 --no-image-sync >/dev/null 2>&1 &
$D --account ft2-$TS --device B --relay "$R" --token "$TOKEN" --group-key "$GK" --clipboard mock --control 127.0.0.1:7304 >/dev/null 2>&1 &
sleep 5; ctl 7303 "IMGADD /tmp/t.png" >/dev/null; sleep 2.5
chk "image-sync off blocks image" "<no-image>" "$(ctl 7304 IMG)"
ctl 7303 "COPY text-ok" >/dev/null; sleep 2.5
chk "text still syncs" "text-ok" "$(ctl 7304 READ)"; kill %1 %2 2>/dev/null; sleep 1

echo "== T3: default → image syncs =="
$D --account ft3-$TS --device A --relay "$R" --token "$TOKEN" --group-key "$GK" --clipboard mock --control 127.0.0.1:7305 >/dev/null 2>&1 &
$D --account ft3-$TS --device B --relay "$R" --token "$TOKEN" --group-key "$GK" --clipboard mock --control 127.0.0.1:7306 >/dev/null 2>&1 &
sleep 5; ctl 7305 "IMGADD /tmp/t.png" >/dev/null; sleep 2.5
case "$(ctl 7306 IMG)" in image*) echo "  PASS: default image sync"; PASS=$((PASS+1));; *) echo "  FAIL: default image sync"; FAIL=$((FAIL+1));; esac

echo "===== config-panel core: $PASS passed, $FAIL failed ====="
[ "$FAIL" -eq 0 ]
