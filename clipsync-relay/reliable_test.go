package main

// Protocol 2 (v1.0 reliable delivery): the event ring, fetch, have_sets, clip_chunk, and the
// replay that runs next to the read loop. Real WebSocket where the property lives in serve()'s
// frame order; direct calls where it lives in one helper.

import (
	"crypto/ed25519"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

func joinProto(t *testing.T, url, deviceID string, proto int, lastCursor uint64, haveSets []string) *websocket.Conn {
	t.Helper()
	c, _, err := websocket.DefaultDialer.Dial(url, nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	t.Cleanup(func() { _ = c.Close() })
	if haveSets == nil {
		haveSets = []string{}
	}
	hl := map[string]any{
		"type": "hello", "account": "presence", "device_id": deviceID, "label": deviceID[:4],
		"token": presenceTestToken, "epoch": 1, "last_cursor": lastCursor, "prev_ids": []string{},
		"proto": proto, "have_sets": haveSets,
	}
	if err := c.WriteJSON(hl); err != nil {
		t.Fatalf("hello: %v", err)
	}
	return c
}

type wireFrame struct {
	binary bool
	raw    []byte
	Type   string          `json:"type"`
	Cursor uint64          `json:"cursor"`
	Head   uint64          `json:"head"`
	ID     string          `json:"id"`
	Event  json.RawMessage `json:"event"`
	Feat   []string        `json:"features"`
}

// readUntil collects frames until one of type `stop` arrives (included). Fails on timeout.
func readUntil(t *testing.T, c *websocket.Conn, stop string, within time.Duration) []wireFrame {
	t.Helper()
	_ = c.SetReadDeadline(time.Now().Add(within))
	var out []wireFrame
	for {
		mt, raw, err := c.ReadMessage()
		if err != nil {
			t.Fatalf("stream ended before %q (got %d frames): %v", stop, len(out), err)
		}
		f := wireFrame{binary: mt == websocket.BinaryMessage, raw: raw}
		if !f.binary {
			_ = json.Unmarshal(raw, &f)
		}
		out = append(out, f)
		if !f.binary && f.Type == stop {
			return out
		}
	}
}

// eventsBetween returns the cursors of the event frames inside the join barrier.
func eventsBetween(frames []wireFrame) []uint64 {
	var cur []uint64
	in := false
	for _, f := range frames {
		switch f.Type {
		case "sync_begin":
			in = true
		case "sync_complete":
			return cur
		case "event":
			if in {
				cur = append(cur, f.Cursor)
			}
		}
	}
	return cur
}

func seedEvents(h *hub, n int) (cursors []uint64) {
	acc := h.account("presence")
	sender := newTestConn(1024)
	for i := 0; i < n; i++ {
		h.handleEvent(acc, sender, "presence", json.RawMessage(fmt.Sprintf(`{"origin":"o","event_id":"e%d","ct":"c%d"}`, i, i)))
		cursors = append(cursors, acc.cursor)
	}
	return cursors
}

// A protocol-2 joiner gets EVERY event after the cursor it persisted — not just the newest one —
// so clips copied while it was offline land in its history.
func TestRingResumeFromCursor(t *testing.T) {
	h, url := startPresenceRelay(t)
	cur := seedEvents(h, 3)
	c := joinProto(t, url, presenceDevA, protoReliable, cur[0], nil)
	got := eventsBetween(readUntil(t, c, "sync_complete", 5*time.Second))
	if len(got) != 2 || got[0] != cur[1] || got[1] != cur[2] {
		t.Fatalf("joiner at cursor %d must get exactly the two later events %v, got %v", cur[0], cur[1:], got)
	}
}

// Older clients send no proto and must see the pre-v1.0 join unchanged: the newest event only,
// and only if it is newer than their cursor.
func TestLegacyHelloGetsOnlyNewestEvent(t *testing.T) {
	h, url := startPresenceRelay(t)
	cur := seedEvents(h, 3)
	c := joinProto(t, url, presenceDevA, 0, 0, nil)
	if got := eventsBetween(readUntil(t, c, "sync_complete", 5*time.Second)); len(got) != 1 || got[0] != cur[2] {
		t.Fatalf("legacy joiner must get the newest event only (%d), got %v", cur[2], got)
	}
	c2 := joinProto(t, url, presenceDevB, 0, cur[2], nil)
	if got := eventsBetween(readUntil(t, c2, "sync_complete", 5*time.Second)); len(got) != 0 {
		t.Fatalf("a legacy joiner already at the newest cursor must get nothing, got %v", got)
	}
}

// ★ The latent bug this fixes: cursors restarted at 0 with the relay while clients kept theirs,
// so "newest > last_cursor" hid the newest clip from everyone after every relay restart.
func TestCursorMonotonicAcrossRelayRestart(t *testing.T) {
	h1 := newHub("t")
	acc1 := h1.account("a")
	s := newTestConn(64)
	for i := 0; i < 5; i++ {
		h1.handleEvent(acc1, s, "a", json.RawMessage(fmt.Sprintf(`{"origin":"o","event_id":"x%d","ct":"c"}`, i)))
	}
	before := acc1.cursor
	time.Sleep(2 * time.Millisecond)
	acc2 := newHub("t").account("a") // the "restarted" relay
	if acc2.cursor <= before {
		t.Fatalf("a restarted relay starts its room at %d, not above the %d clients already hold", acc2.cursor, before)
	}
	if acc2.cursor >= 1<<53 {
		t.Fatalf("cursor %d is past 2^53: JSON/JS readers would round it", acc2.cursor)
	}
}

// The ring is bounded by count and bytes, oldest first — and the newest event survives even
// when it alone is over the byte cap (it is what the old lastClip snapshot held).
func TestRingByteCapKeepsNewest(t *testing.T) {
	old := ringMaxBytes
	t.Cleanup(func() { ringMaxBytes = old })
	ringMaxBytes = 100
	acc := newHub("t").account("a")
	acc.mu.Lock()
	defer acc.mu.Unlock()
	for i := uint64(1); i <= 5; i++ {
		acc.appendRingLocked(i, make([]byte, 40), 1)
	}
	if len(acc.ring) != 2 || acc.ring[1].cursor != 5 || acc.ringBytes != 80 {
		t.Fatalf("byte cap 100 with 40-byte frames must keep the newest two, got %d entries (%d bytes)", len(acc.ring), acc.ringBytes)
	}
	acc.appendRingLocked(6, make([]byte, 500), 1)
	if len(acc.ring) != 1 || acc.ring[0].cursor != 6 {
		t.Fatalf("an oversize newest event must still be kept (alone), got %d entries", len(acc.ring))
	}
	for i := uint64(7); i < 7+ringMaxEvents+10; i++ {
		acc.appendRingLocked(i, nil, 1)
	}
	if len(acc.ring) != ringMaxEvents {
		t.Fatalf("count cap: %d entries, want %d", len(acc.ring), ringMaxEvents)
	}
}

// fetch re-sends what the lossy fanout may have dropped; pong carries the head so a client
// notices it missed the LAST event, which no later cursor would reveal.
func TestFetchAndPongHead(t *testing.T) {
	h, url := startPresenceRelay(t)
	c := joinProto(t, url, presenceDevA, protoReliable, 0, nil)
	readUntil(t, c, "replay_complete", 5*time.Second)
	cur := seedEvents(h, 3)
	readUntil(t, c, "event", 2*time.Second) // drain the live fanout, as far as it goes
	_ = c.WriteJSON(map[string]any{"type": "ping", "t": 7})
	var pong wireFrame
	for _, f := range readUntil(t, c, "pong", 5*time.Second) {
		if f.Type == "pong" {
			pong = f
		}
	}
	if pong.Head != cur[2] {
		t.Fatalf("pong head %d, want the room's newest cursor %d", pong.Head, cur[2])
	}
	_ = c.WriteJSON(map[string]any{"type": "fetch", "after": cur[0]})
	var got []uint64
	_ = c.SetReadDeadline(time.Now().Add(5 * time.Second))
	for len(got) < 2 {
		_, raw, err := c.ReadMessage()
		if err != nil {
			t.Fatalf("fetch reply incomplete: %v (got %v)", err, got)
		}
		var f wireFrame
		_ = json.Unmarshal(raw, &f)
		if f.Type == "event" && f.Cursor > cur[0] {
			got = append(got, f.Cursor)
		}
	}
	if got[len(got)-2] != cur[1] || got[len(got)-1] != cur[2] {
		t.Fatalf("fetch after %d must re-send %v in order, got %v", cur[0], cur[1:], got)
	}
}

// A protocol-2 joiner that already holds a complete stash item in full does not get it replayed.
func TestJoinSkipsHaveSets(t *testing.T) {
	h, url := startPresenceRelay(t)
	acc := h.account("presence")
	held, missing := strings.Repeat("1", 32), strings.Repeat("2", 32)
	acc.mu.Lock()
	acc.chunkItems[held] = &chunkSet{total: 2, binary: true, parts: [][]byte{{1}, {1}}, have: 2, lastMs: nowMs()}
	acc.chunkItems[missing] = &chunkSet{total: 3, binary: true, parts: [][]byte{{2}, {2}, {2}}, have: 3, lastMs: nowMs()}
	acc.mu.Unlock()
	c := joinProto(t, url, presenceDevA, protoReliable, 0, []string{held})
	bins := 0
	for _, f := range readUntil(t, c, "replay_complete", 5*time.Second) {
		if f.binary {
			if f.raw[0] != 2 {
				t.Fatalf("frame from the held set %q was replayed", held)
			}
			bins++
		}
	}
	if bins != 3 {
		t.Fatalf("want the 3 chunks of the set it lacks, got %d", bins)
	}
}

// ★ P2: during the join replay the old relay read nothing from the client, so its copies reached
// nobody for minutes. A protocol-2 joiner's event must be acked BEFORE its long replay ends.
func TestUplinkReadDuringReplay(t *testing.T) {
	h, url := startPresenceRelay(t)
	acc := h.account("presence")
	parts := make([][]byte, 300)
	for i := range parts {
		parts[i] = make([]byte, 8)
		parts[i][0] = 2
	}
	acc.mu.Lock()
	acc.chunkItems[strings.Repeat("3", 32)] = &chunkSet{total: 300, binary: true, parts: parts, have: 300, lastMs: nowMs()}
	acc.mu.Unlock()

	c := joinProto(t, url, presenceDevA, protoReliable, 0, nil)
	// Send at once, reading nothing: the replay fills the 64-frame queue and stalls on us.
	ev := map[string]any{"type": "event", "event": map[string]any{"origin": presenceDevA, "event_id": "uplink-1", "ct": "x"}}
	if err := c.WriteJSON(ev); err != nil {
		t.Fatal(err)
	}
	time.Sleep(200 * time.Millisecond)
	frames := readUntil(t, c, "replay_complete", 10*time.Second)
	for _, f := range frames {
		if f.Type == "ack" {
			return
		}
	}
	t.Fatal("the event sent during the replay was not acked before replay_complete: the uplink was not read")
}

func clipFrame(id [16]byte, seq, total uint32, origin string) []byte {
	f := testChunkFrame(id, seq, total, 16)
	f[0] = clipChunkBinVer
	o, _ := hex.DecodeString(origin)
	copy(f[25:41], o)
	return f
}

// clip_chunk sets are transient: forwarded live to protocol-2 peers only, never pushed on join,
// handed out only on clip_fetch, and an unknown id gets clip_gone at once.
func TestClipChunkForwardFetchAndNeverPushedOnJoin(t *testing.T) {
	h, url := startPresenceRelay(t)
	up := joinProto(t, url, presenceDevA, protoReliable, 0, nil)
	readUntil(t, up, "replay_complete", 5*time.Second)
	legacy := joinProto(t, url, presenceDevB, 0, 0, nil)
	readUntil(t, legacy, "replay_complete", 5*time.Second)
	newPeer := joinProto(t, url, strings.Repeat("c", 32), protoReliable, 0, nil)
	readUntil(t, newPeer, "replay_complete", 5*time.Second)

	id := [16]byte{0xC1}
	for seq := uint32(0); seq < 3; seq++ {
		if err := up.WriteMessage(websocket.BinaryMessage, clipFrame(id, seq, 3, presenceDevA)); err != nil {
			t.Fatal(err)
		}
	}
	_ = newPeer.SetReadDeadline(time.Now().Add(3 * time.Second))
	for got := 0; got < 3; {
		mt, raw, err := newPeer.ReadMessage()
		if err != nil {
			t.Fatalf("protocol-2 peer got %d/3 clip chunks: %v", got, err)
		}
		if mt == websocket.BinaryMessage && raw[0] == clipChunkBinVer {
			got++
		}
	}
	_ = legacy.SetReadDeadline(time.Now().Add(300 * time.Millisecond))
	for {
		mt, raw, err := legacy.ReadMessage()
		if err != nil {
			break // timeout: nothing more for the legacy peer
		}
		if mt == websocket.BinaryMessage && raw[0] == clipChunkBinVer {
			t.Fatal("a clip chunk reached a pre-v1.0 peer, which would read it as a stash chunk")
		}
	}

	late := joinProto(t, url, strings.Repeat("d", 32), protoReliable, 0, nil)
	for _, f := range readUntil(t, late, "replay_complete", 5*time.Second) {
		if f.binary && f.raw[0] == clipChunkBinVer {
			t.Fatal("clip chunks were pushed to a joiner; they must only come on clip_fetch")
		}
	}
	_ = late.WriteJSON(map[string]any{"type": "clip_fetch", "id": hex.EncodeToString(id[:])})
	_ = late.SetReadDeadline(time.Now().Add(3 * time.Second))
	for got := 0; got < 3; {
		mt, raw, err := late.ReadMessage()
		if err != nil {
			t.Fatalf("clip_fetch delivered %d/3 chunks: %v", got, err)
		}
		if mt == websocket.BinaryMessage && raw[0] == clipChunkBinVer {
			got++
		}
	}
	_ = late.WriteJSON(map[string]any{"type": "clip_fetch", "id": strings.Repeat("e", 32)})
	if fs := readUntil(t, late, "clip_gone", 3*time.Second); fs[len(fs)-1].ID != strings.Repeat("e", 32) {
		t.Fatalf("clip_gone names the wrong id: %+v", fs[len(fs)-1])
	}
	_ = h
}

// Clip sets are bounded per account: a new set evicts the stalest one rather than growing.
func TestClipSetsBounded(t *testing.T) {
	old := maxClipBytesPerAccount
	t.Cleanup(func() { maxClipBytesPerAccount = old })
	maxClipBytesPerAccount = 64
	acc := newHub("t").account("a")
	s := newTestConn(8)
	for i := 0; i < maxClipSetsPerAccount+3; i++ {
		id := fmt.Sprintf("%032x", i)
		if r := acc.storeClipChunk(id, 0, 1, make([]byte, 30), s); r != rejectNone {
			t.Fatalf("set %d rejected: %d", i, r)
		}
		time.Sleep(time.Millisecond)
	}
	if len(acc.clipSets) > 2 || acc.clipBytes > 64 {
		t.Fatalf("clip budget 64B / 30B chunks must hold at most 2 sets, have %d (%d bytes)", len(acc.clipSets), acc.clipBytes)
	}
	if r := acc.storeClipChunk(fmt.Sprintf("%032x", 99), 0, 1, make([]byte, 100), s); r != rejectQuota {
		t.Fatalf("a chunk bigger than the whole budget must be rejected, got %d", r)
	}
}

// Control messages (membership) are stored per (kind, sender), forwarded live to protocol-2
// peers, and handed to every protocol-2 joiner — a device offline during a key rotation still
// finds its wrapped key. Senders can only post under their own id.
// signedCtl builds a control message signed the way devices sign them (membership.rs).
func signedCtl(priv ed25519.PrivateKey, kind, from, body string) map[string]any {
	sig := ed25519.Sign(priv, ctlSigInput(kind, from, body))
	return map[string]any{"kind": kind, "from": from, "body": body, "sig": hex.EncodeToString(sig)}
}

func announceBody(id string, pub ed25519.PublicKey, v int) string {
	return fmt.Sprintf(`{"device_id":"%s","epoch":0,"ed_pub":"%s","x_pub":"00","ts":%d}`, id, hex.EncodeToString(pub), v)
}

func TestCtlStoredForwardedAndReplayed(t *testing.T) {
	h, url := startPresenceRelay(t)
	pubA, privA, _ := ed25519.GenerateKey(nil)
	_, privX, _ := ed25519.GenerateKey(nil)
	a := joinProto(t, url, presenceDevA, protoReliable, 0, nil)
	readUntil(t, a, "replay_complete", 5*time.Second)
	b := joinProto(t, url, presenceDevB, protoReliable, 0, nil)
	readUntil(t, b, "replay_complete", 5*time.Second)
	_ = a.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(privA, "announce", presenceDevA, announceBody(presenceDevA, pubA, 1))})
	readUntil(t, b, "ctl", 3*time.Second)
	// a newer message of the same kind replaces the stored one
	_ = a.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(privA, "announce", presenceDevA, announceBody(presenceDevA, pubA, 2))})
	readUntil(t, b, "ctl", 3*time.Second)
	// spoofing another device's id is refused
	_ = a.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(privA, "rekey", presenceDevB, "{}")})
	readUntil(t, a, "error", 3*time.Second)
	// ★ a token holder claiming A's id cannot overwrite A's stored messages: A's id is bound to
	// the key of its first announce
	imp := joinProto(t, url, presenceDevA, protoReliable, 0, nil)
	readUntil(t, imp, "replay_complete", 5*time.Second)
	_ = imp.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(privX, "rekey", presenceDevA, `{"forged":1}`)})
	readUntil(t, imp, "error", 3*time.Second)
	// a rekey from an id that never announced is refused too
	_ = b.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(privX, "rekey", presenceDevB, "{}")})
	readUntil(t, b, "error", 3*time.Second)

	late := joinProto(t, url, strings.Repeat("c", 32), protoReliable, 0, nil)
	var ctls []string
	for _, f := range readUntil(t, late, "sync_complete", 5*time.Second) {
		if f.Type == "ctl" {
			ctls = append(ctls, string(f.raw))
		}
	}
	if len(ctls) != 1 || !strings.Contains(ctls[0], `\"ts\":2`) {
		t.Fatalf("a joiner must get exactly the latest announce of A, got %v", ctls)
	}
	legacy := joinProto(t, url, strings.Repeat("d", 32), 0, 0, nil)
	for _, f := range readUntil(t, legacy, "replay_complete", 5*time.Second) {
		if f.Type == "ctl" {
			t.Fatal("a pre-v1.0 client must not get ctl frames it cannot parse")
		}
	}
	_ = h
}

