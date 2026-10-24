package main

import (
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"strconv"
	"strings"
	"testing"
	"time"
)

// testOrigin is the device identity every binary chunk frame carries and every test conn
// presents by default (the relay now rejects chunks whose wire origin != conn deviceID).
var testOrigin = [16]byte{0xAB}

func testOriginHex() string { return hex.EncodeToString(testOrigin[:]) }

// build a v2 binary stash-chunk frame with the shared test origin and a ctLen-byte ct.
func testChunkFrame(id [16]byte, seq, total uint32, ctLen int) []byte {
	f := make([]byte, stashChunkHdrLen+ctLen)
	f[0] = stashChunkBinVer
	copy(f[1:17], id[:])
	binary.BigEndian.PutUint32(f[17:21], seq)
	binary.BigEndian.PutUint32(f[21:25], total)
	copy(f[25:41], testOrigin[:])
	return f
}

func newTestConn(capacity int) *conn {
	return &conn{send: make(chan outMsg, capacity), done: make(chan struct{}), deviceID: testOriginHex()}
}

// Malformed binary frames must be dropped (no panic, no storage); a valid final chunk is stored
// and the sender gets a text stash_ack. This pins the relay's hand-rolled byte-offset parsing.
func TestHandleStashChunkBinary_EdgeCases(t *testing.T) {
	h := newHub("")
	acc := h.account("acct")
	sender := newTestConn(64)
	acc.conns[sender] = true

	len64 := make([]byte, 64) // one byte short of the 65-byte header
	len64[0] = stashChunkBinVer
	wrongVer := testChunkFrame([16]byte{}, 0, 1, 4)
	wrongVer[0] = 9
	malformed := [][]byte{
		nil,                                 // nil
		{},                                  // empty
		len64,                               // too short (valid ver, still < 65)
		wrongVer,                            // wrong version byte
		testChunkFrame([16]byte{}, 0, 0, 4), // total == 0
		testChunkFrame([16]byte{}, 1, 1, 4), // seq >= total
		testChunkFrame([16]byte{}, 5, 3, 4), // seq >= total
		testChunkFrame([16]byte{}, 0, 1, stashChunkMaxFrame),   // oversized frame (DoS cap)
		testChunkFrame([16]byte{}, 0, stashChunkMaxTotal+1, 4), // total over cap (DoS)
	}
	for i, f := range malformed {
		h.handleStashChunkBinary(acc, sender, "acct", f) // must not panic
		if len(acc.chunkItems) != 0 {
			t.Fatalf("malformed frame %d must not be stored", i)
		}
	}

	// a valid single-chunk item (seq 0 / total 1): stored + sender receives a TEXT stash_ack.
	id := [16]byte{9, 9, 9}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(id, 0, 1, 8))
	idHex := hex.EncodeToString(id[:])
	if cs := acc.chunkItems[idHex]; cs == nil || cs.have != 1 {
		t.Fatalf("valid chunk must be stored once")
	}
	select {
	case m := <-sender.send:
		if m.binary {
			t.Fatalf("stash_ack must be a TEXT frame, got binary")
		}
	default:
		t.Fatalf("sender should have received a stash_ack")
	}
}

// #2: the sender is ACKed only when EVERY unique seq has arrived. A partial upload, or a
// duplicated last chunk with a hole, must NOT confirm the item as synced.
func TestHandleStashChunkBinary_AckOnlyWhenComplete(t *testing.T) {
	h := newHub("")
	acc := h.account("acct")
	sender := newTestConn(64)
	acc.conns[sender] = true
	id := [16]byte{7}

	// only seq 1 of 2 (the "last" chunk) — historically enough to fake an ACK; must NOT now.
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(id, 1, 2, 8))
	select {
	case <-sender.send:
		t.Fatalf("must NOT ACK with seq 0 still missing")
	default:
	}
	// a duplicate of seq 1 still leaves seq 0 missing — still no ACK.
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(id, 1, 2, 8))
	select {
	case <-sender.send:
		t.Fatalf("duplicate last chunk must NOT fake completeness")
	default:
	}
	// now seq 0 arrives -> complete -> ACK.
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(id, 0, 2, 8))
	select {
	case <-sender.send:
	default:
		t.Fatalf("must ACK once every unique seq is present")
	}
}

// The idle TTL evicts only INCOMPLETE (abandoned) sets. A COMPLETE set is the stored stash
// item and must survive until an explicit stash_del, or a device reconnecting after the TTL
// would silently miss the file.
func TestChunkSet_TTLEvictsOnlyIncomplete(t *testing.T) {
	h := newHub("")
	acc := h.account("acct")
	sender := newTestConn(64)

	done := [16]byte{1}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(done, 0, 1, 8)) // complete (1/1)
	doneHex := hex.EncodeToString(done[:])
	part := [16]byte{2}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(part, 0, 2, 8)) // incomplete (1/2)
	partHex := hex.EncodeToString(part[:])

	// age both sets past the idle TTL, then trigger a sweep via another chunk store
	acc.mu.Lock()
	acc.chunkItems[doneHex].lastMs -= chunkSetTTLMs + 1000
	acc.chunkItems[partHex].lastMs -= chunkSetTTLMs + 1000
	acc.mu.Unlock()
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame([16]byte{9}, 0, 1, 8))

	acc.mu.Lock()
	defer acc.mu.Unlock()
	if acc.chunkItems[doneHex] == nil {
		t.Fatalf("a COMPLETE set must survive the idle TTL")
	}
	if acc.chunkItems[partHex] != nil {
		t.Fatalf("an INCOMPLETE stale set must be evicted")
	}
}

// The root cause of the "6-minute upload": a slow/stuck consumer must NOT block the uploader.
// A consumer whose send buffer is full is skipped (lossy), the chunk is still stored, and the
// sender still gets its ack — so the upload runs at the sender's speed, not the slowest device's.
func TestHandleStashChunkBinary_StuckConsumerDoesNotBlockUpload(t *testing.T) {
	h := newHub("")
	acc := h.account("acct")
	sender := newTestConn(64)
	stuck := &conn{send: make(chan outMsg, 1), done: make(chan struct{})}
	stuck.send <- outMsg{} // fill its buffer; nothing ever drains it
	acc.conns[sender] = true
	acc.conns[stuck] = true

	start := time.Now()
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame([16]byte{5}, 0, 1, 8))
	if elapsed := time.Since(start); elapsed > time.Second {
		t.Fatalf("a stuck consumer must NOT block the upload; took %v", elapsed)
	}
	select {
	case m := <-sender.send:
		if m.binary {
			t.Fatalf("stash_ack must be a text frame")
		}
	default:
		t.Fatalf("sender must still get its stash_ack despite the stuck consumer")
	}
}

