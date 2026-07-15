// clipsync relay (P0): content-confidential WebSocket hub.
//
// It routes encrypted clip-events between a user's devices. It assigns a
// monotonic cursor, caches the last clip for snapshots, broadcasts to the
// account room (including sender), and ACKs the sender. It parses ONLY routing
// fields (type, origin, event_id, ct length) and NEVER decrypts or logs `ct`.
package main

import (
	"crypto/rand"
	"encoding/json"
	"flag"
	"log"
	"net/http"
	"sync"
	"sync/atomic"
	"time"

	"github.com/gorilla/websocket"
)

func nowMs() int64 { return time.Now().UnixMilli() }

var upgrader = websocket.Upgrader{
	CheckOrigin: func(r *http.Request) bool { return true }, // P0 local; tighten for prod
}

type hello struct {
	Type       string `json:"type"`
	Account    string `json:"account"`
	DeviceID   string `json:"device_id"`
	Label      string `json:"label"`
	Token      string `json:"token"`
	Epoch      uint32 `json:"epoch"`
	LastCursor uint64 `json:"last_cursor"`
}

type deviceInfo struct {
	Label    string `json:"label"`
	Online   bool   `json:"online"`
	LastSeen int64  `json:"last_seen"` // unix ms
	conns    int
}

type clientMsg struct {
	Type  string          `json:"type"`
	Event json.RawMessage `json:"event,omitempty"`
	Item  json.RawMessage `json:"item,omitempty"`
	Id    string          `json:"id,omitempty"`
	T     uint64          `json:"t,omitempty"`
}

// peeked routing-only view of an event — relay never reads plaintext.
type eventMeta struct {
	Origin  string `json:"origin"`
	EventID string `json:"event_id"`
	Ct      string `json:"ct"`
}

type conn struct {
	ws       *websocket.Conn
	send     chan []byte
	done     chan struct{} // closed when the conn is torn down; senders select on it
	deviceID string
}

// deliver enqueues a frame unless the conn is gone. We NEVER close c.send (a concurrent
// sender racing close(c.send) would "send on closed channel" -> panic -> whole relay
// process dies). Instead the reader closes c.done and every sender selects on it.
func deliver(c *conn, frame []byte) {
	select {
	case c.send <- frame:
	case <-c.done:
	}
}

// deliverLossy drops the frame if the buffer is full (fine for idempotent clip/device
// frames) or the conn is gone. Non-blocking.
func deliverLossy(c *conn, frame []byte) {
	select {
	case c.send <- frame:
	case <-c.done:
	default:
	}
}

// deliverCritical blocks (bounded) for buffer space — used for stash chunks and the
// stash_ack, where a dropped frame is unrecoverable. Returns whether it was delivered.
func deliverCritical(c *conn, frame []byte) bool {
	select {
	case c.send <- frame:
		return true
	case <-c.done:
		return false
	case <-time.After(15 * time.Second):
		return false
	}
}

type account struct {
	mu          sync.Mutex
	cursor      uint64
	lastClip    []byte // a full server "event" frame, for snapshot
	lastCursor  uint64
	conns       map[*conn]bool
	stash       map[string]json.RawMessage   // id -> encrypted StashEnvelope (whole-item, legacy)
	stashChunks map[string][]json.RawMessage // id -> ordered encrypted chunk frames (protocol-v2)
	devices     map[string]*deviceInfo       // device_id -> presence
}

type hub struct {
	mu       sync.Mutex
	accounts map[string]*account
	token    string
}

func newHub(token string) *hub {
	return &hub{accounts: map[string]*account{}, token: token}
}

func (h *hub) account(name string) *account {
	h.mu.Lock()
	defer h.mu.Unlock()
	a := h.accounts[name]
	if a == nil {
		a = &account{conns: map[*conn]bool{}, stash: map[string]json.RawMessage{}, stashChunks: map[string][]json.RawMessage{}, devices: map[string]*deviceInfo{}}
		h.accounts[name] = a
	}
	return a
}

func mustJSON(v any) []byte {
	b, err := json.Marshal(v)
	if err != nil {
		log.Fatalf("marshal: %v", err)
	}
	return b
}