// ★ Requests are never dropped: a fetch that arrives while another is being served is merged
// (lower `after` wins) and answered, each run ending with fetch_done{head}. In-process, so the
// second request deterministically lands while the first is in flight. A dropped fetch used to be
// a gap the client never asked about again (review 2026-10-24, all four panels).
func TestFetchArrivingMidServeIsAnswered(t *testing.T) {
	h := newHub("")
	acc := h.account("presence")
	cur := seedEvents(h, 4)
	c := newTestConn(1)
	c.send <- outMsg{data: []byte(`{"type":"filler"}`)} // full: the first fetch blocks mid-serve
	h.handleFetch(acc, c, cur[2])
	time.Sleep(50 * time.Millisecond)
	h.handleFetch(acc, c, cur[0]) // the first is provably still running: this one must not vanish
	seen := map[uint64]bool{}
	var lastHead uint64
	deadline := time.After(3 * time.Second)
	for !(seen[cur[1]] && lastHead == cur[3]) {
		select {
		case m := <-c.send:
			var f wireFrame
			_ = json.Unmarshal(m.data, &f)
			if f.Type == "event" {
				seen[f.Cursor] = true
			}
			if f.Type == "fetch_done" {
				lastHead = f.Head
			}
		case <-deadline:
			t.Fatalf("the merged fetch was not served: seen=%v head=%d", seen, lastHead)
		}
	}
}

