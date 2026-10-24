//! Protocol 2 (v1.0): gap detection + fetch, and large images as clip_chunk streams.
//!
//! ★ The relay's live fanout stays LOSSY on purpose (a slow device must never pace the room).
//! What makes that safe is this module: every connection sees every cursor in order (the relay
//! fans each event out to its sender too), so a jump in cursors — or a pong whose head is past
//! what we have — means a frame was dropped, and `fetch` gets it back from the relay's ring.
//! The rx_high we compare against advances on every RECEIVED event, applied or not: an event
//! rejected for its epoch (a key rotation) is still a cursor we have seen, or the client would
//! fetch it forever.
//!
//! Large images travel as `clip_chunk` frames plus a small reference event, so no single frame
//! outlasts the relay's ping period (the 80s half-open loop, review_sync_health P4). The chunks
//! are transient: the relay keeps them only for `clip_fetch`, never replays them on join.
use super::*;
use crate::crypto;
use crate::platform::Clipboard;
use std::collections::{HashMap, VecDeque};
use crate::model::*;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

/// Images above this go as clip chunks (when the relay and every peer speak protocol 2).
pub(super) const CLIP_CHUNK_THRESHOLD: usize = 256 * 1024;
/// A parked reference with no chunk progress for this long asks the relay for its chunks.
pub(super) const CLIP_PARK_STALL_MS: u64 = 30_000;
/// clip_fetch attempts before a parked reference is dropped (with a warning).
pub(super) const MAX_CLIP_FETCHES: u8 = 2;
/// At most one fetch request per this window: a gap is re-checked, not hammered.
pub(super) const FETCH_DEBOUNCE_MS: u64 = 5_000;
/// Clip sets being reassembled at once; a newer set evicts the stalest.
const MAX_CLIP_IN_SETS: usize = 2;
/// Reassembled images waiting for their reference event (normally it is already here).
const CLIP_READY_TTL_MS: u64 = 5 * 60 * 1000;
/// Bytes of outgoing clip-chunk frames we queue before falling back to a single frame.
const MAX_CLIP_OUT_BYTES: usize = 64 * 1024 * 1024;
/// Clip-chunk frames handed to the writer per 250ms tick (~16 MB/s ceiling, above any uplink).
const CLIP_CHUNKS_PER_TICK: u32 = 64;

pub(super) struct ClipAccum {
    pub(super) total: u32,
    pub(super) parts: Vec<Option<Vec<u8>>>,
    pub(super) have: u32,
    pub(super) last_ms: u64,
}

pub(super) struct Parked {
    pub(super) ev: ClipEvent,
    /// Received inside a join barrier: when it completes it still goes to history only (I-08).
    pub(super) syncing: bool,
    /// Last progress (park time, a chunk, or a clip_fetch sent).
    pub(super) since: u64,
    pub(super) fetches: u8,
}

#[derive(Default)]
pub(super) struct Reliable {
    pub(super) relay_fetch: bool,
    pub(super) relay_clip_chunk: bool,
    /// Every connected/known peer speaks protocol 2 (from the roster).
    pub(super) peers_reliable: bool,
    /// Highest cursor received this session (0 = not yet known; set at the barrier).
    pub(super) rx_high: u64,
    /// Highest head a pong has reported.
    pub(super) head_seen: u64,
    pub(super) fetch_after: Option<u64>,
    pub(super) last_fetch_ms: u64,
    /// The last_cursor value the watermark file holds.
    pub(super) saved_cursor: u64,
    pub(super) clip_out: VecDeque<Vec<u8>>,
    pub(super) clip_out_bytes: usize,
    pub(super) clip_in: HashMap<String, ClipAccum>,
    pub(super) clip_ready: HashMap<String, (Vec<u8>, u64)>,
    pub(super) parked: HashMap<String, Parked>,
    pub(super) clip_fetch_req: VecDeque<String>,
    /// Device keys + membership (None when the device seed is unavailable).
    pub(super) member: Option<MemberState>,
    /// Control messages (announce / rekey) waiting for the writer.
    pub(super) pending_ctl: VecDeque<crate::membership::Ctl>,
    /// Set when the group key changed; the session loop updates its EngineConfig copy.
    pub(super) key_switched: Option<([u8; 32], u32)>,
}