func devicesPayload(acc *account) []byte {
	acc.mu.Lock()
	list := make([]map[string]any, 0, len(acc.devices))
	for id, d := range acc.devices {
		list = append(list, map[string]any{
			"device_id": id, "label": d.Label, "online": d.Online, "last_seen": d.LastSeen,
		})
	}
	acc.mu.Unlock()
	return mustJSON(map[string]any{"type": "devices", "devices": list})
}

func broadcastDevices(acc *account) {
	frame := devicesPayload(acc)
	acc.mu.Lock()
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		conns = append(conns, cc)
	}
	acc.mu.Unlock()
	for _, cc := range conns {
		deliverLossy(cc, frame)
	}
}

func (h *hub) serve(w http.ResponseWriter, r *http.Request) {
	ws, err := upgrader.Upgrade(w, r, nil)
	if err != nil {
		return
	}
	defer ws.Close()
	// DoS guard: the largest legit inbound frame is an image clip event (~54MB for a
	// 30MB image base64+AEAD, MAX_IMAGE_BYTES in the client); chunks are ~0.7MB. 64MB
	// caps that with headroom while rejecting a hostile client trying to OOM the relay
	// with one giant frame. Must stay >= client MAX_IMAGE_BYTES * ~1.8.
	ws.SetReadLimit(64 << 20)

	// first frame must be hello
	_, raw, err := ws.ReadMessage()
	if err != nil {
		return
	}
	var hl hello
	if err := json.Unmarshal(raw, &hl); err != nil || hl.Type != "hello" {
		_ = ws.WriteMessage(websocket.TextMessage, mustJSON(map[string]any{"type": "error", "message": "expected hello"}))
		return
	}
	if h.token != "" && hl.Token != h.token {
		_ = ws.WriteMessage(websocket.TextMessage, mustJSON(map[string]any{"type": "error", "message": "bad token"}))
		return
	}

	acc := h.account(hl.Account)
	c := &conn{ws: ws, send: make(chan []byte, 64), done: make(chan struct{}), deviceID: hl.DeviceID}

	acc.mu.Lock()
	acc.conns[c] = true
	base := acc.cursor
	lastClip := acc.lastClip
	lastCursor := acc.lastCursor
	stashItems := make([]json.RawMessage, 0, len(acc.stash))
	for _, v := range acc.stash {
		stashItems = append(stashItems, v)
	}
	chunkSets := make([][]json.RawMessage, 0, len(acc.stashChunks))
	for _, ch := range acc.stashChunks {
		cp := make([]json.RawMessage, len(ch))
		copy(cp, ch)
		chunkSets = append(chunkSets, cp)
	}
	di := acc.devices[hl.DeviceID]
	if di == nil {
		di = &deviceInfo{}
		acc.devices[hl.DeviceID] = di
	}
	if hl.Label != "" {
		di.Label = hl.Label
	}
	di.Online = true
	di.conns++
	di.LastSeen = nowMs()
	acc.mu.Unlock()

	// writer goroutine (single writer per conn). Exits on c.done (c.send is never closed).
	go func() {
		for {
			select {
			case msg := <-c.send:
				if err := ws.WriteMessage(websocket.TextMessage, msg); err != nil {
					return
				}
			case <-c.done:
				return
			}
		}
	}()

	// sync barrier: begin -> (snapshot) -> complete
	deliver(c, mustJSON(map[string]any{"type": "sync_begin", "base_cursor": base}))
	if lastClip != nil && lastCursor > hl.LastCursor {
		deliver(c, lastClip)
	}
	deliver(c, mustJSON(map[string]any{"type": "sync_complete", "cursor": base}))
	if len(stashItems) > 0 {
		deliver(c, mustJSON(map[string]any{"type": "stash_snapshot", "items": stashItems}))
	}
	// replay stored chunked items (protocol-v2) — only COMPLETE sets, so a new
	// joiner is not flooded with partial uploads it can never reassemble.
	for _, chunks := range chunkSets {
		if len(chunks) == 0 {
			continue
		}
		var m struct {
			Total int `json:"total"`
		}
		_ = json.Unmarshal(chunks[0], &m)
		if m.Total <= 0 || len(chunks) < m.Total {
			continue
		}
		for _, ch := range chunks {
			deliver(c, mustJSON(map[string]any{"type": "stash_chunk", "item": ch}))
		}
	}
	log.Printf("connect account=%s device=%s base_cursor=%d stash=%d chunks=%d", hl.Account, hl.DeviceID, base, len(stashItems), len(chunkSets))
	broadcastDevices(acc)

	defer func() {
		acc.mu.Lock()
		delete(acc.conns, c)
		if d := acc.devices[hl.DeviceID]; d != nil {
			d.conns--
			if d.conns <= 0 {
				d.Online = false
				d.LastSeen = nowMs()
			}
		}
		acc.mu.Unlock()
		close(c.done) // never close(c.send): a concurrent sender would panic
		broadcastDevices(acc)
		log.Printf("disconnect account=%s device=%s", hl.Account, hl.DeviceID)
	}()

	for {
		_, raw, err := ws.ReadMessage()
		if err != nil {
			return
		}
		var cm clientMsg
		if err := json.Unmarshal(raw, &cm); err != nil {
			continue
		}
		switch cm.Type {
		case "ping":
			deliverLossy(c, mustJSON(map[string]any{"type": "pong", "t": cm.T}))
		case "event":
			h.handleEvent(acc, c, hl.Account, cm.Event)
		case "stash_add":
			h.handleStashAdd(acc, hl.Account, cm.Item)
		case "stash_chunk":
			h.handleStashChunk(acc, c, hl.Account, cm.Item)
		case "stash_del":
			h.handleStashDel(acc, hl.Account, cm.Id)
		}
	}
}

