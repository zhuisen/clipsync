// clipsync relay (P0): content-confidential WebSocket hub.
//
// It routes encrypted clip-events between a user's devices. It assigns a
// monotonic cursor, caches the last clip for snapshots, broadcasts to the
// account room (including sender), and ACKs the sender. It parses ONLY routing
// fields (type, origin, event_id, ct length) and NEVER decrypts or logs `ct`.
package main

import (
	"crypto/rand"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"flag"
	"log"
	"net/http"
	"sync"
	"sync/atomic"
	"time"

	"github.com/gorilla/websocket"
)

// v2 binary stash-chunk frame: ver(1) id(16) seq(4 BE) total(4 BE) origin(16) nonce(24) ct(...).
// The relay reads only the routing header; nonce+ct stay opaque (content-confidential).
const stashChunkBinVer = 2
const stashChunkHdrLen = 1 + 16 + 4 + 4 + 16 + 24

// Per-chunk + per-item caps (DoS): a legit chunk is <= 256 KiB slice + AEAD/header overhead,
// and an item is <= 50 MiB (client MAX_STASH_BYTES) => <= ~264 chunks. Reject anything bigger
// BEFORE copying/storing it, so a single 64 MiB frame (the WS read limit) can't be parked in
// the unbounded stashChunksBin map.
const stashChunkMaxFrame = stashChunkHdrLen + 256*1024 + 4096

// The legacy JSON chunk envelope base64s the data twice (~1.8x) + JSON overhead, so a legit
// 256 KiB slice is ~0.5 MiB on the wire. Cap it higher than that but far below the 64 MiB WS
// read limit, so an old/hostile client can't park a giant JSON chunk in memory either.
const stashChunkMaxJSONFrame = 3 * (stashChunkHdrLen + 256*1024 + 4096)
const stashChunkMaxTotal = 50*1024*1024/(256*1024) + 64

// A chunk set that receives NO new chunk within this window (inactivity, not total age) is
// evicted — an abandoned upload (uploader died, or a chunk dropped and never retried). A slow
// but continuously-progressing large upload keeps its lastMs fresh, so it is NOT evicted.
const chunkSetTTLMs = 5 * 60 * 1000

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

// outMsg is one queued WS frame + whether it must be written as a BINARY frame (v2 stash
// chunks) rather than the default TEXT (all JSON control/clip frames).
type outMsg struct {
	binary bool
	data   []byte
}

type conn struct {
	ws       *websocket.Conn
	send     chan outMsg
	done     chan struct{} // closed when the conn is torn down; senders select on it
	deviceID string
}

// deliver enqueues a frame unless the conn is gone. We NEVER close c.send (a concurrent
// sender racing close(c.send) would "send on closed channel" -> panic -> whole relay
// process dies). Instead the reader closes c.done and every sender selects on it.
func deliver(c *conn, frame []byte) {
	select {
	case c.send <- outMsg{data: frame}:
	case <-c.done:
	}
}

// deliverBin is deliver for a v2 BINARY frame (snapshot replay of stored chunks).
func deliverBin(c *conn, frame []byte) {
	select {
	case c.send <- outMsg{binary: true, data: frame}:
	case <-c.done:
	}
}

// deliverLossy drops the frame if the buffer is full (fine for idempotent clip/device
// frames) or the conn is gone. Non-blocking.
func deliverLossy(c *conn, frame []byte) {
	select {
	case c.send <- outMsg{data: frame}:
	case <-c.done:
	default:
	}
}

// deliverLossyBin is deliverLossy for a v2 BINARY stash-chunk frame. A stash chunk forward is
// NON-blocking: the relay stores every chunk and replays partial sets on (re)connect, so a
// consumer whose buffer is full catches up later WITHOUT gating the uploader — a single slow
// online device must not pace everyone else's upload to a crawl.
func deliverLossyBin(c *conn, frame []byte) {
	select {
	case c.send <- outMsg{binary: true, data: frame}:
	case <-c.done:
	default:
	}
}

// deliverCritical blocks (bounded) for buffer space — used for stash chunks and the
// stash_ack, where a dropped frame is unrecoverable. Returns whether it was delivered.
func deliverCritical(c *conn, frame []byte) bool {
	return deliverCriticalMsg(c, outMsg{data: frame})
}

// deliverCriticalBin is deliverCritical for a v2 BINARY stash-chunk frame.
func deliverCriticalBin(c *conn, frame []byte) bool {
	return deliverCriticalMsg(c, outMsg{binary: true, data: frame})
}

func deliverCriticalMsg(c *conn, m outMsg) bool {
	select {
	case c.send <- m:
		return true
	case <-c.done:
		return false
	case <-time.After(15 * time.Second):
		return false
	}
}