// A valid chunk is forwarded to OTHER conns (no_echo) as a BINARY frame, byte-identical.
func TestHandleStashChunkBinary_ForwardsBinaryNoEcho(t *testing.T) {
	h := newHub("")
	acc := h.account("acct")
	sender := newTestConn(64)
	receiver := newTestConn(64)
	acc.conns[sender] = true
	acc.conns[receiver] = true

	frame := testChunkFrame([16]byte{1, 2, 3}, 0, 2, 16) // not the final chunk (no ack)
	h.handleStashChunkBinary(acc, sender, "acct", frame)

	select {
	case m := <-receiver.send:
		if !m.binary {
			t.Fatalf("forwarded stash chunk must be a BINARY frame")
		}
		if string(m.data) != string(frame) {
			t.Fatalf("forwarded frame must be byte-identical to the received one")
		}
	default:
		t.Fatalf("receiver should have gotten the forwarded chunk")
	}
	// no_echo: the sender must NOT receive its own chunk back
	select {
	case <-sender.send:
		t.Fatalf("sender must not receive its own chunk (no_echo)")
	default:
	}
}

// drain empties a test conn's send buffer without blocking (frames queued by broadcasts).
func drain(c *conn) {
	for {
		select {
		case <-c.send:
		default:
			return
		}
	}
}

// readOne pops exactly one queued frame or fails.
func readOne(t *testing.T, c *conn) outMsg {
	t.Helper()
	select {
	case m := <-c.send:
		return m
	default:
		t.Fatalf("expected a queued frame")
		return outMsg{}
	}
}

// stash quota (count): the (N+1)-th DISTINCT item id is rejected with a protocol error
// frame; the conn stays usable and nothing is stored.
func TestHandleStashAdd_QuotaItemCount(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	sender := newTestConn(maxStashItemsPerAccount + 64)
	sender.deviceID = "devA"
	acc.conns[sender] = true

	for i := 0; i < maxStashItemsPerAccount; i++ {
		item := json.RawMessage(`{"id":"item-` + strconv.Itoa(i) + `","ct":"qq","origin":"devA"}`)
		h.handleStashAdd(acc, sender, "acct", item)
	}
	if len(acc.stash) != maxStashItemsPerAccount {
		t.Fatalf("expected %d stored items, got %d", maxStashItemsPerAccount, len(acc.stash))
	}
	drain(sender)

	h.handleStashAdd(acc, sender, "acct", json.RawMessage(`{"id":"one-too-many","ct":"qq","origin":"devA"}`))
	if len(acc.stash) != maxStashItemsPerAccount {
		t.Fatalf("over-quota item must not be stored")
	}
	if _, ok := acc.stash["one-too-many"]; ok {
		t.Fatalf("over-quota item id must not enter the stash map")
	}
	if m := readOne(t, sender); !strings.Contains(string(m.data), "stash quota exceeded") {
		t.Fatalf("client must be told the stash is full, got %q", m.data)
	}
}

// stash quota (bytes): an add that would push the aggregate over maxStashBytesPerAccount
// is rejected; replacing an existing id with a smaller payload is still allowed.
func TestHandleStashAdd_QuotaBytes(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	sender := newTestConn(64)
	sender.deviceID = "devA"
	acc.conns[sender] = true

	// Seed the accounting near the cap without allocating 512MiB in the test.
	acc.stashBytes = maxStashBytesPerAccount - 8

	h.handleStashAdd(acc, sender, "acct", json.RawMessage(`{"id":"over","ct":"0123456789abcdef","origin":"devA"}`))
	if _, ok := acc.stash["over"]; ok {
		t.Fatalf("item pushing aggregate bytes over the cap must be rejected")
	}
	if m := readOne(t, sender); !strings.Contains(string(m.data), "stash quota exceeded") {
		t.Fatalf("client must be told the stash is full, got %q", m.data)
	}

	// A replace that SHRINKS the footprint fits under the cap and must succeed.
	acc.stash["keep"] = json.RawMessage(strings.Repeat("y", 200))
	acc.stashBytes = maxStashBytesPerAccount
	h.handleStashAdd(acc, sender, "acct", json.RawMessage(`{"id":"keep","ct":"qq","origin":"devA"}`))
	if got := string(acc.stash["keep"]); !strings.Contains(got, `"ct":"qq"`) {
		t.Fatalf("a replace that shrinks the footprint must be stored, got %q", got)
	}
}

// account GC: a room with no conns AND no inbox content is unlinked from the hub; a room
// holding stash items (the cross-disconnect inbox) or with live conns must survive.
func TestAccountGC(t *testing.T) {
	h := newHub("t")

	// empty after the last conn leaves -> collected
	acc := h.account("gc-empty")
	c := newTestConn(1)
	acc.conns[c] = true
	delete(acc.conns, c)
	h.maybeGC("gc-empty", acc)
	if _, ok := h.accounts["gc-empty"]; ok {
		t.Fatalf("a fully-empty account must be garbage-collected")
	}
	if !acc.dead {
		t.Fatalf("a GC'd account must be marked dead so racing joiners re-fetch")
	}

	// stash inbox present with zero conns -> retained
	acc2 := h.account("gc-stash")
	acc2.stash["k"] = json.RawMessage(`{"id":"k"}`)
	h.maybeGC("gc-stash", acc2)
	if h.accounts["gc-stash"] != acc2 || acc2.dead {
		t.Fatalf("an account with a stash inbox must survive having zero connections")
	}

	// live conn present -> retained even with an empty inbox
	acc3 := h.account("gc-live")
	acc3.conns[newTestConn(1)] = true
	h.maybeGC("gc-live", acc3)
	if h.accounts["gc-live"] != acc3 || acc3.dead {
		t.Fatalf("an account with a live conn must not be collected")
	}
}