/// A new session's barrier is starting: learn what this relay supports, forget the old head.
pub(super) fn on_sync_begin(st: &mut State, features: &[String]) {
    st.rel.relay_fetch = features.iter().any(|f| f == "fetch");
    st.rel.relay_clip_chunk = features.iter().any(|f| f == "clip_chunk");
    st.rel.rx_high = 0;
    st.rel.head_seen = 0;
    st.rel.fetch_after = None;
}

/// The barrier is done: everything up to its base is accounted for.
pub(super) fn on_sync_complete(st: &mut State, cursor: u64) {
    st.rel.rx_high = st.rel.rx_high.max(cursor);
}

/// Record a received cursor (event or ack). Outside a barrier, a jump past rx_high+1 means the
/// lossy fanout dropped something: ask for everything after what we had.
pub(super) fn note_rx(st: &mut State, cursor: u64) {
    let rel = &mut st.rel;
    if !st.syncing && rel.rx_high > 0 && cursor > rel.rx_high + 1 {
        debug!(have = rel.rx_high, got = cursor, "cursor gap: fetching the missed events");
        request_fetch(rel, rel.rx_high);
    }
    rel.rx_high = rel.rx_high.max(cursor);
}

/// A pong's head past rx_high = we missed the newest event(s); no later event would show it.
pub(super) fn note_head(st: &mut State, head: u64) {
    let rel = &mut st.rel;
    rel.head_seen = rel.head_seen.max(head);
    if !st.syncing && rel.rx_high > 0 && head > rel.rx_high {
        request_fetch(rel, rel.rx_high);
    }
}

fn request_fetch(rel: &mut Reliable, after: u64) {
    if !rel.relay_fetch {
        return;
    }
    rel.fetch_after = Some(rel.fetch_after.map_or(after, |a| a.min(after)));
}

pub(super) fn on_devices(st: &mut State, list: &[DeviceInfo]) {
    st.rel.peers_reliable = list.iter().filter(|d| d.device_id != st.device_hex).all(|d| d.proto >= PROTO_RELIABLE);
}

/// Chunk-set ids we hold in full — the relay skips them in the join replay.
pub(super) fn have_sets(st: &State, stash: &Option<Stash>) -> Vec<String> {
    let mut ids: Vec<String> = st.completed_chunk_ids.keys().cloned().collect();
    if let Some(s) = stash {
        if let Ok(v) = s.lock() {
            ids.extend(v.iter().filter(|e| e.status == StashStatus::Synced).map(|e| e.id.clone()));
        }
    }
    ids.sort();
    ids.dedup();
    ids.retain(|id| id.len() == 32);
    ids.truncate(100); // the relay's maxChunkSetsPerAccount
    ids
}

/// Should this image go as clip chunks? Only when it is big, the relay supports it, every peer
/// understands the reference, and the outgoing queue has room.
pub(super) fn want_clip_chunks(st: &State, png_len: usize) -> bool {
    png_len > CLIP_CHUNK_THRESHOLD
        && st.rel.relay_clip_chunk
        && st.rel.peers_reliable
        && st.rel.clip_out_bytes + png_len < MAX_CLIP_OUT_BYTES
}

/// Encrypt the image into clip-chunk frames (queued for the tick pump) and return the reference
/// the event will carry.
pub(super) fn queue_clip_chunks(st: &mut State, png: &[u8]) -> Option<ImageRef> {
    let id = crypto::random_bytes::<16>();
    let total = png.len().div_ceil(STASH_CHUNK_BYTES).max(1) as u32;
    let mut frames = Vec::with_capacity(total as usize);
    for seq in 0..total {
        let lo = seq as usize * STASH_CHUNK_BYTES;
        let hi = (lo + STASH_CHUNK_BYTES).min(png.len());
        let aad = clip_chunk_aad(&st.device_id, &id, seq, total);
        let nonce = crypto::random_bytes::<24>();
        let ct = crypto::encrypt(&st.keys.k_clip, &nonce, &aad, &png[lo..hi]).ok()?;
        frames.push(build_chunk_frame_v(CLIP_CHUNK_BIN_VER, &id, seq, total, &st.device_id, &nonce, &ct));
    }
    for f in frames {
        st.rel.clip_out_bytes += f.len();
        st.rel.clip_out.push_back(f);
    }
    Some(ImageRef { id: to_hex(&id), total, len: png.len() as u64, b3: bundle_hash_bytes(png) })
}

