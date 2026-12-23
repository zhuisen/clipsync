//! Protocol 2 (v0.10): gap detection + fetch, and large images as clip_chunk streams.
//!
//! ★ The relay's live fanout stays LOSSY on purpose (a slow device must never pace the room).
//! What makes that safe is this module: every connection sees every cursor in order (the relay
//! fans each event out to its sender too), so a jump in cursors — or a pong whose head is past
//! what we have — means a frame was dropped, and `fetch` gets it back from the relay's ring.
//! The rx_high we compare against advances on every RECEIVED event, applied or not: an event
//! rejected for its epoch (a key rotation) is still a cursor we have seen, or the client would
//! fetch it forever.
//!
//! ★ Invariant: a cursor watermark (rx_high, and the resume cursor we persist and send in hello)
//! only moves past an event that actually arrived, or that the relay has said it no longer
//! holds (`fetch_done.first`). Sending a fetch proves nothing — the reply can be lost with the
//! link — so an unanswered fetch, an unresolved gap and a parked image reference all hold the
//! resume cursor back (`resume_cursor`); the next session's ring replay then brings them back.
//!
//! Large images travel as `clip_chunk` frames plus a small reference event, so no single frame
//! outlasts the relay's ping period (the 80s half-open loop, review_sync_health P4). The chunks
//! are transient: the relay keeps them only for `clip_fetch`, never replays them on join.
use super::*;
use crate::crypto;
use crate::platform::Clipboard;
use std::collections::{HashMap, HashSet, VecDeque};
use crate::model::*;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

/// Images above this go as clip chunks (when the relay and every peer speak protocol 2).
pub(super) const CLIP_CHUNK_THRESHOLD: usize = 256 * 1024;
/// A parked reference with no chunk progress for this long asks the relay for its chunks
/// (at least; a stream slower than this waits three of its own chunk gaps, see `stall_ms`).
/// ★ Was 30s: one chunk lost on the lossy fanout cost 30–60s per image (user report 2026-11-27).
pub(super) const CLIP_PARK_STALL_MS: u64 = 5_000;
/// A clip_fetch with no answer after this long no longer blocks the next one.
pub(super) const CLIP_FETCH_REPLY_MS: u64 = 30_000;
/// clip_gone this soon after the reference means "not uploaded yet" (a pre-0.10.3 sender sends the
/// reference before its chunks), not "evicted": keep waiting.
pub(super) const CLIP_GONE_GRACE_MS: u64 = 30_000;
/// clip_fetch attempts without any chunk progress before a parked reference is dropped.
pub(super) const MAX_CLIP_FETCHES: u8 = 2;
/// A fetch with no fetch_done after this long is asked again.
pub(super) const FETCH_REPLY_TIMEOUT_MS: u64 = 30_000;
/// Parked references kept at once; past it the oldest is dropped (with a warning).
const MAX_PARKED: usize = 16;
/// Reassembled images waiting for their reference event.
const MAX_CLIP_READY: usize = 4;
/// At most one fetch request per this window: a gap is re-checked, not hammered.
pub(super) const FETCH_DEBOUNCE_MS: u64 = 5_000;
/// Clip sets being reassembled at once; a newer set evicts the stalest.
const MAX_CLIP_IN_SETS: usize = 2;
/// Reassembled images waiting for their reference event (normally it is already here).
const CLIP_READY_TTL_MS: u64 = 5 * 60 * 1000;
/// Bytes of outgoing clip-chunk frames we queue before falling back to a single frame.
const MAX_CLIP_OUT_BYTES: usize = 64 * 1024 * 1024;
/// Clip-chunk frames handed to the writer per 250ms tick (16/s, ~4 MB/s). ★ Together with the
/// stash pump (UPLOAD_CHUNKS_PER_TICK) this must stay under the relay's binary-frame rate cut
/// (main.go maxBinPerWindow per rateWindow), or a fast uplink gets disconnected mid-image.
pub(super) const CLIP_CHUNKS_PER_TICK: u32 = 4;

pub(super) struct ClipAccum {
    pub(super) total: u32,
    pub(super) parts: Vec<Option<Vec<u8>>>,
    pub(super) have: u32,
    pub(super) last_ms: u64,
    /// The longest wait between two new chunks so far: the stream's own pace.
    pub(super) max_gap: u64,
}

