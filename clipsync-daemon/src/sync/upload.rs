use super::*;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tracing::warn;

/// Max size of a single stash (收纳箱) item. Single source of truth — the Tauri
/// UI references this same constant so the pre-send check can't drift.
/// Largest single stash item. NOTE this is a MEMORY budget, not just a policy number: a stash
/// item is held whole in RAM by every device (`StashEntry.bytes`), by the sender's resume
/// journal while uploading, and by the relay until its chunk set expires — so raising it has to
/// be paid for on all three. 100 MiB is matched by the relay's per-account chunk quota
/// (`maxChunkBytesPerAccount`) and completed-set TTL; don't raise one without the others.
pub const MAX_STASH_BYTES: usize = 100 * 1024 * 1024;
/// A journaled stash upload resends every chunk on each (re)connect (the relay dedups by
/// seq, so a full resend is idempotent) and is declared Failed only after this many reconnect
/// cycles without a stash_ack — enough to ride out a flaky link, bounded so a truly doomed
/// upload doesn't retry forever. Replaces the old one-shot upload that died with its session.
pub(super) const MAX_UPLOAD_ATTEMPTS: u32 = 8;
/// Backstop for an upload that is going NOWHERE (monotonic): if neither a chunk has been handed
/// to the writer nor the stash_ack has arrived within this idle budget, the item is Failed so it
/// can't sit "上传中" forever (e.g. the relay silently never completes the set).
///
/// Deliberately measured from the last PROGRESS, not from the upload's start. A wall-clock
/// budget is really a minimum-bandwidth requirement in disguise: at the old fixed 300s, a
/// MAX_STASH_BYTES item demanded >341 KB/s of uplink or it was declared Failed mid-flight
/// while still uploading fine — which made large items unusable on an ordinary home uplink.
/// The relay's own chunk-set TTL already works this way ("evicts on INACTIVITY, so a
/// slow-but-active upload survives"); this mirrors it. A slow upload now finishes; a stuck
/// one still dies, because a stuck upload is exactly one that stops making progress.
pub(super) const UPLOAD_IDLE_DEADLINE: Duration = Duration::from_secs(300);
/// Concurrent in-flight uploads kept in the resume journal. Each holds its raw bytes (up to
/// MAX_STASH_BYTES) for idempotent resend, so this bounds worst-case journal memory.
/// Lowered 4 -> 2 when MAX_STASH_BYTES went 50 -> 100 MiB: the product is what matters, so
/// worst-case journal memory stays at ~200 MiB instead of doubling to 400 MiB. Uploads past
/// the cap are shown Failed (retriable) rather than dropped, and they serialize anyway —
/// the pump's per-tick budget is shared, so more in flight never means more throughput.
pub(super) const MAX_PENDING_UPLOADS: usize = 2;
/// Chunks the upload pump hands to the writer per 250 ms poll tick — caps burst work.
pub(super) const UPLOAD_CHUNKS_PER_TICK: u32 = 8;
/// Free slots kept reserved in the 16-slot writer queue: the upload pump stops enqueuing
/// once capacity drops to this, so pings / pongs / clips ALWAYS keep a path out mid-upload.
/// This is the direct fix for the ping-starvation that tripped the stall/liveness watchdogs
/// and reconnected mid-upload — killing it (relay saw a truncated chunk prefix, never acked).
pub(super) const WRITER_QUEUE_RESERVE: usize = 6;