// ★ Two clip_fetch requests in a row are both served (the second used to be dropped silently).
func TestBackToBackClipFetchesAreAllServed(t *testing.T) {
	_, url := startPresenceRelay(t)
	up := joinProto(t, url, presenceDevA, protoReliable, 0, nil)
	readUntil(t, up, "replay_complete", 5*time.Second)
	ids := [][16]byte{{0xA1}, {0xA2}}
	for _, id := range ids {
		for seq := uint32(0); seq < 2; seq++ {
			if err := up.WriteMessage(websocket.BinaryMessage, clipFrame(id, seq, 2, presenceDevA)); err != nil {
				t.Fatal(err)
			}
		}
	}
	time.Sleep(200 * time.Millisecond)
	late := joinProto(t, url, presenceDevB, protoReliable, 0, nil)
	readUntil(t, late, "replay_complete", 5*time.Second)
	for _, id := range ids {
		_ = late.WriteJSON(map[string]any{"type": "clip_fetch", "id": hex.EncodeToString(id[:])})
	}
	got := map[byte]int{}
	_ = late.SetReadDeadline(time.Now().Add(5 * time.Second))
	for got[0xA1] < 2 || got[0xA2] < 2 {
		mt, raw, err := late.ReadMessage()
		if err != nil {
			t.Fatalf("clip_fetch answers incomplete: %v: %v", got, err)
		}
		if mt == websocket.BinaryMessage && raw[0] == clipChunkBinVer {
			got[raw[1]]++
		}
	}
}