// stash_del ownership: an item recorded with origin devA cannot be deleted by devB
// (rejected with an error frame, item stays); the origin device can delete it, and the
// deletion broadcasts stash_removed as before.
func TestHandleStashDel_OriginEnforced(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	owner := newTestConn(64)
	owner.deviceID = "devA"
	other := newTestConn(64)
	other.deviceID = "devB"
	acc.conns[owner] = true
	acc.conns[other] = true

	h.handleStashAdd(acc, owner, "acct", json.RawMessage(`{"id":"i1","ct":"xx","origin":"devA"}`))
	drain(owner)
	drain(other)

	// non-origin delete: rejected, item retained
	h.handleStashDel(acc, other, "acct", "i1")
	if _, ok := acc.stash["i1"]; !ok {
		t.Fatalf("a non-origin stash_del must not remove the item")
	}
	if m := readOne(t, other); !strings.Contains(string(m.data), "not item owner") {
		t.Fatalf("the non-origin deleter must get an error, got %q", m.data)
	}
	select {
	case m := <-owner.send:
		t.Fatalf("no stash_removed broadcast may happen for a rejected delete, got %q", m.data)
	default:
	}

	// origin delete: allowed, item + origin record + byte accounting cleaned up
	h.handleStashDel(acc, owner, "acct", "i1")
	if _, ok := acc.stash["i1"]; ok {
		t.Fatalf("the origin device must be able to delete its own item")
	}
	if _, ok := acc.stashOrigin["i1"]; ok {
		t.Fatalf("the origin record must be removed with the item")
	}
	if acc.stashBytes != 0 {
		t.Fatalf("byte accounting must drop to 0 after deleting the only item, got %d", acc.stashBytes)
	}
	for _, c := range []*conn{owner, other} {
		if m := readOne(t, c); !strings.Contains(string(m.data), "stash_removed") {
			t.Fatalf("stash_removed must be broadcast after a successful delete, got %q", m.data)
		}
	}
}

// hello field policy: account/device_id are strict (1-64 chars of [A-Za-z0-9._-] — empty is
// NOT a valid room/device identity); label allows display UTF-8 but bans HTML-active chars,
// control chars, and >64 runes (label itself may be empty -> falls back to a default).
func TestHelloValidation(t *testing.T) {
	goodFields := []string{"acct", "a.b-c_d", "device.01", strings.Repeat("a", 64)}
	badFields := []string{"", strings.Repeat("a", 65), "bad acct", "acct!", "acct/x", "acc中文", "a@b"}
	for _, s := range goodFields {
		if !validHelloField(s) {
			t.Fatalf("valid account/device id %q rejected", s)
		}
	}
	for _, s := range badFields {
		if validHelloField(s) {
			t.Fatalf("invalid account/device id %q accepted", s)
		}
	}
	goodLabels := []string{"", "My Phone 中文", "emoji ok 🎉", strings.Repeat("好", 64)}
	badLabels := []string{"<script>", `say "hi"`, "a&b", "a>b", "line\nbreak", strings.Repeat("好", 65)}
	for _, s := range goodLabels {
		if !validHelloLabel(s) {
			t.Fatalf("valid label %q rejected", s)
		}
	}
	for _, s := range badLabels {
		if validHelloLabel(s) {
			t.Fatalf("invalid label %q accepted", s)
		}
	}
}

// token policy: empty and the old compiled-in default are fatal at startup (checked via
// checkTokenFlag, not a real os.Exit); the runtime compare is constant-time semantics.
func TestTokenPolicy(t *testing.T) {
	if err := checkTokenFlag(""); err == nil {
		t.Fatalf("empty token must be rejected at startup")
	}
	if err := checkTokenFlag("testtoken"); err == nil {
		t.Fatalf("the old default token must be rejected at startup")
	}
	if err := checkTokenFlag("s3cret-real-token"); err != nil {
		t.Fatalf("a real token must pass startup validation: %v", err)
	}
	if !tokenMatch("abc", "abc") {
		t.Fatalf("identical tokens must match")
	}
	if tokenMatch("abc", "abd") || tokenMatch("abc", "abcd") || tokenMatch("abcd", "abc") {
		t.Fatalf("different tokens (incl. prefixes/length mismatch) must not match")
	}
}

// complete chunk sets are retained stash — but only for the retention window: aged past
// chunkSetCompleteTTLMs they are swept by the same lazy mechanism as abandoned uploads,
// while a FRESH complete set survives.
func TestChunkSet_CompleteSetTTLExpiry(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	sender := newTestConn(64)

	old := [16]byte{1}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(old, 0, 1, 8)) // complete 1/1
	oldHex := hex.EncodeToString(old[:])
	fresh := [16]byte{2}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(fresh, 0, 1, 8)) // complete 1/1
	freshHex := hex.EncodeToString(fresh[:])

	// age only the old set past the 7-day complete-set TTL, then trigger a lazy sweep
	acc.mu.Lock()
	acc.chunkItems[oldHex].lastMs -= chunkSetCompleteTTLMs + 1000
	acc.mu.Unlock()
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame([16]byte{9}, 0, 1, 8))

	acc.mu.Lock()
	defer acc.mu.Unlock()
	if acc.chunkItems[oldHex] != nil {
		t.Fatalf("a complete set past the retention TTL must be evicted")
	}
	if acc.chunkItems[freshHex] == nil {
		t.Fatalf("a fresh complete set must survive the sweep")
	}
}

// ---- S2b: fixes from the S2 acceptance review ----

// remoteIP: X-Forwarded-For is honored ONLY from a loopback reverse proxy (the wss/Caddy
// deployment, where every socket peer is the proxy and per-IP caps would otherwise
// degenerate into one site-wide cap); a directly-exposed client's XFF is attacker-controlled
// and ignored.
func TestRemoteIP_TrustedProxyXFF(t *testing.T) {
	mk := func(remote, xff string) *http.Request {
		r := &http.Request{RemoteAddr: remote, Header: http.Header{}}
		if xff != "" {
			r.Header.Set("X-Forwarded-For", xff)
		}
		return r
	}
	if got := remoteIP(mk("127.0.0.1:9999", "1.2.3.4, 10.0.0.1")); got != "1.2.3.4" {
		t.Fatalf("loopback proxy: first XFF hop must win, got %q", got)
	}
	if got := remoteIP(mk("[::1]:9999", "1.2.3.4")); got != "1.2.3.4" {
		t.Fatalf("::1 proxy: XFF must be honored, got %q", got)
	}
	if got := remoteIP(mk("8.8.8.8:9999", "1.2.3.4")); got != "8.8.8.8" {
		t.Fatalf("direct client: XFF must be IGNORED (spoofable), got %q", got)
	}
	if got := remoteIP(mk("127.0.0.1:9999", "not-an-ip")); got != "127.0.0.1" {
		t.Fatalf("invalid XFF from proxy: fall back to peer, got %q", got)
	}
	if got := remoteIP(mk("9.9.9.9:9999", "")); got != "9.9.9.9" {
		t.Fatalf("no XFF: peer address, got %q", got)
	}
}