/// Resolve an image reference to its bytes. Ok(Some) = ready (and consumed); Ok(None) = not yet
/// here. A reassembled image that fails its length/hash check is an error, never applied.
pub(super) fn take_ready(st: &mut State, r: &ImageRef) -> Result<Option<Vec<u8>>, String> {
    let Some((png, _)) = st.rel.clip_ready.remove(&r.id) else { return Ok(None) };
    if png.len() as u64 != r.len || bundle_hash_bytes(&png) != r.b3 {
        return Err(format!("clip {} reassembled to the wrong bytes", r.id));
    }
    Ok(Some(png))
}

/// Hold a reference event until its chunks are in. Inside a join barrier no chunk will arrive
/// on its own (the relay never pushes them on join), so ask right away.
pub(super) fn park(st: &mut State, r: &ImageRef, ev: ClipEvent) {
    let syncing = st.syncing;
    let since = if syncing { 0 } else { now_ms() };
    st.rel.parked.entry(r.id.clone()).or_insert(Parked { ev, syncing, since, fetches: 0 });
    debug!(id = %r.id, total = r.total, syncing, "image reference parked until its chunks arrive");
}

/// One received clip-chunk frame. Completing a set applies the parked reference, if any.
pub(super) fn accept_clip_chunk(
    st: &mut State,
    clip: &dyn Clipboard,
    history: &Option<History>,
    flags: &Option<Flags>,
    frame: &[u8],
) {
    let Some(h) = parse_chunk_frame_v(frame, CLIP_CHUNK_BIN_VER) else { return };
    let max_total = (MAX_IMAGE_BYTES / STASH_CHUNK_BYTES + 1) as u32;
    if h.total == 0 || h.seq >= h.total || h.total > max_total || h.ct.len() > STASH_CHUNK_BYTES + 4096 {
        return;
    }
    let aad = clip_chunk_aad(&h.origin, &h.id, h.seq, h.total);
    let Ok(pt) = crypto::decrypt(&st.keys.k_clip, &h.nonce, &aad, h.ct) else {
        warn!("clip chunk failed to decrypt id={} seq={}/{}", to_hex(&h.id), h.seq, h.total);
        return;
    };
    let id = to_hex(&h.id);
    if st.rel.clip_ready.contains_key(&id) {
        return; // a duplicate (clip_fetch after the live chunks made it)
    }
    let now = now_ms();
    if !st.rel.clip_in.contains_key(&id) {
        while st.rel.clip_in.len() >= MAX_CLIP_IN_SETS {
            let Some(oldest) = st.rel.clip_in.iter().min_by_key(|(_, a)| a.last_ms).map(|(k, _)| k.clone()) else { break };
            st.rel.clip_in.remove(&oldest);
        }
        st.rel.clip_in.insert(id.clone(), ClipAccum { total: h.total, parts: vec![None; h.total as usize], have: 0, last_ms: now });
    }
    let acc = st.rel.clip_in.get_mut(&id).expect("inserted above");
    if acc.total != h.total {
        return;
    }
    acc.last_ms = now;
    if acc.parts[h.seq as usize].is_none() {
        acc.parts[h.seq as usize] = Some(pt);
        acc.have += 1;
    }
    if let Some(p) = st.rel.parked.get_mut(&id) {
        p.since = p.since.max(now); // progress
    }
    if acc.have < acc.total {
        return;
    }
    let acc = st.rel.clip_in.remove(&id).expect("present");
    let png: Vec<u8> = acc.parts.into_iter().flatten().flatten().collect();
    st.rel.clip_ready.retain(|_, (_, t)| now.saturating_sub(*t) < CLIP_READY_TTL_MS);
    st.rel.clip_ready.insert(id.clone(), (png, now));
    if let Some(p) = st.rel.parked.remove(&id) {
        let saved = st.syncing;
        st.syncing = saved || p.syncing;
        let r = apply_event(st, clip, history, flags, p.ev);
        st.syncing = saved;
        match r {
            Ok(_) => info!(id = %id, "chunked image complete and applied"),
            Err(e) => warn!(id = %id, "chunked image complete but rejected: {e}"),
        }
    }
}

