// clipsync relay (P0): content-confidential WebSocket hub.
//
// It routes encrypted clip-events between a user's devices. It assigns a
// monotonic cursor, caches the last clip for snapshots, broadcasts to the
// account room (including sender), and ACKs the sender. It parses ONLY routing
// fields (type, origin, event_id, ct length) and NEVER decrypts or logs `ct`.
package main

import (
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
	deviceID string
}

type account struct {
	mu         sync.Mutex
	cursor     uint64
	lastClip   []byte // a full server "event" frame, for snapshot
	lastCursor uint64
	conns      map[*conn]bool
	stash      map[string]json.RawMessage // id -> encrypted StashEnvelope (content-confidential)
	devices    map[string]*deviceInfo     // device_id -> presence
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
		a = &account{conns: map[*conn]bool{}, stash: map[string]json.RawMessage{}, devices: map[string]*deviceInfo{}}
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
		select {
		case cc.send <- frame:
		default:
		}
	}
}

func (h *hub) serve(w http.ResponseWriter, r *http.Request) {
	ws, err := upgrader.Upgrade(w, r, nil)
	if err != nil {
		return
	}
	defer ws.Close()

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
	c := &conn{ws: ws, send: make(chan []byte, 64), deviceID: hl.DeviceID}

	acc.mu.Lock()
	acc.conns[c] = true
	base := acc.cursor
	lastClip := acc.lastClip
	lastCursor := acc.lastCursor
	stashItems := make([]json.RawMessage, 0, len(acc.stash))
	for _, v := range acc.stash {
		stashItems = append(stashItems, v)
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

	// writer goroutine (single writer per conn)
	go func() {
		for msg := range c.send {
			if err := ws.WriteMessage(websocket.TextMessage, msg); err != nil {
				return
			}
		}
	}()

	// sync barrier: begin -> (snapshot) -> complete
	c.send <- mustJSON(map[string]any{"type": "sync_begin", "base_cursor": base})
	if lastClip != nil && lastCursor > hl.LastCursor {
		c.send <- lastClip
	}
	c.send <- mustJSON(map[string]any{"type": "sync_complete", "cursor": base})
	if len(stashItems) > 0 {
		c.send <- mustJSON(map[string]any{"type": "stash_snapshot", "items": stashItems})
	}
	log.Printf("connect account=%s device=%s base_cursor=%d stash=%d", hl.Account, hl.DeviceID, base, len(stashItems))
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
		close(c.send)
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
			c.send <- mustJSON(map[string]any{"type": "pong", "t": cm.T})
		case "event":
			h.handleEvent(acc, c, hl.Account, cm.Event)
		case "stash_add":
			h.handleStashAdd(acc, hl.Account, cm.Item)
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
		select {
		case cc.send <- frame:
		default: // slow consumer; drop (P0)
		}
	}
	// ack sender
	select {
	case sender.send <- mustJSON(map[string]any{"type": "ack", "event_id": meta.EventID, "cursor": cursor}):
	default:
	}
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
		select {
		case cc.send <- frame:
		default:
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
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		conns = append(conns, cc)
	}
	acc.mu.Unlock()
	log.Printf("stash_del account=%s id=%s", accName, id)
	for _, cc := range conns {
		select {
		case cc.send <- frame:
		default:
		}
	}
}

func main() {
	addr := flag.String("addr", "127.0.0.1:9099", "listen address")
	token := flag.String("token", "testtoken", "shared device token (empty = accept any)")
	flag.Parse()

	h := newHub(*token)
	http.HandleFunc("/ws", h.serve)
	log.Printf("clipsync-relay listening on %s (content-confidential)", *addr)
	if err := http.ListenAndServe(*addr, nil); err != nil {
		log.Fatal(err)
	}
}