func (h *hub) handleEvent(acc *account, sender *conn, accName string, evRaw json.RawMessage) {
	var meta eventMeta
	if err := json.Unmarshal(evRaw, &meta); err != nil {
		return
	}
	acc.mu.Lock()
	cursor := atomic.AddUint64(&acc.cursor, 1)
	frame := mustJSON(map[string]any{"type": "event", "cursor": cursor, "event": evRaw})
	acc.lastClip = frame
	acc.lastCursor = cursor
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		conns = append(conns, cc)
	}
	acc.mu.Unlock()

	// content-confidential: log routing + ciphertext LENGTH only, never ct.
	log.Printf("event account=%s from=%s cursor=%d event_id=%s ct_len=%d", accName, meta.Origin, cursor, meta.EventID, len(meta.Ct))

	for _, cc := range conns {
		deliverLossy(cc, frame) // clip fanout: idempotent + cursor-recoverable, lossy-OK
	}
	deliverLossy(sender, mustJSON(map[string]any{"type": "ack", "event_id": meta.EventID, "cursor": cursor}))
}

func (h *hub) handleStashAdd(acc *account, accName string, itemRaw json.RawMessage) {
	var meta struct {
		Id string `json:"id"`
		Ct string `json:"ct"`
	}
	if err := json.Unmarshal(itemRaw, &meta); err != nil || meta.Id == "" {
		return
	}
	frame := mustJSON(map[string]any{"type": "stash_item", "item": itemRaw})
	acc.mu.Lock()
	acc.stash[meta.Id] = itemRaw
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		conns = append(conns, cc)
	}
	acc.mu.Unlock()
	log.Printf("stash_add account=%s id=%s ct_len=%d", accName, meta.Id, len(meta.Ct))
	for _, cc := range conns {
		deliverLossy(cc, frame)
	}
}

