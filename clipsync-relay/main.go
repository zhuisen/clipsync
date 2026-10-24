// clipsync relay (P0): content-confidential WebSocket hub.
//
// It routes encrypted clip-events between a user's devices. It assigns a
// monotonic cursor, caches the last clip for snapshots, broadcasts to the
// account room (including sender), and ACKs the sender. It parses ONLY routing
// fields (type, origin, event_id, ct length) and NEVER decrypts or logs `ct`.
package main

import (
	"crypto/ed25519"
	"crypto/rand"
	"crypto/subtle"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"log"
	"net"
	"net/http"
	"regexp"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"
	"unicode"

	"github.com/gorilla/websocket"
)

// v2 binary stash-chunk frame: ver(1) id(16) seq(4 BE) total(4 BE) origin(16) nonce(24) ct(...).
// The relay reads only the routing header; nonce+ct stay opaque (content-confidential).
const stashChunkBinVer = 2
const stashChunkHdrLen = 1 + 16 + 4 + 4 + 16 + 24

// Largest item a current client will upload — MAX_STASH_BYTES in clipsync-daemon/src/sync.rs.
// EVERY relay bound below is DERIVED from it rather than hand-typed, because hand-typing is
// exactly how this broke once: when the client cap went 50 -> 100 MiB, the chunk-count ceiling
// stayed at the 50 MiB value, so every chunk of a 100 MiB item was dropped and the upload hung
// until the client's idle deadline. TestAccountQuotasStayHostSized pins the relationship.
const clientMaxItemBytes = 100 << 20

// Plaintext bytes per chunk — STASH_CHUNK_BYTES on the client side.
const stashChunkPlainBytes = 256 * 1024

// Per-chunk + per-item caps (DoS): a legit chunk is <= 256 KiB slice + AEAD/header overhead,
// and an item is <= clientMaxItemBytes => the chunk-count ceiling below. Reject anything bigger
// BEFORE copying/storing it, so a single 64 MiB frame (the WS read limit) can't be parked in
// the chunk-set map.
const stashChunkMaxFrame = stashChunkHdrLen + stashChunkPlainBytes + 4096

// The legacy JSON chunk envelope base64s the data twice (~1.8x) + JSON overhead, so a legit
// 256 KiB slice is ~0.5 MiB on the wire. Cap it higher than that but far below the 64 MiB WS
// read limit, so an old/hostile client can't park a giant JSON chunk in memory either.
const stashChunkMaxJSONFrame = 3 * (stashChunkHdrLen + stashChunkPlainBytes + 4096)

// Chunk-count ceiling for one set: the client's largest item plus slack for a future bump.
// +64 keeps a small client-side increase from needing a relay redeploy.
const stashChunkMaxTotal = clientMaxItemBytes/stashChunkPlainBytes + 64

// A chunk set that receives NO new chunk within this window (inactivity, not total age) is
// evicted — an abandoned upload (uploader died, or a chunk dropped and never retried). A slow
// but continuously-progressing large upload keeps its lastMs fresh, so it is NOT evicted.
const chunkSetTTLMs = 5 * 60 * 1000

// Budgets that tests override, so they're vars (not consts). Production values are the
// canonical ones; tests shrink them to exercise the cap paths without huge allocations.
var (
	// Outbound queue byte budget per conn: frames are counted AND bytes are budgeted, so a
	// slow consumer can't pin GiBs of ~64 MiB frames (the ORIGINAL OOM invariant from the
	// review: the send queue needs a byte budget, not just a frame count). Must exceed 2x
	// the largest legit frame (lastClip / whole-item stash fanout ~= the 64 MiB read limit)
	// so normal bursts never hit it.
	maxConnQueueBytes int64 = 128 << 20 // 128 MiB
	// Aggregate chunk bytes per account (JSON+binary sets): 100 complete 100 MiB sets would
	// otherwise pin ~10 GiB inside a single room even with the set-count cap.
	//
	// Sized against the HOST, not against what a client might wish for: this relay shares a
	// 2 GB VPS with other services and stash lives entirely in RAM, so the old 1 GiB budget
	// was already larger than the box's free memory — an account could OOM the machine and
	// take the co-tenants down with it. 256 MiB comfortably holds two max-size (100 MiB)
	// items plus churn, and the oldest complete set is evicted first when the budget is hit.
	maxChunkBytesPerAccount = 256 << 20 // 256 MiB
)

// Background sweep cadence: expired chunk sets must become unreachable WITHOUT waiting for
// a future store/disconnect — the lazy sweep alone left expired content replayable forever
// in a room with no traffic.
const sweepInterval = 10 * time.Minute

// Cap of the per-account idempotent-resend log (event_id -> original cursor). 4096 events
// is hours of heavy clipboard use; FIFO eviction means a retry older than that simply gets
// a fresh cursor (safe fallback: peers dedup on event_id anyway).
const maxEventIdLog = 4096

// ---- Event ring + clip_chunk (protocol 2, v1.0 reliable delivery) ----

// protoReliable is the hello `proto` from which a client gets the protocol-2 behaviour: the join
// replays every ring event after its persisted cursor, the stash/chunk replay skips the sets it
// already holds (have_sets) and runs WHILE its uplink is read, and it may use fetch / clip_chunk.
// Lower (older clients, which send no proto) get the exact pre-v1.0 join.
const protoReliable = 2

// The ring keeps the room's accepted clip events, oldest first. ★ The live fanout stays lossy (a
// full queue drops the frame and nothing waits on a slow device); the ring is what makes that
// safe: a client that sees a cursor gap — or a pong whose head is past what it has — asks for
// the missing events with `fetch`, and a joiner gets everything after its last cursor. It
// replaces the single-frame lastClip, whose newest-only snapshot is still what legacy joiners
// get. Bounded by count AND bytes; the newest event always stays, even if alone it is over the
// byte cap (exactly what lastClip held).
const ringMaxEvents = 256

var ringMaxBytes = 32 << 20

// wsReadLimit caps one inbound frame. The ring always keeps its newest event, so one ring can pin
// max(ringMaxBytes, wsReadLimit) — the quota test counts it that way.
const wsReadLimit = 64 << 20

// The ring outlives the last connection (that is its point), but not indefinitely.
const ringTTLMs = 24 * 60 * 60 * 1000

// clip_chunk: binary frame version 3, same layout as the v2 stash chunk. A large clipboard image
// travels as chunks instead of one giant frame, because a single multi-minute frame starves the
// pings on a slow link and trips the half-open watchdog in a loop (review_sync_health P4). The
// relay keeps the sets ONLY so a receiver that missed chunks can ask for them (clip_fetch): they
// are never pushed on join, never touch the stash namespace, and expire after clipSetTTLMs idle.
const clipChunkBinVer = 3

// MAX_IMAGE_BYTES in clipsync-daemon: the largest image a client will stream as clip chunks.
const clientMaxImageBytes = 30 << 20
const clipChunkMaxTotal = clientMaxImageBytes/stashChunkPlainBytes + 8
const maxClipSetsPerAccount = 8
const clipSetTTLMs = 24 * 60 * 60 * 1000

var maxClipBytesPerAccount = 48 << 20

// Control plane (membership: announce / rekey). Signed by the devices, opaque to the relay, and
// small. The relay keeps the LATEST message per (kind, sender) and hands them to every protocol-2
// joiner, so a device that was offline during a key rotation still finds its wrapped key. Lost on
// a relay restart — the devices re-announce and re-wrap on their own (see membership.rs).
const maxCtlEntriesPerAccount = 128 // new ids only; known ids add at most 3 each (announce, rekey, rewrap)
const maxCtlFrameBytes = 32 << 10

// ctlTTLMs: a stored control message expires after this long. A device offline for longer than
// that misses the rotation from the store, and gets the key from a member's re-wrap when it
// announces at its old epoch.
const ctlTTLMs = 7 * 24 * 60 * 60 * 1000

type ctlEntry struct {
	frame []byte
	raw   json.RawMessage // the device's message as sent (a re-post of the same one is a no-op)
	ms    int64
	seq   uint64 // relay arrival order: replays and live forwards follow it
}

// sweepCtlLocked drops expired control messages. Caller holds acc.mu.
func (acc *account) sweepCtlLocked(now int64) {
	for k, e := range acc.ctl {
		if now-e.ms > ctlTTLMs {
			delete(acc.ctl, k)
		}
	}
	// An id stays bound only while it has a stored message: this keeps ctlKeys (and the 3 entries
	// a known id may add past the quota) bounded by the quota itself.
	live := map[string]bool{}
	for k := range acc.ctl {
		if i := strings.IndexByte(k, '/'); i >= 0 {
			live[k[i+1:]] = true
		}
	}
	for id := range acc.ctlKeys {
		if !live[id] {
			delete(acc.ctlKeys, id)
		}
	}
}

// ctlSigInput is the byte string devices sign (membership.rs sig_input): a domain tag, then
// kind, from and body, each NUL-terminated.
func ctlSigInput(kind, from, body string) []byte {
	m := []byte("clipsync/ctl/v1\x00")
	for _, part := range []string{kind, from, body} {
		m = append(m, part...)
		m = append(m, 0)
	}
	return m
}

// verifyCtl checks a control message's Ed25519 signature under pubHex.
func verifyCtl(pubHex, kind, from, body, sigHex string) bool {
	pub, err1 := hex.DecodeString(pubHex)
	sig, err2 := hex.DecodeString(sigHex)
	if err1 != nil || err2 != nil || len(pub) != ed25519.PublicKeySize || len(sig) != ed25519.SignatureSize {
		return false
	}
	return ed25519.Verify(ed25519.PublicKey(pub), ctlSigInput(kind, from, body), sig)
}

// cursorBase is where a NEW room's cursor starts: wall-clock ms << 10 instead of 0. Cursors live
// only in memory, so a relay restart (or the GC of an idle room) used to restart them at 0 while
// every client still held a higher one — and the join check "newest > last_cursor" then hid the
// newest clip from all of them. Starting from the clock keeps cursors increasing across restarts
// (1024 events per ms of headroom) and stays below 2^53, so JSON and JS read it exactly.
var cursorBase = func() uint64 { return uint64(nowMs()) << 10 }

// ---- Resource quotas (the relay is Internet-facing on :9099, so EVERY map must be bounded) ----
const (
	// Legacy whole-item JSON stash (acc.stash): 500 items is weeks of heavy clipboard use;
	// beyond that the oldest data is long stale and the account is likely being abused.
	maxStashItemsPerAccount = 500
	// Aggregate bytes of acc.stash per account. Bounds worst-case RAM an account can pin
	// via the JSON stash path. Also host-sized (see maxChunkBytesPerAccount): 512 MiB on top
	// of the chunk budget could still exhaust a 2 GB box. Current clients never use this path
	// (everything ships chunked), so this is purely a bound for legacy/foreign peers.
	maxStashBytesPerAccount = 128 << 20 // 128 MiB
	// Single-item cap for the JSON stash path. Must stay below the 64 MiB WS read limit
	// (a bigger item can never arrive in one frame anyway) and small enough that the
	// 500-item cap can't multiply out past the byte quota meaningfully.
	maxStashItemBytes = 48 << 20 // 48 MiB
	// Chunk sets (v1 JSON / v2 binary) per account, INCLUDING complete ones — a complete
	// set is the stored stash item, but "stored" must not mean "unbounded".
	maxChunkSetsPerAccount = 100
	// Complete chunk sets expire after 24h (swept by the same lazy mechanism as the
	// incomplete-set idle TTL above); incomplete sets still die after chunkSetTTLMs idle.
	// Cut from 7 days when the item cap doubled to 100 MiB: a completed set is pinned RAM on
	// a memory-tight host, and its only job is to reach devices that were offline when it was
	// sent. A day covers "my other machine was asleep"; anything staler is re-sent by hand.
	chunkSetCompleteTTLMs = 24 * 60 * 60 * 1000
	// Hub-level caps: bounded account map (256 rooms is far above any single-user relay's
	// legit need) and bounded presence map per account. Devices beyond the cap evict the
	// least-recently-seen OFFLINE entry (an online entry is never evicted from under a
	// live conn unless every entry is online, in which case the oldest loses only its
	// presence row — routing goes by acc.conns, not acc.devices).
	maxAccounts          = 256
	maxDevicesPerAccount = 64
)

