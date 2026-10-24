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

func rotBody(epoch int, members, removed []string) string {
	b, _ := json.Marshal(map[string]any{"epoch_new": epoch, "members": members, "removed": removed, "commit": "c", "envelopes": []any{}, "ts": epoch})
	return string(b)
}

type ctlDev struct {
	id   string
	pub  ed25519.PublicKey
	priv ed25519.PrivateKey
	ws   *websocket.Conn
}

func newCtlDev(t *testing.T, url, id string) *ctlDev {
	pub, priv, _ := ed25519.GenerateKey(nil)
	d := &ctlDev{id: id, pub: pub, priv: priv, ws: joinProto(t, url, id, protoReliable, 0, nil)}
	readUntil(t, d.ws, "replay_complete", 5*time.Second)
	return d
}

func (d *ctlDev) send(kind, body string) {
	_ = d.ws.WriteJSON(map[string]any{"type": "ctl", "ctl": signedCtl(d.priv, kind, d.id, body)})
}

func (d *ctlDev) announce(v int) { d.send("announce", announceBody(d.id, d.pub, v)) }

func ctlResult(t *testing.T, ws *websocket.Conn) (ok bool, raw string) {
	t.Helper()
	fs := readUntil(t, ws, "ctl_result", 3*time.Second)
	var r struct {
		Ok bool `json:"ok"`
	}
	_ = json.Unmarshal(fs[len(fs)-1].raw, &r)
	return r.Ok, string(fs[len(fs)-1].raw)
}

func replayedCtl(t *testing.T, url, id string) (kinds []string) {
	late := joinProto(t, url, id, protoReliable, 0, nil)
	for _, f := range readUntil(t, late, "sync_complete", 5*time.Second) {
		if f.Type == "ctl" {
			var m struct {
				Ctl struct {
					Kind string `json:"kind"`
					From string `json:"from"`
				} `json:"ctl"`
			}
			_ = json.Unmarshal(f.raw, &m)
			kinds = append(kinds, m.Ctl.Kind+"/"+m.Ctl.From[:1])
		}
	}
	return kinds
}

// ★ The relay ORDERS rotations (the MLS delivery-service role): exactly one per epoch, only from
// a current member, nothing from a removed device — and the author learns the verdict.
func TestRelayOrdersRotations(t *testing.T) {
	_, url := startPresenceRelay(t)
	a := newCtlDev(t, url, strings.Repeat("a", 32))
	b := newCtlDev(t, url, strings.Repeat("b", 32))
	x := newCtlDev(t, url, strings.Repeat("e", 32))
	a.announce(1)
	b.announce(1)
	x.announce(1)
	time.Sleep(100 * time.Millisecond)
	a.send("rekey", rotBody(2, []string{a.id, b.id}, []string{x.id}))
	if ok, r := ctlResult(t, a.ws); !ok {
		t.Fatalf("the first rotation for epoch 2 must be accepted: %s", r)
	}
	b.send("rekey", rotBody(2, []string{a.id, b.id, x.id}, nil))
	if ok, _ := ctlResult(t, b.ws); ok {
		t.Fatal("a second rotation for the same epoch must be refused")
	}
	x.send("rekey", rotBody(3, []string{x.id, b.id}, []string{a.id}))
	readUntil(t, x.ws, "ctl_result", 3*time.Second)
	x.announce(2)
	readUntil(t, x.ws, "error", 3*time.Second)
	b.send("rekey", rotBody(4, []string{a.id, b.id}, []string{x.id}))
	if ok, _ := ctlResult(t, b.ws); ok {
		t.Fatal("an epoch that skips one must be refused")
	}
	b.send("rekey", rotBody(3, []string{a.id, b.id}, []string{x.id}))
	if ok, r := ctlResult(t, b.ws); !ok {
		t.Fatalf("a member's rotation to the next epoch must be accepted: %s", r)
	}
	f := newCtlDev(t, url, strings.Repeat("f", 32)) // announced, but not listed by the rotation
	f.announce(1)
	time.Sleep(100 * time.Millisecond)
	f.send("rekey", rotBody(4, []string{f.id, a.id}, []string{b.id}))
	if ok, _ := ctlResult(t, f.ws); ok {
		t.Fatal("a device the current rotation does not list must not author the next one")
	}
	got := strings.Join(replayedCtl(t, url, strings.Repeat("c", 32)), ",")
	if got != "announce/a,announce/b,announce/f,rekey/b" {
		t.Fatalf("a joiner must get the members' announces (not the removed one's) and the one current rotation, got %s", got)
	}
}

