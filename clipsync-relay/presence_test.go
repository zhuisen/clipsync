package main

// End-to-end presence tests over a real WebSocket (httptest + gorilla), because the bug they
// pin lived in the ORDER of frames inside serve() — something no unit test of a helper sees.
//
// The bug (docs/review_sync_health_20260923.md, problem 5): the roster was broadcast only after
// the join-time snapshot replay, and lossily. A device with ~130MB of chunk sets to replay spent
// minutes (or its whole session) with an empty roster, and every other device saw it offline for
// that entire time — while the relay itself had it marked online. Measured 2026-09-22: 248
// sessions ended with the roster never having been sent at all.

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

const presenceTestToken = "presence-test-token"

func startPresenceRelay(t *testing.T) (*hub, string) {
	t.Helper()
	h := newHub(presenceTestToken)
	// Registered FIRST so it runs LAST (after the clients and the server are closed): wait until
	// every serve() has left its room. srv.Close does not wait for hijacked WebSocket handlers,
	// and a straggler touching package globals races the next test's overrides (-race caught it).
	t.Cleanup(func() {
		for i := 0; i < 200; i++ {
			h.mu.Lock()
			live := 0
			for _, a := range h.accounts {
				a.mu.Lock()
				live += len(a.conns)
				a.mu.Unlock()
			}
			h.mu.Unlock()
			if live == 0 {
				time.Sleep(50 * time.Millisecond) // let the deferred leave/broadcast finish
				return
			}
			time.Sleep(20 * time.Millisecond)
		}
		t.Error("serve goroutines still in their rooms 4s after cleanup")
	})
	srv := httptest.NewServer(http.HandlerFunc(h.serve))
	t.Cleanup(srv.Close)
	return h, "ws" + strings.TrimPrefix(srv.URL, "http")
}

// joinPresence dials and sends hello. The returned conn is closed in t.Cleanup — registered
// AFTER the server's Close, so it runs FIRST (LIFO) and unblocks any serve() stuck in a replay.
func joinPresence(t *testing.T, url, deviceID, label string) *websocket.Conn {
	t.Helper()
	c, _, err := websocket.DefaultDialer.Dial(url, nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	t.Cleanup(func() { _ = c.Close() })
	hl := map[string]any{
		"type": "hello", "account": "presence", "device_id": deviceID, "label": label,
		"token": presenceTestToken, "epoch": 1, "last_cursor": 0, "prev_ids": []string{},
	}
	if err := c.WriteJSON(hl); err != nil {
		t.Fatalf("hello: %v", err)
	}
	return c
}

type presenceFrame struct {
	Type    string `json:"type"`
	Devices []struct {
		DeviceID string `json:"device_id"`
		Online   bool   `json:"online"`
	} `json:"devices"`
}

// nextText returns the next TEXT frame, skipping binary chunk frames. ok=false on timeout.
func nextText(c *websocket.Conn, within time.Duration) (presenceFrame, bool) {
	_ = c.SetReadDeadline(time.Now().Add(within))
	for {
		mt, raw, err := c.ReadMessage()
		if err != nil {
			return presenceFrame{}, false
		}
		if mt != websocket.TextMessage {
			continue
		}
		var f presenceFrame
		_ = json.Unmarshal(raw, &f)
		return f, true
	}
}

func (f presenceFrame) online(deviceID string) bool {
	for _, d := range f.Devices {
		if d.DeviceID == deviceID && d.Online {
			return true
		}
	}
	return false
}

const (
	presenceDevA = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	presenceDevB = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
)

// A joiner must learn the roster before anything that can take long — sync_begin, the lastClip
// snapshot (up to ~54MB for one image), the stash and chunk replay. Before the fix, its first
// frame was sync_begin and the roster came last, after the replay, if at all.
func TestJoinerReceivesRosterBeforeSnapshot(t *testing.T) {
	_, url := startPresenceRelay(t)
	c := joinPresence(t, url, presenceDevA, "A")

	f, ok := nextText(c, 3*time.Second)
	if !ok {
		t.Fatal("no frame at all after hello")
	}
	if f.Type != "devices" {
		t.Fatalf("first frame after hello = %q, want \"devices\": the roster must precede the snapshot", f.Type)
	}
	if !f.online(presenceDevA) {
		t.Fatal("the joiner's own roster must list it online")
	}
}

// The case that actually hurt: other devices must see the joiner online while its replay is
// still running. The joiner here never reads, so a replay of 400 x 64KiB chunks cannot finish —
// exactly a slow link with a big stash. Before the fix the observer saw nothing until the replay
// ended, i.e. never within this test.
func TestPeersSeeJoinerOnlineWhileItsReplayIsStillRunning(t *testing.T) {
	h, url := startPresenceRelay(t)
	obs := joinPresence(t, url, presenceDevA, "observer")
	for { // drain the observer's own join frames up to sync_complete
		f, ok := nextText(obs, 3*time.Second)
		if !ok {
			t.Fatal("observer never completed its own join")
		}
		if f.Type == "sync_complete" {
			break
		}
	}

	acc := h.account("presence")
	acc.mu.Lock()
	parts := make([][]byte, 400)
	for i := range parts {
		parts[i] = make([]byte, 64<<10)
	}
	acc.chunkItems["big-replay"] = &chunkSet{total: 400, binary: true, parts: parts, have: 400, lastMs: nowMs()}
	acc.mu.Unlock()

	_ = joinPresence(t, url, presenceDevB, "joiner") // never reads: its replay stays stuck

	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		f, ok := nextText(obs, time.Until(deadline))
		if !ok {
			break
		}
		if f.Type == "devices" && f.online(presenceDevB) {
			return
		}
	}
	t.Fatal("observer never saw the joiner online while the joiner's replay was running")
}