// ---- Connection caps & hygiene ----
const (
	// Per-source-IP and global concurrent /ws connection caps. 16 per IP covers a NAT'd
	// household/office full of devices with headroom; 1024 total bounds goroutine/FD use.
	maxConnsPerIP = 16
	maxConnsTotal = 1024
	// hello (the auth gate) must arrive promptly after upgrade — before it the conn is
	// unauthenticated, so an unbounded first read is a free slowloris goroutine pin.
	helloWait = 10 * time.Second
	// Standard gorilla keepalive: server pings every pingPeriod; each pong refreshes the
	// read deadline. pongWait > 2x pingPeriod tolerates one lost ping + slow networks.
	pingPeriod = 30 * time.Second
	pongWait   = 75 * time.Second
	// Every outbound frame (data or ping) gets a fresh write deadline so a stuck consumer
	// can't park the writer (and transitively the serve goroutine) forever.
	writeWait = 30 * time.Second
)

// ---- Per-connection frame rate limits (lightweight sliding window, no deps) ----
const (
	rateWindow = 10 * time.Second
	// Text/JSON control traffic is inherently low-rate (clip events, pings, stash ops):
	// 64 frames / 10s is generous for a human-driven clipboard.
	maxTextPerWindow = 64
	// Binary stash chunks arrive in upload bursts — a max-size 50 MiB item is ~264 chunk
	// frames — so the binary window must be much larger or legit uploads get cut off.
	maxBinPerWindow = 512
)

// hello field policy: account/device_id are map keys and fanout routing fields — short,
// charset-restricted. Label is display-only: any printable UTF-8 except HTML-active chars
// and control characters (it ends up in other clients' UIs).
const helloFieldMaxLen = 64

// prev_ids are the device's own legacy identities (bounded): each must look like an id,
// and the list is capped so a client can't claim a roster of owners.
func validPrevIDs(ids []string) bool {
	if len(ids) > 4 {
		return false
	}
	for _, p := range ids {
		if !validHelloField(p) {
			return false
		}
	}
	return true
}

var helloFieldRE = regexp.MustCompile(`^[A-Za-z0-9._-]*$`)

// account/device_id are room + identity keys: an EMPTY one is meaningless (a nameless room
// or device), so 1..64 chars, not 0..64.
func validHelloField(s string) bool {
	return len(s) >= 1 && len(s) <= helloFieldMaxLen && helloFieldRE.MatchString(s)
}

func validHelloLabel(s string) bool {
	n := 0
	for _, r := range s {
		n++
		if n > helloFieldMaxLen {
			return false
		}
		if unicode.IsControl(r) || !unicode.IsPrint(r) {
			return false
		}
		switch r {
		case '<', '>', '&', '"':
			return false
		}
	}
	return true
}

// tokenMatch compares the presented token in constant time (the token is the ONLY room
// credential; a `!=` compare would leak it byte-by-byte over the network).
func tokenMatch(want, got string) bool {
	return subtle.ConstantTimeCompare([]byte(want), []byte(got)) == 1
}

// checkTokenFlag enforces the startup token policy: the relay is Internet-facing and the
// token is the only auth, so an empty token or the old hardcoded default is a fatal
// misconfiguration. Kept separate from main() so tests can exercise it without os.Exit.
func checkTokenFlag(tok string) error {
	if tok == "" {
		return errors.New("-token is required: the relay is Internet-facing and the token is the only room credential (empty would accept any client)")
	}
	if tok == "testtoken" {
		return errors.New("-token=testtoken is the old insecure compiled-in default; choose a unique token")
	}
	return nil
}

// remoteIP extracts the client IP for connection/mailbox accounting. Production traffic
// arrives via the Caddy reverse proxy (wss termination), so the socket peer is the SAME
// proxy address for every client and a naive RemoteAddr per-IP cap degenerates into one
// site-wide shared cap. Honor X-Forwarded-For (first hop = real client) ONLY when the
// direct peer is a loopback proxy — a directly-exposed client can send any XFF it wants,
// so it is ignored unless the peer is trusted.
func remoteIP(r *http.Request) string {
	ip, _, err := net.SplitHostPort(r.RemoteAddr)
	if err != nil {
		ip = r.RemoteAddr
	}
	if isTrustedProxy(ip) {
		if xff := r.Header.Get("X-Forwarded-For"); xff != "" {
			if first, _, _ := strings.Cut(xff, ","); first != "" {
				if cand := strings.TrimSpace(first); net.ParseIP(cand) != nil {
					return cand
				}
			}
		}
	}
	return ip
}

// isTrustedProxy reports whether the direct peer is allowed to supply X-Forwarded-For.
// The relay listens on loopback behind Caddy in the wss deployment; anything else is a
// direct client whose XFF is attacker-controlled.
func isTrustedProxy(ip string) bool {
	return ip == "127.0.0.1" || ip == "::1"
}

func nowMs() int64 { return time.Now().UnixMilli() }

var upgrader = websocket.Upgrader{
	CheckOrigin: func(r *http.Request) bool { return true }, // P0 local; tighten for prod
}

type hello struct {
	Type       string   `json:"type"`
	Account    string   `json:"account"`
	DeviceID   string   `json:"device_id"`
	Label      string   `json:"label"`
	Token      string   `json:"token"`
	Epoch      uint32   `json:"epoch"`
	LastCursor uint64   `json:"last_cursor"`
	PrevIDs    []string `json:"prev_ids"`  // legacy identities (e.g. blake3(label) pre-UUID) accepted as owner
	Proto      int      `json:"proto"`     // 0 on clients older than v1.0 (see protoReliable)
	HaveSets   []string `json:"have_sets"` // chunk-set ids the client already holds in full (proto >= 2)
}

// validHaveSets bounds the have_sets list: chunk-set ids are 16-byte hex, and nobody can hold
// more sets than the relay keeps per account.
func validHaveSets(ids []string) bool {
	if len(ids) > maxChunkSetsPerAccount {
		return false
	}
	for _, id := range ids {
		if len(id) != 32 || !validHelloField(id) {
			return false
		}
	}
	return true
}

type deviceInfo struct {
	Label    string `json:"label"`
	Online   bool   `json:"online"`
	LastSeen int64  `json:"last_seen"` // unix ms
	Proto    int    `json:"proto"`     // from the device's latest hello: peers check it before using clip_chunk
	conns    int
}

type clientMsg struct {
	Type  string          `json:"type"`
	Event json.RawMessage `json:"event,omitempty"`
	Item  json.RawMessage `json:"item,omitempty"`
	Id    string          `json:"id,omitempty"`
	T     uint64          `json:"t,omitempty"`
	Ctl   json.RawMessage `json:"ctl,omitempty"`
	After uint64          `json:"after,omitempty"` // fetch: re-send ring events with cursor > After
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
	// rosterVer > 0 marks a roster snapshot (devices frame) at that account roster version, so
	// the writer can skip a queued snapshot older than one it already wrote directly.
	rosterVer uint64
}

type conn struct {
	ws         *websocket.Conn
	send       chan outMsg
	done       chan struct{} // closed when the conn is torn down; senders select on it
	doneOnce   sync.Once     // done may be closed by the reader's defer OR by a failed writer
	writerDone chan struct{} // closed when the writer goroutine exits (nil in unit tests)
	deviceID   string
	prevIDs    []string // legacy identities of this device (hello prev_ids): also count as owner
	acc        *account // for the writer's roster resync (nil in unit tests)
	ip         string
	proto      int // hello proto (see protoReliable)
	// fetch / clip_fetch requests are QUEUED, never dropped: a dropped request is a gap the
	// client would never ask about again. One goroutine per kind serves them in order.
	reqMu        sync.Mutex
	fetchAfter   uint64
	fetchPending bool
	fetchRunning bool
	clipQ        []string
	clipRunning  bool
	// Outbound byte accounting (reserve on enqueue, release after the writer writes the
	// frame): a frame COUNT cap alone lets a slow consumer pin 64 x ~64 MiB frames.
	queueBytes atomic.Int64
}

// owns reports whether `id` counts as THIS connection's identity for ownership checks
// (current device_id or any of its declared legacy identities). device_ids are still
// self-asserted in hello — this is an anti-fat-finger / bar-raising check inside the
// account trust domain, not a cryptographic proof.
func (c *conn) owns(id string) bool {
	if id == c.deviceID {
		return true
	}
	for _, p := range c.prevIDs {
		if p == id {
			return true
		}
	}
	return false
}

// teardown closes c.done exactly once. Either side of the conn may trigger it: the reader
// on exit, or the writer on a write error (a dead writer must unblock deliverers and the
// serve goroutine even while the reader is stuck mid-replay, not reading).
func (c *conn) teardown() { c.doneOnce.Do(func() { close(c.done) }) }

// waitWriter lets the writer goroutine flush any terminal frame (e.g. a quota/busy error)
// before the socket is closed, bounded so a stuck consumer can't delay teardown for long.
func (c *conn) waitWriter() {
	if c.writerDone == nil {
		return
	}
	select {
	case <-c.writerDone:
	case <-time.After(3 * time.Second):
	}
}

// drainQueued best-effort-flushes frames still queued at teardown (e.g. a terminal error
// delivered just before the reader returned). Bounded: the first failed/slow write ends it.
// Runs in the writer goroutine, so the single-writer rule is preserved.
func drainQueued(c *conn, ws *websocket.Conn) {
	for {
		select {
		case msg := <-c.send:
			mt := websocket.TextMessage
			if msg.binary {
				mt = websocket.BinaryMessage
			}
			_ = ws.SetWriteDeadline(time.Now().Add(3 * time.Second))
			if err := ws.WriteMessage(mt, msg.data); err != nil {
				return
			}
			c.queueRelease(len(msg.data))
		default:
			return
		}
	}
}

// queueReserve charges n bytes against the conn's outbound byte budget (CAS loop).
func (c *conn) queueReserve(n int) bool {
	need := int64(n)
	for {
		cur := c.queueBytes.Load()
		if cur+need > maxConnQueueBytes {
			return false
		}
		if c.queueBytes.CompareAndSwap(cur, cur+need) {
			return true
		}
	}
}

func (c *conn) queueRelease(n int) { c.queueBytes.Add(-int64(n)) }

// enqueue reserves byte budget, then hands the frame to the send channel. We NEVER close
// c.send (a concurrent sender racing close(c.send) would "send on closed channel" -> panic
// -> whole relay process dies); the reader closes c.done and every sender selects on it.
// block==0 is non-blocking (lossy drop when the channel is full OR over budget — it must
// NEVER wait); block>0 waits (bounded by the deadline) for budget/channel space — used
// where a dropped frame is unrecoverable (barrier, stash_ack).
func (c *conn) enqueue(m outMsg, block time.Duration) bool {
	n := len(m.data)
	deadline := time.Now().Add(block)
	for {
		select {
		case <-c.done:
			return false
		default:
		}
		if !c.queueReserve(n) {
			if block <= 0 || time.Now().After(deadline) {
				return false
			}
			select {
			case <-c.done:
				return false
			case <-time.After(20 * time.Millisecond):
			}
			continue
		}
		if block <= 0 {
			// Lossy: full channel -> drop NOW (never park on it, even with budget reserved).
			select {
			case c.send <- m:
				return true
			case <-c.done:
				c.queueRelease(n)
				return false
			default:
				c.queueRelease(n)
				return false
			}
		}
		remaining := time.Until(deadline)
		if remaining <= 0 {
			c.queueRelease(n)
			return false
		}
		select {
		case c.send <- m:
			return true
		case <-c.done:
			c.queueRelease(n)
			return false
		case <-time.After(remaining):
			c.queueRelease(n)
			return false
		}
	}
}