pub(super) struct Parked {
    pub(super) ev: ClipEvent,
    /// Received inside a join barrier: when it completes it still goes to history only (I-08).
    pub(super) syncing: bool,
    /// Last progress (park time, a chunk, or a clip_fetch sent).
    pub(super) since: u64,
    pub(super) fetches: u8,
    /// When the reference arrived (never reset; `since` is).
    pub(super) parked_at: u64,
    /// The reference event's cursor: holds the resume cursor back until the image is resolved.
    pub(super) cursor: u64,
}

/// One entry of the outgoing clip queue: a chunk frame, or the point after an image's last chunk
/// where its reference event may go out.
pub(super) enum ClipOut {
    Chunk(Vec<u8>),
    Release(String),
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
    /// A fetch that was sent and not yet answered by fetch_done: (after, sent_ms).
    pub(super) fetch_inflight: Option<(u64, u64)>,
    pub(super) last_fetch_ms: u64,
    /// Highest LIVE cursor (above the barrier base) seen while the join barrier runs.
    pub(super) live_high: u64,
    /// The cursor of the event being applied right now (for `park`).
    pub(super) cur_cursor: u64,
    /// The last_cursor value the watermark file holds.
    pub(super) saved_cursor: u64,
    pub(super) clip_out: VecDeque<ClipOut>,
    /// Chunk frames that may still go out before the next tick. ★ One budget for the tick and for
    /// the kick right after a copy, so the kick cannot exceed the relay's binary-frame rate cut.
    pub(super) clip_budget: u32,
    /// Outbox event ids whose image chunks are still queued in clip_out: not sent until released.
    pub(super) held: HashSet<String>,
    pub(super) clip_out_bytes: usize,
    pub(super) clip_in: HashMap<String, ClipAccum>,
    pub(super) clip_ready: HashMap<String, (Vec<u8>, u64)>,
    pub(super) parked: HashMap<String, Parked>,
    pub(super) clip_fetch_req: VecDeque<String>,
    /// The one clip_fetch outstanding: (id, sent_ms). The next waits for it.
    pub(super) clip_fetch_inflight: Option<(String, u64)>,
    /// Devices last seen on a pre-v0.10 protocol (see on_devices), persisted at `legacy_path`.
    pub(super) legacy: std::collections::BTreeSet<String>,
    pub(super) legacy_path: Option<std::path::PathBuf>,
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
    st.rel.fetch_inflight = None; // its reply died with the old link; resume_cursor covered it
    st.rel.live_high = 0;
    st.rel.clip_fetch_inflight = None;
    st.rel.clip_fetch_req.clear();
}

/// The barrier is done: everything up to its base is accounted for. Live events that raced the
/// barrier were buffered, not checked for gaps — and the buffer can overflow — so if any came,
/// fetch everything after the base once (duplicates are dropped by event id).
pub(super) fn on_sync_complete(st: &mut State, cursor: u64) {
    st.rel.rx_high = cursor;
    if st.rel.live_high > cursor {
        request_fetch(&mut st.rel, cursor);
    }
}

/// The relay answered a fetch: every event it still had in (after, head] has been sent (and,
/// on one ordered link, already arrived). `first` is its oldest cursor; (after, first) is gone.
pub(super) fn on_fetch_done(st: &mut State, after: u64, head: u64, first: u64) {
    st.rel.rx_high = st.rel.rx_high.max(head);
    if first > after.saturating_add(1) {
        warn!(after, first, "events between our cursor and the relay's oldest are gone (ring rolled over); they will not arrive");
    }
    if st.rel.fetch_inflight.is_some_and(|(a, _)| a >= after) {
        st.rel.fetch_inflight = None;
    }
}

/// The cursor that is safe to persist and to resume from: below every gap still being fetched
/// and every parked image reference.
pub(super) fn resume_cursor(st: &State) -> u64 {
    let mut c = st.last_cursor;
    if let Some(a) = st.rel.fetch_after {
        c = c.min(a);
    }
    if let Some((a, _)) = st.rel.fetch_inflight {
        c = c.min(a);
    }
    if let Some(p) = st.rel.parked.values().map(|p| p.cursor).filter(|c| *c > 0).min() {
        c = c.min(p - 1);
    }
    c
}