// Outbound byte budget: frames are reserved on enqueue and released after the writer writes
// them; over-budget lossy frames are dropped instead of pinning a slow consumer's memory.
func TestQueueByteBudget(t *testing.T) {
	defer func(v int64) { maxConnQueueBytes = v }(maxConnQueueBytes)
	maxConnQueueBytes = 100

	c := newTestConn(8)
	if !c.enqueue(outMsg{data: make([]byte, 60)}, 0) {
		t.Fatalf("first frame within budget must be queued")
	}
	if c.enqueue(outMsg{data: make([]byte, 60)}, 0) {
		t.Fatalf("second frame (120 > 100 budget) must be dropped")
	}
	// Simulate the writer consuming one frame: budget frees up.
	m := readOne(t, c)
	c.queueRelease(len(m.data))
	if !c.enqueue(outMsg{data: make([]byte, 60)}, 0) {
		t.Fatalf("after the writer frees budget the next frame must queue")
	}
	// blocking enqueue must also give up (bounded) when the budget never frees.
	if c.enqueue(outMsg{data: make([]byte, 200)}, 50*time.Millisecond) {
		t.Fatalf("an over-budget blocking enqueue must fail after its bounded wait")
	}
}

// chunk-set ownership: a different device can't append chunks to (slot-squat) or delete
// someone else's chunk-set item.
func TestStoreChunk_OwnerEnforced(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	owner := newTestConn(64) // testOriginHex by default
	otherOrigin := [16]byte{0xCD}
	other := newTestConn(64)
	other.deviceID = hex.EncodeToString(otherOrigin[:])
	acc.conns[owner] = true
	acc.conns[other] = true

	id := [16]byte{7}
	h.handleStashChunkBinary(acc, owner, "acct", testChunkFrame(id, 0, 2, 8))
	idHex := hex.EncodeToString(id[:])
	drain(other) // the live forward of seq 0 (no_echo only excludes the sender)

	// slot-squat: a chunk from another device (valid wire origin == its OWN conn identity)
	// for the same id is rejected by the OWNER check — seq 0 stays the only stored chunk.
	squat := testChunkFrame(id, 1, 2, 8)
	copy(squat[25:41], otherOrigin[:])
	h.handleStashChunkBinary(acc, other, "acct", squat)
	acc.mu.Lock()
	if acc.chunkItems[idHex].have != 1 {
		t.Fatalf("a foreign device's chunk must not join the set")
	}
	acc.mu.Unlock()
	if m := readOne(t, other); !strings.Contains(string(m.data), "not item owner") {
		t.Fatalf("a slot-squat must be reported as an ownership error, got %q", m.data)
	}

	// devB deletes the chunk-set id: denied, set retained
	h.handleStashDel(acc, other, "acct", idHex)
	acc.mu.Lock()
	if acc.chunkItems[idHex] == nil {
		t.Fatalf("a non-owner stash_del on a chunk-set id must not remove it")
	}
	acc.mu.Unlock()
	if m := readOne(t, other); !strings.Contains(string(m.data), "not item owner") {
		t.Fatalf("non-owner deleter must get an error, got %q", m.data)
	}

	// the owner can delete: set gone + stash_removed broadcast
	h.handleStashDel(acc, owner, "acct", idHex)
	acc.mu.Lock()
	if acc.chunkItems[idHex] != nil {
		t.Fatalf("the owner must be able to delete its chunk-set item")
	}
	if acc.chunkBytes != 0 {
		t.Fatalf("chunk byte accounting must drop to 0, got %d", acc.chunkBytes)
	}
	acc.mu.Unlock()
}

// Aggregate chunk byte budget: when full, the stalest COMPLETE set is evicted first (and the
// room is notified), never an actively-progressing upload.
func TestStoreChunk_ByteQuotaEvictsCompleteFirst(t *testing.T) {
	defer func(v int) { maxChunkBytesPerAccount = v }(maxChunkBytesPerAccount)
	maxChunkBytesPerAccount = 200 // two 81-byte chunk frames fit; a third pushes it over

	h := newHub("t")
	acc := h.account("acct")
	sender := newTestConn(64)
	acc.conns[sender] = true

	old := [16]byte{1}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(old, 0, 1, 16)) // complete, 81B
	oldHex := hex.EncodeToString(old[:])
	part := [16]byte{2}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(part, 0, 2, 16)) // active upload, 81B
	partHex := hex.EncodeToString(part[:])
	drain(sender) // drop the stash_acks

	// The third store (73B) pushes the aggregate over 200: it must evict the stalest
	// COMPLETE set (old), never the in-progress upload.
	fresh := [16]byte{3}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(fresh, 0, 1, 8))
	freshHex := hex.EncodeToString(fresh[:])
	acc.mu.Lock()
	if acc.chunkItems[oldHex] != nil {
		t.Fatalf("the stalest COMPLETE set must be evicted first")
	}
	if acc.chunkItems[partHex] == nil {
		t.Fatalf("an actively-progressing upload must never be the eviction victim")
	}
	if acc.chunkItems[freshHex] == nil {
		t.Fatalf("the new set must be stored")
	}
	acc.mu.Unlock()
	// the room must be told about the relay-initiated eviction
	found := false
	for {
		select {
		case m := <-sender.send:
			if strings.Contains(string(m.data), "stash_removed") && strings.Contains(string(m.data), oldHex) {
				found = true
			}
		default:
			if !found {
				t.Fatalf("clients must be notified when the relay evicts an item")
			}
			return
		}
	}
}

// stash_add ownership binding: wire origin must match the connection identity, and a
// non-owner can't overwrite (take over) an existing item.
func TestHandleStashAdd_OwnerBinding(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	owner := newTestConn(64)
	owner.deviceID = "devA"
	other := newTestConn(64)
	other.deviceID = "devB"
	acc.conns[owner] = true
	acc.conns[other] = true

	// origin mismatch (item claims devA, conn is devB): rejected
	h.handleStashAdd(acc, other, "acct", json.RawMessage(`{"id":"x","ct":"qq","origin":"devA"}`))
	if _, ok := acc.stash["x"]; ok {
		t.Fatalf("origin-mismatched stash_add must be rejected")
	}
	if m := readOne(t, other); !strings.Contains(string(m.data), "origin mismatch") {
		t.Fatalf("origin mismatch must be reported, got %q", m.data)
	}

	// devA stores; devB tries to overwrite the same id: denied (no takeover)
	h.handleStashAdd(acc, owner, "acct", json.RawMessage(`{"id":"y","ct":"aa","origin":"devA"}`))
	drain(owner)
	drain(other)
	h.handleStashAdd(acc, other, "acct", json.RawMessage(`{"id":"y","ct":"bb","origin":"devB"}`))
	if got := string(acc.stash["y"]); !strings.Contains(got, `"ct":"aa"`) {
		t.Fatalf("a non-owner overwrite must not replace the item, got %q", got)
	}
	if m := readOne(t, other); !strings.Contains(string(m.data), "not item owner") {
		t.Fatalf("ownership takeover must be reported, got %q", m.data)
	}
	// the owner CAN replace its own item
	h.handleStashAdd(acc, owner, "acct", json.RawMessage(`{"id":"y","ct":"cc","origin":"devA"}`))
	if got := string(acc.stash["y"]); !strings.Contains(got, `"ct":"cc"`) {
		t.Fatalf("the owner must be able to replace its own item, got %q", got)
	}
}