// Bounded wait for the blocking deliver family (deliver/deliverBin/deliverCritical).
// A var so tests don't have to sit through the production timeout.
var deliverWait = 15 * time.Second

// deliver enqueues a control frame, waiting (bounded) for budget/space — used for the
// sync barrier + snapshot replay + error frames, where silent loss would corrupt catch-up.
// Returns whether the frame was queued (false = conn gone, or budget/space never freed):
// callers whose frames carry data MUST handle false, not drop it silently.
func deliver(c *conn, frame []byte) bool { return c.enqueue(outMsg{data: frame}, deliverWait) }

// deliverBin is deliver for a v2 BINARY frame (snapshot replay of stored chunks). Returns
// whether it was queued — replayed chunk data must be accounted for like any other data frame.
func deliverBin(c *conn, frame []byte) bool {
	return c.enqueue(outMsg{binary: true, data: frame}, deliverWait)
}

// deliverLossy drops the frame if the buffer is full / over the byte budget (fine for
// idempotent clip/device frames) or the conn is gone. Non-blocking.
func deliverLossy(c *conn, frame []byte) { c.enqueue(outMsg{data: frame}, 0) }

// deliverLossyBin is deliverLossy for a v2 BINARY stash-chunk frame. A stash chunk forward is
// NON-blocking: the relay stores every chunk and replays partial sets on (re)connect, so a
// consumer whose buffer is full catches up later WITHOUT gating the uploader — a single slow
// online device must not pace everyone else's upload to a crawl.
func deliverLossyBin(c *conn, frame []byte) { c.enqueue(outMsg{binary: true, data: frame}, 0) }

// deliverCritical blocks (bounded) for buffer/budget space — used for the stash_ack, where
// a dropped frame is unrecoverable. Returns whether it was delivered.
func deliverCritical(c *conn, frame []byte) bool {
	return c.enqueue(outMsg{data: frame}, deliverWait)
}

// deliverStashReplay sends each legacy whole-item stash entry as its own stash_item frame
// (see the join barrier): per-item frames stay under the conn byte budget / client WS cap
// no matter how large the account inbox grows in aggregate. Returns how many items FAILED
// to enqueue — the caller must surface an incomplete replay, never drop data silently.
func deliverStashReplay(c *conn, items []json.RawMessage) (failed int) {
	for _, item := range items {
		if !deliver(c, mustJSON(map[string]any{"type": "stash_item", "item": item})) {
			failed++
		}
	}
	return failed
}

// rateLimitCut ends an abusive conn after the frame-rate window is exceeded with a WS close
// frame carrying the reason. WriteControl is used because gorilla documents it as safe
// concurrently with the writer goroutine (a plain WriteMessage here would risk a
// concurrent-write panic, and a queued frame would race teardown). The caller returns right
// after, so the conn tears down immediately; against a flooding client the close frame may
// still be lost to a TCP RST (unread backlog), which is fine — the cutoff is the point.
func rateLimitCut(ws *websocket.Conn) {
	_ = ws.WriteControl(websocket.CloseMessage,
		websocket.FormatCloseMessage(websocket.ClosePolicyViolation, "rate limited"),
		time.Now().Add(2*time.Second))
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
	mu        sync.Mutex
	cursor    uint64
	ring      []ringEntry // accepted clip events, oldest first (see ringMaxEvents)
	ringBytes int
	clipSets  map[string]*chunkSet // clip_chunk sets (transient, see clipChunkBinVer)
	clipBytes int
	clipOwner map[string]string
	ctl       map[string]ctlEntry // kind + "/" + sender -> the latest control message
	ctlKeys   map[string]string   // device_id -> ed25519 public key (hex) from its first stored announce
	ctlSeq    uint64              // last ctl sequence number handed out
	// Rotation ordering (see handleCtl): the current epoch (0 = unknown, e.g. after a restart),
	// its members (nil = unknown) and every device ever removed.
	rotEpoch    uint32
	rotMembers  map[string]bool
	rotRemoved  map[string]bool
	conns       map[*conn]bool
	stash       map[string]json.RawMessage // id -> encrypted StashEnvelope (whole-item, legacy)
	stashBytes  int                        // aggregate bytes of stash (quota accounting)
	stashOrigin map[string]string          // id -> owner device_id (for stash_del ownership)
	chunkItems  map[string]*chunkSet       // id -> seq-indexed chunk set (JSON or v2 binary)
	chunkBytes  int                        // aggregate payload bytes across chunkItems (quota accounting)
	chunkOwner  map[string]string          // chunk-set id -> owner device_id (anti slot-squat + del ownership)
	devices     map[string]*deviceInfo     // device_id -> presence
	rosterVer   uint64                     // bumped on every presence change (under mu); see rosterResyncPeriod
	eventIds    map[string]uint64          // event_id -> original cursor (idempotent-resend log, FIFO-capped)
	eventOrder  []string                   // FIFO order of eventIds (for cap eviction)
	dead        bool                       // set by hub.maybeGC before unlinking; joiners must re-fetch
}

type ringEntry struct {
	cursor uint64
	frame  []byte // a full server "event" frame
	ms     int64
}

// appendRingLocked records one accepted event and trims the ring to its caps, oldest first —
// never the newest. Caller holds acc.mu.
func (acc *account) appendRingLocked(cursor uint64, frame []byte, now int64) {
	acc.ring = append(acc.ring, ringEntry{cursor: cursor, frame: frame, ms: now})
	acc.ringBytes += len(frame)
	for len(acc.ring) > 1 && (len(acc.ring) > ringMaxEvents || acc.ringBytes > ringMaxBytes) {
		acc.ringBytes -= len(acc.ring[0].frame)
		acc.ring[0] = ringEntry{}
		acc.ring = acc.ring[1:]
	}
}

// ringAfterLocked returns the frames of every ring event with cursor > after, oldest first.
// Caller holds acc.mu.
func (acc *account) ringAfterLocked(after uint64) [][]byte {
	var out [][]byte
	for _, e := range acc.ring {
		if e.cursor > after {
			out = append(out, e.frame)
		}
	}
	return out
}

// sweepRingLocked drops events older than ringTTLMs. Caller holds acc.mu.
func (acc *account) sweepRingLocked(now int64) {
	for len(acc.ring) > 0 && now-acc.ring[0].ms > ringTTLMs {
		acc.ringBytes -= len(acc.ring[0].frame)
		acc.ring[0] = ringEntry{}
		acc.ring = acc.ring[1:]
	}
}

func (acc *account) evictClipSetLocked(k string) {
	cs, ok := acc.clipSets[k]
	if !ok {
		return
	}
	for _, p := range cs.parts {
		acc.clipBytes -= len(p)
	}
	delete(acc.clipSets, k)
	delete(acc.clipOwner, k)
}

// sweepClipSetsLocked drops clip sets idle past clipSetTTLMs. Caller holds acc.mu.
func (acc *account) sweepClipSetsLocked(now int64) {
	for k, cs := range acc.clipSets {
		if now-cs.lastMs > clipSetTTLMs {
			acc.evictClipSetLocked(k)
		}
	}
}

// storeClipChunk records one clip chunk. Simpler than storeChunk because clip sets are
// transient: a new set evicts the stalest ones (in-flight or not) until the count and byte caps
// fit, and a chunk that cannot fit even in an otherwise empty budget is rejected.
func (acc *account) storeClipChunk(id string, seq, total uint32, payload []byte, sender *conn) chunkReject {
	acc.mu.Lock()
	defer acc.mu.Unlock()
	now := nowMs()
	acc.sweepClipSetsLocked(now)
	cs := acc.clipSets[id]
	if cs != nil {
		if rec := acc.clipOwner[id]; rec != "" && !sender.owns(rec) {
			return rejectOwner
		}
		if cs.total != total || int(seq) >= len(cs.parts) {
			return rejectMetadata
		}
	}
	if cs == nil || cs.parts[seq] == nil {
		for (cs == nil && len(acc.clipSets) >= maxClipSetsPerAccount) || acc.clipBytes+len(payload) > maxClipBytesPerAccount {
			victim := ""
			var oldest int64 = 1<<62 - 1
			for k, v := range acc.clipSets {
				if k != id && v.lastMs < oldest {
					victim, oldest = k, v.lastMs
				}
			}
			if victim == "" {
				return rejectQuota
			}
			acc.evictClipSetLocked(victim)
		}
	}
	if cs == nil {
		cs = &chunkSet{total: total, binary: true, parts: make([][]byte, total), lastMs: now}
		acc.clipSets[id] = cs
		acc.clipOwner[id] = sender.deviceID
	}
	cs.lastMs = now
	if cs.parts[seq] == nil {
		cs.parts[seq] = payload
		cs.have++
		acc.clipBytes += len(payload)
	}
	return rejectNone
}

// evictChunkSetLocked removes one set and frees its byte/owner accounting. Caller holds acc.mu.
func (acc *account) evictChunkSetLocked(k string) {
	cs, ok := acc.chunkItems[k]
	if !ok {
		return
	}
	for _, p := range cs.parts {
		if p != nil {
			acc.chunkBytes -= len(p)
		}
	}
	delete(acc.chunkItems, k)
	delete(acc.chunkOwner, k)
}

// sweepChunkSetsLocked evicts (a) INCOMPLETE sets idle past chunkSetTTLMs (abandoned uploads)
// and (b) COMPLETE sets older than chunkSetCompleteTTLMs (7-day retention). Returns the evicted
// ids so callers can notify the room (clients otherwise wait forever for an ACK / item that
// will never come). Caller holds acc.mu.
func (acc *account) sweepChunkSetsLocked(now int64) (evicted []string) {
	for k, cs := range acc.chunkItems {
		if cs.have < cs.total {
			// An INCOMPLETE set is an abandoned upload — evict on inactivity.
			if now-cs.lastMs > chunkSetTTLMs {
				acc.evictChunkSetLocked(k)
				evicted = append(evicted, k)
			}
		} else if now-cs.lastMs > chunkSetCompleteTTLMs {
			// A COMPLETE set is the stored stash item: it survives the idle TTL but is NOT
			// immortal — it expires after the retention window like any cached artifact.
			acc.evictChunkSetLocked(k)
			evicted = append(evicted, k)
		}
	}
	return evicted
}

// oldestChunkSetLocked finds the stalest set (by last activity). completeOnly=true skips
// in-progress uploads — a finished item is re-uploadable cached data, an active upload is
// someone's live work and is only ever the victim of last resort. Caller holds acc.mu.
func (acc *account) oldestChunkSetLocked(completeOnly bool) string {
	oldestK := ""
	var oldestMs int64 = 1<<62 - 1
	for k, cs := range acc.chunkItems {
		if completeOnly && cs.have < cs.total {
			continue
		}
		if cs.lastMs < oldestMs {
			oldestK, oldestMs = k, cs.lastMs
		}
	}
	return oldestK
}

// chunkReject classifies a storeChunk rejection so the client can tell a RETRIABLE quota
// condition from a NON-retriable protocol/ownership error.
type chunkReject int

const (
	rejectNone chunkReject = iota
	rejectQuota
	rejectOwner
	rejectMetadata
)

func (r chunkReject) frame() []byte {
	switch r {
	case rejectOwner:
		return mustJSON(map[string]any{"type": "error", "message": "stash_chunk denied: not item owner"})
	case rejectMetadata:
		return mustJSON(map[string]any{"type": "error", "message": "stash_chunk rejected: inconsistent metadata"})
	default:
		return errStashQuotaFrame
	}
}