/// One in-flight stash upload, journaled so it survives a mid-flight reconnect. `bytes` is the
/// whole item (re-chunked on demand); `next_seq` is the next chunk to hand the writer THIS
/// session and is rewound to 0 on every (re)connect (idempotent full resend — the relay dedups
/// by seq). Retired by the relay's stash_ack; Failed after MAX_UPLOAD_ATTEMPTS / UPLOAD_DEADLINE.
pub(super) struct PendingUpload {
    pub(super) id: [u8; 16],
    pub(super) id_hex: String,
    pub(super) name: String,
    pub(super) mime: String,
    pub(super) created_ms: u64,
    pub(super) bytes: Vec<u8>,
    pub(super) total: u32,
    pub(super) next_seq: u32,
    pub(super) attempts: u32,
    pub(super) started: std::time::Instant,
    /// Last time this upload actually moved: a chunk handed to the writer, or a (re)connect
    /// rewind. Drives UPLOAD_IDLE_DEADLINE so a slow-but-progressing upload is never failed.
    pub(super) last_progress: std::time::Instant,
}
/// Plaintext bytes per stash chunk (protocol-v2). Small frames let clip/ping
/// interleave between chunks in the writer task — no head-of-line stall, no PONG
/// starvation, and no big single-frame CPU spike.
pub const STASH_CHUNK_BYTES: usize = 256 * 1024;
/// Hand journaled stash-upload chunks to the writer, bounded per tick and reserving queue
/// headroom (WRITER_QUEUE_RESERVE) so a bulk upload never starves pings/pongs/clips. Advances
/// each upload's `next_seq`; a fully-enqueued upload just waits for its stash_ack (or a
/// reconnect rewind). Returns true iff the writer channel is gone (caller reconnects). This
/// cooperative pump replaces the old detached upload task that was destroyed by any reconnect.
pub(super) fn pump_uploads(st: &mut State, out_tx: &tokio::sync::mpsc::Sender<Message>, stash: &Option<Stash>) -> bool {
    let mut budget = UPLOAD_CHUNKS_PER_TICK;
    let mut i = 0;
    while i < st.uploads.len() {
        if budget == 0 {
            break;
        }
        // Leave headroom in the bounded queue so latency-sensitive frames (ping/pong/clip)
        // are never starved behind a bulk upload — the starvation that used to trip the
        // 30s stall / 40s liveness watchdogs and reconnect mid-upload, killing it.
        if out_tx.capacity() <= WRITER_QUEUE_RESERVE {
            break;
        }
        let seq = st.uploads[i].next_seq;
        let total = st.uploads[i].total;
        if seq >= total {
            i += 1; // fully handed to the writer this session; await stash_ack
            continue;
        }
        let lo = seq as usize * STASH_CHUNK_BYTES;
        let frame = {
            let up = &st.uploads[i];
            let hi = ((seq as usize + 1) * STASH_CHUNK_BYTES).min(up.bytes.len());
            build_stash_chunk(
                &st.device_id,
                &st.keys.k_clip,
                &up.id,
                seq,
                total,
                &up.name,
                &up.mime,
                up.created_ms,
                &up.bytes[lo..hi],
            )
        };
        match frame {
            None => {
                // Chunk encryption failed — abandon this upload as Failed (retriable).
                let id_hex = st.uploads[i].id_hex.clone();
                fail_if_uploading(stash, &id_hex);
                st.uploads.remove(i);
            }
            Some(f) => match writer_try_send(out_tx, Message::Binary(f), &mut st.writer_stalled_since) {
                WriterSend::Ok => {
                    st.uploads[i].next_seq += 1;
                    st.uploads[i].last_progress = std::time::Instant::now();
                    budget -= 1;
                }
                WriterSend::Full => break, // capacity guard should prevent this; retry next tick
                WriterSend::Closed => return true,
                WriterSend::Refused => {}
            },
        }
    }
    false
}

/// On every (re)connect, rewind each journaled upload to seq 0 (idempotent full resend — the
/// relay dedups by seq) and charge one reconnect attempt; an upload that has burned
/// MAX_UPLOAD_ATTEMPTS reconnects without a stash_ack is declared Failed. This is what makes a
/// stash upload survive a mid-flight reconnect instead of being lost as a truncated prefix.
pub(super) fn resume_uploads_on_reconnect(st: &mut State, stash: &Option<Stash>) {
    st.uploads.retain(|up| {
        if up.attempts >= MAX_UPLOAD_ATTEMPTS {
            fail_if_uploading(stash, &up.id_hex);
            warn!("stash upload {} gave up after {MAX_UPLOAD_ATTEMPTS} reconnects", up.id_hex);
            false
        } else {
            true
        }
    });
    for up in st.uploads.iter_mut() {
        up.attempts += 1;
        up.next_seq = 0;
        // A reconnect IS progress: the resend starts over from seq 0, so don't carry the
        // pre-drop idle clock into the new session and fail an upload that just resumed.
        up.last_progress = std::time::Instant::now();
    }
}

/// Backstop sweep: an upload that has made NO progress (no chunk enqueued, no ack) within
/// UPLOAD_IDLE_DEADLINE is Failed even if the link never dropped — the reconnect counter only
/// advances on reconnects, so a silently-never-completing relay needs its own escape hatch.
/// Monotonic-clocked, and idle-based so a large item on a slow uplink is not killed mid-flight.
pub(super) fn expire_stale_uploads(st: &mut State, stash: &Option<Stash>, now: std::time::Instant) {
    st.uploads.retain(|up| {
        if now.duration_since(up.last_progress) > UPLOAD_IDLE_DEADLINE {
            fail_if_uploading(stash, &up.id_hex);
            warn!(
                "stash upload {} stalled — no progress for {UPLOAD_IDLE_DEADLINE:?} (sent {}/{} chunks, {:?} since start)",
                up.id_hex,
                up.next_seq,
                up.total,
                now.duration_since(up.started)
            );
            false
        } else {
            true
        }
    });
}