// Presence cap: with every roster slot LIVE, a new identity gets no row (conn unaffected)
// and nobody is evicted; with an offline slot, the stalest offline row is evicted instead.
// join/leave use the captured row pointer, so counting stays paired.
func TestJoinDevice_AllOnlineCap(t *testing.T) {
	acc := newPairlessAccount()
	now := nowMs()
	for i := 0; i < maxDevicesPerAccount; i++ {
		acc.joinDevice("dev-"+strconv.Itoa(i), "", 0, now)
	}
	if di := acc.joinDevice("one-too-many", "", 0, now); di != nil {
		t.Fatalf("an all-online full roster must not hand the new identity a row")
	}
	if len(acc.devices) != maxDevicesPerAccount {
		t.Fatalf("no live row may be evicted, roster = %d", len(acc.devices))
	}
	// conns counting pairs via the captured pointer
	di := acc.devices["dev-1"]
	acc.leaveDevice(di, now)
	if acc.devices["dev-1"].Online {
		t.Fatalf("leaveDevice must flip the last-conn device offline")
	}
	// now an offline slot exists: the new join evicts it and gets a row
	if di := acc.joinDevice("newbie", "", 0, now); di == nil {
		t.Fatalf("with an offline slot free the new identity must get a row")
	}
	if acc.devices["dev-1"] != nil {
		t.Fatalf("the stalest offline row must be the eviction victim")
	}
}

// newPairlessAccount builds an account the way hub.account does (test helper so presence
// tests don't need the hub).
func newPairlessAccount() *account {
	return &account{conns: map[*conn]bool{}, stash: map[string]json.RawMessage{}, stashOrigin: map[string]string{}, chunkItems: map[string]*chunkSet{}, chunkOwner: map[string]string{}, devices: map[string]*deviceInfo{}}
}

// sweepAll: an expired complete set dies WITHOUT any new traffic on the room (the lazy
// sweep used to wait for a store/disconnect), the room notifies, and a left-empty room GCs.
func TestSweepAll_ExpiresWithoutTraffic(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	sender := newTestConn(64)
	acc.conns[sender] = true

	old := [16]byte{1}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(old, 0, 1, 8))
	oldHex := hex.EncodeToString(old[:])
	drain(sender)

	acc.mu.Lock()
	acc.chunkItems[oldHex].lastMs -= chunkSetCompleteTTLMs + 1000
	acc.mu.Unlock()

	h.sweepAll() // no store, no disconnect — expiry must still happen
	acc.mu.Lock()
	if acc.chunkItems[oldHex] != nil {
		t.Fatalf("an expired complete set must be swept without traffic")
	}
	acc.mu.Unlock()
	if m := readOne(t, sender); !strings.Contains(string(m.data), "stash_removed") {
		t.Fatalf("the room must be notified of the relay-initiated expiry, got %q", m.data)
	}

	// a room left completely empty by the sweep is GC'd
	delete(acc.conns, sender)
	h.sweepAll()
	if _, ok := h.accounts["acct"]; ok {
		t.Fatalf("a fully-empty room must be GC'd by sweepAll")
	}
}

// ---- S2 R3: fixes from the second acceptance round ----

// The aggregate byte budget binds APPENDS to existing sets too: pre-creating a small set and
// growing it later must evict stalest complete sets, then reject when only active uploads
// remain — never silently breach the budget.
func TestStoreChunk_AppendRespectsByteQuota(t *testing.T) {
	defer func(v int) { maxChunkBytesPerAccount = v }(maxChunkBytesPerAccount)
	maxChunkBytesPerAccount = 200 // two-ish 81B frames, as in the eviction test

	h := newHub("t")
	acc := h.account("acct")
	sender := newTestConn(64)
	acc.conns[sender] = true

	done := [16]byte{1}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(done, 0, 1, 16)) // complete, 81B
	doneHex := hex.EncodeToString(done[:])
	part := [16]byte{2}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(part, 0, 3, 8)) // in-flight, 73B
	partHex := hex.EncodeToString(part[:])
	drain(sender)

	// append seq 1 (73B): 154+73 > 200 -> evicts the COMPLETE set to fit
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(part, 1, 3, 8))
	acc.mu.Lock()
	if acc.chunkItems[doneHex] != nil {
		t.Fatalf("append over budget must evict the stalest complete set")
	}
	if acc.chunkItems[partHex] == nil || acc.chunkItems[partHex].have != 2 {
		t.Fatalf("the in-flight append must be stored after eviction")
	}
	acc.mu.Unlock()
	drain(sender)

	// append seq 2 (73B): only the active upload remains -> rejected with a QUOTA error
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(part, 2, 3, 8))
	acc.mu.Lock()
	if acc.chunkItems[partHex].have != 2 {
		t.Fatalf("an over-budget append with no evictable set must be rejected")
	}
	acc.mu.Unlock()
	if m := readOne(t, sender); !strings.Contains(string(m.data), "stash quota exceeded") {
		t.Fatalf("quota rejection must be reported honestly, got %q", m.data)
	}
}

// JSON chunk origin: required AND must match the connection identity (same bar as binary).
func TestHandleStashChunkJson_OriginRequired(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	sender := newTestConn(64)
	acc.conns[sender] = true

	h.handleStashChunk(acc, sender, "acct", json.RawMessage(`{"id":"j1","seq":0,"total":1,"ct":"qq"}`))
	if len(acc.chunkItems) != 0 {
		t.Fatalf("a JSON chunk WITHOUT origin must be rejected")
	}
	if m := readOne(t, sender); !strings.Contains(string(m.data), "origin mismatch") {
		t.Fatalf("missing origin must be reported, got %q", m.data)
	}

	h.handleStashChunk(acc, sender, "acct", json.RawMessage(`{"id":"j1","seq":0,"total":1,"ct":"qq","origin":"someone-else"}`))
	if len(acc.chunkItems) != 0 {
		t.Fatalf("a JSON chunk with a FOREIGN origin must be rejected")
	}
	if m := readOne(t, sender); !strings.Contains(string(m.data), "origin mismatch") {
		t.Fatalf("foreign origin must be reported, got %q", m.data)
	}

	h.handleStashChunk(acc, sender, "acct", json.RawMessage(`{"id":"j1","seq":0,"total":1,"ct":"qq","origin":"`+testOriginHex()+`"}`))
	if acc.chunkItems["j1"] == nil {
		t.Fatalf("a JSON chunk with the matching origin must be stored")
	}
}