// protocol-v2: store + forward one encrypted stash chunk. Forwarded to everyone
// EXCEPT the sender (no_echo) so the uploader never receives its own large item
// back; on the final chunk the sender gets a stash_ack to confirm the upload.
func (h *hub) handleStashChunk(acc *account, sender *conn, accName string, itemRaw json.RawMessage) {
	var meta struct {
		Id    string `json:"id"`
		Seq   uint32 `json:"seq"`
		Total uint32 `json:"total"`
		Ct    string `json:"ct"`
	}
	if err := json.Unmarshal(itemRaw, &meta); err != nil || meta.Id == "" || meta.Total == 0 || meta.Seq >= meta.Total {
		return
	}
	frame := mustJSON(map[string]any{"type": "stash_chunk", "item": itemRaw})
	acc.mu.Lock()
	acc.stashChunks[meta.Id] = append(acc.stashChunks[meta.Id], itemRaw)
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		if cc != sender { // no_echo
			conns = append(conns, cc)
		}
	}
	acc.mu.Unlock()
	log.Printf("stash_chunk account=%s id=%s seq=%d/%d ct_len=%d", accName, meta.Id, meta.Seq, meta.Total, len(meta.Ct))
	// Unlike clips (small, lossy-OK), a dropped chunk makes the whole item
	// un-reassemblable. Block (bounded by a timeout) instead of dropping on a full
	// buffer — this also paces the uploader to the slowest consumer (backpressure).
	// The timeout only fires if a consumer is genuinely stuck, so we never stall the
	// uploader forever on a dead connection.
	for _, cc := range conns {
		deliverCritical(cc, frame) // a dropped chunk makes the item un-reassemblable
	}
	if meta.Seq == meta.Total-1 {
		// The stash_ack is the ONLY upload confirmation (no_echo) and is NOT recoverable:
		// a dropped ack strands the sender at "uploading" forever even though every chunk
		// arrived. So block (bounded) for buffer space instead of dropping like clips do.
		if deliverCritical(sender, mustJSON(map[string]any{"type": "stash_ack", "id": meta.Id})) {
			log.Printf("stash_ack account=%s id=%s total=%d (upload complete)", accName, meta.Id, meta.Total)
		} else {
			log.Printf("stash_ack DROPPED (send timeout/gone) account=%s id=%s", accName, meta.Id)
		}
	}
}

func (h *hub) handleStashDel(acc *account, accName string, id string) {
	if id == "" {
		return
	}
	frame := mustJSON(map[string]any{"type": "stash_removed", "id": id})
	acc.mu.Lock()
	delete(acc.stash, id)
	delete(acc.stashChunks, id)
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		conns = append(conns, cc)
	}
	acc.mu.Unlock()
	log.Printf("stash_del account=%s id=%s", accName, id)
	for _, cc := range conns {
		deliverLossy(cc, frame)
	}
}

// ---------- pairing rendezvous (pre-auth, content-confidential mailbox) ----------
//
// Fresh devices have no account/group_key yet, so pairing runs on a SEPARATE pre-auth
// endpoint (/pair) that only shuttles OPAQUE handshake payloads between the two parties
// sharing a nameplate. The relay never sees the pairing secret (the out-of-band short code)
// nor the transferred config (X25519-handshake-encrypted, readable only by the guest).
// Guarded by a per-conn 2-min read deadline (idle conns auto-expire), a mailbox cap, and a
// tiny read limit. Reuses the proven `conn`/`deliver` done-channel pattern (never close send).
const (
	pairTTL       = 2 * time.Minute
	maxMailboxes  = 4096
	pairReadLimit = 64 * 1024
	nameplateLen  = 5
	// unambiguous alphabet (no 0/O/1/I/L) so a code survives being read aloud / retyped.
	nameplateAlphabet = "ABCDEFGHJKMNPQRSTUVWXYZ23456789"
)

type mailbox struct {
	host  *conn
	guest *conn
}

type pairHub struct {
	mu    sync.Mutex
	boxes map[string]*mailbox
}

func newPairHub() *pairHub { return &pairHub{boxes: map[string]*mailbox{}} }

// Cryptographically-random nameplate — unpredictable so an attacker can't pre-join active
// mailboxes to block a pairing. Caller holds ph.mu; retries on the astronomically rare clash.
func (ph *pairHub) allocNameplate() string {
	buf := make([]byte, nameplateLen)
	for try := 0; try < 50; try++ {
		if _, err := rand.Read(buf); err != nil {
			return ""
		}
		np := make([]byte, nameplateLen)
		for i, b := range buf {
			np[i] = nameplateAlphabet[int(b)%len(nameplateAlphabet)]
		}
		s := string(np)
		if _, exists := ph.boxes[s]; !exists {
			return s
		}
	}
	return ""
}