// Announces replay before rotations: a rekey is only accepted from a signer the device trusts.
func TestCtlReplayAnnouncesFirst(t *testing.T) {
	_, url := startPresenceRelay(t)
	pub, priv, _ := ed25519.GenerateKey(nil)
	// an id that sorts AFTER "rekey/..." would put its announce last in plain key order
	a := joinProto(t, url, presenceDevA, protoReliable, 0, nil)
	readUntil(t, a, "replay_complete", 5*time.Second)
	_ = a.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(priv, "rekey", presenceDevA, "{}")})
	readUntil(t, a, "error", 3*time.Second) // no announce yet: refused
	_ = a.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(priv, "announce", presenceDevA, announceBody(presenceDevA, pub, 1))})
	_ = a.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(priv, "rekey", presenceDevA, `{"r":1}`)})
	time.Sleep(200 * time.Millisecond)
	late := joinProto(t, url, presenceDevB, protoReliable, 0, nil)
	var kinds []string
	for _, f := range readUntil(t, late, "sync_complete", 5*time.Second) {
		if f.Type == "ctl" {
			var m struct {
				Ctl struct {
					Kind string `json:"kind"`
				} `json:"ctl"`
			}
			_ = json.Unmarshal(f.raw, &m)
			kinds = append(kinds, m.Ctl.Kind)
		}
	}
	if len(kinds) != 2 || kinds[0] != "announce" || kinds[1] != "rekey" {
		t.Fatalf("ctl replay order %v, want [announce rekey]", kinds)
	}
}