// chunkSet is one in-flight/stored stash item, indexed BY seq (not append order) so a duplicate
// or out-of-order chunk can't fake completeness, and a partial set can be replayed to a device
// that joined mid-upload. `binary` picks the replay wire format (v2 Binary vs legacy JSON).
type chunkSet struct {
	total  uint32
	binary bool
	parts  [][]byte // by seq; nil = not yet received
	have   uint32
	lastMs int64 // last chunk arrival — TTL evicts on INACTIVITY, so a slow-but-active upload survives
}

type account struct {
	mu         sync.Mutex
	cursor     uint64
	lastClip   []byte // a full server "event" frame, for snapshot
	lastCursor uint64
	conns      map[*conn]bool
	stash      map[string]json.RawMessage // id -> encrypted StashEnvelope (whole-item, legacy)
	chunkItems map[string]*chunkSet       // id -> seq-indexed chunk set (JSON or v2 binary)
	devices    map[string]*deviceInfo     // device_id -> presence
}

// storeChunk records one chunk (deduped by seq) and reports whether the item is now COMPLETE
// (every unique seq present). A mismatched total / wire-format for an existing id is rejected
// (ok=false). Lazily evicts sets older than the TTL so an abandoned upload can't pin memory or
// be replayed forever. Caller must pass an owned `payload` (already copied off the read buffer).
func (acc *account) storeChunk(id string, seq, total uint32, isBinary bool, payload []byte) (complete, ok bool) {
	acc.mu.Lock()
	defer acc.mu.Unlock()
	now := nowMs()
	for k, cs := range acc.chunkItems {
		// Only evict INCOMPLETE (abandoned) sets. A COMPLETE set is the stored stash item — it
		// must persist until an explicit stash_del (like acc.stash), or a device reconnecting
		// after the TTL would silently miss the file in its snapshot.
		if cs.have < cs.total && now-cs.lastMs > chunkSetTTLMs {
			delete(acc.chunkItems, k)
		}
	}
	cs := acc.chunkItems[id]
	if cs == nil {
		cs = &chunkSet{total: total, binary: isBinary, parts: make([][]byte, total), lastMs: now}
		acc.chunkItems[id] = cs
	}
	if cs.total != total || cs.binary != isBinary || int(seq) >= len(cs.parts) {
		return false, false // inconsistent metadata for this id
	}
	cs.lastMs = now // activity keeps a slow-but-progressing upload alive past the TTL
	if cs.parts[seq] == nil {
		cs.parts[seq] = payload
		cs.have++
	}
	return cs.have == cs.total, true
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
		a = &account{conns: map[*conn]bool{}, stash: map[string]json.RawMessage{}, chunkItems: map[string]*chunkSet{}, devices: map[string]*deviceInfo{}}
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
	c := &conn{ws: ws, send: make(chan outMsg, 64), done: make(chan struct{}), deviceID: hl.DeviceID}

	acc.mu.Lock()
	acc.conns[c] = true
	base := acc.cursor
	lastClip := acc.lastClip
	lastCursor := acc.lastCursor
	stashItems := make([]json.RawMessage, 0, len(acc.stash))
	for _, v := range acc.stash {
		stashItems = append(stashItems, v)
	}
	// Snapshot the chunk sets (shallow-copy the parts slice; the frames themselves are immutable).
	// Both COMPLETE and PARTIAL sets are captured so a device joining mid-upload gets the chunks so
	// far and the live forward delivers the rest — otherwise it would miss every earlier chunk.
	type chunkSnap struct {
		binary bool
		parts  [][]byte
	}
	chunkSnaps := make([]chunkSnap, 0, len(acc.chunkItems))
	for _, cs := range acc.chunkItems {
		cp := make([][]byte, len(cs.parts))
		copy(cp, cs.parts)
		chunkSnaps = append(chunkSnaps, chunkSnap{binary: cs.binary, parts: cp})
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
				mt := websocket.TextMessage
				if msg.binary {
					mt = websocket.BinaryMessage
				}
				if err := ws.WriteMessage(mt, msg.data); err != nil {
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
	// replay stored chunk sets — every chunk we HAVE (complete or partial), so a device that
	// joined mid-upload gets the earlier chunks and the live forward completes it. Missing seqs
	// are simply skipped; the receiver reassembles once it has all `total` of them.
	for _, cs := range chunkSnaps {
		for _, ch := range cs.parts {
			if ch == nil {
				continue // seq not yet received
			}
			if cs.binary {
				deliverBin(c, ch)
			} else {
				deliver(c, mustJSON(map[string]any{"type": "stash_chunk", "item": json.RawMessage(ch)}))
			}
		}
	}
	log.Printf("connect account=%s device=%s base_cursor=%d stash=%d chunk_sets=%d", hl.Account, hl.DeviceID, base, len(stashItems), len(chunkSnaps))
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
		mt, raw, err := ws.ReadMessage()
		if err != nil {
			return
		}
		if mt == websocket.BinaryMessage {
			h.handleStashChunkBinary(acc, c, hl.Account, raw) // v2 stash chunk (no JSON)
			continue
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
	if err := json.Unmarshal(itemRaw, &meta); err != nil || meta.Id == "" || meta.Total == 0 || meta.Total > stashChunkMaxTotal || meta.Seq >= meta.Total || len(itemRaw) > stashChunkMaxJSONFrame {
		return
	}
	// itemRaw is a sub-slice of the reused read buffer; copy before storing/forwarding.
	buf := make([]byte, len(itemRaw))
	copy(buf, itemRaw)
	complete, ok := acc.storeChunk(meta.Id, meta.Seq, meta.Total, false, buf)
	if !ok {
		return // metadata inconsistent with an existing set for this id
	}
	frame := mustJSON(map[string]any{"type": "stash_chunk", "item": json.RawMessage(buf)})
	acc.mu.Lock()
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		if cc != sender { // no_echo
			conns = append(conns, cc)
		}
	}
	acc.mu.Unlock()
	log.Printf("stash_chunk account=%s id=%s seq=%d/%d ct_len=%d", accName, meta.Id, meta.Seq, meta.Total, len(meta.Ct))
	// Non-blocking forward: the relay stored the chunk and replays partial sets on reconnect, so
	// a slow consumer catches up later instead of pacing the uploader (see deliverLossyBin).
	for _, cc := range conns {
		deliverLossy(cc, frame)
	}
	// ACK only once EVERY unique seq has arrived — a duplicated / out-of-order last chunk must
	// not confirm an upload that is still missing pieces.
	if complete {
		if deliverCritical(sender, mustJSON(map[string]any{"type": "stash_ack", "id": meta.Id})) {
			log.Printf("stash_ack account=%s id=%s total=%d (upload complete)", accName, meta.Id, meta.Total)
		} else {
			log.Printf("stash_ack DROPPED (send timeout/gone) account=%s id=%s", accName, meta.Id)
		}
	}
}

// handleStashChunkBinary stores + forwards one v2 BINARY stash-chunk frame (no JSON/base64).
// Mirrors handleStashChunk's reliability (deliverCritical, no_echo, stash_ack on the last chunk)
// but the payload is a raw frame the relay never decrypts — it reads only the routing header.
func (h *hub) handleStashChunkBinary(acc *account, sender *conn, accName string, frame []byte) {
	if len(frame) < stashChunkHdrLen || len(frame) > stashChunkMaxFrame || frame[0] != stashChunkBinVer {
		return
	}
	id := hex.EncodeToString(frame[1:17])
	seq := binary.BigEndian.Uint32(frame[17:21])
	total := binary.BigEndian.Uint32(frame[21:25])
	if total == 0 || total > stashChunkMaxTotal || seq >= total {
		return
	}
	// The gorilla read slice is only valid until the next ReadMessage; copy before we hand it
	// to the async writer goroutines / store it for snapshot replay.
	buf := make([]byte, len(frame))
	copy(buf, frame)
	complete, ok := acc.storeChunk(id, seq, total, true, buf)
	if !ok {
		return // metadata inconsistent with an existing set for this id
	}
	acc.mu.Lock()
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		if cc != sender { // no_echo
			conns = append(conns, cc)
		}
	}
	acc.mu.Unlock()
	log.Printf("stash_chunk_bin account=%s id=%s seq=%d/%d len=%d", accName, id, seq, total, len(frame))
	// Non-blocking: don't let one slow online consumer pace the whole upload (see deliverLossyBin).
	for _, cc := range conns {
		deliverLossyBin(cc, buf)
	}
	// ACK only once every unique seq has arrived (see the JSON path).
	if complete {
		if deliverCritical(sender, mustJSON(map[string]any{"type": "stash_ack", "id": id})) {
			log.Printf("stash_ack account=%s id=%s total=%d (upload complete, bin)", accName, id, total)
		} else {
			log.Printf("stash_ack DROPPED (bin) account=%s id=%s", accName, id)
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
	delete(acc.chunkItems, id)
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

	c := &conn{ws: ws, send: make(chan outMsg, 8), done: make(chan struct{})}
	go func() {
		for {
			select {
			case msg := <-c.send:
				mt := websocket.TextMessage
				if msg.binary {
					mt = websocket.BinaryMessage
				}
				if err := ws.WriteMessage(mt, msg.data); err != nil {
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