/// Record a received cursor (event or ack). Outside a barrier, a jump past rx_high+1 means the
/// lossy fanout dropped something: ask for everything after what we had.
pub(super) fn note_rx(st: &mut State, cursor: u64) {
    let rel = &mut st.rel;
    rel.cur_cursor = cursor;
    if st.syncing {
        // Inside the barrier rx_high is not known yet (sync_complete sets it); just remember
        // whether live events raced it.
        if cursor > st.barrier_base_cursor {
            rel.live_high = rel.live_high.max(cursor);
        }
        return;
    }
    if rel.rx_high > 0 && cursor > rel.rx_high + 1 {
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
    if rel.fetch_inflight.is_some_and(|(a, _)| a <= after) {
        return; // the fetch in flight already covers it
    }
    rel.fetch_after = Some(rel.fetch_after.map_or(after, |a| a.min(after)));
}

/// ★ The relay's roster is memory-only: after a relay restart (every deploy) an offline
/// pre-v0.10 device is simply absent, and would silently get image references it cannot read.
/// So every device ever seen on an old protocol is remembered (legacy_peers.json) until it shows up
/// on protocol 2, and chunking stays off while any is left.
pub(super) fn on_devices(st: &mut State, list: &[DeviceInfo]) {
    let me = st.device_hex.clone();
    let roster_ok = list.iter().filter(|d| d.device_id != me).all(|d| d.proto >= PROTO_RELIABLE);
    let before = st.rel.legacy.clone();
    for d in list.iter().filter(|d| d.device_id != me) {
        if d.proto >= PROTO_RELIABLE {
            st.rel.legacy.remove(&d.device_id);
        } else {
            st.rel.legacy.insert(d.device_id.clone());
        }
    }
    if st.rel.legacy != before {
        if let Some(p) = &st.rel.legacy_path {
            if let Err(e) = save_legacy(p, &st.rel.legacy) {
                warn!("legacy_peers.json save failed: {e}");
            }
        }
    }
    st.rel.peers_reliable = roster_ok && st.rel.legacy.is_empty();
}

/// The persisted legacy set. A missing or unreadable file is an empty set.
pub(super) fn load_legacy(path: &std::path::Path) -> std::collections::BTreeSet<String> {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_legacy(path: &std::path::Path, set: &std::collections::BTreeSet<String>) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(set).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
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
        st.rel.clip_out.push_back(ClipOut::Chunk(f));
    }
    Some(ImageRef { id: to_hex(&id), total, len: png.len() as u64, b3: bundle_hash_bytes(png) })
}

/// ★ The reference event of a chunked image waits until its chunks are handed to the writer
/// (user report 2026-11-27). Sent first, it started the receiver's wait while the chunks still sat
/// in this queue; behind a slow uplink the receiver's clip_fetch found nothing at the relay and the
/// image was dropped. Same link, same order: the relay now holds every chunk before it fans out
/// the reference.
pub(super) fn hold_until_chunks_sent(st: &mut State, event_id: &str) {
    st.rel.held.insert(event_id.to_string());
    st.rel.clip_out.push_back(ClipOut::Release(event_id.to_string()));
}