// ★ Stored control messages replay in ARRIVAL order (announces first): a device that missed a
// rotation and the removed device's reaction to it sees the rotation first (review 2026-10-24).
// Here the later-arriving rotation's sender id sorts first, so key order would get it wrong.
func TestCtlReplayFollowsArrivalOrder(t *testing.T) {
	_, url := startPresenceRelay(t)
	pubA, privA, _ := ed25519.GenerateKey(nil)
	pubB, privB, _ := ed25519.GenerateKey(nil)
	idLow, idHigh := strings.Repeat("1", 32), strings.Repeat("9", 32)
	hi := joinProto(t, url, idHigh, protoReliable, 0, nil)
	readUntil(t, hi, "replay_complete", 5*time.Second)
	lo := joinProto(t, url, idLow, protoReliable, 0, nil)
	readUntil(t, lo, "replay_complete", 5*time.Second)
	_ = hi.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(privA, "announce", idHigh, announceBody(idHigh, pubA, 1))})
	_ = lo.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(privB, "announce", idLow, announceBody(idLow, pubB, 1))})
	time.Sleep(100 * time.Millisecond)
	_ = hi.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(privA, "rekey", idHigh, `{"first":1}`)})
	time.Sleep(100 * time.Millisecond)
	_ = lo.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(privB, "rewrap", idLow, `{"second":1}`)})
	time.Sleep(200 * time.Millisecond)
	late := joinProto(t, url, presenceDevA, protoReliable, 0, nil)
	var order []string
	for _, f := range readUntil(t, late, "sync_complete", 5*time.Second) {
		if f.Type == "ctl" {
			var m struct {
				Ctl struct {
					Kind string `json:"kind"`
					From string `json:"from"`
				} `json:"ctl"`
			}
			_ = json.Unmarshal(f.raw, &m)
			order = append(order, m.Ctl.Kind+"/"+m.Ctl.From[:1])
		}
	}
	want := []string{"announce/9", "announce/1", "rekey/9", "rewrap/1"}
	if strings.Join(order, ",") != strings.Join(want, ",") {
		t.Fatalf("replay order %v, want %v", order, want)
	}
}