// "已同步" on the client is keyed on replay_complete, so it must come after EVERY replayed chunk —
// the relay reads none of the client's uplink until that point — and sync_complete must announce
// that it is coming. Before this, sync_complete was the last word and it preceded the replay.
func TestReplayCompleteFollowsTheWholeReplay(t *testing.T) {
	h, url := startPresenceRelay(t)
	acc := h.account("presence")
	acc.mu.Lock()
	acc.chunkItems["small-replay"] = &chunkSet{total: 3, binary: true,
		parts: [][]byte{make([]byte, 1024), make([]byte, 1024), make([]byte, 1024)}, have: 3, lastMs: nowMs()}
	acc.mu.Unlock()

	c := joinPresence(t, url, presenceDevA, "A")
	_ = c.SetReadDeadline(time.Now().Add(5 * time.Second))
	binaries, sawFollows, sawSyncComplete := 0, false, false
	for {
		mt, raw, err := c.ReadMessage()
		if err != nil {
			t.Fatalf("stream ended before replay_complete (binaries so far: %d): %v", binaries, err)
		}
		if mt == websocket.BinaryMessage {
			if !sawSyncComplete {
				t.Fatal("a replayed chunk arrived before sync_complete")
			}
			binaries++
			continue
		}
		var m struct {
			Type          string `json:"type"`
			ReplayFollows bool   `json:"replay_follows"`
		}
		_ = json.Unmarshal(raw, &m)
		switch m.Type {
		case "sync_complete":
			sawSyncComplete, sawFollows = true, m.ReplayFollows
		case "replay_complete":
			if !sawFollows {
				t.Fatal("sync_complete must announce replay_follows=true")
			}
			if binaries != 3 {
				t.Fatalf("replay_complete after %d of 3 replayed chunks: it must come last", binaries)
			}
			return
		}
	}
}

// ★ The one-way visibility bug: A pairs/joins and sees B, B never sees A. The "A is online"
// roster frame to B was LOSSY; if B's queue was full at that instant (a chunk burst, a slow
// link) it was dropped and nothing ever re-sent it until some other device came or went.
// Here B's byte budget is exhausted exactly while A joins, then freed: B must still converge.
func TestPeerConvergesOnRosterItMissedWhileItsQueueWasFull(t *testing.T) {
	old := rosterResyncPeriod
	rosterResyncPeriod = 150 * time.Millisecond
	t.Cleanup(func() { rosterResyncPeriod = old })

	h, url := startPresenceRelay(t)
	b := joinPresence(t, url, presenceDevB, "B")
	for {
		f, ok := nextText(b, 3*time.Second)
		if !ok {
			t.Fatal("B never completed its join")
		}
		if f.Type == "replay_complete" {
			break
		}
	}
	acc := h.account("presence")
	acc.mu.Lock()
	var bc *conn
	for c := range acc.conns {
		bc = c
	}
	acc.mu.Unlock()
	bc.queueBytes.Store(1 << 62) // B's outbound budget is full: every lossy frame to B drops

	_ = joinPresence(t, url, presenceDevA, "A")
	time.Sleep(300 * time.Millisecond) // A's join broadcast has come and gone
	bc.queueBytes.Store(0)             // B's queue drains

	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		f, ok := nextText(b, time.Until(deadline))
		if !ok {
			break
		}
		if f.Type == "devices" && f.online(presenceDevA) {
			return
		}
	}
	t.Fatal("B never learned that A is online: a dropped roster frame is never re-sent")
}