// A same-owner metadata conflict (total/wire-format mismatch) is a PROTOCOL error, not a
// quota condition — the client must be able to tell them apart.
func TestStoreChunk_MetadataConflictHonestError(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	sender := newTestConn(64)
	acc.conns[sender] = true

	id := [16]byte{3}
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(id, 0, 2, 8))
	drain(sender)
	h.handleStashChunkBinary(acc, sender, "acct", testChunkFrame(id, 1, 3, 8)) // total 3 vs 2
	if m := readOne(t, sender); !strings.Contains(string(m.data), "inconsistent metadata") {
		t.Fatalf("a metadata conflict must NOT be reported as quota, got %q", m.data)
	}
}

// The join-time legacy stash replay sends ONE stash_item frame per item (never a single
// giant stash_snapshot that would exceed the byte budget / client WS cap).
func TestDeliverStashReplay_PerItemFrames(t *testing.T) {
	c := newTestConn(8)
	items := []json.RawMessage{
		json.RawMessage(`{"id":"a","ct":"1"}`),
		json.RawMessage(`{"id":"b","ct":"2"}`),
		json.RawMessage(`{"id":"c","ct":"3"}`),
	}
	deliverStashReplay(c, items)
	for _, want := range []string{`"a"`, `"b"`, `"c"`} {
		m := readOne(t, c)
		if !strings.Contains(string(m.data), `"stash_item"`) || !strings.Contains(string(m.data), want) {
			t.Fatalf("expected a per-item stash_item frame for %s, got %q", want, m.data)
		}
	}
	select {
	case m := <-c.send:
		t.Fatalf("exactly %d frames must be sent, extra %q", len(items), m.data)
	default:
	}
}

// Cross-namespace collisions are PREVENTED at write time (a whole-item stash and a chunk-set
// with the same id would otherwise be undeletable by either side), and each namespace still
// deletes independently against its own owner.
func TestCrossNamespaceCollisionPrevented(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	devA := newTestConn(64)
	devA.deviceID = "devA"
	otherOrigin := [16]byte{0xCD}
	devB := newTestConn(64)
	devB.deviceID = hex.EncodeToString(otherOrigin[:])
	acc.conns[devA] = true
	acc.conns[devB] = true

	// chunk-set ids are HEX of the 16-byte id — a whole-item stash collides only via that hex.
	var xid, yid [16]byte
	xid[0], yid[0] = 'x', 'y'
	xHex := hex.EncodeToString(xid[:])
	yHex := hex.EncodeToString(yid[:])

	// devA owns whole-item stash xHex; devB's chunk-set with the same id is REJECTED (owner).
	h.handleStashAdd(acc, devA, "acct", json.RawMessage(`{"id":"`+xHex+`","ct":"aa","origin":"devA"}`))
	drain(devA)
	drain(devB)
	chunkX := testChunkFrame(xid, 0, 1, 8)
	copy(chunkX[25:41], otherOrigin[:])
	h.handleStashChunkBinary(acc, devB, "acct", chunkX)
	if m := readOne(t, devB); !strings.Contains(string(m.data), "not item owner") {
		t.Fatalf("a cross-namespace claim must be denied, got %q", m.data)
	}
	if len(acc.chunkItems) != 0 {
		t.Fatalf("the colliding chunk-set must not be created")
	}

	// devB owns chunk-set yHex; devA's whole-item stash with the same id is denied too.
	chunkY := testChunkFrame(yid, 0, 1, 8)
	copy(chunkY[25:41], otherOrigin[:])
	h.handleStashChunkBinary(acc, devB, "acct", chunkY)
	drain(devA)
	drain(devB)
	h.handleStashAdd(acc, devA, "acct", json.RawMessage(`{"id":"`+yHex+`","ct":"aa","origin":"devA"}`))
	if m := readOne(t, devA); !strings.Contains(string(m.data), "id in use by chunked stash") {
		t.Fatalf("the reverse cross-namespace claim must be denied, got %q", m.data)
	}

	// same-owner collision is rejected too (namespaces must stay disjoint, not just non-hostile)
	devC := newTestConn(64) // testOriginHex (binary chunks need a hex identity)
	acc.conns[devC] = true
	var zid [16]byte
	zid[0] = 'z'
	zHex := hex.EncodeToString(zid[:])
	h.handleStashAdd(acc, devC, "acct", json.RawMessage(`{"id":"`+zHex+`","ct":"aa","origin":"`+testOriginHex()+`"}`))
	drain(devC)
	chunkZ := testChunkFrame(zid, 0, 1, 8) // devC uploading chunks for the id IT owns in stash
	h.handleStashChunkBinary(acc, devC, "acct", chunkZ)
	if m := readOne(t, devC); !strings.Contains(string(m.data), "not item owner") {
		t.Fatalf("a same-owner cross-namespace claim must also be denied, got %q", m.data)
	}

	// each owner deletes its own namespace entry independently
	h.handleStashDel(acc, devA, "acct", xHex)
	if _, ok := acc.stash[xHex]; ok {
		t.Fatalf("devA must delete its whole-item stash")
	}
	h.handleStashDel(acc, devB, "acct", yHex)
	if _, ok := acc.chunkItems[yHex]; ok {
		t.Fatalf("devB must delete its chunk-set")
	}
}

