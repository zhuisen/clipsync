package main

import (
	"encoding/binary"
	"encoding/hex"
	"testing"
	"time"
)

// build a v2 binary stash-chunk frame with a zeroed nonce/origin and a ctLen-byte ct.
func testChunkFrame(id [16]byte, seq, total uint32, ctLen int) []byte {
	f := make([]byte, stashChunkHdrLen+ctLen)
	f[0] = stashChunkBinVer
	copy(f[1:17], id[:])
	binary.BigEndian.PutUint32(f[17:21], seq)
	binary.BigEndian.PutUint32(f[21:25], total)
	return f
}

func newTestConn(capacity int) *conn {
	return &conn{send: make(chan outMsg, capacity), done: make(chan struct{})}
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