func (ph *pairHub) servePair(w http.ResponseWriter, r *http.Request) {
	ws, err := upgrader.Upgrade(w, r, nil)
	if err != nil {
		return
	}
	defer ws.Close()
	ws.SetReadLimit(pairReadLimit)
	_ = ws.SetReadDeadline(time.Now().Add(pairTTL)) // total pairing budget

	c := &conn{ws: ws, send: make(chan []byte, 8), done: make(chan struct{})}
	go func() {
		for {
			select {
			case msg := <-c.send:
				if err := ws.WriteMessage(websocket.TextMessage, msg); err != nil {
					return
				}
			case <-c.done:
				return
			}
		}
	}()

	var myNameplate string
	var iAmHost bool
	defer func() {
		close(c.done) // never close(c.send)
		if myNameplate == "" {
			return
		}
		ph.mu.Lock()
		if mb := ph.boxes[myNameplate]; mb != nil {
			other := mb.guest
			if !iAmHost {
				other = mb.host
			}
			delete(ph.boxes, myNameplate)
			if other != nil {
				deliverLossy(other, mustJSON(map[string]any{"type": "pair_closed"}))
			}
		}
		ph.mu.Unlock()
	}()

	for {
		_, raw, err := ws.ReadMessage()
		if err != nil {
			return
		}
		var m struct {
			Type      string          `json:"type"`
			Nameplate string          `json:"nameplate"`
			Payload   json.RawMessage `json:"payload"`
		}
		if json.Unmarshal(raw, &m) != nil {
			continue
		}
		switch m.Type {
		case "pair_open":
			if myNameplate != "" {
				continue
			}
			ph.mu.Lock()
			if len(ph.boxes) >= maxMailboxes {
				ph.mu.Unlock()
				deliver(c, mustJSON(map[string]any{"type": "error", "message": "relay pairing busy"}))
				return
			}
			np := ph.allocNameplate()
			if np == "" {
				ph.mu.Unlock()
				deliver(c, mustJSON(map[string]any{"type": "error", "message": "nameplate alloc failed"}))
				return
			}
			ph.boxes[np] = &mailbox{host: c}
			ph.mu.Unlock()
			myNameplate = np
			iAmHost = true
			deliver(c, mustJSON(map[string]any{"type": "pair_opened", "nameplate": np}))
		case "pair_join":
			if myNameplate != "" {
				continue
			}
			ph.mu.Lock()
			mb := ph.boxes[m.Nameplate]
			if mb == nil || mb.host == nil || mb.guest != nil {
				ph.mu.Unlock()
				deliver(c, mustJSON(map[string]any{"type": "error", "message": "无效或已被占用的配对码"}))
				return
			}
			mb.guest = c
			host := mb.host
			ph.mu.Unlock()
			myNameplate = m.Nameplate
			iAmHost = false
			deliver(host, mustJSON(map[string]any{"type": "pair_joined"}))
			deliver(c, mustJSON(map[string]any{"type": "pair_joined"}))
		case "pair_msg":
			if myNameplate == "" {
				continue
			}
			ph.mu.Lock()
			var other *conn
			if mb := ph.boxes[myNameplate]; mb != nil {
				if iAmHost {
					other = mb.guest
				} else {
					other = mb.host
				}
			}
			ph.mu.Unlock()
			if other != nil {
				deliver(other, mustJSON(map[string]any{"type": "pair_msg", "payload": m.Payload}))
			}
		case "pair_close":
			return
		}
	}
}

func main() {
	addr := flag.String("addr", "127.0.0.1:9099", "listen address")
	token := flag.String("token", "testtoken", "shared device token (empty = accept any)")
	flag.Parse()

	h := newHub(*token)
	ph := newPairHub()
	http.HandleFunc("/ws", h.serve)
	http.HandleFunc("/pair", ph.servePair)
	log.Printf("clipsync-relay listening on %s (content-confidential)", *addr)
	if err := http.ListenAndServe(*addr, nil); err != nil {
		log.Fatal(err)
	}
}