// A same-id entry in BOTH namespaces is a legacy-only state (writes now prevent it):
// deletion is per-namespace independent — the caller removes what they own and is told
// about the part they don't (no all-or-nothing deadlock).
func TestCrossNamespaceLegacyCollisionIndependentDelete(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	ownerA := newTestConn(64) // testOriginHex
	otherOrigin := [16]byte{0xCD}
	otherB := newTestConn(64)
	otherB.deviceID = hex.EncodeToString(otherOrigin[:])
	acc.conns[ownerA] = true
	acc.conns[otherB] = true

	var id [16]byte
	id[0] = 'w'
	idHex := hex.EncodeToString(id[:])
	// Seed a legacy collision directly (write paths now prevent this): A owns the
	// whole-item stash, B owns the chunk-set — same id.
	acc.stash[idHex] = json.RawMessage(`{"id":"` + idHex + `","ct":"aa"}`)
	acc.stashOrigin[idHex] = testOriginHex()
	acc.chunkItems[idHex] = &chunkSet{total: 1, binary: true, parts: [][]byte{[]byte("x")}, have: 1, lastMs: nowMs()}
	acc.chunkOwner[idHex] = otherB.deviceID

	// A deletes: its own namespace entry goes; B's chunk-set survives; A is told why; and NO
	// global stash_removed is broadcast (clients drop BOTH namespaces' state for an id, so a
	// partial delete must stay quiet or B's live side gets hidden everywhere).
	h.handleStashDel(acc, ownerA, "acct", idHex)
	if _, ok := acc.stash[idHex]; ok {
		t.Fatalf("the caller's own namespace entry must be removed")
	}
	if _, ok := acc.chunkItems[idHex]; !ok {
		t.Fatalf("the OTHER owner's namespace entry must survive an independent delete")
	}
	foundPartial := false
	for {
		select {
		case m := <-ownerA.send:
			if strings.Contains(string(m.data), "not item owner") {
				foundPartial = true
			}
			if strings.Contains(string(m.data), "stash_removed") {
				t.Fatalf("a PARTIAL delete must not broadcast stash_removed")
			}
		default:
			if !foundPartial {
				t.Fatalf("the caller must be told the other namespace entry isn't theirs")
			}
			goto checkRoom
		}
	}
checkRoom:
	select {
	case m := <-otherB.send:
		if strings.Contains(string(m.data), "stash_removed") {
			t.Fatalf("a PARTIAL delete must not broadcast stash_removed to the room")
		}
	default:
	}
}

// A FULL delete (owner of the only namespace entry) still broadcasts stash_removed.
func TestStashDel_FullDeleteBroadcasts(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	owner := newTestConn(64)
	watcher := newTestConn(64)
	acc.conns[owner] = true
	acc.conns[watcher] = true

	h.handleStashAdd(acc, owner, "acct", json.RawMessage(`{"id":"i1","ct":"xx","origin":"`+testOriginHex()+`"}`))
	drain(owner)
	drain(watcher)
	h.handleStashDel(acc, owner, "acct", "i1")
	if m := readOne(t, watcher); !strings.Contains(string(m.data), "stash_removed") {
		t.Fatalf("a complete delete must broadcast stash_removed, got %q", m.data)
	}
}

// deliverStashReplay reports failures instead of dropping items silently (byte budget).
func TestDeliverStashReplay_ReportsFailures(t *testing.T) {
	defer func(v int64) { maxConnQueueBytes = v }(maxConnQueueBytes)
	defer func(v time.Duration) { deliverWait = v }(deliverWait)
	maxConnQueueBytes = 10 // nothing fits
	deliverWait = 50 * time.Millisecond
	c := newTestConn(64)
	items := []json.RawMessage{json.RawMessage(`{"id":"a"}`), json.RawMessage(`{"id":"b"}`)}
	if failed := deliverStashReplay(c, items); failed != len(items) {
		t.Fatalf("every item must be counted as failed when the budget is full, got %d/%d", failed, len(items))
	}
}

// Idempotent event resend: the SAME event_id arriving again (client outbox retry after a
// lost Ack) gets the ORIGINAL cursor back — cursor does not bump, lastClip is not
// overwritten by the stale retry, nothing re-broadcasts. A different event_id proceeds.
func TestHandleEvent_IdempotentResend(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	sender := newTestConn(64)
	peer := newTestConn(64)
	acc.conns[sender] = true
	acc.conns[peer] = true

	base := acc.cursor
	ev1 := json.RawMessage(`{"origin":"o1","event_id":"evt-1","ct":"first"}`)
	h.handleEvent(acc, sender, "acct", ev1)
	if acc.cursor != base+1 {
		t.Fatalf("first event must take cursor base+1, got %d", acc.cursor-base)
	}
	firstClip := string(acc.ring[len(acc.ring)-1].frame)
	drain(sender)
	drain(peer)

	// resend the SAME event_id: ack carries the ORIGINAL cursor, no bump, no fanout
	h.handleEvent(acc, sender, "acct", ev1)
	if acc.cursor != base+1 {
		t.Fatalf("a duplicate event_id must NOT bump the cursor, got %d", acc.cursor-base)
	}
	if len(acc.ring) != 1 || string(acc.ring[0].frame) != firstClip {
		t.Fatalf("a stale retry must NOT add to (or rewrite) the ring")
	}
	m := readOne(t, sender)
	if !strings.Contains(string(m.data), `"ack"`) || !strings.Contains(string(m.data), fmt.Sprintf(`"cursor":%d`, base+1)) {
		t.Fatalf("the duplicate must be re-acked with the ORIGINAL cursor, got %q", m.data)
	}
	select {
	case m := <-peer.send:
		t.Fatalf("a duplicate must NOT re-broadcast to the room, got %q", m.data)
	default:
	}

	// a NEW event_id bumps normally
	h.handleEvent(acc, sender, "acct", json.RawMessage(`{"origin":"o1","event_id":"evt-2","ct":"second"}`))
	if acc.cursor != base+2 {
		t.Fatalf("a fresh event_id must take the next cursor, got %d", acc.cursor-base)
	}
}

// prev_ids (legacy identities from hello) are accepted as owner everywhere ownership is
// checked: a device that upgraded from a label-hash id to a random UUID can still
// delete/replace/append items recorded under its old identity.
func TestPrevIDsAcceptedAsOwner(t *testing.T) {
	h := newHub("t")
	acc := h.account("acct")
	legacyOrigin := testOrigin
	legacyID := testOriginHex()
	var upgradedOrigin [16]byte
	upgradedOrigin[0] = 0xAA
	upgraded := newTestConn(64)
	upgraded.deviceID = hex.EncodeToString(upgradedOrigin[:])
	upgraded.prevIDs = []string{legacyID}
	other := newTestConn(64)
	other.deviceID = "ffffffffffffffffffffffffffffffff"
	acc.conns[upgraded] = true
	acc.conns[other] = true
	legacy := &conn{send: make(chan outMsg, 8), done: make(chan struct{}), deviceID: legacyID}

	// whole-item stash owned by the LEGACY id: deletable via the prev_ids alias
	h.handleStashAdd(acc, legacy, "acct", json.RawMessage(`{"id":"old","ct":"aa","origin":"`+legacyID+`"}`))
	drain(upgraded)
	drain(other)
	h.handleStashDel(acc, upgraded, "acct", "old")
	if _, ok := acc.stash["old"]; ok {
		t.Fatalf("a prev_ids identity must count as owner for deletion")
	}
	// but a conn WITHOUT the alias is still denied
	h.handleStashAdd(acc, legacy, "acct", json.RawMessage(`{"id":"old2","ct":"aa","origin":"`+legacyID+`"}`))
	drain(other)
	h.handleStashDel(acc, other, "acct", "old2")
	if _, ok := acc.stash["old2"]; !ok {
		t.Fatalf("a conn without the prev_ids alias must NOT delete the legacy-owned item")
	}

	// chunk-set started under the legacy id: the upgraded conn can append (set owner ∈ prevIDs)
	var id [16]byte
	id[0] = 0x55
	f1 := testChunkFrame(id, 0, 2, 8)
	copy(f1[25:41], legacyOrigin[:])
	h.handleStashChunkBinary(acc, legacy, "acct", f1)
	f2 := testChunkFrame(id, 1, 2, 8)
	copy(f2[25:41], upgradedOrigin[:])
	h.handleStashChunkBinary(acc, upgraded, "acct", f2)
	idHex := hex.EncodeToString(id[:])
	acc.mu.Lock()
	if acc.chunkItems[idHex].have != 2 {
		t.Fatalf("a prev_ids identity must be allowed to append to its legacy-owned set")
	}
	acc.mu.Unlock()
}