// storeChunk records one chunk (deduped by seq) and reports whether the item is now COMPLETE
// (every unique seq present). A mismatched total / wire-format for an existing id is rejected
// (rejectMetadata), as is a chunk from a DIFFERENT device than the set's owner (slot-squatting:
// a room member can't hijack an in-flight item by re-using its id — rejectOwner). Lazily
// evicts expired sets, and enforces BOTH the set-count cap and the aggregate byte budget on
// EVERY store (new sets AND appends — appending to many pre-created small sets must not be a
// quota bypass): the stalest COMPLETE sets are evicted first; an active upload is never the
// victim (if every set is an actively-progressing upload the NEW store is rejected instead).
// Caller must pass an owned `payload` (already copied off the read buffer).
func (acc *account) storeChunk(id string, seq, total uint32, isBinary bool, payload []byte, sender *conn) (complete bool, reject chunkReject, evicted []string) {
	acc.mu.Lock()
	defer acc.mu.Unlock()
	now := nowMs()
	evicted = acc.sweepChunkSetsLocked(now)
	cs := acc.chunkItems[id]
	if cs == nil {
		// A new chunk-set id must not collide with the JSON-stash namespace AT ALL (either
		// owner): the two namespaces have independent lifecycles, and a shared id — even
		// same-owner — makes delete/replay semantics inconsistent.
		if _, taken := acc.stash[id]; taken {
			return false, rejectOwner, evicted
		}
		// Enforce count + aggregate-byte caps by evicting the stalest COMPLETE sets first
		// (a finished upload is re-uploadable cached data; an in-flight one is someone's
		// active work). Only when no complete set remains do we consider incomplete sets.
		needRoom := func() bool {
			return len(acc.chunkItems) >= maxChunkSetsPerAccount ||
				acc.chunkBytes+len(payload) > maxChunkBytesPerAccount
		}
		for needRoom() {
			victim := acc.oldestChunkSetLocked(true) // complete sets first
			if victim == "" {
				victim = acc.oldestChunkSetLocked(false)
				if victim == "" {
					break // nothing stored at all (needRoom must be the byte budget on set 1)
				}
				if vcs := acc.chunkItems[victim]; vcs != nil && now-vcs.lastMs < chunkSetTTLMs {
					// Every set is an actively-progressing upload: reject the NEWCOMER rather
					// than silently killing someone's upload (they'd wait forever for an ACK).
					return false, rejectQuota, evicted
				}
			}
			log.Printf("chunk-set quota: evicting id=%s (count/byte cap)", victim)
			acc.evictChunkSetLocked(victim)
			evicted = append(evicted, victim)
		}
		cs = &chunkSet{total: total, binary: isBinary, parts: make([][]byte, total), lastMs: now}
		acc.chunkItems[id] = cs
		acc.chunkOwner[id] = sender.deviceID
	} else {
		if rec := acc.chunkOwner[id]; rec != "" && !sender.owns(rec) {
			return false, rejectOwner, evicted // someone else's in-flight/stored item
		}
		if cs.total != total || cs.binary != isBinary || int(seq) >= len(cs.parts) {
			return false, rejectMetadata, evicted // inconsistent metadata for this id
		}
		// The byte budget binds APPENDS too (otherwise: pre-create small sets, grow each
		// later -> bypass). Evict stalest complete sets (never this in-flight one) to fit.
		if cs.parts[seq] == nil {
			for acc.chunkBytes+len(payload) > maxChunkBytesPerAccount {
				victim := acc.oldestChunkSetLocked(true)
				if victim == "" || victim == id {
					// Only incomplete sets remain (or just this one): reject this chunk —
					// the uploader times out (Failed, retriable) rather than the relay
					// breaching its own memory budget.
					return false, rejectQuota, evicted
				}
				log.Printf("chunk byte quota: evicting complete set id=%s to fit append", victim)
				acc.evictChunkSetLocked(victim)
				evicted = append(evicted, victim)
			}
		}
	}
	cs.lastMs = now // activity keeps a slow-but-progressing upload alive past the TTL
	if cs.parts[seq] == nil {
		cs.parts[seq] = payload
		cs.have++
		acc.chunkBytes += len(payload)
	}
	return cs.have == cs.total, rejectNone, evicted
}

type hub struct {
	mu         sync.Mutex
	accounts   map[string]*account
	token      string
	connsPerIP map[string]int // live /ws connections per source IP
	connsTotal int            // live /ws connections overall
}

func newHub(token string) *hub {
	return &hub{accounts: map[string]*account{}, token: token, connsPerIP: map[string]int{}}
}

// account returns the named room, creating it if needed — or nil if the hub is already at
// the account cap (a new room would be an unbounded-map growth vector).
func (h *hub) account(name string) *account {
	h.mu.Lock()
	defer h.mu.Unlock()
	a := h.accounts[name]
	if a == nil {
		if len(h.accounts) >= maxAccounts {
			return nil
		}
		a = &account{cursor: cursorBase(), conns: map[*conn]bool{}, stash: map[string]json.RawMessage{}, stashOrigin: map[string]string{}, chunkItems: map[string]*chunkSet{}, chunkOwner: map[string]string{}, devices: map[string]*deviceInfo{}, eventIds: map[string]uint64{}, clipSets: map[string]*chunkSet{}, clipOwner: map[string]string{}, ctl: map[string]ctlEntry{}, ctlKeys: map[string]string{}, rotRemoved: map[string]bool{}}
		h.accounts[name] = a
	}
	return a
}

// maybeGC unlinks an account once it holds nothing: no live conns AND no inbox content.
// The stash/chunk inbox is a CROSS-DISCONNECT store, so an account with stored items must
// survive having zero connections — only a fully-empty room is collected. The dead flag +
// double-check under both locks closes the race with a concurrent join (see hub.serve).
func (h *hub) maybeGC(name string, acc *account) {
	acc.mu.Lock()
	empty := len(acc.conns) == 0 && len(acc.stash) == 0 && len(acc.chunkItems) == 0 && len(acc.ring) == 0 && len(acc.clipSets) == 0 && len(acc.ctl) == 0
	if empty {
		acc.dead = true // joiners holding acc.mu next will re-fetch and get a fresh account
	}
	acc.mu.Unlock()
	if !empty {
		return
	}
	h.mu.Lock()
	if h.accounts[name] == acc {
		delete(h.accounts, name)
	}
	h.mu.Unlock()
}

// joinDevice registers presence for deviceID, capping the roster at maxDevicesPerAccount:
// the stalest OFFLINE row is evicted first; if every row is a LIVE device the new identity
// simply gets NO presence row (routing runs on acc.conns, so the conn still works — a live
// device's row is never evicted from under it, and an old conn's exit can never corrupt a
// newer same-id row). Returns the row, possibly nil; the caller passes the SAME pointer to
// leaveDevice. Caller holds acc.mu.
func (acc *account) joinDevice(deviceID, label string, proto int, now int64) *deviceInfo {
	di := acc.devices[deviceID]
	if di == nil {
		if len(acc.devices) >= maxDevicesPerAccount {
			evictID := ""
			evictSeen := now + 1 // every LastSeen <= now, so the first entry always wins
			for id, d := range acc.devices {
				if !d.Online && d.LastSeen < evictSeen {
					evictID, evictSeen = id, d.LastSeen
				}
			}
			if evictID == "" {
				return nil // all slots are live devices: no roster row, conn unaffected
			}
			delete(acc.devices, evictID)
		}
		di = &deviceInfo{}
		acc.devices[deviceID] = di
	}
	if label != "" {
		di.Label = label
	}
	di.Online = true
	di.Proto = proto
	di.conns++
	di.LastSeen = now
	acc.rosterVer++
	return di
}

// leaveDevice undoes joinDevice using the CAPTURED row pointer — never a fresh map lookup:
// a newer same-id join reuses the same row only via joinDevice, so counting stays paired.
// Caller holds acc.mu.
func (acc *account) leaveDevice(di *deviceInfo, now int64) {
	if di == nil {
		return
	}
	di.conns--
	if di.conns <= 0 {
		di.Online = false
		di.LastSeen = now
	}
	acc.rosterVer++
}

// sweepAll is the periodic (traffic-independent) expiry pass: evict TTL-expired chunk sets
// in every room, notify the room about relay-initiated removals, then GC any room left
// empty. Without it, an expired-but-quiet room would hold (and replay) stale state forever.
func (h *hub) sweepAll() {
	type room struct {
		name string
		acc  *account
	}
	h.mu.Lock()
	rooms := make([]room, 0, len(h.accounts))
	for name, acc := range h.accounts {
		rooms = append(rooms, room{name, acc})
	}
	h.mu.Unlock()
	now := nowMs()
	for _, r := range rooms {
		r.acc.mu.Lock()
		evicted := r.acc.sweepChunkSetsLocked(now)
		r.acc.sweepRingLocked(now)
		r.acc.sweepClipSetsLocked(now)
		r.acc.sweepCtlLocked(now)
		r.acc.mu.Unlock()
		h.notifyStashRemoved(r.acc, evicted)
		h.maybeGC(r.name, r.acc)
	}
}

// admitConn registers one /ws connection attempt against the per-IP and global caps.
// Called BEFORE the upgrade so an over-limit client gets a plain HTTP 429.
func (h *hub) admitConn(ip string) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.connsTotal >= maxConnsTotal || h.connsPerIP[ip] >= maxConnsPerIP {
		return false
	}
	h.connsPerIP[ip]++
	h.connsTotal++
	return true
}

func (h *hub) releaseConn(ip string) {
	h.mu.Lock()
	defer h.mu.Unlock()
	if n := h.connsPerIP[ip]; n <= 1 {
		delete(h.connsPerIP, ip)
	} else {
		h.connsPerIP[ip] = n - 1
	}
	h.connsTotal--
}

func mustJSON(v any) []byte {
	b, err := json.Marshal(v)
	if err != nil {
		log.Fatalf("marshal: %v", err)
	}
	return b
}

func devicesPayload(acc *account) []byte {
	frame, _ := devicesPayloadVer(acc)
	return frame
}

// devicesPayloadVer builds the roster frame and the roster version it reflects, atomically.
func devicesPayloadVer(acc *account) ([]byte, uint64) {
	acc.mu.Lock()
	ver := acc.rosterVer
	list := make([]map[string]any, 0, len(acc.devices))
	for id, d := range acc.devices {
		list = append(list, map[string]any{
			"device_id": id, "label": d.Label, "online": d.Online, "last_seen": d.LastSeen, "proto": d.Proto,
		})
	}
	acc.mu.Unlock()
	return mustJSON(map[string]any{"type": "devices", "devices": list}), ver
}

// rosterResyncPeriod: how often each conn's writer checks that the roster it last WROTE is the
// account's current one, and writes a fresh snapshot directly if not.
//
// ★ Presence broadcasts are lossy (a full queue drops them) and nothing used to re-send one, so
// a device whose queue was full at the moment a peer joined never learned of that peer: A saw B,
// B never saw A — reported 2026-09-26 as "paired but not two-way". The resync makes every
// connected device converge on the live roster within this period no matter what was dropped.
// It writes directly from the writer (which owns the socket), so a full queue cannot block it.
// Pinned by TestPeerConvergesOnRosterItMissedWhileItsQueueWasFull.
var rosterResyncPeriod = 5 * time.Second

func broadcastDevices(acc *account) {
	frame, ver := devicesPayloadVer(acc)
	acc.mu.Lock()
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		conns = append(conns, cc)
	}
	acc.mu.Unlock()
	for _, cc := range conns {
		cc.enqueue(outMsg{data: frame, rosterVer: ver}, 0) // lossy; the writer's resync covers a drop
	}
}