/// Send a released reference event now. Returns true if the writer is gone.
fn release_event(st: &mut State, out_tx: &tokio::sync::mpsc::Sender<Message>, id: &str) -> bool {
    st.rel.held.remove(id);
    let Some(entry) = st.outbox.iter_mut().find(|e| e.0 == id && !e.2) else { return false };
    match writer_try_send(out_tx, Message::Text(entry.1.clone()), &mut st.writer_stalled_since) {
        WriterSend::Ok => entry.2 = true,
        WriterSend::Closed => return true,
        WriterSend::Full | WriterSend::Refused => {} // no longer held: the resend tick sends it
    }
    false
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
    let cursor = st.rel.cur_cursor;
    if !st.rel.parked.contains_key(&r.id) && st.rel.parked.len() >= MAX_PARKED {
        if let Some(old) = st.rel.parked.iter().min_by_key(|(_, p)| p.cursor).map(|(k, _)| k.clone()) {
            st.rel.parked.remove(&old);
            warn!(id = %old, "too many images waiting for their chunks; dropped the oldest");
        }
    }
    st.rel.parked.entry(r.id.clone()).or_insert(Parked { ev, syncing, since, fetches: 0, parked_at: now_ms(), cursor });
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
        st.rel.clip_in.insert(id.clone(), ClipAccum { total: h.total, parts: vec![None; h.total as usize], have: 0, last_ms: now, max_gap: 0 });
    }
    let acc = st.rel.clip_in.get_mut(&id).expect("inserted above");
    if acc.total != h.total {
        return;
    }
    if acc.parts[h.seq as usize].is_none() {
        acc.parts[h.seq as usize] = Some(pt);
        if acc.have > 0 {
            acc.max_gap = acc.max_gap.max(now.saturating_sub(acc.last_ms));
        }
        acc.have += 1;
        acc.last_ms = now;
        if let Some(p) = st.rel.parked.get_mut(&id) {
            p.since = p.since.max(now); // progress (a duplicate chunk is not)
            p.fetches = 0; // the budget is for fetches that bring nothing
        }
    }
    if acc.have < acc.total {
        return;
    }
    let acc = st.rel.clip_in.remove(&id).expect("present");
    let png: Vec<u8> = acc.parts.into_iter().flatten().flatten().collect();
    sweep_clip_ready(&mut st.rel, now);
    while st.rel.clip_ready.len() >= MAX_CLIP_READY {
        let Some(old) = st.rel.clip_ready.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k.clone()) else { break };
        st.rel.clip_ready.remove(&old);
    }
    st.rel.clip_ready.insert(id.clone(), (png, now));
    if st.rel.clip_fetch_inflight.as_ref().is_some_and(|(f, _)| *f == id) {
        st.rel.clip_fetch_inflight = None;
    }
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
fn sweep_clip_ready(rel: &mut Reliable, now: u64) {
    rel.clip_ready.retain(|_, (_, t)| now.saturating_sub(*t) < CLIP_READY_TTL_MS);
}

/// The relay's clip_fetch queue was full: not an attempt, ask again later.
pub(super) fn on_clip_busy(st: &mut State, id: &str) {
    if st.rel.clip_fetch_inflight.as_ref().is_some_and(|(f, _)| f == id) {
        st.rel.clip_fetch_inflight = None;
    }
    if let Some(p) = st.rel.parked.get_mut(id) {
        p.fetches = p.fetches.saturating_sub(1);
    }
}

pub(super) fn on_clip_gone(st: &mut State, id: &str) {
    if st.rel.clip_fetch_inflight.as_ref().is_some_and(|(f, _)| f == id) {
        st.rel.clip_fetch_inflight = None;
    }
    let now = now_ms();
    if let Some(p) = st.rel.parked.get_mut(id) {
        if !p.syncing && now.saturating_sub(p.parked_at) < CLIP_GONE_GRACE_MS {
            p.fetches = p.fetches.saturating_sub(1);
            p.since = now;
            debug!(id, "clip_gone soon after the reference: chunks not uploaded yet, asking again later");
            return;
        }
    }
    st.rel.clip_in.remove(id);
    if st.rel.parked.remove(id).is_some() {
        warn!(id, "image chunks are gone from the relay; this image will not arrive");
    }
}

/// How long a parked reference may see no new chunk before it is fetched: CLIP_PARK_STALL_MS, or
/// three of the stream's own longest gaps when the link is slower than that.
fn stall_ms(rel: &Reliable, id: &str) -> u64 {
    let gap = rel.clip_in.get(id).map_or(0, |a| a.max_gap);
    CLIP_PARK_STALL_MS.max(gap.saturating_mul(3))
}