// A re-posted, unchanged rotation keeps its place; after a relay restart a re-post (by any
// device) of the author's announce and the rotation restores the ordering state.
func TestRepostRestoresOrdering(t *testing.T) {
	h, url := startPresenceRelay(t)
	a := newCtlDev(t, url, strings.Repeat("a", 32))
	b := newCtlDev(t, url, strings.Repeat("b", 32))
	a.announce(1)
	b.announce(1)
	time.Sleep(100 * time.Millisecond)
	rot := signedCtl(a.priv, "rekey", a.id, rotBody(2, []string{a.id, b.id}, []string{strings.Repeat("e", 32)}))
	_ = a.ws.WriteJSON(map[string]any{"type": "ctl", "ctl": rot})
	ctlResult(t, a.ws)
	acc := h.account("presence")
	acc.mu.Lock()
	seq := acc.ctl["rekey"].seq
	acc.mu.Unlock()
	_ = b.ws.WriteJSON(map[string]any{"type": "ctl_repost", "ctl": rot})
	time.Sleep(100 * time.Millisecond)
	acc.mu.Lock()
	if acc.ctl["rekey"].seq != seq {
		acc.mu.Unlock()
		t.Fatal("re-posting the same rotation must not move it in the order")
	}
	// relay restart: all ordering state gone
	acc.rotEpoch, acc.rotMembers, acc.rotRemoved = 0, nil, map[string]bool{}
	acc.ctl, acc.ctlKeys = map[string]ctlEntry{}, map[string]string{}
	acc.mu.Unlock()
	annA := signedCtl(a.priv, "announce", a.id, announceBody(a.id, a.pub, 1))
	_ = b.ws.WriteJSON(map[string]any{"type": "ctl_repost", "ctl": annA})
	_ = b.ws.WriteJSON(map[string]any{"type": "ctl_repost", "ctl": rot})
	time.Sleep(150 * time.Millisecond)
	acc.mu.Lock()
	defer acc.mu.Unlock()
	if acc.rotEpoch != 2 || !acc.rotRemoved[strings.Repeat("e", 32)] {
		t.Fatalf("re-post must restore the rotation state, got epoch %d", acc.rotEpoch)
	}
}

// Ids bind to their first announce's key: a token holder claiming another id is refused, and so
// is a rotation from an id that never announced.
func TestCtlSignatureBinding(t *testing.T) {
	_, url := startPresenceRelay(t)
	a := newCtlDev(t, url, presenceDevA)
	a.announce(1)
	time.Sleep(100 * time.Millisecond)
	imp := newCtlDev(t, url, presenceDevA) // same id, different key
	imp.send("announce", announceBody(imp.id, imp.pub, 2))
	readUntil(t, imp.ws, "error", 3*time.Second)
	b := newCtlDev(t, url, presenceDevB)
	b.send("rekey", rotBody(2, []string{b.id}, nil))
	if ok, _ := ctlResult(t, b.ws); ok {
		t.Fatal("a rotation from an id that never announced must be refused")
	}
	legacy := joinProto(t, url, strings.Repeat("d", 32), 0, 0, nil)
	for _, f := range readUntil(t, legacy, "replay_complete", 5*time.Second) {
		if f.Type == "ctl" {
			t.Fatal("a pre-v1.0 client must not get ctl frames it cannot parse")
		}
	}
}

// ★ The ctl quota limits NEW ids only: flooding fresh announces cannot stop a known member from
// storing its rotation.
func TestCtlQuotaNeverBlocksAKnownDevice(t *testing.T) {
	h := newHub("")
	acc := h.account("q")
	pub, priv, _ := ed25519.GenerateKey(nil)
	known := strings.Repeat("a", 32)
	kc := newTestConn(1024)
	kc.deviceID = known
	raw := func(m map[string]any) json.RawMessage { b, _ := json.Marshal(m); return b }
	h.handleCtl(acc, kc, "q", raw(signedCtl(priv, "announce", known, announceBody(known, pub, 1))), false)
	for i := 0; len(acc.ctl) < maxCtlEntriesPerAccount; i++ {
		id := fmt.Sprintf("%032x", i+1)
		fp, fpriv, _ := ed25519.GenerateKey(nil)
		fc := newTestConn(1024)
		fc.deviceID = id
		h.handleCtl(acc, fc, "q", raw(signedCtl(fpriv, "announce", id, announceBody(id, fp, 1))), false)
	}
	h.handleCtl(acc, kc, "q", raw(signedCtl(priv, "rekey", known, rotBody(2, []string{known}, nil))), false)
	if _, ok := acc.ctl["rekey"]; !ok {
		t.Fatal("a known device's rotation was refused by the quota")
	}
	nc := newTestConn(1024)
	nc.deviceID = strings.Repeat("f", 32)
	np, npriv, _ := ed25519.GenerateKey(nil)
	h.handleCtl(acc, nc, "q", raw(signedCtl(npriv, "announce", nc.deviceID, announceBody(nc.deviceID, np, 1))), false)
	if _, ok := acc.ctl["announce/"+nc.deviceID]; ok {
		t.Fatal("a new id must still be refused past the quota")
	}
}