func (h *hub) serve(w http.ResponseWriter, r *http.Request) {
	ip := remoteIP(r)
	if !h.admitConn(ip) {
		http.Error(w, "too many connections", http.StatusTooManyRequests)
		return
	}
	defer h.releaseConn(ip)

	ws, err := upgrader.Upgrade(w, r, nil)
	if err != nil {
		return
	}
	defer ws.Close()
	// DoS guard: the largest legit inbound frame is an image clip event (~54MB for a
	// 30MB image base64+AEAD, MAX_IMAGE_BYTES in the client); chunks are ~0.7MB. 64MB
	// caps that with headroom while rejecting a hostile client trying to OOM the relay
	// with one giant frame. Must stay >= client MAX_IMAGE_BYTES * ~1.8.
	ws.SetReadLimit(wsReadLimit)
	// Pre-hello the conn is UNAUTHENTICATED: bound the first read so a slowloris can't
	// pin a goroutine forever, and bound the early writes (the error frames below).
	_ = ws.SetReadDeadline(time.Now().Add(helloWait))
	_ = ws.SetWriteDeadline(time.Now().Add(helloWait))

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
	if !tokenMatch(h.token, hl.Token) {
		_ = ws.WriteMessage(websocket.TextMessage, mustJSON(map[string]any{"type": "error", "message": "bad token"}))
		return
	}
	// account/device_id become map keys + routing fields; label lands in other clients' UIs.
	if !validHelloField(hl.Account) || !validHelloField(hl.DeviceID) || !validHelloLabel(hl.Label) {
		_ = ws.WriteMessage(websocket.TextMessage, mustJSON(map[string]any{"type": "error", "message": "invalid hello field"}))
		return
	}
	// prev_ids are the device's own legacy identities (bounded, validated by one helper).
	if !validPrevIDs(hl.PrevIDs) {
		_ = ws.WriteMessage(websocket.TextMessage, mustJSON(map[string]any{"type": "error", "message": "invalid prev_ids"}))
		return
	}
	if !validHaveSets(hl.HaveSets) {
		_ = ws.WriteMessage(websocket.TextMessage, mustJSON(map[string]any{"type": "error", "message": "invalid have_sets"}))
		return
	}
	if hl.Proto < 0 || hl.Proto > 255 {
		hl.Proto = 0 // clients read it as u8: one bad roster row must not break the whole roster
	}
	reliable := hl.Proto >= protoReliable

	// Join the room. The loop defends against a concurrent maybeGC: if the account we were
	// handed was just marked dead (GC unlinks it from the map right after), re-fetch until
	// we land on a live instance. Terminates because maybeGC deletes exactly once.
	var acc *account
	for {
		acc = h.account(hl.Account)
		if acc == nil {
			_ = ws.WriteMessage(websocket.TextMessage, mustJSON(map[string]any{"type": "error", "message": "relay at capacity"}))
			return
		}
		acc.mu.Lock()
		if !acc.dead {
			break // joined: acc.mu stays held through the registration below
		}
		acc.mu.Unlock()
	}

	c := &conn{ws: ws, send: make(chan outMsg, 64), done: make(chan struct{}), writerDone: make(chan struct{}), deviceID: hl.DeviceID, prevIDs: hl.PrevIDs, ip: ip, acc: acc, proto: hl.Proto}

	// (acc.mu held from the join loop above)
	// Join-time sweep: expired chunk sets must never be replayed to a fresh joiner (the lazy
	// sweep used to wait for the NEXT store/disconnect — after the stale snapshot had gone out).
	// The evicted ids ARE reported to the room below: silently dropping them here would leave
	// every other client showing items the relay no longer holds.
	joinSwept := acc.sweepChunkSetsLocked(nowMs())
	acc.conns[c] = true
	base := acc.cursor
	acc.sweepRingLocked(nowMs())
	var ringReplay [][]byte
	if reliable {
		after := hl.LastCursor
		if after > base {
			after = 0 // a cursor ahead of this room's head came from a relay whose clock ran ahead
		}
		ringReplay = acc.ringAfterLocked(after)
	} else if n := len(acc.ring); n > 0 && acc.ring[n-1].cursor > hl.LastCursor {
		ringReplay = [][]byte{acc.ring[n-1].frame} // legacy: the newest only, exactly what lastClip was
	}
	var ctlReplay [][]byte
	if reliable {
		// Announces first (a rekey is only accepted from a signer the device already trusts),
		// then by key, so every joiner sees the same order.
		acc.sweepCtlLocked(nowMs())
		keys := make([]string, 0, len(acc.ctl))
		for k := range acc.ctl {
			keys = append(keys, k)
		}
		// Announces first (a rotation is only accepted from a signer the device already trusts),
		// then in arrival order — the order every live device saw them in. A removed device can
		// only react to its removal AFTER the rotation that removed it, so arrival order puts the
		// legitimate rotation first for a device that missed both (review 2026-10-24).
		sort.Slice(keys, func(i, j int) bool {
			ai, aj := strings.HasPrefix(keys[i], "announce/"), strings.HasPrefix(keys[j], "announce/")
			if ai != aj {
				return ai
			}
			return acc.ctl[keys[i]].seq < acc.ctl[keys[j]].seq
		})
		for _, k := range keys {
			ctlReplay = append(ctlReplay, acc.ctl[k].frame)
		}
	}
	have := map[string]bool{}
	for _, id := range hl.HaveSets {
		have[id] = true
	}
	stashItems := make([]json.RawMessage, 0, len(acc.stash))
	for id, v := range acc.stash {
		if have[id] {
			continue // the joiner already holds it
		}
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
	for id, cs := range acc.chunkItems {
		if have[id] && cs.have == cs.total {
			continue // the joiner already holds this item in full: replaying it is pure waste
		}
		cp := make([][]byte, len(cs.parts))
		copy(cp, cs.parts)
		chunkSnaps = append(chunkSnaps, chunkSnap{binary: cs.binary, parts: cp})
	}
	di := acc.joinDevice(hl.DeviceID, hl.Label, hl.Proto, nowMs())
	acc.mu.Unlock()

	// writer goroutine (single writer per conn — it also owns the WS pings). Every write
	// gets a fresh deadline; on error it closes the socket AND tears down the conn, so the
	// reader's ReadMessage AND any deliverer blocked mid-replay both wake up (a dead writer
	// must not strand the serve goroutine). Exits on c.done (c.send is never closed).
	go func() {
		ticker := time.NewTicker(pingPeriod)
		defer ticker.Stop()
		resync := time.NewTicker(rosterResyncPeriod)
		defer resync.Stop()
		defer close(c.writerDone)
		var sentRoster uint64 // roster version last written to this conn (writer-owned)
		for {
			select {
			case msg := <-c.send:
				if msg.rosterVer > 0 && msg.rosterVer <= sentRoster {
					c.queueRelease(len(msg.data)) // stale snapshot: a newer one was already written
					continue
				}
				mt := websocket.TextMessage
				if msg.binary {
					mt = websocket.BinaryMessage
				}
				_ = ws.SetWriteDeadline(time.Now().Add(writeWait))
				if err := ws.WriteMessage(mt, msg.data); err != nil {
					// Logged because a relay-side write failure used to be indistinguishable
					// from a client going away (review_sync_health P3).
					log.Printf("write error device=%s bytes=%d: %v", c.deviceID, len(msg.data), err)
					_ = ws.Close() // unblock the reader
					c.teardown()   // unblock deliverers
					return
				}
				c.queueRelease(len(msg.data))
				if msg.rosterVer > sentRoster {
					sentRoster = msg.rosterVer
				}
			case <-resync.C:
				frame, ver := devicesPayloadVer(c.acc)
				if ver == sentRoster {
					continue
				}
				_ = ws.SetWriteDeadline(time.Now().Add(writeWait))
				if err := ws.WriteMessage(websocket.TextMessage, frame); err != nil {
					_ = ws.Close()
					c.teardown()
					return
				}
				sentRoster = ver
			case <-ticker.C:
				_ = ws.SetWriteDeadline(time.Now().Add(writeWait))
				if err := ws.WriteMessage(websocket.PingMessage, nil); err != nil {
					log.Printf("ping write error device=%s: %v", c.deviceID, err)
					_ = ws.Close()
					c.teardown()
					return
				}
			case <-c.done:
				drainQueued(c, ws) // flush any terminal frame before giving up
				return
			}
		}
	}()

	// ★ Presence goes out FIRST — before sync_begin, the lastClip snapshot and the stash/chunk
	// replay. It used to be sent only after the replay (and lossily): a device with ~130MB of
	// chunk sets to replay spent minutes, often its whole session, with an empty roster, and every
	// other device saw it offline the entire time while the relay itself had it online. Measured
	// 2026-09-22: 248 sessions ended before the roster was ever sent
	// (docs/review_sync_health_20260923.md, problem 5). The joiner's queue has only just been
	// registered, so its copy is not realistically dropped (a 42k-join loopback stress test lost
	// none). The post-replay broadcast below stays as a best-effort refresh for a roster that
	// changed mid-replay — it is lossy, and right after a big replay the queue may still be full.
	// Pinned by presence_test.go.
	broadcastDevices(acc)

	// Tell the room what the join-time sweep expired — AFTER the writer is running: with a
	// big sweep (>64 removals) and no consumer yet, notifications would otherwise park on a
	// full channel and time out one by one.
	h.notifyStashRemoved(acc, joinSwept)

	// sync barrier: begin -> (snapshot) -> complete. If any of these fail to queue the
	// session is broken (the client would sit in `syncing` forever) — say so in the log;
	// the client's liveness watchdog then drives a reconnect.
	begin := map[string]any{"type": "sync_begin", "base_cursor": base}
	if reliable {
		begin["features"] = []string{"fetch", "clip_chunk"}
	}
	// barrier: sync_begin -> ctl -> ring -> sync_complete. ★ For protocol 2, sync_complete(base)
	// tells the client "you have everything up to base", and it persists that as its resume
	// cursor. So a barrier frame that fails to queue must NOT be followed by sync_complete:
	// the conn is torn down instead and the client resumes from its old cursor on reconnect.
	barrier := func() bool {
		if !deliver(c, mustJSON(begin)) {
			log.Printf("sync_begin FAILED to queue account=%s device=%s", hl.Account, hl.DeviceID)
			return false
		}
		for _, f := range ctlReplay {
			if !deliver(c, f) {
				log.Printf("ctl replay FAILED to queue account=%s device=%s", hl.Account, hl.DeviceID)
				return false
			}
		}
		for _, f := range ringReplay {
			if !deliver(c, f) {
				log.Printf("ring replay FAILED to queue account=%s device=%s", hl.Account, hl.DeviceID)
				return false
			}
		}
		// replay_follows: the stash/chunk replay below comes AFTER the barrier, and (legacy) this
		// goroutine reads none of the client's uplink until it ends. A client that sees this flag
		// must not show "synced" until replay_complete. Older clients ignore the field.
		if !deliver(c, mustJSON(map[string]any{"type": "sync_complete", "cursor": base, "replay_follows": true})) {
			log.Printf("sync_complete FAILED to queue account=%s device=%s", hl.Account, hl.DeviceID)
			return false
		}
		return true
	}
	replay := func() {
		// The legacy whole-item stash replays as INDIVIDUAL stash_item frames, never one giant
		// stash_snapshot: a big account (up to 512 MiB) would otherwise be marshalled into a
		// single frame exceeding BOTH the conn's 128 MiB byte budget and the client's WS message
		// cap — silently dropped by the enqueue. Per-item frames (each <= 48 MiB) fit both and
		// drain through the writer at wire speed. (The daemon handles stash_item already; the
		// stash_snapshot message stays for old relays.)
		if failed := deliverStashReplay(c, stashItems); failed > 0 {
			log.Printf("stash replay INCOMPLETE account=%s device=%s dropped=%d/%d", hl.Account, hl.DeviceID, failed, len(stashItems))
			deliver(c, mustJSON(map[string]any{"type": "error", "message": "stash replay incomplete; reconnect to refetch"}))
		}
		// replay stored chunk sets — every chunk we HAVE (complete or partial), so a device that
		// joined mid-upload gets the earlier chunks and the live forward completes it. Missing seqs
		// are simply skipped; the receiver reassembles once it has all `total` of them. Chunk data
		// is DATA: every frame is accounted, and an incomplete replay is reported, never silent.
		chunkReplayFailed := 0
		for _, cs := range chunkSnaps {
			for _, ch := range cs.parts {
				if ch == nil {
					continue // seq not yet received
				}
				if cs.binary {
					if !deliverBin(c, ch) {
						chunkReplayFailed++
					}
				} else {
					if !deliver(c, mustJSON(map[string]any{"type": "stash_chunk", "item": json.RawMessage(ch)})) {
						chunkReplayFailed++
					}
				}
			}
		}
		if chunkReplayFailed > 0 {
			log.Printf("chunk replay INCOMPLETE account=%s device=%s dropped=%d frames", hl.Account, hl.DeviceID, chunkReplayFailed)
			deliver(c, mustJSON(map[string]any{"type": "error", "message": "chunk replay incomplete; reconnect to refetch"}))
		}
		// ★ The session is only really live from here: the read loop below is what makes our clips
		// reach the room. Reliable deliver — it is the client's only signal that "已同步" is now
		// true (docs/review_sync_health_20260923.md, problem 5: sync_complete used to be that signal,
		// but it precedes a replay that measured minutes, with the uplink unread throughout).
		deliver(c, mustJSON(map[string]any{"type": "replay_complete"}))
		log.Printf("connect account=%s device=%s proto=%d base_cursor=%d ring=%d stash=%d chunk_sets=%d", hl.Account, hl.DeviceID, hl.Proto, base, len(ringReplay), len(stashItems), len(chunkSnaps))
		broadcastDevices(acc)
	}

	replayDone := make(chan struct{})
	defer func() {
		acc.mu.Lock()
		delete(acc.conns, c)
		acc.leaveDevice(di, nowMs())
		// Sweep expired chunk sets so a stale set can't pin the room against the GC check —
		// and REPORT the removals (a quiet sweep would strand the items on other clients).
		swept := acc.sweepChunkSetsLocked(nowMs())
		acc.mu.Unlock()
		c.teardown() // never close(c.send): a concurrent sender would panic
		<-replayDone // the replay goroutine (protocol 2) still uses acc and c
		c.waitWriter()
		h.notifyStashRemoved(acc, swept)
		h.maybeGC(hl.Account, acc)
		broadcastDevices(acc)
		log.Printf("disconnect account=%s device=%s", hl.Account, hl.DeviceID)
	}()

	// hello passed: switch from the short unauthenticated deadline to the long-lived keepalive —
	// any pong refreshes the read deadline, the writer pings every pingPeriod.
	keepalive := func() {
		_ = ws.SetReadDeadline(time.Now().Add(pongWait))
		ws.SetPongHandler(func(string) error {
			return ws.SetReadDeadline(time.Now().Add(pongWait))
		})
	}
	if reliable {
		// ★ Protocol 2: the barrier and the replay run NEXT TO the read loop. Before, the uplink
		// went unread for the whole replay (measured minutes on a big account), so nothing this
		// device copied reached anyone and its pongs were not read either (review_sync_health P2).
		keepalive()
		go func() {
			defer close(replayDone)
			if !barrier() {
				c.teardown() // the read loop below ends with the socket
				_ = ws.Close()
				return
			}
			replay()
		}()
	} else {
		// Legacy order, unchanged: barrier and replay first, then read. The keepalive is armed
		// AFTER the (potentially long) replay so the replay time can't burn the read deadline.
		barrier()
		replay()
		close(replayDone)
		keepalive()
	}

	// Lightweight per-conn rate limiting: separate sliding windows for text (control) and
	// binary (chunk) frames; past the cap the client is protocol-abusive — disconnect.
	var txtWin, binWin time.Time
	var txtN, binN int
	for {
		mt, raw, err := ws.ReadMessage()
		if err != nil {
			return
		}
		now := time.Now()
		if mt == websocket.BinaryMessage {
			if now.Sub(binWin) > rateWindow {
				binWin, binN = now, 0
			}
			binN++
			if binN > maxBinPerWindow {
				rateLimitCut(ws)
				return
			}
			if len(raw) > 0 && raw[0] == clipChunkBinVer {
				if c.proto >= protoReliable {
					h.handleClipChunk(acc, c, hl.Account, raw)
				}
				continue
			}
			h.handleStashChunkBinary(acc, c, hl.Account, raw) // v2 stash chunk (no JSON)
			continue
		}
		if now.Sub(txtWin) > rateWindow {
			txtWin, txtN = now, 0
		}
		txtN++
		if txtN > maxTextPerWindow {
			rateLimitCut(ws)
			return
		}
		var cm clientMsg
		if err := json.Unmarshal(raw, &cm); err != nil {
			continue
		}
		switch cm.Type {
		case "ping":
			// head: the room's newest cursor, so a client can notice it missed the LAST event
			// (no later event will ever reveal that gap) within one ping.
			deliverLossy(c, mustJSON(map[string]any{"type": "pong", "t": cm.T, "head": atomic.LoadUint64(&acc.cursor)}))
		case "fetch":
			h.handleFetch(acc, c, cm.After)
		case "clip_fetch":
			h.handleClipFetch(acc, c, cm.Id)
		case "ctl", "ctl_repost":
			if c.proto >= protoReliable {
				h.handleCtl(acc, c, hl.Account, cm.Ctl, cm.Type == "ctl_repost")
			}
		case "event":
			h.handleEvent(acc, c, hl.Account, cm.Event)
		case "stash_add":
			h.handleStashAdd(acc, c, hl.Account, cm.Item)
		case "stash_chunk":
			h.handleStashChunk(acc, c, hl.Account, cm.Item)
		case "stash_del":
			h.handleStashDel(acc, c, hl.Account, cm.Id)
		}
	}
}

func (h *hub) handleEvent(acc *account, sender *conn, accName string, evRaw json.RawMessage) {
	var meta eventMeta
	if err := json.Unmarshal(evRaw, &meta); err != nil {
		return
	}
	acc.mu.Lock()
	// Idempotent resend: the client's outbox retries until the Ack lands, so the SAME
	// event_id may legitimately arrive again. It must get the ORIGINAL cursor back —
	// never a new one (a bumped cursor would re-broadcast duplicates and let a STALE
	// retry overwrite lastClip's newer content).
	if meta.EventID != "" {
		if orig, dup := acc.eventIds[meta.EventID]; dup {
			ack := mustJSON(map[string]any{"type": "ack", "event_id": meta.EventID, "cursor": orig})
			acc.mu.Unlock()
			if !deliverCritical(sender, ack) {
				log.Printf("event ack (dup) DROPPED account=%s event_id=%s", accName, meta.EventID)
			}
			return
		}
	}
	cursor := atomic.AddUint64(&acc.cursor, 1)
	frame := mustJSON(map[string]any{"type": "event", "cursor": cursor, "event": evRaw})
	acc.appendRingLocked(cursor, frame, nowMs())
	if meta.EventID != "" {
		acc.eventIds[meta.EventID] = cursor
		acc.eventOrder = append(acc.eventOrder, meta.EventID)
		if len(acc.eventOrder) > maxEventIdLog {
			trim := len(acc.eventOrder) - maxEventIdLog
			for _, old := range acc.eventOrder[:trim] {
				delete(acc.eventIds, old)
			}
			acc.eventOrder = acc.eventOrder[trim:]
		}
	}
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
	// The sender's Ack confirms relay receipt — the client's outbox resend journal (I-02)
	// depends on it, so a dropped Ack means a spurious resend. Deliver it reliably (bounded);
	// clip fanout to OTHERS stays lossy (idempotent + cursor-recoverable).
	if !deliverCritical(sender, mustJSON(map[string]any{"type": "ack", "event_id": meta.EventID, "cursor": cursor})) {
		log.Printf("event ack DROPPED account=%s event_id=%s (client will resend idempotently)", accName, meta.EventID)
	}
}

// handleFetch queues a fetch; one goroutine per conn serves them in order. Requests that arrive
// while one is being served are merged (lowest `after` wins) — never dropped: a dropped fetch is
// a gap the client would not ask about again.
func (h *hub) handleFetch(acc *account, c *conn, after uint64) {
	c.reqMu.Lock()
	if !c.fetchPending || after < c.fetchAfter {
		c.fetchAfter = after
	}
	c.fetchPending = true
	start := !c.fetchRunning
	c.fetchRunning = true
	c.reqMu.Unlock()
	if start {
		go h.serveFetches(acc, c)
	}
}

// serveFetches re-sends the ring events after each requested cursor, reliably, then
// fetch_done{after, head, first}: everything in (after, head] that the ring still had has been
// sent, and `first` is the oldest cursor it still holds (anything in (after, first) is gone).
// A frame that cannot be queued tears the conn down: the client then resumes from its cursor.
func (h *hub) serveFetches(acc *account, c *conn) {
	for {
		c.reqMu.Lock()
		if !c.fetchPending {
			c.fetchRunning = false
			c.reqMu.Unlock()
			return
		}
		after := c.fetchAfter
		c.fetchPending = false
		c.reqMu.Unlock()

		acc.mu.Lock()
		acc.sweepRingLocked(nowMs())
		frames := acc.ringAfterLocked(after)
		head := acc.cursor
		first := head + 1
		if len(acc.ring) > 0 {
			first = acc.ring[0].cursor
		}
		acc.mu.Unlock()
		for _, f := range frames {
			if !deliver(c, f) {
				c.teardown()
				return
			}
		}
		if !deliver(c, mustJSON(map[string]any{"type": "fetch_done", "after": after, "head": head, "first": first})) {
			c.teardown()
			return
		}
	}
}

// handleCtl stores and forwards control messages (devices' signed announce / rekey). The relay
// cannot read the group key, but it checks signatures and it ORDERS rotations:
//   - an id is bound to the key of its first stored announce; every later message from that id
//     must verify under it (otherwise anyone holding the token could overwrite a device's
//     announce or claim its rotations);
//   - ★ one rotation per epoch per account, only from a current member, never from a removed
//     device — the role of the delivery service in MLS (RFC 9420). Without an ordering point, a
//     device that missed a rotation cannot tell the real one from one a removed device forged
//     with the old key (three client-side designs failed review on exactly that, 2026-10-24);
//   - anything a removed device sends is refused.
//
// repost = a device re-sends a message signed by ANOTHER device (the current rotation and its
// author's announce), so a restarted relay gets its ordering state back from whoever connects.
// The sender of a rekey (not a repost) gets ctl_result: the author adopts its rotation only on ok.
func (h *hub) handleCtl(acc *account, c *conn, accName string, raw json.RawMessage, repost bool) {
	var meta struct {
		Kind string `json:"kind"`
		From string `json:"from"`
		Body string `json:"body"`
		Sig  string `json:"sig"`
	}
	if len(raw) == 0 || len(raw) > maxCtlFrameBytes || json.Unmarshal(raw, &meta) != nil {
		return
	}
	denied := func(why string) {
		if meta.Kind == "rekey" && !repost {
			deliver(c, mustJSON(map[string]any{"type": "ctl_result", "kind": meta.Kind, "ok": false, "reason": why}))
			return
		}
		deliver(c, mustJSON(map[string]any{"type": "error", "message": "ctl denied: " + why}))
	}
	if meta.Kind != "announce" && meta.Kind != "rekey" {
		denied("kind")
		return
	}
	if !repost && !c.owns(meta.From) {
		denied("sender")
		return
	}
	var ann struct {
		DeviceID string `json:"device_id"`
		EdPub    string `json:"ed_pub"`
	}
	var rot struct {
		EpochNew uint32   `json:"epoch_new"`
		Members  []string `json:"members"`
		Removed  []string `json:"removed"`
	}
	if meta.Kind == "announce" && (json.Unmarshal([]byte(meta.Body), &ann) != nil || ann.DeviceID != meta.From) {
		denied("announce")
		return
	}
	if meta.Kind == "rekey" && (json.Unmarshal([]byte(meta.Body), &rot) != nil || rot.EpochNew == 0) {
		denied("rotation")
		return
	}
	acc.mu.Lock()
	defer acc.mu.Unlock()
	if acc.rotRemoved[meta.From] || (!repost && acc.rotRemoved[c.deviceID]) {
		denied("removed")
		return
	}
	bound, known := acc.ctlKeys[meta.From]
	switch {
	case known && !verifyCtl(bound, meta.Kind, meta.From, meta.Body, meta.Sig):
		denied("signature")
		return
	case !known && (meta.Kind != "announce" || !verifyCtl(ann.EdPub, meta.Kind, meta.From, meta.Body, meta.Sig)):
		denied("unknown signer")
		return
	}
	key := meta.Kind + "/" + meta.From
	if meta.Kind == "rekey" {
		key = "rekey" // the account's current rotation: exactly one
		if cur, ok := acc.ctl[key]; ok && string(cur.raw) == string(raw) {
			cur.ms = nowMs() // the same rotation re-posted: keep its place in the order
			acc.ctl[key] = cur
			if !repost {
				deliver(c, mustJSON(map[string]any{"type": "ctl_result", "kind": "rekey", "ok": true, "epoch": rot.EpochNew}))
			}
			return
		}
		if acc.rotEpoch != 0 && rot.EpochNew != acc.rotEpoch+1 {
			denied(fmt.Sprintf("epoch %d is not the next one (current %d)", rot.EpochNew, acc.rotEpoch))
			return
		}
		if acc.rotMembers != nil && !acc.rotMembers[meta.From] {
			denied("author is not a member")
			return
		}
	} else if _, exists := acc.ctl[key]; !exists && !known && len(acc.ctl) >= maxCtlEntriesPerAccount {
		// The quota limits NEW ids only: a known device can always replace its own announce.
		deliver(c, mustJSON(map[string]any{"type": "error", "message": "ctl quota exceeded"}))
		return
	}
	if !known {
		acc.ctlKeys[meta.From] = ann.EdPub
	}
	if meta.Kind == "rekey" {
		acc.rotEpoch = rot.EpochNew
		acc.rotMembers = map[string]bool{}
		for _, m := range rot.Members {
			acc.rotMembers[m] = true
		}
		for _, r := range rot.Removed {
			acc.rotRemoved[r] = true
			delete(acc.ctl, "announce/"+r) // no longer replayed to anyone
		}
	}
	acc.ctlSeq++
	frame := mustJSON(map[string]any{"type": "ctl", "seq": acc.ctlSeq, "ctl": raw})
	acc.ctl[key] = ctlEntry{frame: frame, raw: append(json.RawMessage(nil), raw...), ms: nowMs(), seq: acc.ctlSeq}
	if meta.Kind == "rekey" && !repost {
		deliver(c, mustJSON(map[string]any{"type": "ctl_result", "kind": "rekey", "ok": true, "epoch": rot.EpochNew}))
	}
	// Forward now, under acc.mu, without blocking: every peer gets control messages in arrival
	// order. A peer whose queue is full is torn down; the stored message replays on reconnect.
	for cc := range acc.conns {
		if cc != c && cc.proto >= protoReliable && !cc.enqueue(outMsg{data: frame}, 0) {
			log.Printf("ctl DROPPED kind=%s device=%s (conn torn down)", meta.Kind, cc.deviceID)
			cc.teardown()
		}
	}
	log.Printf("ctl account=%s kind=%s from=%s repost=%v len=%d", accName, meta.Kind, meta.From, repost, len(raw))
}

// handleClipChunk stores and forwards one clip_chunk frame. Forwarded lossily (a receiver that
// misses chunks asks with clip_fetch) and only to protocol-2 peers: an older client would read
// the frame as a stash chunk.
func (h *hub) handleClipChunk(acc *account, sender *conn, accName string, frame []byte) {
	if len(frame) < stashChunkHdrLen || len(frame) > stashChunkMaxFrame {
		return
	}
	id := hex.EncodeToString(frame[1:17])
	seq := binary.BigEndian.Uint32(frame[17:21])
	total := binary.BigEndian.Uint32(frame[21:25])
	origin := hex.EncodeToString(frame[25:41])
	if total == 0 || seq >= total || total > clipChunkMaxTotal {
		return
	}
	if !sender.owns(origin) {
		deliver(sender, mustJSON(map[string]any{"type": "error", "message": "clip_chunk denied: origin mismatch"}))
		return
	}
	buf := make([]byte, len(frame))
	copy(buf, frame)
	if reject := acc.storeClipChunk(id, seq, total, buf, sender); reject != rejectNone {
		log.Printf("clip_chunk rejected account=%s id=%s seq=%d/%d reason=%d", accName, id, seq, total, reject)
		return
	}
	acc.mu.Lock()
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		if cc != sender && cc.proto >= protoReliable {
			conns = append(conns, cc)
		}
	}
	acc.mu.Unlock()
	if seq == 0 || seq == total-1 {
		log.Printf("clip_chunk account=%s id=%s seq=%d/%d len=%d", accName, id, seq, total, len(frame))
	}
	for _, cc := range conns {
		deliverLossyBin(cc, buf)
	}
}