/// Tick work: the fetch request, clip_fetch requests (and parked timeouts), outgoing clip
/// chunks. Returns true if the writer is gone.
pub(super) fn pump_reliable(st: &mut State, out_tx: &tokio::sync::mpsc::Sender<Message>) -> bool {
    let now = now_ms();
    if let Some((after, sent)) = st.rel.fetch_inflight {
        if now.saturating_sub(sent) >= FETCH_REPLY_TIMEOUT_MS {
            st.rel.fetch_inflight = None;
            request_fetch(&mut st.rel, after); // no answer: ask again
        }
    }
    if let Some(after) = st.rel.fetch_after {
        if now.saturating_sub(st.rel.last_fetch_ms) >= FETCH_DEBOUNCE_MS {
            if let Ok(f) = serde_json::to_string(&ClientMsg::Fetch { after }) {
                match writer_try_send(out_tx, Message::Text(f), &mut st.writer_stalled_since) {
                    WriterSend::Ok => {
                        // Not answered yet: rx_high moves on fetch_done, not here.
                        st.rel.fetch_after = None;
                        st.rel.fetch_inflight = Some((after, now));
                        st.rel.last_fetch_ms = now;
                    }
                    WriterSend::Closed => return true,
                    WriterSend::Full | WriterSend::Refused => {}
                }
            }
        }
    }
    sweep_clip_ready(&mut st.rel, now);
    // One clip_fetch outstanding at a time: the relay serves them in order, and a burst of them
    // (a joiner with many parked images) would trip its text-frame rate cut.
    if st.rel.clip_fetch_inflight.as_ref().is_some_and(|(id, sent)| {
        now.saturating_sub(*sent) >= CLIP_FETCH_REPLY_MS || !st.rel.parked.contains_key(id)
    }) {
        st.rel.clip_fetch_inflight = None;
    }
    let mut give_up = Vec::new();
    let mut next: Option<(String, u64)> = None;
    for (id, p) in st.rel.parked.iter() {
        if now.saturating_sub(p.since) < stall_ms(&st.rel, id) {
            continue;
        }
        if p.fetches >= MAX_CLIP_FETCHES {
            give_up.push(id.clone());
        } else if next.as_ref().is_none_or(|(_, c)| p.cursor < *c) {
            next = Some((id.clone(), p.cursor));
        }
    }
    for id in give_up {
        st.rel.parked.remove(&id);
        st.rel.clip_in.remove(&id);
        warn!(id = %id, "image chunks never completed after {MAX_CLIP_FETCHES} fetches; dropped");
    }
    if st.rel.clip_fetch_inflight.is_none() && st.rel.clip_fetch_req.is_empty() {
        if let Some((id, _)) = next {
            if let Some(p) = st.rel.parked.get_mut(&id) {
                p.fetches += 1;
                p.since = now;
            }
            st.rel.clip_fetch_req.push_back(id);
        }
    }
    while let Some(id) = st.rel.clip_fetch_req.front().cloned() {
        let Ok(f) = serde_json::to_string(&ClientMsg::ClipFetch { id }) else { break };
        match writer_try_send(out_tx, Message::Text(f), &mut st.writer_stalled_since) {
            WriterSend::Ok => {
                if let Some(id) = st.rel.clip_fetch_req.pop_front() {
                    st.rel.clip_fetch_inflight = Some((id, now));
                }
            }
            WriterSend::Closed => return true,
            WriterSend::Full | WriterSend::Refused => break,
        }
    }
    st.rel.clip_budget = CLIP_CHUNKS_PER_TICK;
    pump_clip_out(st, out_tx)
}

/// Hand queued clip chunks (and the references they release) to the writer, within the tick's
/// budget. Returns true if the writer is gone.
pub(super) fn pump_clip_out(st: &mut State, out_tx: &tokio::sync::mpsc::Sender<Message>) -> bool {
    while out_tx.capacity() > WRITER_QUEUE_RESERVE {
        let f = match st.rel.clip_out.pop_front() {
            None => break,
            Some(ClipOut::Release(id)) => {
                if release_event(st, out_tx, &id) {
                    return true;
                }
                continue;
            }
            Some(ClipOut::Chunk(f)) if st.rel.clip_budget > 0 => f,
            Some(chunk) => {
                st.rel.clip_out.push_front(chunk);
                break;
            }
        };
        let n = f.len();
        match writer_try_send(out_tx, Message::Binary(f.clone()), &mut st.writer_stalled_since) {
            WriterSend::Ok => {
                st.rel.clip_out_bytes -= n;
                st.rel.clip_budget -= 1;
            }
            WriterSend::Closed => {
                st.rel.clip_out.push_front(ClipOut::Chunk(f));
                return true;
            }
            WriterSend::Full | WriterSend::Refused => {
                st.rel.clip_out.push_front(ClipOut::Chunk(f));
                break;
            }
        }
    }
    false
}