/// The relay no longer holds this set: stop waiting.
pub(super) fn on_clip_gone(st: &mut State, id: &str) {
    st.rel.clip_in.remove(id);
    if st.rel.parked.remove(id).is_some() {
        warn!(id, "image chunks are gone from the relay; this image will not arrive");
    }
}

/// Tick work: the fetch request, clip_fetch requests (and parked timeouts), outgoing clip
/// chunks. Returns true if the writer is gone.
pub(super) fn pump_reliable(st: &mut State, out_tx: &tokio::sync::mpsc::Sender<Message>) -> bool {
    let now = now_ms();
    if let Some(after) = st.rel.fetch_after {
        if now.saturating_sub(st.rel.last_fetch_ms) >= FETCH_DEBOUNCE_MS {
            if let Ok(f) = serde_json::to_string(&ClientMsg::Fetch { after }) {
                match writer_try_send(out_tx, Message::Text(f), &mut st.writer_stalled_since) {
                    WriterSend::Ok => {
                        st.rel.fetch_after = None;
                        st.rel.last_fetch_ms = now;
                        // Everything up to the head we know of has now been asked for: if the ring
                        // no longer has it, asking again every 5s would not change that.
                        st.rel.rx_high = st.rel.rx_high.max(st.rel.head_seen);
                    }
                    WriterSend::Closed => return true,
                    WriterSend::Full | WriterSend::Refused => {}
                }
            }
        }
    }
    let mut give_up = Vec::new();
    for (id, p) in st.rel.parked.iter_mut() {
        if now.saturating_sub(p.since) < CLIP_PARK_STALL_MS {
            continue;
        }
        if p.fetches >= MAX_CLIP_FETCHES {
            give_up.push(id.clone());
            continue;
        }
        p.fetches += 1;
        p.since = now;
        st.rel.clip_fetch_req.push_back(id.clone());
    }
    for id in give_up {
        st.rel.parked.remove(&id);
        st.rel.clip_in.remove(&id);
        warn!(id = %id, "image chunks never completed after {MAX_CLIP_FETCHES} fetches; dropped");
    }
    while let Some(id) = st.rel.clip_fetch_req.front().cloned() {
        let Ok(f) = serde_json::to_string(&ClientMsg::ClipFetch { id }) else { break };
        match writer_try_send(out_tx, Message::Text(f), &mut st.writer_stalled_since) {
            WriterSend::Ok => {
                st.rel.clip_fetch_req.pop_front();
            }
            WriterSend::Closed => return true,
            WriterSend::Full | WriterSend::Refused => break,
        }
    }
    if st.rel.relay_fetch {
        while let Some(c) = st.rel.pending_ctl.front().cloned() {
            let Ok(f) = serde_json::to_string(&ClientMsg::Ctl { ctl: c }) else { break };
            match writer_try_send(out_tx, Message::Text(f), &mut st.writer_stalled_since) {
                WriterSend::Ok => {
                    st.rel.pending_ctl.pop_front();
                }
                WriterSend::Closed => return true,
                WriterSend::Full | WriterSend::Refused => break,
            }
        }
    }
    let mut budget = CLIP_CHUNKS_PER_TICK;
    while budget > 0 && out_tx.capacity() > WRITER_QUEUE_RESERVE {
        let Some(f) = st.rel.clip_out.pop_front() else { break };
        let n = f.len();
        match writer_try_send(out_tx, Message::Binary(f.clone()), &mut st.writer_stalled_since) {
            WriterSend::Ok => {
                st.rel.clip_out_bytes -= n;
                budget -= 1;
            }
            WriterSend::Closed => {
                st.rel.clip_out.push_front(f);
                return true;
            }
            WriterSend::Full | WriterSend::Refused => {
                st.rel.clip_out.push_front(f);
                break;
            }
        }
    }
    false
}