// handleClipFetch queues a clip_fetch; one goroutine per conn serves them in order. Never
// dropped silently: a full queue answers clip_busy so the client retries without spending an
// attempt.
func (h *hub) handleClipFetch(acc *account, c *conn, id string) {
	if len(id) != 32 || !validHelloField(id) {
		return
	}
	c.reqMu.Lock()
	for _, q := range c.clipQ {
		if q == id {
			c.reqMu.Unlock()
			return
		}
	}
	if len(c.clipQ) >= maxClipSetsPerAccount {
		c.reqMu.Unlock()
		deliver(c, mustJSON(map[string]any{"type": "clip_busy", "id": id}))
		return
	}
	c.clipQ = append(c.clipQ, id)
	start := !c.clipRunning
	c.clipRunning = true
	c.reqMu.Unlock()
	if start {
		go h.serveClipFetches(acc, c)
	}
}

// serveClipFetches re-sends every chunk the relay holds for each queued clip set, reliably. A set
// the relay no longer has is answered with clip_gone so the client stops waiting at once. A
// frame that cannot be queued tears the conn down.
func (h *hub) serveClipFetches(acc *account, c *conn) {
	for {
		c.reqMu.Lock()
		if len(c.clipQ) == 0 {
			c.clipRunning = false
			c.reqMu.Unlock()
			return
		}
		id := c.clipQ[0]
		c.clipQ = c.clipQ[1:]
		c.reqMu.Unlock()

		acc.mu.Lock()
		var parts [][]byte
		if cs := acc.clipSets[id]; cs != nil {
			parts = append(parts, cs.parts...)
		}
		acc.mu.Unlock()
		if parts == nil {
			if !deliver(c, mustJSON(map[string]any{"type": "clip_gone", "id": id})) {
				c.teardown()
				return
			}
			continue
		}
		for _, p := range parts {
			if p != nil && !deliverBin(c, p) {
				c.teardown()
				return
			}
		}
	}
}