// ★ The ctl quota limits NEW ids only: flooding fresh announces cannot stop a known device from
// storing its rotation.
func TestCtlQuotaNeverBlocksAKnownDevice(t *testing.T) {
	h := newHub("")
	acc := h.account("q")
	pub, priv, _ := ed25519.GenerateKey(nil)
	known := strings.Repeat("a", 32)
	kc := newTestConn(1024)
	kc.deviceID = known
	raw := func(m map[string]any) json.RawMessage { b, _ := json.Marshal(m); return b }
	h.handleCtl(acc, kc, "q", raw(signedCtl(priv, "announce", known, announceBody(known, pub, 1))))
	for i := 0; len(acc.ctl) < maxCtlEntriesPerAccount; i++ {
		id := fmt.Sprintf("%032x", i+1)
		fp, fpriv, _ := ed25519.GenerateKey(nil)
		fc := newTestConn(1024)
		fc.deviceID = id
		h.handleCtl(acc, fc, "q", raw(signedCtl(fpriv, "announce", id, announceBody(id, fp, 1))))
	}
	h.handleCtl(acc, kc, "q", raw(signedCtl(priv, "rekey", known, `{"r":1}`)))
	if _, ok := acc.ctl["rekey/"+known]; !ok {
		t.Fatal("a known device's rotation was refused by the quota")
	}
	nc := newTestConn(1024)
	nc.deviceID = strings.Repeat("f", 32)
	np, npriv, _ := ed25519.GenerateKey(nil)
	h.handleCtl(acc, nc, "q", raw(signedCtl(npriv, "announce", nc.deviceID, announceBody(nc.deviceID, np, 1))))
	if _, ok := acc.ctl["announce/"+nc.deviceID]; ok {
		t.Fatal("a new id must still be refused past the quota")
	}
}