// hello prev_ids are bounded and validated by one helper: >4 entries or a malformed entry
// is rejected at the door (a client must not claim a roster of owners).
func TestPrevIDsHelloValidation(t *testing.T) {
	if !validPrevIDs(nil) {
		t.Fatalf("nil prev_ids must be valid (legacy clients)")
	}
	if !validPrevIDs([]string{"abc-123._", testOriginHex()}) {
		t.Fatalf("well-formed prev_ids must pass")
	}
	if validPrevIDs([]string{"a", "b", "c", "d", "e"}) {
		t.Fatalf("more than 4 prev_ids must be rejected")
	}
	for _, bad := range []string{"", "has space", "a/b", "a@b", "with<tag>"} {
		if validPrevIDs([]string{bad}) {
			t.Fatalf("prev_ids entry %q must not pass field validation", bad)
		}
	}
}

// Rejection-sampled nameplates: right length, only the unambiguous alphabet, and (smoke)
// the full alphabet is actually reachable — the old modulo path biased the first entries.
func TestAllocNameplate_AlphabetAndReachability(t *testing.T) {
	ph := newPairHub()
	seen := map[byte]bool{}
	for i := 0; i < 2000; i++ {
		np := ph.allocNameplate()
		if np == "" {
			t.Fatalf("allocNameplate must not fail in bulk")
		}
		if len(np) != nameplateLen {
			t.Fatalf("nameplate must be %d chars, got %q", nameplateLen, np)
		}
		for j := 0; j < len(np); j++ {
			c := np[j]
			if byte('A') <= c && c <= byte('Z') && (c != 'O' && c != 'I' && c != 'L') || byte('2') <= c && c <= byte('9') {
				seen[c] = true
			} else {
				t.Fatalf("nameplate %q contains an off-alphabet char %q", np, c)
			}
		}
		ph.boxes = map[string]*mailbox{} // don't accumulate 2000 boxes (global cap is 4096)
	}
	if len(seen) != len(nameplateAlphabet) {
		t.Fatalf("the full alphabet must be reachable, saw %d/%d", len(seen), len(nameplateAlphabet))
	}
}

// The relay stores stash entirely in RAM, so its per-account quotas are sized against the HOST,
// not against client wishes. Two invariants must hold together, and they pull in opposite
// directions — pin both so a future change to either end trips here instead of in production:
//
//  1. the chunk budget must still fit the client's largest item (a 100 MiB item that can never
//     be stored is a feature that silently doesn't work), and
//  2. the worst case an account can pin (chunk budget + legacy JSON stash budget) must stay
//     well under the memory of the 2 GB VPS this relay shares with other services.
func TestAccountQuotasStayHostSized(t *testing.T) {
	const hostBudgetBytes = 512 << 20 // must leave room for co-tenants on a 2 GB box

	// The one that actually bit us: a 100 MiB item is 400 chunks, but the chunk-count ceiling
	// was still hand-typed for 50 MiB (264), so every chunk was dropped with no error and the
	// sender hung until its idle deadline. The relay MUST accept the client's largest item.
	if need := (clientMaxItemBytes + stashChunkPlainBytes - 1) / stashChunkPlainBytes; stashChunkMaxTotal < need {
		t.Fatalf("stashChunkMaxTotal=%d rejects the client's largest item (needs %d chunks for %d MiB) — "+
			"uploads of that size hang instead of failing fast", stashChunkMaxTotal, need, clientMaxItemBytes>>20)
	}

	if maxChunkBytesPerAccount < 2*clientMaxItemBytes {
		t.Fatalf("chunk budget %d MiB cannot hold two max-size (%d MiB) items; a single upload "+
			"plus churn would evict itself", maxChunkBytesPerAccount>>20, clientMaxItemBytes>>20)
	}
	if worst := maxChunkBytesPerAccount + maxStashBytesPerAccount + max(ringMaxBytes, wsReadLimit) + maxClipBytesPerAccount + 3*maxCtlEntriesPerAccount*maxCtlFrameBytes; worst > hostBudgetBytes {
		t.Fatalf("one account can pin %d MiB (chunks %d + legacy stash %d + event ring %d + clip sets %d), "+
			"over the %d MiB host budget — the relay is in-memory and shares the box",
			worst>>20, maxChunkBytesPerAccount>>20, maxStashBytesPerAccount>>20, ringMaxBytes>>20,
			maxClipBytesPerAccount>>20, hostBudgetBytes>>20)
	}
	// clip_chunk must be able to carry the client's largest image, or large images silently
	// fall back to (or fail as) the single frame that starves pings.
	if need := (clientMaxImageBytes + stashChunkPlainBytes - 1) / stashChunkPlainBytes; clipChunkMaxTotal < need {
		t.Fatalf("clipChunkMaxTotal=%d rejects a %d MiB image (needs %d chunks)", clipChunkMaxTotal, clientMaxImageBytes>>20, need)
	}
	if maxClipBytesPerAccount < clientMaxImageBytes+clientMaxImageBytes/8 {
		t.Fatalf("clip budget %d MiB cannot hold one max-size image plus chunk overhead", maxClipBytesPerAccount>>20)
	}
	// A completed set is pinned RAM whose only job is to reach devices that were offline when
	// it was sent; a week of that on a memory-tight host is what we walked back from.
	if chunkSetCompleteTTLMs > 48*60*60*1000 {
		t.Fatalf("completed chunk sets pinned for %dh — too long for an in-memory relay",
			chunkSetCompleteTTLMs/3600000)
	}
}