// errStashQuotaFrame is the shared reject frame for every stash quota breach: the client
// gets a protocol-level error and stays connected — a quota is not a protocol violation.
var errStashQuotaFrame = mustJSON(map[string]any{"type": "error", "message": "stash quota exceeded"})

func (h *hub) handleStashAdd(acc *account, c *conn, accName string, itemRaw json.RawMessage) {
	var meta struct {
		Id     string `json:"id"`
		Ct     string `json:"ct"`
		Origin string `json:"origin"`
	}
	if err := json.Unmarshal(itemRaw, &meta); err != nil || meta.Id == "" {
		return
	}
	// The wire origin must match the connection's hello identity — otherwise a room member
	// could plant items under someone else's name (or rewrite THEIR item to steal ownership).
	if meta.Origin == "" || !c.owns(meta.Origin) {
		deliver(c, mustJSON(map[string]any{"type": "error", "message": "stash_add denied: origin mismatch"}))
		return
	}
	if len(itemRaw) > maxStashItemBytes {
		deliver(c, errStashQuotaFrame)
		return
	}
	frame := mustJSON(map[string]any{"type": "stash_item", "item": itemRaw})
	acc.mu.Lock()
	old, exists := acc.stash[meta.Id]
	// A replace is only allowed by the CURRENT owner (or for a legacy item with no recorded
	// owner) — otherwise overwrite becomes an ownership-takeover primitive.
	if exists {
		if cur := acc.stashOrigin[meta.Id]; cur != "" && !c.owns(cur) {
			acc.mu.Unlock()
			deliver(c, mustJSON(map[string]any{"type": "error", "message": "stash_add denied: not item owner"}))
			return
		}
	}
	// Cross-namespace collision: a chunk-set with this id (ANY owner) blocks a whole-item
	// stash with the same id — the two namespaces have independent lifecycles, and sharing
	// an id (even same-owner) makes delete/replay semantics inconsistent.
	if _, taken := acc.chunkItems[meta.Id]; taken {
		acc.mu.Unlock()
		deliver(c, mustJSON(map[string]any{"type": "error", "message": "stash_add denied: id in use by chunked stash"}))
		return
	}
	if !exists && len(acc.stash) >= maxStashItemsPerAccount {
		acc.mu.Unlock()
		deliver(c, errStashQuotaFrame)
		return
	}
	newBytes := acc.stashBytes - len(old) + len(itemRaw)
	if newBytes > maxStashBytesPerAccount {
		acc.mu.Unlock()
		deliver(c, errStashQuotaFrame)
		return
	}
	acc.stash[meta.Id] = itemRaw
	acc.stashBytes = newBytes
	// Ownership comes from the CONNECTION identity (validated above), not the self-asserted
	// wire field. Still only an anti-fat-finger / bar-raising check inside the account trust
	// domain — device_id itself is declared in hello with no proof.
	acc.stashOrigin[meta.Id] = c.deviceID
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
		Id     string `json:"id"`
		Seq    uint32 `json:"seq"`
		Total  uint32 `json:"total"`
		Ct     string `json:"ct"`
		Origin string `json:"origin"`
	}
	if err := json.Unmarshal(itemRaw, &meta); err != nil || meta.Id == "" || meta.Total == 0 || meta.Total > stashChunkMaxTotal || meta.Seq >= meta.Total || len(itemRaw) > stashChunkMaxJSONFrame {
		return
	}
	// Origin must ride the envelope AND match the connection identity (same bar as the v2
	// binary header). The daemon has always sent it, so this costs no compatibility.
	if meta.Origin == "" || !sender.owns(meta.Origin) {
		deliver(sender, mustJSON(map[string]any{"type": "error", "message": "stash_chunk denied: origin mismatch"}))
		return
	}
	// itemRaw is a sub-slice of the reused read buffer; copy before storing/forwarding.
	buf := make([]byte, len(itemRaw))
	copy(buf, itemRaw)
	complete, reject, evicted := acc.storeChunk(meta.Id, meta.Seq, meta.Total, false, buf, sender)
	h.notifyStashRemoved(acc, evicted)
	if reject != rejectNone {
		deliver(sender, reject.frame()) // honest reason: retriable quota vs protocol/ownership error
		return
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
	origin := hex.EncodeToString(frame[25:41])
	if total == 0 || seq >= total {
		return // malformed header — nothing meaningful to report back
	}
	if total > stashChunkMaxTotal {
		// Silently dropping this used to make an oversize item look like a black hole: the
		// sender streamed every chunk and then sat on "上传中" until its idle deadline with no
		// idea why. Answer once (on the first chunk, so a 400-chunk item doesn't generate 400
		// error frames) — the sender's log then names the real reason immediately.
		if seq == 0 {
			deliver(sender, mustJSON(map[string]any{
				"type":    "error",
				"message": fmt.Sprintf("stash_chunk rejected: item too large (%d chunks, max %d)", total, stashChunkMaxTotal),
			}))
		}
		return
	}
	// The header origin travels inside the AEAD AAD (tamper-proof end-to-end), and it must
	// match the connection identity — otherwise a room member could upload under someone
	// else's id (slot-squatting) or name.
	if !sender.owns(origin) {
		deliver(sender, mustJSON(map[string]any{"type": "error", "message": "stash_chunk denied: origin mismatch"}))
		return
	}
	// The gorilla read slice is only valid until the next ReadMessage; copy before we hand it
	// to the async writer goroutines / store it for snapshot replay.
	buf := make([]byte, len(frame))
	copy(buf, frame)
	complete, reject, evicted := acc.storeChunk(id, seq, total, true, buf, sender)
	h.notifyStashRemoved(acc, evicted)
	if reject != rejectNone {
		deliver(sender, reject.frame()) // honest reason: retriable quota vs protocol/ownership error
		return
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

func (h *hub) handleStashDel(acc *account, c *conn, accName string, id string) {
	if id == "" {
		return
	}
	frame := mustJSON(map[string]any{"type": "stash_removed", "id": id})
	acc.mu.Lock()
	// Ownership is checked PER NAMESPACE, independently: with a same-id entry in both
	// (a legacy-only state — writes now prevent it) the caller deletes what THEY own and
	// is told about the part they don't, instead of an all-or-nothing deadlock.
	denied := false
	deleted := false
	if old, ok := acc.stash[id]; ok {
		if origin := acc.stashOrigin[id]; origin != "" && !c.owns(origin) {
			denied = true
		} else {
			acc.stashBytes -= len(old)
			delete(acc.stash, id)
			delete(acc.stashOrigin, id)
			deleted = true
		}
	}
	if _, ok := acc.chunkItems[id]; ok {
		if owner := acc.chunkOwner[id]; owner != "" && !c.owns(owner) {
			denied = true
		} else {
			acc.evictChunkSetLocked(id)
			deleted = true
		}
	}
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		conns = append(conns, cc)
	}
	acc.mu.Unlock()
	if denied {
		msg := "stash_del denied: not item owner"
		if deleted {
			msg += " (own-namespace entries removed)"
		}
		deliver(c, mustJSON(map[string]any{"type": "error", "message": msg}))
	}
	if !denied {
		// Complete removal (or legacy idempotent no-op): tell the room. A PARTIAL delete
		// (one namespace denied) must NOT broadcast a global stash_removed — clients drop
		// BOTH namespaces' state for the id (stash entry AND chunk reassembly), which would
		// hide the side the relay still holds. The broadcast is RELIABLE (bounded wait):
		// the DELETER relies on this echo as the delivery confirmation for its tombstone —
		// a lossy echo would make it retry (or give up) while the delete actually landed.
		log.Printf("stash_del account=%s id=%s", accName, id)
		for _, cc := range conns {
			if !deliver(cc, frame) {
				log.Printf("stash_removed (user del) DROPPED id=%s device=%s", id, cc.deviceID)
			}
		}
	}
}

// notifyStashRemoved tells the room about chunk-set ids the relay itself evicted (quota or
// TTL), so clients drop the item instead of waiting forever for an ACK / download that will
// never complete. Caller must NOT hold acc.mu.
func (h *hub) notifyStashRemoved(acc *account, ids []string) {
	if len(ids) == 0 {
		return
	}
	acc.mu.Lock()
	conns := make([]*conn, 0, len(acc.conns))
	for cc := range acc.conns {
		conns = append(conns, cc)
	}
	acc.mu.Unlock()
	for _, id := range ids {
		frame := mustJSON(map[string]any{"type": "stash_removed", "id": id})
		for _, cc := range conns {
			// Removals are delivered RELIABLY (bounded wait), never lossy: the client's stash
			// only ever shrinks on stash_removed, so a dropped one strands the item forever.
			// A failure is at least LOUD (the client's next join replay re-fetches anyway).
			if !deliver(cc, frame) {
				log.Printf("stash_removed notification DROPPED id=%s device=%s", id, cc.deviceID)
			}
		}
	}
}

// ---------- pairing rendezvous (pre-auth, content-confidential mailbox) ----------
//
// Fresh devices have no account/group_key yet, so pairing runs on a SEPARATE pre-auth
// endpoint (/pair) that only shuttles OPAQUE handshake payloads between the two parties
// sharing a nameplate. The relay never sees the pairing secret (the out-of-band short code)
// nor the transferred config (X25519-handshake-encrypted, readable only by the guest).
// Guarded by a short idle deadline (pair_open/join must arrive within pairIdleWait, then the
// 2-min pairTTL budget starts), global + per-IP mailbox caps, and a tiny read limit. Reuses
// the proven `conn`/`deliver` done-channel pattern (never close send).
const (
	pairTTL = 2 * time.Minute
	// A /pair conn must declare its intent (pair_open / pair_join) within this window;
	// only then does the full pairTTL budget start. Pre-auth squatting costs 10s, not 2min.
	pairIdleWait = 10 * time.Second
	maxMailboxes = 4096
	// Per-IP mailbox quota: the global cap alone let one source exhaust all 4096 boxes and
	// DoS pairing for everyone; 8 concurrent pairings per IP is far above legit use.
	maxMailboxesPerIP = 8
	pairReadLimit     = 64 * 1024
	nameplateLen      = 5
	// unambiguous alphabet (no 0/O/1/I/L) so a code survives being read aloud / retyped.
	nameplateAlphabet = "ABCDEFGHJKMNPQRSTUVWXYZ23456789"
)

type mailbox struct {
	host  *conn
	guest *conn
	ip    string // opener's source IP, for the per-IP quota (charged on open, refunded on close)
}

type pairHub struct {
	mu         sync.Mutex
	boxes      map[string]*mailbox
	boxesPerIP map[string]int
}

func newPairHub() *pairHub {
	return &pairHub{boxes: map[string]*mailbox{}, boxesPerIP: map[string]int{}}
}

// Cryptographically-random nameplate — unpredictable so an attacker can't pre-join active
// mailboxes to block a pairing. Caller holds ph.mu; retries on the astronomically rare clash.
// Rejection sampling (not int(b)%31): the naive modulo biases the first 8 alphabet entries
// (256 = 8*31+8), matching the daemon's gen_secret discipline.
func (ph *pairHub) allocNameplate() string {
	buf := make([]byte, nameplateLen)
	for try := 0; try < 50; try++ {
		if _, err := rand.Read(buf); err != nil {
			return ""
		}
		np := make([]byte, nameplateLen)
		ok := true
		for i, b := range buf {
			if int(b) >= 256-256%len(nameplateAlphabet) { // reject the biased tail (248..255)
				ok = false
				break
			}
			np[i] = nameplateAlphabet[int(b)%len(nameplateAlphabet)]
		}
		if !ok {
			continue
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
	// Idle deadline: the conn must pair_open / pair_join within pairIdleWait; only after
	// that does the full pairTTL budget start (extended below on open/join).
	_ = ws.SetReadDeadline(time.Now().Add(pairIdleWait))
	_ = ws.SetWriteDeadline(time.Now().Add(pairIdleWait))

	c := &conn{ws: ws, send: make(chan outMsg, 8), done: make(chan struct{}), writerDone: make(chan struct{}), ip: remoteIP(r)}
	// writer goroutine (single writer). Same discipline as /ws: fresh write deadline per
	// frame, and on error close + teardown so the reader and deliverers wake up.
	go func() {
		defer close(c.writerDone)
		for {
			select {
			case msg := <-c.send:
				mt := websocket.TextMessage
				if msg.binary {
					mt = websocket.BinaryMessage
				}
				_ = ws.SetWriteDeadline(time.Now().Add(writeWait))
				if err := ws.WriteMessage(mt, msg.data); err != nil {
					_ = ws.Close()
					c.teardown()
					return
				}
				c.queueRelease(len(msg.data))
			case <-c.done:
				drainQueued(c, ws) // flush any terminal error frame before giving up
				return
			}
		}
	}()

	var myNameplate string
	var iAmHost bool
	defer func() {
		c.teardown() // never close(c.send)
		c.waitWriter()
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
			// refund the opener's per-IP quota
			if n := ph.boxesPerIP[mb.ip]; n <= 1 {
				delete(ph.boxesPerIP, mb.ip)
			} else {
				ph.boxesPerIP[mb.ip] = n - 1
			}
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
			if len(ph.boxes) >= maxMailboxes || ph.boxesPerIP[c.ip] >= maxMailboxesPerIP {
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
			ph.boxes[np] = &mailbox{host: c, ip: c.ip}
			ph.boxesPerIP[c.ip]++
			ph.mu.Unlock()
			myNameplate = np
			iAmHost = true
			_ = ws.SetReadDeadline(time.Now().Add(pairTTL)) // full pairing budget from here
			if !deliver(c, mustJSON(map[string]any{"type": "pair_opened", "nameplate": np})) {
				log.Printf("pair_opened FAILED to queue ip=%s (mailbox dies at TTL)", c.ip)
			}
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
			_ = ws.SetReadDeadline(time.Now().Add(pairTTL)) // full pairing budget from here
			if !deliver(host, mustJSON(map[string]any{"type": "pair_joined"})) {
				log.Printf("pair_joined FAILED to queue for host nameplate=%s", m.Nameplate)
			}
			if !deliver(c, mustJSON(map[string]any{"type": "pair_joined"})) {
				log.Printf("pair_joined FAILED to queue for guest nameplate=%s", m.Nameplate)
			}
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
				// pair_msg carries the PAKE handshake + sealed config: a dropped frame hangs
				// the whole pairing — log it AND tell the sender (it can surface an error
				// instead of the user staring at a silent 2-minute timeout).
				if !deliver(other, mustJSON(map[string]any{"type": "pair_msg", "payload": m.Payload})) {
					log.Printf("pair_msg FAILED to queue nameplate=%s host=%v", myNameplate, iAmHost)
					deliver(c, mustJSON(map[string]any{"type": "error", "message": "pair delivery failed; please retry"}))
				}
			}
		case "pair_close":
			return
		}
	}
}

func main() {
	addr := flag.String("addr", "127.0.0.1:9099", "listen address")
	token := flag.String("token", "", "shared device token (REQUIRED — the only room credential)")
	flag.Parse()
	// Deliberate breaking change: the relay is Internet-facing and the token is the only
	// auth, so booting without an explicit real token is a fatal misconfiguration.
	if err := checkTokenFlag(*token); err != nil {
		log.Fatalf("refusing to start: %v", err)
	}

	h := newHub(*token)
	ph := newPairHub()
	// Background expiry sweeper: expired chunk sets become unreachable WITHOUT waiting for
	// traffic on the room (a quiet room would otherwise hold/replay stale state forever).
	go func() {
		t := time.NewTicker(sweepInterval)
		defer t.Stop()
		for range t.C {
			h.sweepAll()
		}
	}()
	mux := http.NewServeMux()
	mux.HandleFunc("/ws", h.serve)
	mux.HandleFunc("/pair", ph.servePair)
	srv := &http.Server{
		Addr:    *addr,
		Handler: mux,
		// Slowloris guard on the HTTP upgrade request itself (pre-hijack).
		ReadHeaderTimeout: 10 * time.Second,
		IdleTimeout:       120 * time.Second,
		// Hijacked WS conns are exempt: gorilla's Upgrade clears the server-set deadlines
		// and the relay manages per-frame write deadlines (writeWait) itself. This only
		// bounds non-upgraded HTTP responses (e.g. the 429 rejection).
		WriteTimeout: 30 * time.Second,
	}
	log.Printf("clipsync-relay listening on %s (content-confidential)", *addr)
	if err := srv.ListenAndServe(); err != nil {
		log.Fatal(err)
	}
}
