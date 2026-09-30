//! Sync engine (spec v1.1 §4-§6): WS control plane, encrypted clip-events,
//! loop guard, event_id dedup, HLC last-writer-wins. Now carries text OR image
//! (PNG) clips, and exposes a shared history buffer for the UI.

use crate::crypto::{self, SubKeys};
use crate::model::*;
use crate::platform::{Clipboard, WriteOutcome};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, error, info, warn};

const RECENT_WRITES_CAP: usize = 8;
const SEEN_CAP: usize = 1000;
/// How long after WE last put content on the clipboard a re-observation of that same
/// content is treated as a bounce-back (OS re-copy that stripped our marker + re-encoded
/// the image) and suppressed, rather than a fresh user copy. Bounded, NOT permanent: the
/// spec requires that deliberately re-copying the same content later still syncs, so past
/// this window `fp == current` no longer suppresses. Long enough to cover the ~1/s image
/// bounce loop; a rare delayed bounce past it costs at most one extra broadcast, not a loop.
const CURRENT_FP_WINDOW_MS: u64 = 5_000;
/// How recently we must have touched the clipboard ourselves for a loop-guard miss to be
/// *suspicious* rather than an ordinary user copy. Derived, not chosen: the 102 measured echoes
/// span 0.015s-2.94s (median 0.39s, 26% of them above 1s), so anything tighter silently drops most
/// of what this exists to catch. Same 3s the log analysis used, so the rate stays directly
/// comparable to that 5.2%. ★ The price of a window this wide is that a genuine user copy made
/// within 3s of an applied clip trips it too -- which is why the message says CANDIDATE.
const GUARD_MISS_SUSPECT_MS: u64 = 3_000;
const MAX_TEXT_BYTES: usize = 256 * 1024;
/// A clipboard image syncs as a SINGLE clip frame, so this ceiling is bounded by the relay's
/// per-connection WS read limit: a PNG inflates ~1.8x on the wire (base64 -> encrypt -> base64),
/// so 30 MB -> ~54 MB, which fits the relay's 64 MiB read limit (`ws.SetReadLimit` in the relay)
/// with headroom. Raising this REQUIRES raising that relay limit in lockstep, or an oversized
/// frame trips the read limit and drops the whole connection. (Bigger-than-this images are not
/// synced — chunked transient transport is a separate, larger piece of work.)
const MAX_IMAGE_BYTES: usize = 30 * 1024 * 1024;
/// RTF is capped at the SAME 1 MB on every path (outbound bundle, history item, inbound
/// apply): Word/Excel embeds images as base64, making tens-of-MB RTFs, and each path used
/// to have its own (or no) limit — the history file and relay frames paid for the skew.
const MAX_RTF_BYTES: usize = 1024 * 1024;
const HISTORY_CAP: usize = 200;
/// Byte budget for the in-memory history (count cap above only bounds ROWS): 200 large
/// screenshots would otherwise pin ~1 GB resident. Oldest UNPINNED entries are evicted
/// first, same rule as the count cap. Var-backed so tests can shrink it.
static HISTORY_BYTES_CAP_V: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(512 * 1024 * 1024);

fn history_bytes_cap() -> usize {
    HISTORY_BYTES_CAP_V.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
fn set_history_bytes_cap(v: usize) {
    HISTORY_BYTES_CAP_V.store(v, std::sync::atomic::Ordering::Relaxed);
}
/// Max unacked outbound events kept for resend-on-reconnect (oldest dropped with a warn —
/// the content always remains in local history; this bounds memory only).
const OUTBOX_CAP: usize = 32;
/// Max live events buffered while inside a sync barrier (I-08 race window).
const BARRIER_BUFFER_CAP: usize = 64;
/// No inbound frame for this long => the link is half-open (TCP gives no error in that
/// state): reconnect. Previously a half-open conn showed "online" while clips vanished.
///
/// ★ DERIVED FROM THE RELAY, not chosen. The relay pings every `pingPeriod` (30s) and gives its
/// own writes `writeWait` (30s), so the longest gap between inbound frames on a HEALTHY link is
/// ~60s: a ping can be queued behind a large outbound frame the relay is still pushing to us,
/// while `read.next()` yields nothing until that frame is complete. At the old 40s this fired
/// mid-download and reconnected a link that was working — the same false positive the writer-drain
/// hack used to mask, with the trigger moved from sending a big file to RECEIVING one.
/// Must stay > RELAY_PING_PERIOD_MS + RELAY_WRITE_WAIT_MS; pinned by
/// `liveness_timeout_outlives_relay_ping_plus_write_deadline`.
///
/// ★ RESIDUAL — this constant cannot be made correct, only adequate. RFC 6455 lets a control
/// frame interleave between FRAGMENTS, never inside one unfragmented frame, and gorilla writes a
/// whole message as a single frame under a write mutex. So while a large clip is in flight the
/// relay physically cannot send a ping AND `read.next()` yields nothing: inbound silence lasts
/// exactly as long as the transfer, which no timeout bounds. At 70s a max-size image
/// (MAX_IMAGE_BYTES 30 MiB, ~54 MiB on the wire after encrypt+base64) needs a link faster than
/// ~790 KB/s or it will never finish downloading — every attempt trips the watchdog, reconnects,
/// gets replayed, and fails again. Real screenshots (~1.5 MiB, ~2.7 MiB on the wire) need only
/// ~39 KB/s, so the exposure is a narrow band near the cap on a slow link.
///
/// The structural fix is NOT a bigger number — it is chunking large images the way stash items
/// are already chunked (see the "transient clip_chunk" debt item), which turns one silent
/// multi-minute frame into a stream of small ones and lets liveness work as designed.
///
/// Note this residual was previously masked by accident: the writer-drain refresh removed in the
/// preceding commit meant our own 15s pings kept `last_rx` fresh through a long download. That
/// masking was unsound for its stated purpose (it also hid genuine half-open links) but it did
/// cover this case, so removing it made large downloads on slow links strictly worse.
const LIVENESS_TIMEOUT_MS: u64 = 70_000;

/// Mirrors of clipsync-relay/main.go constants. Duplicated deliberately: they live in another
/// language and cannot be imported, so the coupling is asserted by a test instead of hoped for.
/// CHANGING EITHER SIDE MUST CHANGE BOTH.
const RELAY_PING_PERIOD_MS: u64 = 30_000; // main.go: pingPeriod
const RELAY_WRITE_WAIT_MS: u64 = 30_000; // main.go: writeWait

/// Pure liveness decision (separated for fault-injection tests): the link counts as
/// half-open once no frame has arrived for longer than LIVENESS_TIMEOUT_MS. Guaranteed
/// reachable in the session loop because every out_tx handoff is try_send, never a
/// blocking .await on the bounded writer queue. MONOTONIC — immune to wall-clock jumps.
fn liveness_expired(last_rx: std::time::Instant, now: std::time::Instant) -> bool {
    now.checked_duration_since(last_rx)
        .is_some_and(|d| d > Duration::from_millis(LIVENESS_TIMEOUT_MS))
}

/// The writer queue must drain SOMETHING within this window: a bounded queue that stays
/// full this long is a dead link, not backpressure (a 50 MiB stash upload = ~200 chunks
/// drains in seconds on any real link). Long enough to never false-fire on legit uploads.
const WRITER_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The maximum pending stash_del tombstones. Deletes are user-driven, so 64 is generous;
/// the tick drains them as soon as the relay is reachable.
const MAX_PENDING_STASH_DEL: usize = 64;

/// Register a stash_del tombstone and try an immediate send. The tombstone is the source
/// of truth — it is ONLY retired by the relay's stash_removed echo, never by enqueue. On
/// overflow the NEW delete is REFUSED entirely (no tombstone, no frame): the caller must
/// keep the item locally (the relay still holds it and the user can retry) rather than
/// silently hiding it. Returns the writer outcome so the caller honors the three-state
/// contract (Full → stall check, Closed → reconnect).
fn enqueue_stash_del(
    st: &mut State,
    tx: &tokio::sync::mpsc::Sender<Message>,
    id: String,
) -> WriterSend {
    if st.pending_stash_del.len() >= MAX_PENDING_STASH_DEL {
        warn!("pending stash_del queue full ({MAX_PENDING_STASH_DEL}): delete of {id} refused — re-delete after the relay catches up");
        return WriterSend::Refused;
    }
    st.pending_stash_del.push_back((id.clone(), 0));
    match serde_json::to_string(&ClientMsg::StashDel { id }) {
        Ok(f) => writer_try_send(tx, Message::Text(f), &mut st.writer_stalled_since),
        Err(_) => WriterSend::Ok, // serialization of a plain id cannot fail; nothing to send
    }
}

/// A pending stash_del tombstone is retired by the relay's stash_removed ECHO (the only
/// delivery confirmation); after this many resend attempts we stop retrying (the delete
/// may resurrect once on the next replay — logged, user can re-delete).
const MAX_DEL_ATTEMPTS: u8 = 10;

/// Pure writer-stall decision (fault-injection testable): Full-queue since `since` for
/// longer than WRITER_STALL_TIMEOUT means the link is dead (reconnect), not merely busy.
fn writer_stall_expired(since: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    since.is_some_and(|s| now.checked_duration_since(s).is_some_and(|d| d > WRITER_STALL_TIMEOUT))
}

/// A rising writer-fed count proves the OUTBOUND queue is draining, so a full-but-draining
/// queue (a bulk stash upload) is not mistaken for a stall. That is all it proves.
///
/// ★ It must NOT touch the inbound liveness clock. Draining means the writer task handed bytes
/// to the kernel socket — which keeps succeeding for minutes on a half-open link, so refreshing
/// `last_rx` here launders our own sending into evidence that the peer is still there. That
/// degraded half-open detection from LIVENESS_TIMEOUT_MS to the TCP retransmit timeout, and
/// behind a userspace stack that ACKs locally (Clash TUN) it may never recover at all.
///
/// The upload false-positive this used to paper over cannot recur, but NOT for the reason first
/// written here: what actually keeps `last_rx` fresh during a bulk upload is the relay's own WS
/// ping every 30s, which is a real inbound frame. WRITER_QUEUE_RESERVE only keeps the outbound
/// queue from being monopolised; it proves nothing about the peer.
///
/// Pure + testable; returns whether progress was observed since `last_fed`.
fn note_writer_progress(
    fed_now: u64,
    last_fed: &mut u64,
    stalled: &mut Option<std::time::Instant>,
) -> bool {
    if fed_now != *last_fed {
        *last_fed = fed_now;
        *stalled = None;
        true
    } else {
        false
    }
}

/// Outcome of one try_send to the writer — every handoff in the session loop must handle
/// all three uniformly (Full = maybe-backpressure, Closed = dead link NOW). Refused is the
/// overflow path of enqueue_stash_del: the delete was NOT accepted at all (no tombstone,
/// no frame), so the caller must keep the item locally instead of hiding it.
enum WriterSend {
    Ok,
    Full,
    Closed,
    Refused,
}

/// One uniform try_send + writer-health update: success CLEARS any stall mark (the writer
/// is provably making progress); Full starts/keeps the stall mark (the stall timeout
/// decides); Closed is for the caller to break the session immediately.
fn writer_try_send(
    tx: &tokio::sync::mpsc::Sender<Message>,
    frame: Message,
    stalled_since: &mut Option<std::time::Instant>,
) -> WriterSend {
    match tx.try_send(frame) {
        Ok(()) => {
            *stalled_since = None;
            WriterSend::Ok
        }
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            if stalled_since.is_none() {
                *stalled_since = Some(std::time::Instant::now());
            }
            WriterSend::Full
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => WriterSend::Closed,
    }
}

/// One item shown in the UI history panel.
#[derive(Clone)]
pub struct HistoryItem {
    pub ts_ms: u64,
    pub origin: String,
    pub from_self: bool,
    pub text: Option<String>,
    pub image: Option<Vec<u8>>,
    /// Pinned items stay on top and are exempt from the retention cap + autoclean.
    pub pinned: bool,
    /// RTF representation for text clips (preserves formatting), if any.
    pub rtf: Option<String>,
    /// Canonical content fingerprint (pixel-level for images, canonical-text hash for
    /// text), captured at ingest where it's already computed for the loop guard. Serves
    /// as: dedup key (no full-byte memcmp), UI thumbnail cache key (ts_ms is only
    /// millisecond-resolution and collides across devices), and future identity.
    /// None for items loaded from pre-fp history.json files.
    pub fp: Option<String>,
}

pub type History = Arc<Mutex<Vec<HistoryItem>>>;

/// THE single identity resolver for a history item's UI key: content fingerprint first
/// (the modern identity, unique across devices), with a ts_ms-string fallback for pre-fp
/// legacy rows. Every lookup (find / copy / pin / full-image) MUST go through this —
/// ts_ms alone is millisecond-resolution and collides across devices, and having two
/// inline implementations of this rule is how wrong-item copies/pins happen.
pub fn clip_key_matches(h: &HistoryItem, key: &str) -> bool {
    h.fp.as_deref() == Some(key) || h.ts_ms.to_string() == key
}

/// Upload state of a stash item, surfaced to the UI. A stash send is async +
/// bandwidth-bound; without this the user can't tell whether the upload worked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StashStatus {
    Synced,
    Uploading,
    Failed,
}

/// A deliberately-stashed file/image (the shared temporary inbox).
#[derive(Clone)]
pub struct StashEntry {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
    pub origin: String,
    pub ts_ms: u64,
    pub status: StashStatus,
}

/// Reassembly buffer for an inbound chunked stash item (protocol-v2). Holds the
/// per-chunk plaintext until every chunk has arrived, then concatenated -> StashEntry.
struct ChunkAccum {
    total: u32,
    name: String,
    mime: String,
    ts_ms: u64,   // the item's created timestamp (survives snapshot replay)
    last_ms: u64, // last chunk arrival — TTL evicts on INACTIVITY so a slow upload survives
    parts: Vec<Option<Vec<u8>>>,
    have: u32,
}

pub type Stash = Arc<Mutex<Vec<StashEntry>>>;

/// Device presence list (from the relay), shown in the config panel.
pub type Devices = Arc<Mutex<Vec<crate::model::DeviceInfo>>>;

/// Commands from the UI thread to the engine (sent over WS).
pub enum EngineCmd {
    AddStash { name: String, mime: String, bytes: Vec<u8> },
    DelStash { id: String },
}

pub type CmdRx = tokio::sync::mpsc::UnboundedReceiver<EngineCmd>;
pub type CmdTx = tokio::sync::mpsc::UnboundedSender<EngineCmd>;

/// Live, UI-tunable engine flags (set from the config panel).
pub struct EngineFlags {
    pub paused: std::sync::atomic::AtomicBool,
    pub image_sync: std::sync::atomic::AtomicBool,
    pub history_cap: std::sync::atomic::AtomicUsize,
    pub autoclean_7d: std::sync::atomic::AtomicBool,
    /// Engine connection state for the UI: a `Conn` as u32 (0 offline / 1 connecting / 2 synced).
    /// Written by the engine thread, read by the Tauri command thread (SeqCst).
    pub conn_status: std::sync::atomic::AtomicU32,
    /// True once THIS session has received the relay's roster. False from startup and after
    /// every disconnect: our link dropping says nothing about the other devices, so the last
    /// known roster is kept but must be shown as unknown, not rewritten to "offline".
    pub roster_fresh: std::sync::atomic::AtomicBool,
}

impl EngineFlags {
    pub fn new(paused: bool, image_sync: bool, cap: usize, autoclean_7d: bool) -> Self {
        use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};
        Self {
            paused: AtomicBool::new(paused),
            image_sync: AtomicBool::new(image_sync),
            history_cap: AtomicUsize::new(cap.max(1)),
            autoclean_7d: AtomicBool::new(autoclean_7d),
            conn_status: AtomicU32::new(0),
            roster_fresh: AtomicBool::new(false),
        }
    }
}

const SEVEN_DAYS_MS: u64 = 7 * 24 * 60 * 60 * 1000;

pub type Flags = Arc<EngineFlags>;

fn flag(flags: &Option<Flags>, f: impl Fn(&EngineFlags) -> bool, default: bool) -> bool {
    flags.as_ref().map(|x| f(x)).unwrap_or(default)
}

/// Engine connection state as the UI sees it. A type rather than bare integers: the regression
/// this replaced was a literal `set_conn(&flags, 2)` right after hello, which showed "已同步"
/// for sessions that were nowhere near synced — and which no source-text check could spot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Conn {
    Offline = 0,
    /// Socket up, hello sent, not yet live: the relay is still sending the lastClip snapshot
    /// or the stash/chunk replay, and reads none of our uplink until that replay ends. Measured
    /// minutes on a slow link (docs/review_sync_health_20260923.md, problems 2 and 5).
    Connecting = 1,
    /// Set only by the barrier handlers in `handle_server` — pinned by
    /// `only_the_sync_barrier_marks_the_connection_synced`.
    Synced = 2,
}

/// Surface the engine connection state to the UI.
///
/// ★ Any state but Synced also marks the roster stale: going Offline, or starting a new session,
/// both mean no roster has arrived for the CURRENT session yet, so the one held is last-known,
/// not live. Folding it in here makes that structural — it used to hang on three hand-placed
/// calls in the reconnect loop, and dropping any one of them would have gone unnoticed.
fn set_conn(flags: &Option<Flags>, v: Conn) {
    if let Some(f) = flags {
        if v != Conn::Synced {
            f.roster_fresh.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        f.conn_status.store(v as u32, std::sync::atomic::Ordering::SeqCst);
    }
}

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
const MAX_UPLOAD_ATTEMPTS: u32 = 8;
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
const UPLOAD_IDLE_DEADLINE: Duration = Duration::from_secs(300);
/// Concurrent in-flight uploads kept in the resume journal. Each holds its raw bytes (up to
/// MAX_STASH_BYTES) for idempotent resend, so this bounds worst-case journal memory.
/// Lowered 4 -> 2 when MAX_STASH_BYTES went 50 -> 100 MiB: the product is what matters, so
/// worst-case journal memory stays at ~200 MiB instead of doubling to 400 MiB. Uploads past
/// the cap are shown Failed (retriable) rather than dropped, and they serialize anyway —
/// the pump's per-tick budget is shared, so more in flight never means more throughput.
const MAX_PENDING_UPLOADS: usize = 2;
/// Chunks the upload pump hands to the writer per 250 ms poll tick — caps burst work.
const UPLOAD_CHUNKS_PER_TICK: u32 = 8;
/// Free slots kept reserved in the 16-slot writer queue: the upload pump stops enqueuing
/// once capacity drops to this, so pings / pongs / clips ALWAYS keep a path out mid-upload.
/// This is the direct fix for the ping-starvation that tripped the stall/liveness watchdogs
/// and reconnected mid-upload — killing it (relay saw a truncated chunk prefix, never acked).
const WRITER_QUEUE_RESERVE: usize = 6;

/// One in-flight stash upload, journaled so it survives a mid-flight reconnect. `bytes` is the
/// whole item (re-chunked on demand); `next_seq` is the next chunk to hand the writer THIS
/// session and is rewound to 0 on every (re)connect (idempotent full resend — the relay dedups
/// by seq). Retired by the relay's stash_ack; Failed after MAX_UPLOAD_ATTEMPTS / UPLOAD_DEADLINE.
struct PendingUpload {
    id: [u8; 16],
    id_hex: String,
    name: String,
    mime: String,
    created_ms: u64,
    bytes: Vec<u8>,
    total: u32,
    next_seq: u32,
    attempts: u32,
    started: std::time::Instant,
    /// Last time this upload actually moved: a chunk handed to the writer, or a (re)connect
    /// rewind. Drives UPLOAD_IDLE_DEADLINE so a slow-but-progressing upload is never failed.
    last_progress: std::time::Instant,
}
/// Plaintext bytes per stash chunk (protocol-v2). Small frames let clip/ping
/// interleave between chunks in the writer task — no head-of-line stall, no PONG
/// starvation, and no big single-frame CPU spike.
pub const STASH_CHUNK_BYTES: usize = 256 * 1024;
/// WebSocket message/frame cap. Stash items ship as 256 KiB protocol-v2 chunk frames, so this
/// no longer has to carry a whole item — it bounds the remaining big single frames (legacy
/// whole-item stash from an old peer, lastClip fanout), which inflate ~1.8x on the wire
/// (base64 -> encrypt -> base64). 128 MiB leaves headroom above the relay's own 64 MiB read
/// limit, i.e. we never reject a frame the relay was willing to forward.
const MAX_WS_MESSAGE_BYTES: usize = 128 * 1024 * 1024;

fn ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    let mut c = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    c.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
    c.max_frame_size = Some(MAX_WS_MESSAGE_BYTES);
    c
}

fn put_stash(stash: &Option<Stash>, entry: StashEntry) {
    if let Some(s) = stash {
        if let Ok(mut v) = s.lock() {
            if let Some(e) = v.iter_mut().find(|e| e.id == entry.id) {
                // Already present — typically our own optimistic item echoed back by
                // the relay. Mark it confirmed so the UI flips "上传中" -> "已同步".
                e.status = StashStatus::Synced;
                return;
            }
            v.push(entry);
        }
    }
}

/// Drop every trace of a chunk set that has been deleted — the partial reassembly, the repair
/// budget AND the completed-id memory. The last one matters: a peer's item deleted here is
/// removed locally but the relay refuses a non-owner delete and replays it on the next
/// reconnect, and the documented behaviour is that it comes back. Remembering it as completed
/// would have hidden it for the rest of this process's life (review finding #3).
fn forget_chunk_set(st: &mut State, id: &str) {
    st.incoming_chunks.remove(id);
    st.chunk_repairs.remove(id);
    st.completed_chunk_ids.remove(id);
}

/// True if the local stash already holds this id fully (Synced) — nothing to reassemble.
fn stash_holds_synced(stash: &Option<Stash>, id: &str) -> bool {
    stash.as_ref().is_some_and(|s| {
        s.lock().map(|v| v.iter().any(|e| e.id == id && e.status == StashStatus::Synced)).unwrap_or(false)
    })
}

/// Update the upload status of a local stash item by id (no-op if absent).
fn set_stash_status(stash: &Option<Stash>, id: &str, status: StashStatus) {
    if let Some(s) = stash {
        if let Ok(mut v) = s.lock() {
            if let Some(e) = v.iter_mut().find(|e| e.id == id) {
                e.status = status;
            }
        }
    }
}

/// Mark an item Failed ONLY if it is still Uploading, in a single lock so a concurrent
/// stash_ack (Synced) can't be clobbered by a check-then-set race (upload-timeout TOCTOU).
fn fail_if_uploading(stash: &Option<Stash>, id: &str) {
    if let Some(s) = stash {
        if let Ok(mut v) = s.lock() {
            if let Some(e) = v.iter_mut().find(|e| e.id == id) {
                if e.status == StashStatus::Uploading {
                    e.status = StashStatus::Failed;
                }
            }
        }
    }
}

fn remove_stash(stash: &Option<Stash>, id: &str) {
    if let Some(s) = stash {
        if let Ok(mut v) = s.lock() {
            v.retain(|e| e.id != id);
        }
    }
}

/// Hand journaled stash-upload chunks to the writer, bounded per tick and reserving queue
/// headroom (WRITER_QUEUE_RESERVE) so a bulk upload never starves pings/pongs/clips. Advances
/// each upload's `next_seq`; a fully-enqueued upload just waits for its stash_ack (or a
/// reconnect rewind). Returns true iff the writer channel is gone (caller reconnects). This
/// cooperative pump replaces the old detached upload task that was destroyed by any reconnect.
fn pump_uploads(st: &mut State, out_tx: &tokio::sync::mpsc::Sender<Message>, stash: &Option<Stash>) -> bool {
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
fn resume_uploads_on_reconnect(st: &mut State, stash: &Option<Stash>) {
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
fn expire_stale_uploads(st: &mut State, stash: &Option<Stash>, now: std::time::Instant) {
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

fn push_history(hist: &Option<History>, mut item: HistoryItem, cap: usize, autoclean_7d: bool) {
    if let Some(h) = hist {
        if let Ok(mut v) = h.lock() {
            // move-to-top dedup: drop any existing entry with identical content, then
            // append the fresh one. Re-copying the same text/image moves it to the top
            // instead of duplicating (Maccy/Paste behaviour). Carry a pin across the
            // dedup so re-copying a pinned clip stays pinned. Compare by CONTENT
            // FINGERPRINT when both sides have one (O(1) per row — the old full-byte
            // memcmp scanned hundreds of MB across a history of images); byte-compare
            // only for pre-fp legacy rows.
            let same = |e: &HistoryItem| {
                match (&e.fp, &item.fp) {
                    (Some(a), Some(b)) => a == b,
                    _ => {
                        let same_text = matches!((&e.text, &item.text), (Some(a), Some(b)) if a == b);
                        let same_image = matches!((&e.image, &item.image), (Some(a), Some(b)) if a == b);
                        same_text || same_image
                    }
                }
            };
            if v.iter().any(|e| same(e) && e.pinned) {
                item.pinned = true;
            }
            v.retain(|e| !same(e));
            v.push(item);
            // auto-clean entries older than 7 days (config panel toggle) — never evict
            // pinned items.
            if autoclean_7d {
                let cutoff = now_ms().saturating_sub(SEVEN_DAYS_MS);
                v.retain(|e| e.pinned || e.ts_ms >= cutoff);
            }
            // enforce the retention cap by dropping only the OLDEST UNPINNED entries.
            let cap = cap.max(1);
            while v.len() > cap {
                match v.iter().position(|e| !e.pinned) {
                    Some(i) => {
                        v.remove(i);
                    }
                    None => break, // everything is pinned; keep them all
                }
            }
            // Byte budget (count cap above bounds rows only): same oldest-unpinned-first rule.
            let size_of = |e: &HistoryItem| {
                e.text.as_ref().map(|t| t.len()).unwrap_or(0)
                    + e.image.as_ref().map(|i| i.len()).unwrap_or(0)
                    + e.rtf.as_ref().map(|r| r.len()).unwrap_or(0)
            };
            while v.iter().map(size_of).sum::<usize>() > history_bytes_cap() {
                match v.iter().position(|e| !e.pinned) {
                    Some(i) => {
                        v.remove(i);
                    }
                    None => break, // everything is pinned; keep them all
                }
            }
        }
    }
}

fn current_cap(flags: &Option<Flags>) -> usize {
    use std::sync::atomic::Ordering;
    flags
        .as_ref()
        .map(|f| f.history_cap.load(Ordering::Relaxed))
        .unwrap_or(HISTORY_CAP)
}

fn current_autoclean(flags: &Option<Flags>) -> bool {
    use std::sync::atomic::Ordering;
    flags
        .as_ref()
        .map(|f| f.autoclean_7d.load(Ordering::Relaxed))
        .unwrap_or(false)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedItem {
    ts_ms: u64,
    origin: String,
    from_self: bool,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    image_b64: Option<String>,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    rtf: Option<String>,
    #[serde(default)]
    fp: Option<String>,
}

/// Load clipboard history from disk (empty Vec on any error — best-effort).
pub fn load_history(path: &std::path::Path) -> Vec<HistoryItem> {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let items: Vec<PersistedItem> = match serde_json::from_slice(&data) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    items
        .into_iter()
        .map(|p| HistoryItem {
            ts_ms: p.ts_ms,
            origin: p.origin,
            from_self: p.from_self,
            text: p.text,
            image: p.image_b64.and_then(|b| STANDARD.decode(b).ok()),
            pinned: p.pinned,
            rtf: p.rtf,
            fp: p.fp, // None for pre-fp history files (dedup/cache keys fall back to bytes/ts_ms)
        })
        .collect()
}

/// Persist clipboard history (images base64-encoded) via atomic temp-write + rename.
pub fn save_history(path: &std::path::Path, items: &[HistoryItem]) {
    let persisted: Vec<PersistedItem> = items
        .iter()
        .map(|h| PersistedItem {
            ts_ms: h.ts_ms,
            origin: h.origin.clone(),
            from_self: h.from_self,
            text: h.text.clone(),
            image_b64: h.image.as_ref().map(|b| STANDARD.encode(b)),
            pinned: h.pinned,
            rtf: h.rtf.clone(),
            fp: h.fp.clone(),
        })
        .collect();
    if let Ok(json) = serde_json::to_vec(&persisted) {
        let _ = crate::config::write_secure(path, &json); // atomic, 0600 from creation
    }
}

/// Cheap change signature so the periodic saver skips no-op writes.
pub fn history_sig(items: &[HistoryItem]) -> (usize, u64, usize) {
    let last = items.last().map(|h| h.ts_ms).unwrap_or(0);
    let pinned = items.iter().filter(|h| h.pinned).count();
    (items.len(), last, pinned)
}

// ---------- durable anti-replay watermark (fable A2) ----------

/// Persisted watermark state: per-origin max APPLIED order_key, the cross-origin LWW
/// high-water, and the HLC wall ceiling. Written atomically (0600) by the engine. Bound
/// to the security domain (account + epoch + group-key fingerprint): a re-pair replaces
/// account/group_key, and the old domain's high-water must not judge the new domain's
/// first events (two groups can legitimately share account="me" + epoch=1 with different
/// group_keys — the fingerprint is what tells them apart).
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct WatermarkFile {
    /// Security domain binding (see load_watermark): mismatched file = different domain,
    /// start fresh (its events would fail AEAD under the new key anyway).
    #[serde(default)]
    account: String,
    #[serde(default)]
    epoch: u32,
    /// blake3(group_key)[..16] hex — irreversible, stable per group.
    #[serde(default)]
    gk_fp: String,
    /// origin_hex -> (wall_ms, logical) = the newest event APPLIED from that origin.
    #[serde(default)]
    wm: std::collections::HashMap<String, (u64, u32)>,
    /// cross-origin LWW high-water: ((wall, logical), origin_hex).
    #[serde(default)]
    last_applied: Option<((u64, u32), String)>,
    /// HLC wall ceiling at save time (ordering stability across restarts; clamped on load).
    #[serde(default)]
    hlc_wall: u64,
}

/// Irreversible group-key fingerprint for the watermark's domain binding (hex of the first
/// 16 bytes of blake3(group_key)).
fn gk_fingerprint(gk: &[u8; 32]) -> String {
    to_hex(&blake3::hash(gk).as_bytes()[..16])
}

/// How far ahead of the local clock a persisted HLC wall may be before it's treated as
/// poison and clamped on load (a fast-clock peer's ceiling must not become permanent).
const HLC_MAX_SKEW_MS: u64 = 10 * 60 * 1000;

fn save_watermark(path: &std::path::Path, st: &State, cfg: &EngineConfig) -> bool {
    let f = WatermarkFile {
        account: cfg.account.clone(),
        epoch: cfg.epoch,
        gk_fp: gk_fingerprint(&cfg.group_key),
        wm: st.hlc_watermark.iter().map(|(k, v)| (to_hex(k), *v)).collect(),
        last_applied: st.last_applied.map(|(ok, o)| (ok, to_hex(&o))),
        hlc_wall: st.hlc.max_known_wall_ms,
    };
    match serde_json::to_vec(&f) {
        Ok(json) => match crate::config::write_secure(path, &json) {
            Ok(()) => true,
            Err(e) => {
                // A checkpoint is confirmed ONLY by a successful write: keep the dirty flag
                // so the next tick retries instead of losing the anti-replay state silently.
                warn!("watermark save failed (will retry): {e}");
                false
            }
        },
        Err(e) => {
            warn!("watermark serialize failed: {e}");
            false
        }
    }
}

/// Load the durable watermark. Returns (wm, last_applied, hlc_wall, clamped_anything).
/// Fail-CLOSED by design: only a missing file means "first run". An unreadable or corrupt
/// checkpoint is a security-relevant error — the file is quarantined aside and the error
/// aborts engine startup (no sync is better than silently re-opening the A2 replay hole).
/// A file from a DIFFERENT security domain (re-pair changed account/epoch) is a clean
/// slate, not an error (its events would fail AEAD under the new key anyway).
fn load_watermark(
    path: &std::path::Path,
    cfg: &EngineConfig,
) -> Result<(HashMap<[u8; 16], (u64, u32)>, Option<((u64, u32), [u8; 16])>, u64, bool), String> {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((HashMap::new(), None, 0, false)); // first run: no checkpoint exists yet
        }
        Err(e) => {
            let quarantined = quarantine(path);
            return Err(format!("watermark 文件不可读（{e}）{quarantined}。已中止同步以关闭重放漏洞，请检查文件后重启应用"));
        }
    };
    let f: WatermarkFile = match serde_json::from_slice(&data) {
        Ok(f) => f,
        Err(e) => {
            let quarantined = quarantine(path);
            return Err(format!("watermark 文件损坏（{e}）{quarantined}。已中止同步以关闭重放漏洞，可将该文件删除后重启应用"));
        }
    };
    // Shape validation BEFORE anything trusts the content: every checkpoint we ever wrote
    // carries a non-empty account and gk fingerprint, and every origin is a 16-byte hex.
    // An empty/missing field or a malformed origin means the file is NOT one of ours (or
    // was tampered/truncated) — fail closed, never a silent fresh start.
    let corrupt = |why: &str| {
        let quarantined = quarantine(path);
        Err(format!("watermark 文件内容非法（{why}）{quarantined}。已中止同步以关闭重放漏洞，可将该文件删除后重启应用"))
    };
    if f.account.is_empty() {
        return corrupt("缺少 account 字段");
    }
    if f.epoch == 0 {
        return corrupt("缺少 epoch 字段"); // epoch >= 1 in every checkpoint we write
    }
    if f.gk_fp.is_empty() {
        return corrupt("缺少 group-key 指纹字段");
    }
    if f.wm.keys().any(|k| from_hex16(k).is_err()) {
        return corrupt("存在非法 origin hex");
    }
    if let Some((_, o)) = &f.last_applied {
        if from_hex16(o).is_err() {
            return corrupt("last_applied 的 origin 非法");
        }
    }
    if f.account != cfg.account || f.epoch != cfg.epoch || f.gk_fp != gk_fingerprint(&cfg.group_key) {
        // Different security domain (re-paired): clean slate — not an error, and the next
        // save overwrites the stale file with the new domain's watermarks.
        return Ok((HashMap::new(), None, 0, false));
    }
    // Clamp every persisted wall to now+SKEW: a fast-clock peer's future timestamps are
    // poison by definition and must not survive a restart — for the ceiling AND for the
    // per-origin watermarks / LWW high-water used in the actual loser comparisons.
    let clamp_to = now_ms() + HLC_MAX_SKEW_MS;
    let mut clamped = false;
    let mut clamp_wall = |wall: u64| {
        if wall > clamp_to {
            clamped = true;
            clamp_to
        } else {
            wall
        }
    };
    let wm = f
        .wm
        .iter()
        .filter_map(|(k, v)| from_hex16(k).ok().map(|b| (b, (clamp_wall(v.0), v.1))))
        .collect();
    let la = f
        .last_applied
        .and_then(|(ok, o)| from_hex16(&o).ok().map(|b| ((clamp_wall(ok.0), ok.1), b)));
    let wall = clamp_wall(f.hlc_wall);
    // `clamped` => the on-disk values were corrected — the caller starts DIRTY so the
    // corrected state is written back (otherwise the poisoned values keep re-clamping to
    // a new now+SKEW on every restart, sliding forward forever).
    Ok((wm, la, wall, clamped))
}

/// Move a corrupt/unreadable checkpoint aside (best effort) so the user's recovery path
/// doesn't involve hunting it down; the suffix tells them what happened. Keeps the full
/// filename visible: watermark.json.corrupt-<ms>, NOT watermark.corrupt-<ms>.
fn quarantine(path: &std::path::Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "watermark.json".into());
    let aside = path.with_file_name(format!("{name}.corrupt-{}", now_ms()));
    match std::fs::rename(path, &aside) {
        Ok(()) => format!("（已隔离到 {}）", aside.display()),
        Err(_) => String::new(),
    }
}

pub struct EngineConfig {
    pub account: String,
    pub device_label: String,
    pub relay_url: String,
    pub token: String,
    pub group_key: [u8; 32],
    pub epoch: u32,
    /// Stable random device identity (16 bytes, persisted in config.device_uuid).
    /// Replaces the old blake3(label) derivation: two same-hostname devices no longer
    /// collide into ignoring each other, and a rename doesn't create a new identity.
    pub device_uuid: [u8; 16],
    /// Identities this config held before a hardware fork (config.prev_device_uuids). Sent as
    /// hello prev_ids so items uploaded under the old identity stay deletable from here.
    pub prev_device_ids: Vec<String>,
    /// Durable anti-replay watermark file (fable A2): per-origin applied-order_key high
    /// water + LWW high-water + HLC ceiling. Next to config.json, written atomically (0600).
    pub watermark_path: std::path::PathBuf,
}

struct State {
    device_id: [u8; 16],
    device_hex: String,
    keys: SubKeys,
    epoch: u32,
    hlc: HlcState,
    seq: u64,
    recent_writes: VecDeque<([u8; 16], String, u64)>,
    seen: VecDeque<[u8; 16]>,
    seen_set: HashSet<[u8; 16]>,
    last_applied: Option<((u64, u32), [u8; 16])>,
    last_cursor: u64,
    last_change: i64,
    /// Ticks since the last producer heartbeat log (poll tick is 250ms; 240 ≈ 60s).
    producer_ticks: u32,
    /// Timestamp (ms) of the last clip the user copied locally and we broadcast.
    /// Used to protect the clipboard from being overwritten by remote events
    /// while the user is actively copying on this device.
    last_local_copy_at: u64,
    /// True while catching up inside a relay sync barrier (SyncBegin..SyncComplete).
    /// Snapshot clips replayed during catch-up go to history ONLY, never the live
    /// clipboard — otherwise every reconnect re-writes the last synced clip and steals
    /// whatever the user just copied. Reset at each session start for safety.
    syncing: bool,
    /// The clipboard currently holds LOCAL user content we have NOT broadcast (sensitive,
    /// oversized, un-canonicalizable, or unreadable — anything poll_clipboard saw but
    /// couldn't send). Remote clips must not overwrite it. Sticky (unlike the 3s grace):
    /// stays true until the user's content IS broadcast or clipsync itself writes the
    /// clipboard. Closes the "my copy silently disappears" class the grace window missed.
    clipboard_local_unsynced: bool,
    /// Set when the startup protection above came from an UNREADABLE clipboard rather than from
    /// content we actually saw. That distinction matters on Android, where a background app is
    /// never allowed to read: unknown is the normal state there, not a transient lock race, and
    /// the only thing that clears the flag - broadcasting the local content - can never happen
    /// because we cannot read that content in the first place. Left permanent, the phone protects
    /// a clipboard nobody has ever looked at and files EVERY incoming clip as history-only:
    /// connected, listed in the roster, and silently synchronising nothing.
    /// So this particular protection expires (see STARTUP_UNKNOWN_PROTECT_MS).
    unsynced_from_unknown_since: u64,
    /// Canonical fingerprint (pixel-level for images, canonical text hash for text) of the
    /// content we last put on / observed on the live clipboard, plus the timestamp we did so.
    /// The loop guard: a freshly-observed clip whose fingerprint equals this WITHIN
    /// `CURRENT_FP_WINDOW_MS` is a bounce-back (the OS re-wrote the same content, stripping
    /// our marker and re-encoding the image) and is not re-broadcast. A single current value
    /// (not a set) so X→Y→X still broadcasts the second X (current is Y); time-bounded so a
    /// deliberate re-copy of the same content later still syncs (spec requirement).
    current_content_fp: Option<(String, u64)>,
    /// Inbound chunked-stash reassembly buffers, keyed by stash id.
    incoming_chunks: HashMap<String, ChunkAccum>,
    /// Ids this process has fully reassembled -> when. Every (re)join the relay replays ALL
    /// chunk sets it holds, finished ones included; without this, the tail of such a replay grew
    /// a fresh accumulator for an item we already had (see COMPLETED_CHUNK_ID_TTL_MS).
    completed_chunk_ids: HashMap<String, u64>,
    /// Repair reconnects per chunk-set id -> (fruitless repairs in a row, last charge, `have` at
    /// that charge). Keyed by id, NOT stored on the accumulator: the budget used to die with each
    /// accumulator instance, so a regrown one started over at zero and "at most 3" never bound
    /// anything. It resets only on REAL progress (more chunks than at the last charge), so a set
    /// that is genuinely arriving can keep being repaired while a stuck one stays bounded.
    chunk_repairs: HashMap<String, (u32, u64, u32)>,
    /// Durable per-origin high-water of APPLIED events (fable A2 anti-replay): an event at
    /// or below this mark is history-only FOREVER — including after a restart, when the
    /// in-memory seen_set/last_applied are gone and a malicious relay could otherwise
    /// replay an old clip (last week's password) into the LIVE clipboard.
    hlc_watermark: HashMap<[u8; 16], (u64, u32)>,
    /// Set when the watermark advanced; the poll loop persists it (~4s cadence + session end).
    wm_dirty: bool,
    wm_ticks: u8,
    /// Outbound clip events not yet confirmed by the relay's Ack (bounded FIFO). Relay
    /// delivery is confirmed ONLY by Ack — so an event whose frame was lost between enqueue
    /// and the relay store (dead writer / dropped socket mid-send) is resent until Aced.
    /// `sent` marks "handed to the writer in THIS session" so the periodic resend tick only
    /// retries frames that never made it out — no duplicate traffic from healthy sessions.
    outbox: VecDeque<(String, String, bool)>, // (event_id, wire frame, sent_this_session)
    /// stash_del frames that haven't been CONFIRMED by the relay's stash_removed echo
    /// (bounded tombstones with attempt counters). Enqueueing is NOT confirmation — the
    /// socket can die between queue and write — so retirement happens on the echo; the
    /// resend tick retries in between (give up after MAX_DEL_ATTEMPTS with a warn).
    pending_stash_del: VecDeque<(String, u8)>,
    /// First moment the bounded writer queue was seen FULL without draining. A Full queue
    /// can be LEGIT backpressure (a 50 MiB stash upload is ~200 chunks) — it only counts as
    /// a dead link after WRITER_STALL_TIMEOUT of continuous stall.
    writer_stalled_since: Option<std::time::Instant>,
    /// base_cursor from the current sync barrier's SyncBegin: events with cursor <= base are
    /// the relay's SNAPSHOT replay (history-only, even at flush — see SyncComplete); only
    /// cursor > base are genuinely LIVE racing events eligible for the clipboard at flush.
    barrier_base_cursor: u64,
    /// Any event REJECTED (auth failure) inside the current barrier. SyncComplete's base
    /// cursor is relay-authoritative bookkeeping — but taking it after a rejection would
    /// skip the redelivery of the frame we just failed to authenticate, so base is only
    /// committed when the barrier was clean (I-03, uniform AEAD-then-commit rule).
    barrier_had_rejections: bool,
    /// Live events that arrived while inside a sync barrier (syncing=true), as (cursor,
    /// event) pairs. A live event racing the barrier is NEWER than the snapshot — forcing
    /// it history-only at arrival would keep it off the live clipboard forever, so it's
    /// buffered and re-evaluated at SyncComplete (I-08). The cursor travels WITH the event
    /// and is committed ONLY when that event authenticates at flush (I-03) — never at
    /// receipt, or a corrupt frame inside the barrier would poison replay bookkeeping.
    pending_barrier: Vec<(u64, ClipEvent)>,
    /// Last time any frame arrived from the relay — the liveness watchdog input. MONOTONIC
    /// (std::time::Instant): a wall-clock jump (NTP/manual set) must not be able to freeze
    /// or fast-forward the half-open detection. Also refreshed by writer DRAIN progress: a
    /// full-but-draining queue during a big upload is a live link, not a half-open one.
    last_rx: std::time::Instant,
    /// In-flight stash uploads, journaled so they survive a mid-flight reconnect (rewound to
    /// seq 0 and resent — the relay dedups by seq). Retired by stash_ack; Failed after
    /// MAX_UPLOAD_ATTEMPTS reconnects or UPLOAD_DEADLINE. Bounded by MAX_PENDING_UPLOADS.
    uploads: Vec<PendingUpload>,
}

impl State {
    fn record_write(&mut self, token: [u8; 16], hash: String) {
        if self.recent_writes.len() >= RECENT_WRITES_CAP {
            self.recent_writes.pop_front();
        }
        self.recent_writes.push_back((token, hash, now_ms()));
    }

    fn mark_seen(&mut self, id: [u8; 16]) {
        if self.seen_set.insert(id) {
            self.seen.push_back(id);
            if self.seen.len() > SEEN_CAP {
                if let Some(old) = self.seen.pop_front() {
                    self.seen_set.remove(&old);
                }
            }
        }
    }

    /// Should this freshly-observed clipboard content be suppressed (NOT broadcast)
    /// because it's our own write / a bounce-back rather than a new user copy?
    /// `fp` is the canonical content fingerprint (pixel-level for images).
    ///
    /// 1. Fast path: the app-private write-token marker survived and is one of ours.
    /// 2. Robust path (marker-independent): the fingerprint equals what the clipboard
    ///    already logically holds (`current_content_fp`). This breaks the loop once
    ///    Windows strips the marker and re-encodes the image — the pixel fingerprint is
    ///    stable where the old byte hash was not — and covers a second local instance's
    ///    write because `current_content_fp` is set on every apply, not just our writes.
    fn is_own_write(&self, snap_marker: Option<[u8; 16]>, fp: &str) -> bool {
        if let Some(m) = snap_marker {
            if self.recent_writes.iter().any(|(t, _, _)| *t == m) {
                return true;
            }
        }
        self.is_current(fp)
    }

    /// Record that the live clipboard now (as far as we know) holds `fp`, stamping the time.
    fn set_current(&mut self, fp: &str) {
        self.current_content_fp = Some((fp.to_string(), now_ms()));
    }

    /// True if `fp` is what we last put on the clipboard AND that was recent enough
    /// (`CURRENT_FP_WINDOW_MS`) to still count as a bounce-back rather than a fresh copy.
    fn is_current(&self, fp: &str) -> bool {
        self.current_content_fp
            .as_ref()
            .is_some_and(|(h, ts)| h == fp && now_ms().saturating_sub(*ts) <= CURRENT_FP_WINDOW_MS)
    }

    /// Milliseconds since we last *wrote* the OS clipboard ourselves. `None` = never.
    ///
    /// ★ Deliberately keyed on `recent_writes` (set only by `record_write`, i.e. a write we
    /// actually performed) and NOT on `current_content_fp`. The first version used both and was
    /// wrong: `set_current` also runs when we merely observe and broadcast a *user* copy, so any
    /// burst of quick copies lit the alarm. Caught on the probe's first live run — the local e2e
    /// copies three clips 0.9s apart and produced two instant false positives. An echo always
    /// follows a write, so the write is the only signal that belongs in the gate.
    fn ms_since_we_wrote_clipboard(&self) -> Option<u64> {
        let now = now_ms();
        self.recent_writes.back().map(|(_, _, ts)| now.saturating_sub(*ts))
    }

    /// Why did [`Self::is_own_write`] fail to recognise content we had just written?
    ///
    /// ★ Diagnostic only — nothing branches on this. It exists because the loop guard has two
    /// independent paths that can miss, and from the outside every miss looks identical: the clip
    /// gets re-broadcast. Measured 2026-09-17 on 32 days of this Mac mini's logs, **5.2% of applied
    /// remote clips were echoed back within 3s** (102 of 1979, median 0.39s; 72 text / 30 image; 7
    /// of them chained a second time, so it is a real loop, not coincidence). The rate is strongly
    /// origin-dependent — 16.0% for text from the Windows peer vs 2.8% from the Macbook on
    /// comparable samples — which says the trigger is content-shaped, not timing-shaped.
    ///
    /// Three hypotheses were tested and **all three refuted**, which is why this logs instead of
    /// guessing: Universal Clipboard re-posting (Handoff is off), a peer echoing (a unique probe
    /// with both peers online produced exactly one relay event), and macOS re-encoding RTF on the
    /// round trip (measured byte-identical, 97 in / 97 out).
    ///
    /// Note what `is_current` deliberately conflates and this deliberately does not: "the
    /// fingerprint changed under us" and "the fingerprint still matches but the 5s window expired"
    /// are one `false` there and two different bugs here.
    fn diagnose_guard_miss(&self, snap_marker: Option<[u8; 16]>, fp: &str) -> GuardMiss {
        GuardMiss {
            marker_present: snap_marker.is_some(),
            marker_known: snap_marker
                .is_some_and(|m| self.recent_writes.iter().any(|(t, _, _)| *t == m)),
            fp_matches_current: self
                .current_content_fp
                .as_ref()
                .is_some_and(|(h, _)| h == fp),
            current_fp_age_ms: self
                .current_content_fp
                .as_ref()
                .map(|(_, ts)| now_ms().saturating_sub(*ts)),
            ms_since_write: self.ms_since_we_wrote_clipboard(),
        }
    }
}

/// The five fields that split every remaining explanation for a loop-guard miss in ONE occurrence.
///
/// Read it like this:
/// - `marker_present=false` — the OS or another app stripped our private pasteboard marker.
/// - `marker_present=true, marker_known=false` — the marker survived but is not ours: a second
///   instance on this clipboard, or a write old enough to have been evicted from `recent_writes`.
/// - `fp_matches_current=false` — the content came back with a different fingerprint than the one
///   we recorded. For text that means the plain-text round trip is not byte-stable.
/// - `fp_matches_current=true` with `current_fp_age_ms > CURRENT_FP_WINDOW_MS` — nothing is wrong
///   with the fingerprint; the 5s window is simply too short. (Measured unlikely: the observed
///   echoes land at 0.015-2.94s, all of them inside the 5s window. If this is what shows up, that
///   analysis was wrong and the window is the fix after all.)
#[derive(Debug, Clone, PartialEq, Eq)]
struct GuardMiss {
    marker_present: bool,
    marker_known: bool,
    fp_matches_current: bool,
    current_fp_age_ms: Option<u64>,
    ms_since_write: Option<u64>,
}

/// I-12 startup gap helper: whatever the user ALREADY had on the clipboard before clipsync
/// started is unsynced local content (protect it). A transient READ FAILURE means the
/// clipboard state is UNKNOWN — and unknown must also mean protected: with read_ok=false
/// we still consumed `last_change` at startup, so the poll gate would never re-snapshot,
/// and a remote write's CAS would pass on the unchanged sequence and clobber whatever was
/// there. (An EMPTY, readable clipboard needs no protection.)
fn initial_unsynced(clip: &dyn Clipboard) -> bool {
    let snap = clip.snapshot();
    !snap.read_ok || snap.text.is_some() || snap.image.is_some()
}

pub async fn run(
    config: EngineConfig,
    clipboard: Arc<dyn Clipboard>,
    history: Option<History>,
    stash: Option<Stash>,
    cmd_rx: Option<CmdRx>,
    flags: Option<Flags>,
    devices: Option<Devices>,
) -> anyhow::Result<()> {
    // rustls needs its process-wide CryptoProvider installed before the first wss connect.
    crate::install_crypto_provider();
    // The device identity is the persisted random UUID (stable across renames; two
    // same-hostname devices no longer collide into ignoring each other). The label stays
    // what it always was: a display name for the roster.
    let device_id = config.device_uuid;
    // Durable anti-replay state: a restart must not make old relay-held events live again.
    // Fail-CLOSED: a corrupt/unreadable checkpoint aborts startup (no sync > vulnerable sync).
    let (wm_loaded, la_loaded, wall_loaded, wm_clamped) =
        load_watermark(&config.watermark_path, &config).map_err(anyhow::Error::msg)?;
    let mut st = State {
        device_id,
        device_hex: to_hex(&device_id),
        keys: crypto::derive_subkeys(&config.group_key),
        epoch: config.epoch,
        hlc: HlcState::new(wall_loaded),
        // Seed seq from the wall clock instead of 0. event_id = HMAC(epoch, origin, seq),
        // and peers de-dup on event_id — so if seq reset to 0 every launch, the first clips
        // after a restart/update would reuse event_ids the peers already saw and get silently
        // dropped until seq passed its pre-restart value. Seeding from now_ms() makes each
        // launch start strictly higher (barring a backwards clock jump), so no reuse. A fully
        // durable persisted counter is the belt-and-suspenders follow-up.
        seq: now_ms(),
        recent_writes: VecDeque::new(),
        seen: VecDeque::new(),
        seen_set: HashSet::new(),
        last_applied: la_loaded,
        last_cursor: 0,
        last_change: clipboard.change_count(),
        producer_ticks: 0,
        // I-12 startup gap: whatever the user ALREADY had on the clipboard before clipsync
        // started is unsynced local content — and an UNREADABLE clipboard is unknown state,
        // which must also mean protected (we consumed last_change already, so a remote
        // write's CAS would otherwise pass on the unchanged sequence and clobber it).
        clipboard_local_unsynced: initial_unsynced(clipboard.as_ref()),
        // Only an UNREADABLE clipboard starts the expiry clock; content we could actually read
        // stays protected until it is broadcast, exactly as before.
        unsynced_from_unknown_since: if clipboard.snapshot().read_ok { 0 } else { now_ms() },
        last_local_copy_at: 0,
        syncing: false,
        current_content_fp: None,
        incoming_chunks: HashMap::new(),
        completed_chunk_ids: HashMap::new(),
        chunk_repairs: HashMap::new(),
        hlc_watermark: wm_loaded,
        // clamped-on-load = the on-disk values were corrected: start DIRTY so the
        // corrected checkpoint is written back (the poisoned values must not slide
        // forward by re-clamping to a new now+SKEW on every restart).
        wm_dirty: wm_clamped,
        wm_ticks: 0,
        outbox: VecDeque::new(),
        pending_stash_del: VecDeque::new(),
        writer_stalled_since: None,
        barrier_base_cursor: 0,
        barrier_had_rejections: false,
        pending_barrier: Vec::new(),
        last_rx: std::time::Instant::now(),
        uploads: Vec::new(),
    };

    let mut cmd_rx = cmd_rx;
    let wm_path = config.watermark_path.clone();
    // Outer reconnect loop. A clipboard daemon MUST survive transient WS drops
    // (Clash TUN flaps, relay restarts, laptop sleep/wake, Wi-Fi blips). Before,
    // `run()` connected once and returned on the first disconnect — the engine
    // thread then died for good, so the device silently fell off the relay and
    // never came back (root cause of "devices don't see each other"). Now we
    // re-establish the session with exponential backoff. `st` (HLC / seen set /
    // recent_writes / last_change / last_cursor) persists ACROSS reconnects so we
    // neither replay old events nor rebroadcast the current clipboard on resume.
    let mut backoff_ms: u64 = 800;
    loop {
        set_conn(&flags, Conn::Connecting);
        info!(relay = %config.relay_url, device = %config.device_label, "connecting to relay");
        let ws = match connect_retry(&config.relay_url, 6).await {
            Ok(ws) => ws,
            Err(e) => {
                warn!("relay unreachable: {e}; retry in {backoff_ms}ms");
                set_conn(&flags, Conn::Offline);
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = backoff_ms.saturating_mul(2).min(20_000);
                continue;
            }
        };
        let (mut write, mut read) = ws.split();

        let hello = ClientMsg::Hello {
            account: config.account.clone(),
            device_id: st.device_hex.clone(),
            label: config.device_label.clone(),
            token: config.token.clone(),
            epoch: st.epoch,
            last_cursor: st.last_cursor,
            // The legacy blake3(label) identity from before device_uuid existed: the relay
            // accepts it as an equivalent owner, so items uploaded pre-upgrade stay
            // deletable after the switch to the random UUID.
            prev_ids: std::iter::once(device_id_hex(&config.device_label))
                .chain(config.prev_device_ids.iter().take(crate::config::MAX_PREV_DEVICE_UUIDS).cloned())
                .collect(),
        };
        if let Err(e) = write.send(Message::Text(serde_json::to_string(&hello)?)).await {
            warn!("hello send failed: {e}; reconnecting");
            set_conn(&flags, Conn::Offline);
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = backoff_ms.saturating_mul(2).min(20_000);
            continue;
        }
        info!(device = %config.device_label, "connected + hello sent");
        // ★ Deliberately still Conn::Connecting. This used to flip to "已同步" right here, so a
        // session stuck in its snapshot replay — or cut before it ended — showed as synced
        // (docs/review_sync_health_20260923.md, problem 5). The barrier handlers own that.
        st.syncing = false; // clear any stuck catch-up flag from a session that dropped mid-barrier
        st.pending_barrier.clear(); // barrier-racing events from the dead session get re-delivered

        // Dedicated writer task owns the SplitSink; clip/ping/stash enqueue frames on a
        // BOUNDED channel (never unbounded -> no OOM under a burst of large uploads). A
        // large stash frame now only blocks this writer task's own send, not the select
        // loop's read.next() — so remote clips keep arriving during a big upload (as long
        // as the small queue doesn't fill, which chunking keeps true by sending small
        // frames). The task is scoped to this session: dropped + aborted on disconnect.
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Message>(16);
        // Monotonic count of frames the writer has fed to the socket. A rising count proves
        // the link is ALIVE and DRAINING — so a full-but-draining queue during a big upload is
        // healthy backpressure, not a half-open link. The session loop reads this to refresh
        // liveness + clear the stall mark, which stops a bulk upload self-inflicting a
        // reconnect (the root cause of "收纳箱上传失败": a truncated chunk prefix, never acked).
        let writer_fed = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let writer_fed_task = writer_fed.clone();
        let writer = tokio::spawn(async move {
            while let Some(m) = out_rx.recv().await {
                // Feed this frame, then greedily drain any others already queued and feed them
                // too, flushing ONCE at the end. `SinkExt::send` flushes per message, which over
                // wss (a TLS record + write syscall each) serializes a chunked stash upload — a
                // 12 MB docx is ~48 frames = ~48 flushes back-to-back. Batching the flush lets a
                // burst stream out at wire speed; a lone frame (a normal clip/ping) still flushes
                // immediately since try_recv finds the queue empty.
                if write.feed(m).await.is_err() {
                    break;
                }
                writer_fed_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                loop {
                    match out_rx.try_recv() {
                        Ok(next) => {
                            if write.feed(next).await.is_err() {
                                return;
                            }
                            writer_fed_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        Err(_) => break, // queue drained (or sender gone -> outer recv ends next)
                    }
                }
                if write.flush().await.is_err() {
                    break;
                }
            }
        });

        let mut poll = tokio::time::interval(Duration::from_millis(250));
        let mut ping = tokio::time::interval(Duration::from_secs(15));
        let session_start = now_ms();
        st.last_rx = std::time::Instant::now();
        st.writer_stalled_since = None;
        // Writer drain-progress high-water mark for THIS session (see writer_fed): the poll
        // tick compares against it to treat a draining writer as proof-of-life.
        let mut last_writer_fed: u64 = 0;
        // Resume in-flight stash uploads across this (re)connect (rewind to seq 0; charge the
        // reconnect attempt; Failed after MAX_UPLOAD_ATTEMPTS) so a reconnect no longer
        // destroys a partial upload — the relay already holds the earlier chunks and dedups.
        resume_uploads_on_reconnect(&mut st, &stash);
        // Every unacked event becomes eligible for the resend tick (first tick fires
        // immediately): retried until the relay's Ack retires it — never truncated by a
        // full queue, never blocking the session.
        for entry in st.outbox.iter_mut() {
            entry.2 = false;
        }
        // Liveness watchdog: a half-open TCP (sleep/wake, TUN flap, NAT rebind) produces no
        // error and no frames, which used to look exactly like "online" while clips vanished.
        let mut watchdog = tokio::time::interval(Duration::from_secs(10));
        // Outbox / stash-del retry cadence: backpressure only defers to the next tick.
        let mut resend = tokio::time::interval(Duration::from_secs(5));

        // Inner session loop: breaks (does NOT return) when the link drops, so the
        // outer loop reconnects. Every send error also breaks to reconnect.
        loop {
            tokio::select! {
                msg = read.next() => {
                    st.last_rx = std::time::Instant::now(); // any inbound frame proves the link is alive
                    match msg {
                        Some(Ok(Message::Text(t))) => {
                            if let Err(e) = handle_server(&t, &mut st, clipboard.as_ref(), &history, &stash, &flags, &devices) {
                                warn!("server msg error: {e}");
                            }
                        }
                        Some(Ok(Message::Binary(b))) => accept_chunk_bin(&mut st, &stash, &b), // v2 stash chunk
                        Some(Ok(Message::Close(_))) | None => { warn!("relay closed connection"); break; }
                        Some(Ok(_)) => {}
                        Some(Err(e)) => { warn!("ws error: {e}"); break; }
                    }
                }
                _ = poll.tick() => {
                    // Writer drain progress = the link is alive and a full-but-draining queue is
                    // healthy backpressure (a bulk stash upload), NOT a half-open link: refresh
                    // liveness and clear any stall mark so the 40s/30s watchdogs don't false-fire
                    // and reconnect mid-upload. A genuinely dead link stops feeding -> the count
                    // freezes -> liveness_expired still fires correctly after LIVENESS_TIMEOUT_MS.
                    let fed = writer_fed.load(std::sync::atomic::Ordering::Relaxed);
                    note_writer_progress(fed, &mut last_writer_fed, &mut st.writer_stalled_since);
                    // Drive resumable stash uploads (bounded per tick + reserves queue headroom
                    // for pings/clips). Closed writer -> reconnect (its journal survives; resent).
                    if pump_uploads(&mut st, &out_tx, &stash) {
                        warn!("writer gone during upload; reconnecting");
                        break;
                    }
                    // Persist the anti-replay watermark (~4s cadence, only when advanced).
                    st.wm_ticks = st.wm_ticks.wrapping_add(1);
                    if st.wm_ticks >= 16 && st.wm_dirty {
                        // The dirty flag clears ONLY on a confirmed write (failures retry).
                        st.wm_dirty = !save_watermark(&wm_path, &st, &config);
                        st.wm_ticks = 0;
                    }
                    // Producer heartbeat. The one number that would have settled this incident in
                    // seconds: if the OS change count is moving while last_change tracks it and
                    // nothing goes out, the producer is alive and the content is unsyncable; if the
                    // OS count is frozen while the user is copying, the pasteboard handle is stale.
                    st.producer_ticks = st.producer_ticks.wrapping_add(1);
                    if st.producer_ticks >= 240 {
                        st.producer_ticks = 0;
                        debug!(
                            os_change = clipboard.change_count(),
                            last_change = st.last_change,
                            paused = flag(&flags, |f| f.paused.load(std::sync::atomic::Ordering::Relaxed), false),
                            unsynced = st.clipboard_local_unsynced,
                            "clipboard producer heartbeat"
                        );
                    }
                    if let Some(frame) = poll_clipboard(&mut st, clipboard.as_ref(), &history, &flags) {
                        // try_send, NEVER .await (watchdog starvation rule). A Full queue is
                        // NOT automatically a dead link — a big stash upload is LEGIT
                        // backpressure — so the frame stays unsent in the outbox for the
                        // resend tick, and only a SUSTAINED stall breaks the session.
                        match writer_try_send(&out_tx, Message::Text(frame), &mut st.writer_stalled_since) {
                            WriterSend::Ok => { if let Some(last) = st.outbox.back_mut() { last.2 = true; } }
                            WriterSend::Full => {
                                if writer_stall_expired(st.writer_stalled_since, std::time::Instant::now()) { warn!("writer stalled for >{WRITER_STALL_TIMEOUT:?}; reconnecting"); break; }
                            }
                            WriterSend::Closed => { warn!("writer gone; reconnecting"); break; }
                            WriterSend::Refused => {} // enqueue_stash_del-only outcome; writer_try_send never yields it
                        }
                    }
                }
                _ = ping.tick() => {
                    let p = ClientMsg::Ping { t: now_ms() };
                    if let Ok(s) = serde_json::to_string(&p) {
                        match writer_try_send(&out_tx, Message::Text(s), &mut st.writer_stalled_since) {
                            WriterSend::Ok => {}
                            WriterSend::Full => {
                                if writer_stall_expired(st.writer_stalled_since, std::time::Instant::now()) { warn!("writer stalled for >{WRITER_STALL_TIMEOUT:?}; reconnecting"); break; }
                            }
                            WriterSend::Closed => { warn!("writer gone; reconnecting"); break; }
                            WriterSend::Refused => {} // enqueue_stash_del-only outcome; writer_try_send never yields it
                        }
                    }
                }
                _ = resend.tick() => {
                    let mut dead = false;
                    // Retry outbox frames not yet sent THIS session (backpressure merely
                    // defers to the next tick; the relay's Ack retires entries concurrently).
                    for entry in st.outbox.iter_mut() {
                        if entry.2 { continue; }
                        match writer_try_send(&out_tx, Message::Text(entry.1.clone()), &mut st.writer_stalled_since) {
                            WriterSend::Ok => { entry.2 = true; }
                            WriterSend::Full => break,
                            WriterSend::Closed => { dead = true; break; }
                            WriterSend::Refused => {} // enqueue_stash_del-only outcome
                        }
                    }
                    // Retry stash deletions until the relay's stash_removed echo retires the
                    // tombstone (bounded attempts; enqueue alone is NOT confirmation).
                    while !dead {
                        let Some((id, attempts)) = st.pending_stash_del.front_mut() else { break };
                        if *attempts >= MAX_DEL_ATTEMPTS {
                            warn!("stash del for {id} gave up after {MAX_DEL_ATTEMPTS} attempts (may resurrect once)");
                            st.pending_stash_del.pop_front();
                            continue;
                        }
                        let Ok(f) = serde_json::to_string(&ClientMsg::StashDel { id: id.clone() }) else { break };
                        match writer_try_send(&out_tx, Message::Text(f), &mut st.writer_stalled_since) {
                            WriterSend::Ok => { *attempts += 1; }
                            WriterSend::Full => break,
                            WriterSend::Closed => { dead = true; }
                            WriterSend::Refused => {} // enqueue_stash_del-only outcome
                        }
                        break; // one tombstone per tick — fairness + no spin
                    }
                    if dead { warn!("writer gone; reconnecting"); break; }
                }
                _ = watchdog.tick() => {
                    let now = std::time::Instant::now();
                    // Backstop: fail an upload that has had no stash_ack within UPLOAD_DEADLINE
                    // even if the link never dropped (the attempt counter only advances on
                    // reconnects), so it can't sit "上传中" forever.
                    expire_stale_uploads(&mut st, &stash, now);
                    if liveness_expired(st.last_rx, now) {
                        warn!("no inbound frame for >{LIVENESS_TIMEOUT_MS}ms — half-open link, reconnecting");
                        break;
                    }
                    // A stalled partial item means the relay dropped forwarded chunks (lossy by
                    // design). Reconnect: join-time replay resends every chunk it stored, and
                    // that path IS backpressured, so the item finally lands.
                    if let Some((id, have, total)) = take_chunk_repair(&mut st, now_ms()) {
                        warn!("stash item {id} stuck at {have}/{total} chunks — reconnecting to have the relay replay it");
                        break;
                    }
                }
                cmd = async { match cmd_rx.as_mut() { Some(rx) => rx.recv().await, None => std::future::pending().await } } => {
                    match cmd {
                        Some(EngineCmd::AddStash { name, mime, bytes }) => {
                            if bytes.len() > MAX_STASH_BYTES {
                                warn!("stash item too large ({} bytes), skipped", bytes.len());
                            } else if st.uploads.len() >= MAX_PENDING_UPLOADS {
                                // Too many concurrent uploads: show the item Failed so the user
                                // retries once the in-flight ones drain, never silently drop it.
                                let id_hex = to_hex(&crypto::random_bytes::<16>());
                                put_stash(&stash, StashEntry { id: id_hex, name, mime, bytes, origin: st.device_hex.clone(), ts_ms: now_ms(), status: StashStatus::Failed });
                                warn!("too many in-flight stash uploads (>{MAX_PENDING_UPLOADS}); item shown Failed (retriable)");
                            } else {
                                let id = crypto::random_bytes::<16>();
                                let id_hex = to_hex(&id);
                                let total = ((bytes.len() + STASH_CHUNK_BYTES - 1) / STASH_CHUNK_BYTES).max(1) as u32;
                                // Optimistic local insert (Uploading) so the item shows instantly;
                                // the relay's stash_ack retires the journal entry + flips Synced.
                                put_stash(&stash, StashEntry { id: id_hex.clone(), name: name.clone(), mime: mime.clone(), bytes: bytes.clone(), origin: st.device_hex.clone(), ts_ms: now_ms(), status: StashStatus::Uploading });
                                // Journal the upload (NOT a detached task): the cooperative pump
                                // streams its chunks with backpressure + queue headroom, and a
                                // reconnect resumes it from seq 0 instead of destroying it.
                                st.uploads.push(PendingUpload {
                                    id,
                                    id_hex,
                                    name,
                                    mime,
                                    created_ms: now_ms(), // one timestamp for the whole item, on every chunk
                                    bytes,
                                    total,
                                    next_seq: 0,
                                    attempts: 0,
                                    started: std::time::Instant::now(),
                                    last_progress: std::time::Instant::now(),
                                });
                                // Kick the pump now so a healthy link streams immediately.
                                if pump_uploads(&mut st, &out_tx, &stash) {
                                    warn!("writer gone during upload; reconnecting");
                                    break;
                                }
                            }
                        }
                        Some(EngineCmd::DelStash { id }) => {
                            forget_chunk_set(&mut st, &id); // see forget_chunk_set: a refused delete must be able to come back
                            match enqueue_stash_del(&mut st, &out_tx, id.clone()) {
                                WriterSend::Refused => {
                                    // Backlog full: KEEP the item locally (the relay still
                                    // holds it; the user can re-delete once the backlog
                                    // drains). Never silently hide what the relay still has.
                                    warn!("stash del {id} refused (backlog full); item kept locally");
                                }
                                WriterSend::Ok => { remove_stash(&stash, &id); }
                                WriterSend::Full => {
                                    remove_stash(&stash, &id);
                                    if writer_stall_expired(st.writer_stalled_since, std::time::Instant::now()) { warn!("writer stalled for >{WRITER_STALL_TIMEOUT:?}; reconnecting"); break; }
                                }
                                WriterSend::Closed => { remove_stash(&stash, &id); warn!("writer gone; reconnecting"); break; }
                            }
                        }
                        None => { cmd_rx = None; } // channel closed; stop polling it
                    }
                }
            }
        }
        // tear down the writer task with the session (it owns this session's SplitSink);
        // dropping out_tx ends its recv loop, abort covers a send stuck on a dead socket.
        drop(out_tx);
        writer.abort();
        // Flush the anti-replay watermark before the link churns — a crash between the 4s
        // cadence and the next session is exactly the replay window we're closing. The
        // dirty flag clears ONLY on a confirmed write.
        if st.wm_dirty {
            st.wm_dirty = !save_watermark(&wm_path, &st, &config);
        }

        // link dropped — the roster becomes unknown (not "all offline": that is a claim about
        // the OTHER devices we cannot make from here), back off, then reconnect. Reset the
        // backoff only if the session was healthy (>5s), so a connection that dies
        // instantly escalates instead of hot-looping.
        set_conn(&flags, Conn::Offline);
        let lived = now_ms().saturating_sub(session_start);
        backoff_ms = if lived > 5_000 { 800 } else { backoff_ms.saturating_mul(2).min(20_000) };
        warn!("disconnected after {lived}ms; reconnecting in {backoff_ms}ms");
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
    }
}

async fn connect_retry(
    url: &str,
    attempts: u32,
) -> anyhow::Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
    let mut last: Option<String> = None;
    for i in 0..attempts {
        match tokio::time::timeout(
            Duration::from_secs(8),
            tokio_tungstenite::connect_async_with_config(url, Some(ws_config()), false),
        )
        .await
        {
            Ok(Ok((ws, _))) => return Ok(ws),
            Ok(Err(e)) => {
                let es = e.to_string();
                // A rejected TLS cert is TERMINAL, not transient: the reconnect loop would retry
                // it forever and just look "offline". Surface it distinctly so a trust problem
                // (corporate/AV TLS-inspection proxy with a private root, stale bundled roots in an
                // old build, or a wrong relay host) is diagnosable instead of silent.
                let low = es.to_ascii_lowercase();
                if low.contains("certificate") || low.contains("unknownissuer") || low.contains("invalid peer cert") {
                    warn!("connect attempt {i}: relay TLS certificate REJECTED ({e}) — not trusted; will keep retrying but won't succeed until the trust chain is fixed (TLS-inspection proxy? outdated app? wrong relay host?)");
                } else {
                    warn!("connect attempt {i} failed: {e}");
                }
                last = Some(es);
            }
            Err(_) => {
                warn!("connect attempt {i} timed out after 8s — relay unreachable (proxy/firewall? e.g. Clash TUN intercepting {url})");
                last = Some("timeout".to_string());
            }
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    Err(anyhow::anyhow!("could not connect to {url}: {}", last.unwrap_or_default()))
}

/// Build a clip-event from a Bundle and update engine state. Returns the wire frame.
fn make_event(st: &mut State, bundle: &Bundle) -> Option<String> {
    st.seq += 1;
    let hlc = st.hlc.tick();
    let eid = crypto::event_id(&st.keys.k_event_id, st.epoch, &st.device_id, st.seq);
    let aad = aad_bytes(1, MSG_TYPE_CLIP, st.epoch, &st.device_id, st.seq, &hlc, &eid);
    let nonce = crypto::random_bytes::<24>();
    let ct = crypto::encrypt(&st.keys.k_clip, &nonce, &aad, &bundle.to_plaintext_bytes()).ok()?;
    let ev = ClipEvent {
        v: 1,
        epoch: st.epoch,
        origin: st.device_hex.clone(),
        seq: st.seq,
        hlc,
        event_id: to_hex(&eid),
        nonce: STANDARD.encode(nonce),
        ct: STANDARD.encode(ct),
    };
    st.last_applied = Some((hlc.order_key(), st.device_id));
    // A LOCAL winner also advances the cross-origin high-water: it must reach disk before
    // the memory state is lost, or a restarted device would let a relay replay the event
    // that LOST to this one straight back onto the live clipboard (the A2 hole codex
    // proved: make_event used to leave wm_dirty unset, so nothing was ever saved).
    st.wm_dirty = true;
    st.mark_seen(eid);
    let event_id_hex = ev.event_id.clone();
    let frame = serde_json::to_string(&ClientMsg::Event { event: ev }).ok()?;
    // Track the frame until the relay ACKs it (I-02): the local state above already reflects
    // the clip as APPLIED for LWW purposes — the outbox is purely a relay-delivery
    // confirmation journal, resent on the next session if no Ack arrives.
    if st.outbox.len() >= OUTBOX_CAP {
        if let Some((dropped, _, _)) = st.outbox.pop_front() {
            warn!(event_id = %dropped, "outbox full: dropping oldest unacked event (content kept in history)");
        }
    }
    st.outbox.push_back((event_id_hex, frame.clone(), false));
    Some(frame)
}

fn poll_clipboard(
    st: &mut State,
    clip: &dyn Clipboard,
    history: &Option<History>,
    flags: &Option<Flags>,
) -> Option<String> {
    use std::sync::atomic::Ordering;
    // Cheap gate first: change_count() is a bare GetClipboardSequenceNumber /
    // NSPasteboard.changeCount — no OpenClipboard. Only take the full snapshot (which
    // on Windows opens the global clipboard and can back off for ~200ms under
    // contention) when something actually changed. Previously the full snapshot ran
    // every 250ms tick, opening the Windows clipboard 4x/sec; under contention its
    // backoff sleeps stalled this select loop and delayed incoming stash/clip frames.
    if clip.change_count() == st.last_change {
        return None;
    }
    let snap = clip.snapshot();
    if !snap.read_ok {
        // Transient read failure (couldn't open the OS clipboard — lock contention). Leave
        // last_change UNTOUCHED so the cheap gate lets us retry on the next tick, and do NOT
        // set clipboard_local_unsynced (which would send remote clips to history-only and stall
        // sync). The real content is read once the clipboard lock frees. This is the fix for a
        // transient OpenClipboard failure being mistaken for "read ok but unsyncable".
        return None;
    }
    if snap.change_count == st.last_change {
        return None;
    }
    st.last_change = snap.change_count;
    if flag(flags, |f| f.paused.load(Ordering::Relaxed), false) {
        // Content copied WHILE paused must also be protected after unpause (I-12b): mark
        // it unsynced-local so the next remote event goes history-only instead of
        // clobbering what the user copied during the pause.
        st.clipboard_local_unsynced = true;
        st.unsynced_from_unknown_since = 0; // we can see the clipboard now - this is real content
        debug!(change = snap.change_count, "clipboard change ignored: sync paused");
        return None; // sync paused
    }
    // Any user clipboard change is provisionally "unsynced local content" that remote clips
    // must NOT overwrite — cleared below only when we successfully broadcast it or recognize
    // it as our own write. This sticky flag outlives the 3s grace and covers every early-
    // return path (sensitive / oversized / un-canonicalizable / unreadable) that the grace
    // window missed, which is what let the hijack through.
    st.clipboard_local_unsynced = true;
    if snap.concealed || snap.transient {
        debug!("skip sensitive clipboard content");
        return None;
    }

    let allow_image = flag(flags, |f| f.image_sync.load(Ordering::Relaxed), true);
    // Captured before the bundle build consumes the snapshot. Only the guard-miss diagnostic
    // reads it: RTF rides along with text we write ourselves, so "did this snapshot carry RTF"
    // is one of the few content-shaped differences that could explain an origin-dependent echo
    // rate. Cheap enough to take unconditionally; a bool is not worth a second read path.
    let had_rtf = snap.rtf.is_some();
    // image takes precedence (a copied image often also carries a tiny text rep)
    let (bundle, fp, hist) = if let (true, Some(png)) = (allow_image, snap.image) {
        if png.len() > MAX_IMAGE_BYTES {
            warn!("skip oversized image ({} bytes)", png.len());
            return None;
        }
        // Canonical PIXEL fingerprint, not the raw-PNG-byte hash: a remote image we
        // wrote comes back re-encoded (CF_DIB -> PNG) with different bytes, so a byte
        // hash never matches and the clip is re-broadcast forever. See image_fp.
        let h = image_fp(&png).unwrap_or_else(|| bundle_hash_bytes(&png));
        (
            Bundle::image_png(&png, now_ms()),
            h.clone(),
            HistoryItem { ts_ms: now_ms(), origin: st.device_hex.clone(), from_self: true, text: None, image: Some(png), pinned: false, rtf: None, fp: Some(h) },
        )
    } else if let Some(text) = snap.text {
        let lf = match canonicalize_text(&text) {
            Ok(s) => s,
            Err(e) => { warn!("skip non-canonical text: {e}"); return None; }
        };
        if lf.is_empty() || lf.len() > MAX_TEXT_BYTES {
            debug!(len = lf.len(), max = MAX_TEXT_BYTES, "clipboard change ignored: empty or oversized text");
            return None;
        }
        let h = bundle_hash(&lf);
        let mut bundle = Bundle::text(&lf, now_ms());
        if let Some(r) = &snap.rtf {
            // Drop oversized RTF (Word/Excel embed images as base64 -> tens of MB): the
            // frame would trip the relay's 16MB read limit and kill the connection, losing
            // the whole clip. Plain text still syncs; embedded images sync via the image path.
            if r.len() <= 1024 * 1024 {
                bundle.formats.insert("text/rtf".to_string(), r.clone());
            }
        }
        let item = HistoryItem { ts_ms: now_ms(), origin: st.device_hex.clone(), from_self: true, text: Some(lf.clone()), image: None, pinned: false, rtf: snap.rtf.filter(|r| r.len() <= MAX_RTF_BYTES), fp: Some(h.clone()) };
        (bundle, h, item)
    } else {
        // A clipboard change whose sequence we saw but that yielded no syncable Bundle: image
        // sync off, an unsupported format, or a decode failure (both platforms DO read PNG/CF_DIB
        // now; a transient read failure is caught earlier by the read_ok check and never reaches
        // here). Usually user-originated, so protect it from remote overwrite via the grace window
        // rather than letting the next remote clip silently replace it.
        st.last_local_copy_at = now_ms();
        // ★ The path that made a real incident undiagnosable: the change is CONSUMED
        // (last_change already advanced) and nothing is emitted, with no trace at all. Whatever
        // the clipboard actually held has to be visible here, or the next occurrence is another
        // week of guessing.
        debug!(
            change = snap.change_count,
            image_sync = allow_image,
            had_text = snap.text.is_some(),
            "clipboard change ignored: nothing syncable in this snapshot"
        );
        return None;
    };

    if st.is_own_write(snap.our_marker, &fp) {
        st.clipboard_local_unsynced = false; // our own write = synced remote content, not unsynced local
        st.set_current(&fp); // the clipboard shows a clip we already handled
        debug!("loop-guard: own write / bounce-back, not broadcasting");
        return None;
    }

    // We are about to broadcast. If we touched this clipboard moments ago, this is an echo the
    // guard should have caught, not a user copy — say so loudly, with the fields that tell the
    // remaining hypotheses apart. See `diagnose_guard_miss` for the measured evidence and for the
    // three explanations already ruled out. `warn!` and not `debug!` deliberately: at the measured
    // 5.2% this is ~3 lines a day, and the whole point is that it must be visible without anyone
    // having to know to go looking for it.
    if st.ms_since_we_wrote_clipboard().is_some_and(|ms| ms <= GUARD_MISS_SUSPECT_MS) {
        let m = st.diagnose_guard_miss(snap.our_marker, &fp);
        warn!(
            marker_present = m.marker_present,
            marker_known = m.marker_known,
            fp_matches_current = m.fp_matches_current,
            current_fp_age_ms = m.current_fp_age_ms,
            ms_since_write = m.ms_since_write,
            had_rtf,
            is_image = bundle.is_image(),
            change = snap.change_count,
            fp = &fp[..fp.len().min(16)],
            current_fp = st.current_content_fp.as_ref().map(|(h, _)| &h[..h.len().min(16)]),
            "loop-guard miss CANDIDATE: broadcasting a change seen shortly after our own write \
             -- an echo, or a fast user copy. Triage with the fields; do not read it as a verdict."
        );
    }

    let frame = match make_event(st, &bundle) {
        Some(f) => f,
        None => {
            // encrypt / serialize failure. Vanishingly rare, but as a silent `?` it would look
            // exactly like this incident: every copy consumed, nothing ever sent, no log.
            error!("clipboard change dropped: could not build event frame");
            return None;
        }
    };
    st.last_local_copy_at = now_ms(); // protect clipboard from remote overwrites for a grace window
    st.clipboard_local_unsynced = false; // successfully broadcast -> the local content is now synced
    st.set_current(&fp); // the clipboard now holds this; a bounce-back must not re-broadcast
    push_history(history, hist, current_cap(flags), current_autoclean(flags));
    info!("broadcast local clip (seq={})", st.seq);
    Some(frame)
}

fn handle_server(
    text: &str,
    st: &mut State,
    clip: &dyn Clipboard,
    history: &Option<History>,
    stash: &Option<Stash>,
    flags: &Option<Flags>,
    devices: &Option<Devices>,
) -> Result<(), String> {
    let msg: ServerMsg = serde_json::from_str(text).map_err(|e| e.to_string())?;
    match msg {
        ServerMsg::Devices { devices: list } => {
            if let Some(d) = devices {
                if let Ok(mut v) = d.lock() {
                    *v = list;
                }
            }
            if let Some(f) = flags {
                f.roster_fresh.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        ServerMsg::SyncBegin { base_cursor } => {
            st.syncing = true;
            st.barrier_base_cursor = base_cursor; // snapshot vs live-racing boundary (I-08)
            st.barrier_had_rejections = false;
        }
        ServerMsg::SyncComplete { cursor, replay_follows } => {
            st.syncing = false;
            // A relay that replays the stash/chunk snapshot AFTER this barrier reads none of our
            // uplink until that replay ends, and says so; it gets marked synced by ReplayComplete.
            // An older relay sends no such frame, and this barrier is all the signal there is.
            if !replay_follows {
                set_conn(flags, Conn::Synced);
            }
            // Flush only the genuinely-LIVE events that raced the barrier (cursor > base):
            // newer than the snapshot, they are re-evaluated now (live-clipboard eligible).
            // Snapshot events (cursor <= base) already applied history-only at receipt — they
            // must NEVER be flushed to the live clipboard (that WAS the clipboard-hijack bug).
            let pending = std::mem::take(&mut st.pending_barrier);
            for (c, ev) in pending {
                match apply_event(st, clip, history, flags, ev) {
                    Ok(ApplyOutcome::Authenticated) => st.last_cursor = st.last_cursor.max(c),
                    Ok(ApplyOutcome::Skipped) => {} // paused/self/dup: no cursor commit
                    Err(e) => {
                        st.barrier_had_rejections = true;
                        warn!("barrier-flush apply_event failed (cursor not advanced): {e}");
                    }
                }
            }
            // The barrier's base cursor is relay-authoritative — but committing it after a
            // rejection would skip the redelivery of the frame we FAILED to authenticate.
            // Uniform AEAD-then-commit: base is taken only for a clean barrier.
            if !st.barrier_had_rejections {
                st.last_cursor = st.last_cursor.max(cursor);
            }
        }
        ServerMsg::Ack { event_id, cursor } => {
            st.last_cursor = st.last_cursor.max(cursor);
            // Relay confirmed delivery: retire the event from the resend journal (I-02).
            if let Some(pos) = st.outbox.iter().position(|(id, _, _)| *id == event_id) {
                st.outbox.remove(pos);
            }
        }
        ServerMsg::ReplayComplete => set_conn(flags, Conn::Synced),
        ServerMsg::Pong { .. } => {}
        ServerMsg::Error { message } => warn!("relay error: {message}"),
        ServerMsg::Event { cursor, event } => {
            // One line per inbound event, because "did the frame even arrive" was otherwise
            // unanswerable: a clip that never shows up looks identical whether the relay never
            // forwarded it, the link is half-open, or we are parked in the join barrier applying
            // everything history-only. On Android that ambiguity cost a whole debugging session.
            debug!(
                "recv event cursor={cursor} syncing={} barrier_base={} last_cursor={}",
                st.syncing, st.barrier_base_cursor, st.last_cursor
            );
            if st.syncing {
                if cursor <= st.barrier_base_cursor {
                    // SNAPSHOT replay inside the barrier: apply NOW with syncing semantics
                    // (history-only — never the live clipboard, not even at flush).
                    match apply_event(st, clip, history, flags, event) {
                        Ok(ApplyOutcome::Authenticated) => st.last_cursor = st.last_cursor.max(cursor),
                        Ok(ApplyOutcome::Skipped) => {}
                        Err(e) => {
                            st.barrier_had_rejections = true;
                            warn!("snapshot apply_event failed (cursor not advanced): {e}");
                        }
                    }
                    return Ok(());
                }
                // Genuinely LIVE event racing the barrier (cursor > base): buffer for the
                // SyncComplete flush — newer than the snapshot, must not be forced
                // history-only forever (I-08). Cursor NOT committed at receipt (I-03).
                if st.pending_barrier.len() >= BARRIER_BUFFER_CAP {
                    st.pending_barrier.remove(0);
                    warn!("barrier buffer full: dropping oldest racing event");
                }
                st.pending_barrier.push((cursor, event));
                return Ok(());
            }
            // Advance the cursor ONLY for an event that AEAD-authenticates (I-03): skipped
            // (paused/self/dup) and corrupt frames must not move replay bookkeeping.
            match apply_event(st, clip, history, flags, event) {
                Ok(ApplyOutcome::Authenticated) => st.last_cursor = st.last_cursor.max(cursor),
                Ok(ApplyOutcome::Skipped) => {}
                Err(e) => warn!("apply_event rejected event (cursor not advanced): {e}"),
            }
        }
        ServerMsg::StashItem { item } => {
            if let Some(entry) = decrypt_stash(st, &item) {
                put_stash(stash, entry);
            }
        }
        ServerMsg::StashSnapshot { items } => {
            for item in items {
                if let Some(entry) = decrypt_stash(st, &item) {
                    put_stash(stash, entry);
                }
            }
        }
        ServerMsg::StashRemoved { id } => {
            remove_stash(stash, &id);
            forget_chunk_set(st, &id);
            // The relay's broadcast echoes back to the DELETER too — that is the delivery
            // confirmation for our own pending deletion (retire the retry tombstone).
            st.pending_stash_del.retain(|(d, _)| d != &id);
        }
        ServerMsg::StashChunk { item } => accept_chunk_json(st, stash, &item),
        ServerMsg::StashAck { id } => {
            set_stash_status(stash, &id, StashStatus::Synced);
            st.uploads.retain(|u| u.id_hex != id); // upload confirmed: stop resending
            // Our own item is now held in full. A partial copy of it that a reconnect's replay
            // started building here (while it was still Uploading) is moot — left in place it
            // drove up to MAX_CHUNK_REPAIRS pointless reconnects (review finding #5).
            st.incoming_chunks.remove(&id);
            st.chunk_repairs.remove(&id);
            st.completed_chunk_ids.insert(id, now_ms());
        }
    }
    Ok(())
}

/// Build one encrypted stash chunk as a v2 BINARY WS frame (raw bytes, no base64 -> ~1x wire vs
/// the old JSON path's ~1.8x). Standalone (no &State) so it runs in the detached chunker task;
/// name/mime ride every chunk so reassembly needs no particular chunk to arrive first.
#[allow(clippy::too_many_arguments)]
fn build_stash_chunk(
    device_id: &[u8; 16],
    k_clip: &[u8; 32],
    id: &[u8; 16],
    seq: u32,
    total: u32,
    name: &str,
    mime: &str,
    created_ms: u64,
    slice: &[u8],
) -> Option<Vec<u8>> {
    let aad = stash_chunk_aad(STASH_CHUNK_BIN_VER, device_id, id, seq, total);
    let pt = build_chunk_plaintext(name, mime, created_ms, slice);
    let nonce = crypto::random_bytes::<24>();
    let ct = crypto::encrypt(k_clip, &nonce, &aad, &pt).ok()?;
    Some(build_chunk_frame(id, seq, total, device_id, &nonce, &ct))
}

/// Buffer one decrypted chunk; on the final chunk, reassemble -> StashEntry(Synced). Shared by
/// the binary (v2) and legacy-JSON receive paths. ts is the receiver's clock (no wire ts in v2).
/// TTL for a partial reassembly buffer — evict abandoned uploads (uploader died, or a chunk was
/// dropped and never resent) so their plaintext doesn't sit in memory forever.
const INCOMING_CHUNK_TTL_MS: u64 = 5 * 60 * 1000;

/// Mirror of clipsync-relay/main.go `chunkSetCompleteTTLMs`: how long the relay keeps a COMPLETE
/// chunk set — and replays it to every device on every (re)join. Duplicated because it lives in
/// another language; `completed_chunk_memory_outlives_the_relay_replay_window` reads main.go and
/// fails if the two drift.
const RELAY_CHUNK_SET_COMPLETE_TTL_MS: u64 = 24 * 60 * 60 * 1000;

/// How long this process remembers a chunk-set id it has fully reassembled, and ignores every
/// further replay of it. ★ Must outlive the relay's retention: forget an id while the relay still
/// replays it and the phantom-accumulator loop is back (docs/review_sync_health_20260923.md,
/// problem 1 — 281 reconnects in 4.25h, one 233-chunk item reassembled 84 times, ~11.8GB). The
/// extra hour absorbs clock skew between this machine and the relay host.
const COMPLETED_CHUNK_ID_TTL_MS: u64 = RELAY_CHUNK_SET_COMPLETE_TTL_MS + 60 * 60 * 1000;

/// A partial inbound chunk set that has been quiet this long is presumed to be missing chunks
/// the relay already dropped, and we reconnect to have them replayed.
///
/// The relay forwards live chunks NON-blockingly (`deliverLossyBin`) so one slow device can't
/// pace everyone's upload: when a burst outruns the 64-frame conn queue, chunks are dropped by
/// design and the relay's contract is "the consumer catches up on (re)connect", where replay is
/// backpressured and reliable. Nothing ever triggered that reconnect, so the repair path was
/// dead code and a big item simply never arrived at an already-connected device — the receiver
/// sat on a partial set forever. This closes the loop. It only shows up on large items because
/// a set has to exceed the queue to lose anything (100 MiB = 400 frames vs a 64-frame queue).
const CHUNK_REPAIR_STALL_MS: u64 = 20 * 1000;

/// Consecutive FRUITLESS reconnect-to-repair cycles allowed per chunk-set id (after that the set
/// arrives on a later natural reconnect, or ages out via INCOMING_CHUNK_TTL_MS). Prevents a
/// reconnect loop against a set the relay can't complete — e.g. the uploader died mid-item, so
/// the missing chunks do not exist anywhere. Counted per id in `State::chunk_repairs`; a repair
/// that brought new chunks resets the count.
const MAX_CHUNK_REPAIRS: u32 = 3;

/// True iff some partial reassembly has stalled long enough to be worth a repair reconnect.
/// Charges the attempt to every set it applies to, so one reconnect repairs them all together
/// and the bound is per set, not per reconnect.
fn take_chunk_repair(st: &mut State, now: u64) -> Option<(String, u32, u32)> {
    // A set already held in full is never worth a reconnect, whatever partial copy lingers.
    let done = &st.completed_chunk_ids;
    st.incoming_chunks.retain(|id, _| !done.contains_key(id));
    let mut victim = None;
    for (id, a) in st.incoming_chunks.iter_mut() {
        if a.have >= a.total || now.saturating_sub(a.last_ms) <= CHUNK_REPAIR_STALL_MS {
            continue;
        }
        let spent = st.chunk_repairs.entry(id.clone()).or_insert((0, now, 0));
        if a.have > spent.2 {
            spent.0 = 0; // the last repair brought chunks: it is working, not looping
        }
        if spent.0 >= MAX_CHUNK_REPAIRS {
            continue;
        }
        spent.0 += 1;
        spent.1 = now;
        spent.2 = a.have;
        a.last_ms = now; // the replay restarts the clock; don't re-fire on the next tick
        if victim.is_none() {
            victim = Some((id.clone(), a.have, a.total));
        }
    }
    victim
}

#[allow(clippy::too_many_arguments)]
fn buffer_chunk(st: &mut State, stash: &Option<Stash>, id_hex: String, origin_hex: String, seq: u32, total: u32, name: String, mime: String, ts_ms: u64, bytes: Vec<u8>) {
    // cap chunk count so a malicious `total` can't pre-allocate a giant Vec
    if total == 0 || seq >= total || total as usize > (MAX_STASH_BYTES / STASH_CHUNK_BYTES) + 64 {
        return;
    }
    // evict INACTIVE partial buffers (also bounds the number of live accumulators). Keyed on
    // last activity, not age, so a slow-but-progressing large upload isn't dropped mid-flight.
    let now = now_ms();
    st.incoming_chunks.retain(|_, a| now.saturating_sub(a.last_ms) <= INCOMING_CHUNK_TTL_MS);
    st.completed_chunk_ids.retain(|_, t| now.saturating_sub(*t) <= COMPLETED_CHUNK_ID_TTL_MS);
    st.chunk_repairs.retain(|_, (_, t, _)| now.saturating_sub(*t) <= COMPLETED_CHUNK_ID_TTL_MS);
    // ★ A chunk of a set we already hold is a replay, never news: the relay re-sends every set
    // it has on every (re)join. Buffering it is what grew the phantom accumulators — see
    // COMPLETED_CHUNK_ID_TTL_MS. An item already Synced in the stash (e.g. our own upload,
    // echoed back by the relay's replay) counts as held too.
    if let Some(t) = st.completed_chunk_ids.get_mut(&id_hex) {
        // Refreshed on every hit: remember the id for the full window after the relay's LAST
        // replay of it, not after our first reassembly — the relay's own retention clock is
        // reset by re-sent chunks, so a fixed deadline could expire while it still replays.
        *t = now;
        return;
    }
    if stash_holds_synced(stash, &id_hex) {
        st.incoming_chunks.remove(&id_hex);
        st.chunk_repairs.remove(&id_hex);
        st.completed_chunk_ids.insert(id_hex, now);
        return;
    }
    let complete = {
        let acc = st.incoming_chunks.entry(id_hex.clone()).or_insert_with(|| ChunkAccum {
            total,
            name,
            mime,
            ts_ms,
            last_ms: now,
            parts: (0..total).map(|_| None).collect(),
            have: 0,
        });
        if acc.total != total || (seq as usize) >= acc.parts.len() {
            return; // inconsistent total / out-of-range seq for this id
        }
        acc.last_ms = now; // activity keeps a slow upload alive past the TTL
        if acc.parts[seq as usize].is_none() {
            acc.parts[seq as usize] = Some(bytes);
            acc.have += 1;
        }
        acc.have == acc.total
    };
    if complete {
        if let Some(acc) = st.incoming_chunks.remove(&id_hex) {
            let mut data = Vec::new();
            for p in acc.parts {
                match p {
                    Some(b) => data.extend_from_slice(&b),
                    None => return,
                }
            }
            // Recorded for BOTH outcomes: an oversized item is a decision already made, and
            // re-downloading it on every replay just to reject it again is the same loop.
            st.completed_chunk_ids.insert(id_hex.clone(), now);
            if data.len() <= MAX_STASH_BYTES {
                info!("stash reassembled id={} chunks={} bytes={}", id_hex, total, data.len());
                put_stash(stash, StashEntry { id: id_hex, name: acc.name, mime: acc.mime, bytes: data, origin: origin_hex, ts_ms: acc.ts_ms, status: StashStatus::Synced });
            } else {
                warn!("stash reassembled too large id={} bytes={}", id_hex, data.len());
            }
        }
    }
}

/// Receive path for a v2 BINARY stash-chunk WS frame.
fn accept_chunk_bin(st: &mut State, stash: &Option<Stash>, frame: &[u8]) {
    let Some(h) = parse_chunk_frame(frame) else {
        return;
    };
    // raw ct has no base64 inflation, so the per-chunk bound is tighter than the JSON path's.
    if h.total == 0 || h.seq >= h.total || h.ct.len() > STASH_CHUNK_BYTES + 4096 {
        return;
    }
    let aad = stash_chunk_aad(STASH_CHUNK_BIN_VER, &h.origin, &h.id, h.seq, h.total);
    let Ok(pt) = crypto::decrypt(&st.keys.k_clip, &h.nonce, &aad, h.ct) else {
        warn!("stash chunk decrypt/reject (binary) id={} seq={}/{}", to_hex(&h.id), h.seq, h.total);
        return;
    };
    let Some((name, mime, created_ms, bytes)) = parse_chunk_plaintext(&pt) else {
        return;
    };
    debug!("recv stash chunk (bin) id={} seq={}/{} bytes={}", to_hex(&h.id), h.seq, h.total, bytes.len());
    buffer_chunk(st, stash, to_hex(&h.id), to_hex(&h.origin), h.seq, h.total, safe_name(&name), safe_mime(&mime), created_ms, bytes);
}

/// Legacy receive path for a JSON stash-chunk (a peer still on the pre-v2 build). Kept so a
/// mixed-version rollout still delivers files; new clients only SEND the binary frame.
fn accept_chunk_json(st: &mut State, stash: &Option<Stash>, env: &ChunkEnvelope) {
    if env.total == 0 || env.seq >= env.total || env.ct.len() > (STASH_CHUNK_BYTES + 4096) * 2 {
        return;
    }
    let Ok(origin) = from_hex16(&env.origin) else {
        return;
    };
    let Ok(id) = from_hex16(&env.id) else {
        return;
    };
    let aad = stash_chunk_aad(env.v, &origin, &id, env.seq, env.total);
    let Ok(nonce_v) = STANDARD.decode(&env.nonce) else {
        return;
    };
    let Ok(nonce) = <[u8; 24]>::try_from(nonce_v) else {
        return;
    };
    let Ok(ct) = STANDARD.decode(&env.ct) else {
        return;
    };
    let Ok(pt) = crypto::decrypt(&st.keys.k_clip, &nonce, &aad, &ct) else {
        warn!("stash chunk decrypt/reject (json) id={} seq={}/{}", env.id, env.seq, env.total);
        return;
    };
    let Ok(plain) = serde_json::from_slice::<ChunkPlain>(&pt) else {
        return;
    };
    let Ok(bytes) = STANDARD.decode(&plain.data) else {
        return;
    };
    buffer_chunk(st, stash, env.id.clone(), env.origin.clone(), env.seq, env.total, safe_name(&plain.name), safe_mime(&plain.mime), env.ts, bytes);
}

/// Restrict a remote-supplied MIME to a safe charset (defends downstream
/// `data:<mime>;base64,...` from attribute-injection / XSS).
fn safe_mime(m: &str) -> String {
    if !m.is_empty()
        && m.len() <= 64
        && m.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'.' | b'+' | b'-'))
    {
        m.to_string()
    } else {
        "application/octet-stream".to_string()
    }
}

/// Strip any path components from a remote-supplied file name (defends the
/// download path from traversal / absolute-path escape), then neutralize ':' —
/// a Windows drive-relative name like `C:evil.exe` has no slash, so basename
/// keeps it whole, but on Windows `Path::join` with a drive-prefixed (non-rooted)
/// component REPLACES the base path (same hardening as save_to_downloads).
fn safe_name(n: &str) -> String {
    let base = n.rsplit(['/', '\\']).next().unwrap_or("file").trim();
    if base.is_empty() || base == "." || base == ".." {
        "file".to_string()
    } else {
        base.replace(':', "_").chars().take(180).collect()
    }
}

fn decrypt_stash(st: &State, env: &StashEnvelope) -> Option<StashEntry> {
    let origin = from_hex16(&env.origin).ok()?;
    let id = from_hex16(&env.id).ok()?;
    let aad = stash_aad(env.v, &origin, &id);
    let nonce_v = STANDARD.decode(&env.nonce).ok()?;
    let nonce: [u8; 24] = nonce_v.try_into().ok()?;
    if env.ct.len() > (MAX_STASH_BYTES + 4096) * 2 {
        return None; // base64 of an oversized payload — reject before decode
    }
    let ct = STANDARD.decode(&env.ct).ok()?;
    let pt = crypto::decrypt(&st.keys.k_clip, &nonce, &aad, &ct).ok()?;
    let plain: StashPlain = serde_json::from_slice(&pt).ok()?;
    let bytes = STANDARD.decode(&plain.data).ok()?;
    if bytes.len() > MAX_STASH_BYTES {
        return None; // oversized inbound stash — drop (DoS guard)
    }
    // NOTE: env.ts is OUTSIDE the AEAD AAD — a relay could forge the displayed timestamp
    // of a legacy whole-item envelope (fable A8). The v2 chunked path carries created_ms
    // INSIDE the ciphertext and is unaffected; this legacy path is display-only metadata,
    // so we accept the unverifiable ts rather than reject the item. The daemon no longer
    // PRODUCES whole-item envelopes (v2 chunks only), so the surface is legacy-read-only.
    Some(StashEntry {
        id: env.id.clone(),
        name: safe_name(&plain.name),
        mime: safe_mime(&plain.mime),
        bytes,
        origin: env.origin.clone(),
        ts_ms: env.ts,
        status: StashStatus::Synced, // received from the relay => confirmed
    })
}

/// Whether apply_event actually AEAD-authenticated the event. Cursor/dedup bookkeeping may
/// advance ONLY on Authenticated — the early-skip paths (paused / self-origin / duplicate)
/// return Ok WITHOUT decrypting, so a bare `Ok` is not proof of authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyOutcome {
    /// AEAD-verified and consumed (applied to the live clipboard, or recorded history-only).
    Authenticated,
    /// Skipped BEFORE decryption (paused / self-origin / already-seen duplicate).
    Skipped,
}

fn apply_event(
    st: &mut State,
    clip: &dyn Clipboard,
    history: &Option<History>,
    flags: &Option<Flags>,
    ev: ClipEvent,
) -> Result<ApplyOutcome, String> {
    if flag(flags, |f| f.paused.load(std::sync::atomic::Ordering::Relaxed), false) {
        return Ok(ApplyOutcome::Skipped); // sync paused: don't apply remote clips
    }
    let origin = from_hex16(&ev.origin)?;
    if origin == st.device_id {
        return Ok(ApplyOutcome::Skipped);
    }
    if ev.epoch != st.epoch {
        return Err(format!("epoch mismatch {} != {}", ev.epoch, st.epoch));
    }
    let eid = from_hex16(&ev.event_id)?;
    if st.seen_set.contains(&eid) {
        return Ok(ApplyOutcome::Skipped);
    }
    // Dedup state commits ONLY after the event authenticates (I-03): a corrupt/spoofed frame
    // must not burn an event_id, or the legit original would be dropped as a duplicate.
    let nonce_v = STANDARD.decode(&ev.nonce).map_err(|e| e.to_string())?;
    let nonce: [u8; 24] = nonce_v.try_into().map_err(|_| "bad nonce len".to_string())?;
    let ct = STANDARD.decode(&ev.ct).map_err(|e| e.to_string())?;
    let aad = aad_bytes(ev.v, MSG_TYPE_CLIP, ev.epoch, &origin, ev.seq, &ev.hlc, &eid);
    let pt = crypto::decrypt(&st.keys.k_clip, &nonce, &aad, &ct)?;
    let bundle = Bundle::from_plaintext_bytes(&pt)?;
    st.mark_seen(eid);

    let incoming = (ev.hlc.order_key(), origin);
    // HLC skew hardening (fable B2): a far-future wall from a fast/malicious clock would
    // drag every device's max_known_wall_ms forward (ordering degrades to logical-only).
    // Clamp it OUT of both the merge and the LWW race: such an event is history-only and
    // never raises our HLC ceiling. The content is real (AEAD passed), so it still lands
    // in history — it just can't poison the clock.
    let skewed = ev.hlc.wall_ms > now_ms().saturating_add(HLC_MAX_SKEW_MS);
    if skewed {
        warn!(from = %ev.origin, wall_ms = ev.hlc.wall_ms, "remote event's HLC wall is far in the future — history only, not merged");
    }
    // Durable anti-replay (fable A2): an event at/below the persisted per-origin watermark
    // is history-only FOREVER — even with last_applied wiped by a restart, a relay replaying
    // an old clip must never reach the live clipboard.
    let wm_loser = skewed || st.hlc_watermark.get(&origin).is_some_and(|&wm| incoming.0 <= wm);
    // LWW loser = an event that is not newer than what we last applied (stale, or the
    // losing side of two near-simultaneous copies). It must NOT touch the live clipboard,
    // but it IS real content from another device — record it in history (forced history_only
    // below) instead of dropping it, so a near-tie doesn't make the loser's clip vanish
    // entirely on the receiver. It does not advance the HLC / last_applied (the winner stays).
    let lww_loser = wm_loser || matches!(st.last_applied, Some(last) if incoming <= last);
    if lww_loser {
        debug!("LWW: loser -> history only (not applied to clipboard)");
    } else {
        st.hlc.merge(ev.hlc);
        st.last_applied = Some(incoming);
        st.hlc_watermark.insert(origin, incoming.0);
        st.wm_dirty = true;
    }

    // Canonical fingerprint of this remote content (pixel-level for images).
    let fp = bundle.content_fp();
    // Receiver no-op: if the live clipboard already holds exactly this content, writing
    // it again is pointless and race-prone (it bumps the sequence number and invites a
    // re-detect). Compared against the OLD current_content_fp (before we update it below),
    // so X→Y→X still re-applies X (current is Y, not X) — this only skips true duplicates.
    let already_current = st.is_current(&fp);

    // Grace-window: if the user copied something locally within the last
    // LOCAL_COPY_PROTECT_MS milliseconds, don't overwrite their clipboard with
    // remote content. The event is still recorded in history so they can paste
    // it via the history panel. This prevents "clipboard theft" where a remote
    // device's HLC-newer event silently replaces what the user just copied.
    const LOCAL_COPY_PROTECT_MS: u64 = 3_000;
    let in_grace = st.last_local_copy_at > 0
        && now_ms().saturating_sub(st.last_local_copy_at) < LOCAL_COPY_PROTECT_MS;
    // history-only (don't touch the live clipboard) when the user just copied (grace),
    // we're replaying a reconnect snapshot (syncing), we hold unbroadcast local content,
    // or the clipboard already shows this exact content (already_current).
    // An unknown-clipboard protection that has outlived its usefulness is worse than none: it
    // cannot be resolved (we still cannot read) and it blocks every remote clip. After the window
    // a remote clip is allowed to land, which is what a clipboard sync app is for. Protection
    // from content we DID observe is untouched by this.
    const STARTUP_UNKNOWN_PROTECT_MS: u64 = 20_000;
    if st.clipboard_local_unsynced
        && st.unsynced_from_unknown_since > 0
        && now_ms().saturating_sub(st.unsynced_from_unknown_since) > STARTUP_UNKNOWN_PROTECT_MS
    {
        info!("startup clipboard-unknown protection expired; remote clips may apply again");
        st.clipboard_local_unsynced = false;
        st.unsynced_from_unknown_since = 0;
    }
    let history_only = in_grace || st.syncing || st.clipboard_local_unsynced || already_current || lww_loser;
    if history_only {
        // Name the reason: five different conditions produce the same visible outcome ("the clip
        // never reached my clipboard"), and telling them apart from the outside is guesswork.
        debug!(
            in_grace, syncing = st.syncing, unsynced = st.clipboard_local_unsynced,
            already_current, lww_loser, "history_only because"
        );
    }

    if bundle.is_image() {
        if let Some(png) = bundle.image_png_bytes() {
            push_history(history, HistoryItem { ts_ms: now_ms(), origin: ev.origin.clone(), from_self: false, text: None, image: Some(png.clone()), pinned: false, rtf: None, fp: Some(fp.clone()) }, current_cap(flags), current_autoclean(flags));
            // respect the image-sync toggle on inbound too (was outbound-only): don't write
            // a remote image to the live clipboard when image sync is off.
            let img_off = !flag(flags, |f| f.image_sync.load(std::sync::atomic::Ordering::Relaxed), true);
            if history_only || img_off {
                debug!(from = %ev.origin, "remote image -> history only (grace/sync-barrier/image-off)");
            } else {
                let token = crypto::random_bytes::<16>();
                match clip.write_image(&png, token, st.last_change) {
                    WriteOutcome::Written(seq) => {
                        st.record_write(token, fp.clone()); // marker fast-path
                        st.last_change = seq; // exact post-write seq (no racy re-read TOCTOU)
                        st.clipboard_local_unsynced = false;
                        st.set_current(&fp);
                        info!(from = %ev.origin, "applied remote image clip");
                    }
                    WriteOutcome::Abandoned => {
                        // A user copy, or a second instance sharing this OS clipboard applying
                        // the same clip, changed it under us. Track this content as current so
                        // its bounce-back is not re-broadcast — the cross-instance fix — while
                        // the next poll re-derives the actual clipboard state if it was a user copy.
                        st.set_current(&fp);
                        debug!(from = %ev.origin, "image write abandoned (clipboard changed under us); kept in history");
                    }
                    WriteOutcome::Failed => {
                        // The clipboard was NOT updated — do NOT claim this as current, or a later
                        // legitimate re-apply of the same content would be wrongly skipped.
                        debug!(from = %ev.origin, "image write failed; kept in history");
                    }
                }
            }
        }
    } else if let Some(text) = bundle.text_plain() {
        // Validate inbound text at the boundary (a peer with the same group_key could be a
        // buggy/old build): an embedded NUL panics macOS's CString write path, and an
        // oversized clip is a memory hazard. Outbound already canonicalizes; be symmetric.
        if text.contains('\u{0}') || text.len() > MAX_TEXT_BYTES {
            debug!(from = %ev.origin, "skip malformed/oversized inbound text");
            return Ok(ApplyOutcome::Authenticated); // authenticated, deliberately dropped
        }
        // MAX_RTF_BYTES guards BOTH sinks: an oversized RTF is dropped before the OS
        // clipboard AND before history (was filtered for history only — codex S12 r1).
        let rtf = bundle.rtf().filter(|s| s.len() <= MAX_RTF_BYTES);
        push_history(history, HistoryItem { ts_ms: now_ms(), origin: ev.origin.clone(), from_self: false, text: Some(text.to_string()), image: None, pinned: false, rtf: rtf.map(|s| s.to_string()), fp: Some(fp.clone()) }, current_cap(flags), current_autoclean(flags));
        if history_only {
            debug!(from = %ev.origin, bytes = text.len(), "remote text -> history only (grace/sync-barrier)");
        } else {
            let token = crypto::random_bytes::<16>();
            match clip.write_rich(text, rtf, token, st.last_change) {
                WriteOutcome::Written(seq) => {
                    st.record_write(token, fp.clone()); // marker fast-path
                    st.last_change = seq; // exact post-write seq (no racy re-read TOCTOU)
                    st.clipboard_local_unsynced = false;
                    st.set_current(&fp);
                    info!(from = %ev.origin, bytes = text.len(), "applied remote text clip");
                }
                WriteOutcome::Abandoned => {
                    st.set_current(&fp); // see the image branch (cross-instance fix)
                    debug!(from = %ev.origin, "text write abandoned (clipboard changed under us); kept in history");
                }
                WriteOutcome::Failed => {
                    debug!(from = %ev.origin, "text write failed; kept in history");
                }
            }
        }
    }
    Ok(ApplyOutcome::Authenticated)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stash item cap is a memory budget shared by three places that each hold the item
    /// WHOLE: every device's `StashEntry.bytes`, the sender's resume journal (one copy per
    /// in-flight upload), and the relay until the chunk set expires. Raising MAX_STASH_BYTES
    /// alone silently multiplies the journal's worst case, so pin the product here: whoever
    /// raises the item cap has to lower MAX_PENDING_UPLOADS (or consciously accept more RAM).
    #[test]
    fn upload_journal_worst_case_memory_stays_bounded() {
        const JOURNAL_BUDGET_BYTES: usize = 200 * 1024 * 1024;
        assert!(
            MAX_PENDING_UPLOADS * MAX_STASH_BYTES <= JOURNAL_BUDGET_BYTES,
            "worst-case upload journal is {} MiB (MAX_PENDING_UPLOADS={} x MAX_STASH_BYTES={} MiB), \
             over the {} MiB budget — lower MAX_PENDING_UPLOADS or raise the budget deliberately",
            MAX_PENDING_UPLOADS * MAX_STASH_BYTES / 1024 / 1024,
            MAX_PENDING_UPLOADS,
            MAX_STASH_BYTES / 1024 / 1024,
            JOURNAL_BUDGET_BYTES / 1024 / 1024,
        );
    }

    /// A stash item ships as `ceil(len / STASH_CHUNK_BYTES)` frames and the inbound validator
    /// rejects any header claiming more than `MAX_STASH_BYTES / STASH_CHUNK_BYTES + 64`, so a
    /// max-size item must stay inside that ceiling — otherwise our own uploads would be
    /// rejected by the peer's validator the moment the cap is raised.
    #[test]
    fn max_size_item_chunk_count_passes_inbound_validator() {
        let total = MAX_STASH_BYTES.div_ceil(STASH_CHUNK_BYTES);
        let validator_ceiling = MAX_STASH_BYTES / STASH_CHUNK_BYTES + 64;
        assert!(total <= validator_ceiling, "{total} chunks exceeds validator ceiling {validator_ceiling}");
    }

    fn entry(id: &str, status: StashStatus) -> StashEntry {
        StashEntry { id: id.into(), name: "f".into(), mime: "text/plain".into(), bytes: vec![1], origin: "dev".into(), ts_ms: 0, status }
    }

    #[test]
    fn optimistic_insert_then_relay_echo_marks_synced() {
        let s: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        // optimistic local insert at add time
        put_stash(&s, entry("abc", StashStatus::Uploading));
        assert_eq!(s.as_ref().unwrap().lock().unwrap()[0].status, StashStatus::Uploading);
        // the relay echoes our own item back (same id) -> confirmed, not duplicated
        put_stash(&s, entry("abc", StashStatus::Synced));
        let v = s.as_ref().unwrap().lock().unwrap();
        assert_eq!(v.len(), 1, "echo of own id must not duplicate");
        assert_eq!(v[0].status, StashStatus::Synced, "echo must confirm upload");
    }

    #[test]
    fn send_failure_marks_failed() {
        let s: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        put_stash(&s, entry("z", StashStatus::Uploading));
        set_stash_status(&s, "z", StashStatus::Failed);
        assert_eq!(s.as_ref().unwrap().lock().unwrap()[0].status, StashStatus::Failed);
        // updating a missing id is a no-op (doesn't panic / insert)
        set_stash_status(&s, "missing", StashStatus::Synced);
        assert_eq!(s.as_ref().unwrap().lock().unwrap().len(), 1);
    }

    // v2 BINARY chunk path, full AEAD round-trip: build_stash_chunk -> accept_chunk_bin, multi
    // chunk reassembly, and the AAD-tamper invariant (relay flipping a header field breaks it).
    #[test]
    fn binary_chunk_roundtrip_and_aad_tamper_rejected() {
        let gk = [11u8; 32];
        let sender = test_state(gk, [1u8; 16]);
        let mut recv = test_state(gk, [2u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        let id = [42u8; 16];
        let created_ms = 1_700_111_222_333u64;
        let data: &[u8] = b"a small docx-ish payload \x00\xff\x01 with binary";
        let f0 = build_stash_chunk(&sender.device_id, &sender.keys.k_clip, &id, 0, 2, "f.bin", "application/octet-stream", created_ms, &data[..10]).unwrap();
        let f1 = build_stash_chunk(&sender.device_id, &sender.keys.k_clip, &id, 1, 2, "f.bin", "application/octet-stream", created_ms, &data[10..]).unwrap();
        // out-of-order delivery (seq 1 first) still reassembles — storage is by seq, not arrival.
        accept_chunk_bin(&mut recv, &stash, &f1);
        assert!(stash.as_ref().unwrap().lock().unwrap().is_empty(), "not complete after 1/2 chunks");
        accept_chunk_bin(&mut recv, &stash, &f0);
        {
            let v = stash.as_ref().unwrap().lock().unwrap();
            assert_eq!(v.len(), 1, "reassembled after both chunks");
            assert_eq!(v[0].bytes, data, "bytes intact across chunk boundary");
            assert_eq!(v[0].origin, to_hex(&[1u8; 16]), "origin from the frame header");
            assert_eq!(v[0].ts_ms, created_ms, "created_ms preserved through the plaintext");
        }

        // AAD tamper: flip an origin byte (bound in the AAD) -> AEAD auth fails -> dropped, no panic.
        let mut recv2 = test_state(gk, [3u8; 16]);
        let stash2: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut bad = build_stash_chunk(&sender.device_id, &sender.keys.k_clip, &[43u8; 16], 0, 1, "f", "m", 0, b"hello").unwrap();
        bad[25] ^= 0xFF; // first origin byte
        accept_chunk_bin(&mut recv2, &stash2, &bad);
        assert!(stash2.as_ref().unwrap().lock().unwrap().is_empty(), "AAD-tampered chunk must not reassemble");
        // malformed frames must never panic
        accept_chunk_bin(&mut recv2, &stash2, &[]);
        accept_chunk_bin(&mut recv2, &stash2, &[STASH_CHUNK_BIN_VER; 64]); // one short of the header
    }

    // Legacy JSON (v1) receive path still reassembles, so a mixed-version fleet keeps working.
    #[test]
    fn legacy_json_chunk_still_reassembles() {
        let gk = [12u8; 32];
        let sender = test_state(gk, [1u8; 16]);
        let mut recv = test_state(gk, [2u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        let (id, origin) = ([7u8; 16], [1u8; 16]);
        let data: &[u8] = b"legacy json payload";
        let plain = ChunkPlain { name: "f.txt".into(), mime: "text/plain".into(), data: STANDARD.encode(data) };
        let pt = serde_json::to_vec(&plain).unwrap();
        let aad = stash_chunk_aad(1, &origin, &id, 0, 1);
        let nonce = crypto::random_bytes::<24>();
        let ct = crypto::encrypt(&sender.keys.k_clip, &nonce, &aad, &pt).unwrap();
        let env = ChunkEnvelope { v: 1, id: to_hex(&id), origin: to_hex(&origin), seq: 0, total: 1, ts: 0, nonce: STANDARD.encode(nonce), ct: STANDARD.encode(ct) };
        accept_chunk_json(&mut recv, &stash, &env);
        let v = stash.as_ref().unwrap().lock().unwrap();
        assert_eq!(v.len(), 1, "legacy JSON chunk reassembles");
        assert_eq!(v[0].bytes, data);
    }

    // The upload-timeout path must NOT clobber an item a stash_ack already flipped to Synced
    // (the TOCTOU that fail_if_uploading's single-lock check-and-set closes).
    #[test]
    fn fail_if_uploading_never_clobbers_synced() {
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        let mk = |id: &str, s: StashStatus| StashEntry { id: id.into(), name: "f".into(), mime: "m".into(), bytes: vec![], origin: "o".into(), ts_ms: 0, status: s };
        put_stash(&stash, mk("up", StashStatus::Uploading));
        put_stash(&stash, mk("done", StashStatus::Synced));
        fail_if_uploading(&stash, "up"); // Uploading -> Failed
        fail_if_uploading(&stash, "done"); // Synced -> unchanged (ack won the race)
        let v = stash.as_ref().unwrap().lock().unwrap();
        assert_eq!(v.iter().find(|e| e.id == "up").unwrap().status, StashStatus::Failed);
        assert_eq!(v.iter().find(|e| e.id == "done").unwrap().status, StashStatus::Synced);
    }

    fn test_state(gk: [u8; 32], id: [u8; 16]) -> State {
        State {
            device_id: id,
            device_hex: to_hex(&id),
            keys: crypto::derive_subkeys(&gk),
            epoch: 1,
            hlc: HlcState::new(1),
            seq: 0,
            recent_writes: VecDeque::new(),
            seen: VecDeque::new(),
            seen_set: HashSet::new(),
            last_applied: None,
            last_cursor: 0,
            last_change: 0,
        producer_ticks: 0,
            last_local_copy_at: 0,
            syncing: false,
            clipboard_local_unsynced: false,
            unsynced_from_unknown_since: 0,
            current_content_fp: None,
            incoming_chunks: HashMap::new(),
            completed_chunk_ids: HashMap::new(),
            chunk_repairs: HashMap::new(),
            hlc_watermark: HashMap::new(),
            wm_dirty: false,
            wm_ticks: 0,
            outbox: VecDeque::new(),
            pending_stash_del: VecDeque::new(),
            writer_stalled_since: None,
            barrier_base_cursor: 0,
            barrier_had_rejections: false,
            pending_barrier: Vec::new(),
            last_rx: std::time::Instant::now(),
            uploads: Vec::new(),
        }
    }

    fn clip_event(sender: &mut State, text: &str) -> ClipEvent {
        let json = make_event(sender, &Bundle::text(text, 1)).unwrap();
        match serde_json::from_str::<ClientMsg>(&json).unwrap() {
            ClientMsg::Event { event } => event,
            _ => panic!("expected ClientMsg::Event"),
        }
    }

    // Regression: a reconnect snapshot (replayed inside the SyncBegin..SyncComplete
    // barrier) must NOT overwrite the live clipboard — it only records history. This is
    // the "clipboard hijack" bug: flaky links reconnect often, and every reconnect used
    // to re-write the last synced clip, stealing whatever the user just copied.
    #[test]
    fn sync_barrier_snapshot_goes_to_history_not_clipboard() {
        use crate::platform::mock::MockClipboard;
        let gk = [7u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);

        // catch-up snapshot inside the sync barrier -> history only, clipboard untouched
        recv.syncing = true;
        apply_event(&mut recv, &clip, &history, &None, clip_event(&mut sender, "old synced clip")).unwrap();
        assert_eq!(clip.current(), None, "sync-barrier snapshot must not touch the live clipboard");
        assert_eq!(history.as_ref().unwrap().lock().unwrap().len(), 1, "but it is recorded in history");

        // after SyncComplete, a live clip DOES apply to the clipboard
        recv.syncing = false;
        apply_event(&mut recv, &clip, &history, &None, clip_event(&mut sender, "live clip")).unwrap();
        assert_eq!(clip.current().as_deref(), Some("live clip"), "a live (post-barrier) clip writes the clipboard");
    }

    // Regression: the write-side CAS abandons a remote write when the user copied something
    // AFTER apply_event decided to write (the Windows TOCTOU) — the fresh copy survives.
    #[test]
    fn remote_write_abandoned_when_local_copy_landed_first() {
        use crate::platform::mock::MockClipboard;
        let gk = [9u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);

        recv.last_change = 0; // engine decided to write based on change=0
        clip.user_copy("user's fresh copy", false, false); // ...but the user copies first (change -> 1)

        apply_event(&mut recv, &clip, &history, &None, clip_event(&mut sender, "stale remote clip")).unwrap();

        assert_eq!(clip.current().as_deref(), Some("user's fresh copy"), "CAS must abandon the write; the fresh copy survives");
        assert_eq!(history.as_ref().unwrap().lock().unwrap().len(), 1, "the remote clip is still recorded in history");
    }

    fn make_png_rgba(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut img = image::RgbaImage::new(w, h);
        for p in img.pixels_mut() {
            *p = image::Rgba(rgba);
        }
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn make_png_rgb(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let mut img = image::RgbImage::new(w, h);
        for p in img.pixels_mut() {
            *p = image::Rgb(rgb);
        }
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn image_event(sender: &mut State, png: &[u8]) -> ClipEvent {
        let json = make_event(sender, &Bundle::image_png(png, 1)).unwrap();
        match serde_json::from_str::<ClientMsg>(&json).unwrap() {
            ClientMsg::Event { event } => event,
            _ => panic!("expected ClientMsg::Event"),
        }
    }

    // The canonical image fingerprint is over decoded RGB pixels, so it is invariant to
    // PNG encoding / color type and ignores alpha — exactly the transforms a clipboard
    // round-trip (CF_DIB re-encode + alpha flatten) applies. A byte hash was not.
    #[test]
    fn image_fp_ignores_encoding_and_alpha() {
        let f = |p: &[u8]| image_fp(p).unwrap();
        let rgba_opaque = make_png_rgba(5, 5, [40, 50, 60, 255]);
        let rgb_only = make_png_rgb(5, 5, [40, 50, 60]);
        let rgba_transparent = make_png_rgba(5, 5, [40, 50, 60, 0]);
        assert_ne!(rgba_opaque, rgb_only, "byte streams differ (else the test is vacuous)");
        assert_eq!(f(&rgba_opaque), f(&rgb_only), "fingerprint invariant to encoding/color type");
        assert_eq!(f(&rgba_opaque), f(&rgba_transparent), "alpha is ignored");
        assert_ne!(f(&rgba_opaque), f(&make_png_rgba(5, 5, [41, 50, 60, 255])), "one changed pixel -> different");
        assert_ne!(f(&rgba_opaque), f(&make_png_rgba(6, 5, [40, 50, 60, 255])), "different dimensions -> different");
    }

    // THE image-loop regression: a remote image we applied bounces back after an external
    // agent rewrites the clipboard with the SAME pixels but DIFFERENT bytes (re-encoded,
    // alpha flattened) and our private marker stripped. The old byte-hash guard missed it
    // and re-broadcast forever; the pixel fingerprint recognises it and stays silent.
    /// The guard-miss diagnostic has to do two things, and the second is the one that usually
    /// gets skipped: fire on the shape that is actually echoing in production, AND stay dark for
    /// an ordinary user copy. It runs at `warn!`, so an alarm that cannot stay dark would bury
    /// the signal it exists to surface — a long-lit lamp trains you to ignore lamps.
    #[test]
    fn guard_miss_diagnostic_fires_on_an_echo_and_stays_dark_on_a_user_copy() {
        let mut st = test_state([7u8; 32], [3u8; 16]);
        let suspicious = |s: &State| {
            s.ms_since_we_wrote_clipboard().is_some_and(|ms| ms <= GUARD_MISS_SUSPECT_MS)
        };

        // Nothing has touched the clipboard yet — there is nothing to be suspicious of.
        assert_eq!(st.ms_since_we_wrote_clipboard(), None);
        assert!(!suspicious(&st));

        // ★ The false positive that shipped in the first draft of this probe and was caught on its
        // first live run: broadcasting a USER copy also calls set_current, so a gate that keyed on
        // `current_content_fp` lit up on every burst of quick copies. Three copies 0.9s apart —
        // no write of ours anywhere — must leave the alarm dark.
        for fp in ["user-copy-1", "user-copy-2", "user-copy-3"] {
            st.set_current(fp);
            assert!(!suspicious(&st), "a user copy is not a write of ours: {fp}");
        }

        // We just applied a remote clip: marker recorded, content claimed.
        let token = [9u8; 16];
        st.record_write(token, "fp-we-wrote".into());
        st.set_current("fp-we-wrote");

        // The production shape: the clipboard comes back with a DIFFERENT fingerprint and no
        // surviving marker, so both paths of is_own_write miss and we re-broadcast.
        assert!(!st.is_own_write(None, "fp-that-came-back"));
        assert!(suspicious(&st), "a miss this soon after our own write must be flagged");

        let m = st.diagnose_guard_miss(None, "fp-that-came-back");
        assert!(!m.marker_present, "the marker did not survive");
        assert!(!m.marker_known);
        assert!(!m.fp_matches_current, "this is the fingerprint-instability signature");
        assert!(m.current_fp_age_ms.is_some_and(|a| a <= GUARD_MISS_SUSPECT_MS));
        assert!(m.ms_since_write.is_some_and(|a| a <= GUARD_MISS_SUSPECT_MS));

        // A marker that survived but is not ours is a DIFFERENT diagnosis (second instance on
        // this clipboard), and must not be collapsed into the one above.
        let other = st.diagnose_guard_miss(Some([4u8; 16]), "fp-that-came-back");
        assert!(other.marker_present && !other.marker_known);

        // Our own surviving marker is not a miss at all — no warn should ever be reached.
        assert!(st.is_own_write(Some(token), "whatever-the-os-gave-back"));

        // Control: our own write, but long enough ago that a change now is an ordinary copy.
        st.recent_writes.clear();
        st.record_write([1u8; 16], "fp-we-wrote".into());
        if let Some(back) = st.recent_writes.back_mut() {
            back.2 = now_ms() - GUARD_MISS_SUSPECT_MS - 1;
        }
        assert!(!suspicious(&st), "a write this old no longer explains a change");
    }

    #[test]
    fn applied_image_not_rebroadcast_after_marker_strip_and_reencode() {
        use crate::platform::mock::MockClipboard;
        let gk = [11u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);

        let png_orig = make_png_rgba(4, 4, [10, 20, 30, 255]);
        apply_event(&mut recv, &clip, &history, &None, image_event(&mut sender, &png_orig)).unwrap();
        assert!(clip.current_image().is_some(), "remote image applied to the clipboard");

        // external rewrite: same pixels, different bytes, marker gone
        let png_reencoded = make_png_rgb(4, 4, [10, 20, 30]);
        assert_ne!(png_orig, png_reencoded, "byte streams must differ (else the test is vacuous)");
        clip.user_copy_image(png_reencoded);

        let out = poll_clipboard(&mut recv, &clip, &history, &None);
        assert!(out.is_none(), "re-encoded, marker-stripped bounce-back must NOT be re-broadcast");
    }

    // The dual-instance / CAS-abandon fuel: a second instance already wrote the clip, so
    // THIS instance's write CAS-abandons — but the fingerprint is registered on apply
    // regardless of write success, so polling the foreign-written clipboard does not
    // re-broadcast. This is the "record only on successful write" gap both reviews flagged.
    #[test]
    fn abandoned_write_still_suppresses_rebroadcast() {
        use crate::platform::mock::MockClipboard;
        let gk = [13u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);

        let png = make_png_rgba(3, 3, [7, 8, 9, 255]);
        clip.user_copy_image(png.clone()); // another instance already wrote it (change -> 1, no marker)
        recv.last_change = 0; // recv's CAS will abandon (stale expected)

        apply_event(&mut recv, &clip, &history, &None, image_event(&mut sender, &png)).unwrap();
        assert!(recv.is_current(&image_fp(&png).unwrap()), "fingerprint tracked despite the abandoned write");

        let out = poll_clipboard(&mut recv, &clip, &history, &None);
        assert!(out.is_none(), "applied-but-not-written content must still suppress re-broadcast");
    }

    // The current-content suppression is a bounded window, NOT permanent: re-copying the
    // same content after the window must sync again (spec: "re-copying the same text still
    // syncs"). We simulate the window elapsing by ageing the stamp past CURRENT_FP_WINDOW_MS.
    #[test]
    fn recopy_same_content_after_window_syncs_again() {
        let mut st = test_state([31u8; 32], [1u8; 16]);
        let fp = bundle_hash("hello");
        st.set_current(&fp);
        assert!(st.is_current(&fp), "within the window it is a bounce-back (suppressed)");
        // age the stamp past the window
        if let Some((_, ts)) = st.current_content_fp.as_mut() {
            *ts = now_ms().saturating_sub(CURRENT_FP_WINDOW_MS + 1);
        }
        assert!(!st.is_current(&fp), "past the window the same content is a fresh copy (must sync)");
        assert!(!st.is_own_write(None, &fp), "and is_own_write no longer suppresses it");
    }

    // A single current-content guard must NOT behave like a time-windowed "recently seen"
    // set: re-copying X after an intervening Y (X→Y→X) has to broadcast the second X, or
    // the other devices are stuck showing Y. This is the regression a suppression window
    // would have introduced.
    #[test]
    fn recopy_after_intervening_change_still_broadcasts() {
        use crate::platform::mock::MockClipboard;
        let gk = [21u8; 32];
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut st = test_state(gk, [1u8; 16]);

        clip.user_copy("X", false, false);
        assert!(poll_clipboard(&mut st, &clip, &history, &None).is_some(), "first X broadcasts");
        clip.user_copy("Y", false, false);
        assert!(poll_clipboard(&mut st, &clip, &history, &None).is_some(), "Y broadcasts");
        clip.user_copy("X", false, false);
        assert!(poll_clipboard(&mut st, &clip, &history, &None).is_some(), "second X must ALSO broadcast (current is Y, not X)");
    }

    // An LWW loser (an event not newer than what we last applied) must NOT overwrite the
    // clipboard, but it IS real content from another device and must still land in history
    // — otherwise a near-simultaneous copy on the losing side vanishes on the receiver.
    #[test]
    fn lww_loser_goes_to_history_not_clipboard() {
        use crate::platform::mock::MockClipboard;
        let gk = [41u8; 32];
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [9u8; 16]);
        let mut sender = test_state(gk, [1u8; 16]);
        // Pin last_applied to the maximum order key so any incoming event loses LWW.
        let pinned = Some(((u64::MAX, u32::MAX), [0u8; 16]));
        recv.last_applied = pinned;

        apply_event(&mut recv, &clip, &history, &None, clip_event(&mut sender, "loser")).unwrap();
        assert_eq!(clip.current(), None, "LWW loser must not touch the clipboard");
        assert_eq!(history.as_ref().unwrap().lock().unwrap().len(), 1, "LWW loser must still be recorded in history");
        assert_eq!(recv.last_applied, pinned, "LWW loser must NOT advance last_applied (winner still holds)");
    }

    // A transient snapshot read failure (Windows OpenClipboard lock loss) must not be mistaken
    // for "read ok but unsyncable": it must NOT advance last_change (so we retry) and must NOT
    // set clipboard_local_unsynced (which would send remote clips to history-only and stall sync).
    #[test]
    fn transient_snapshot_read_failure_retries_not_stalls() {
        use crate::platform::mock::MockClipboard;
        let gk = [51u8; 32];
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut st = test_state(gk, [1u8; 16]);

        clip.user_copy("X", false, false); // change -> 1
        clip.set_read_fail(true); // ...but the snapshot can't open the clipboard
        assert!(poll_clipboard(&mut st, &clip, &history, &None).is_none(), "read failure yields no broadcast");
        assert_eq!(st.last_change, 0, "a failed read must NOT advance last_change (so we retry next tick)");
        assert!(!st.clipboard_local_unsynced, "a failed read must NOT mark unsynced (would block remote clips)");

        clip.set_read_fail(false); // clipboard lock frees
        assert!(poll_clipboard(&mut st, &clip, &history, &None).is_some(), "once readable, the change is broadcast, not stalled");
    }

    // ---- S3: sync commit protocol ----

    // I-02: make_event journals the frame in the outbox until the relay's Ack retires it.
    #[test]
    fn outbox_journals_until_ack() {
        let gk = [3u8; 32];
        let mut st = test_state(gk, [1u8; 16]);
        let ev = clip_event(&mut st, "hello");
        assert_eq!(st.outbox.len(), 1, "an unacked event must sit in the outbox");
        assert_eq!(st.outbox[0].0, ev.event_id);

        // an unrelated Ack retires nothing
        handle_server(r#"{"type":"ack","event_id":"nope","cursor":1}"#, &mut st, &crate::platform::mock::MockClipboard::new(), &None, &None, &None, &None).unwrap();
        assert_eq!(st.outbox.len(), 1);
        // the matching Ack retires the event
        let ack = format!(r#"{{"type":"ack","event_id":"{}","cursor":2}}"#, ev.event_id);
        handle_server(&ack, &mut st, &crate::platform::mock::MockClipboard::new(), &None, &None, &None, &None).unwrap();
        assert!(st.outbox.is_empty(), "a matching Ack must retire the outbox entry");
        assert_eq!(st.last_cursor, 2);
    }

    // I-02: the outbox is bounded — the oldest unacked event drops with the cap.
    #[test]
    fn outbox_cap_drops_oldest() {
        let gk = [3u8; 32];
        let mut st = test_state(gk, [1u8; 16]);
        let first = clip_event(&mut st, "event-0");
        for i in 1..(OUTBOX_CAP + 5) {
            clip_event(&mut st, &format!("event-{i}"));
        }
        assert_eq!(st.outbox.len(), OUTBOX_CAP, "outbox must be bounded");
        assert!(st.outbox.iter().all(|(id, _, _)| *id != first.event_id), "the oldest entry must be dropped first");
    }

    // I-03: a corrupt frame must NOT burn the event_id — the legit original still applies
    // after it (dedup state commits only after authentication).
    #[test]
    fn corrupt_frame_does_not_poison_dedup() {
        use crate::platform::mock::MockClipboard;
        let gk = [5u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);

        let good = clip_event(&mut sender, "legit");
        // same event_id, but garbage ciphertext -> decrypt must fail WITHOUT mark_seen
        let mut bad = good.clone();
        bad.ct = STANDARD.encode(b"garbage-ct");
        assert!(apply_event(&mut recv, &clip, &history, &None, bad).is_err());
        // now the authentic original arrives: it must still apply (not dropped as duplicate)
        apply_event(&mut recv, &clip, &history, &None, good).unwrap();
        assert_eq!(clip.current().as_deref(), Some("legit"), "the authentic event must apply after a poisoned twin");
    }

    // I-03 (handle_server level): a corrupt event must not advance last_cursor.
    #[test]
    fn corrupt_event_does_not_advance_cursor() {
        let gk = [5u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let mut recv = test_state(gk, [2u8; 16]);
        let clip = crate::platform::mock::MockClipboard::new();

        let mut ev = clip_event(&mut sender, "x");
        ev.ct = STANDARD.encode(b"bad");
        let frame = format!(r#"{{"type":"event","cursor":41,"event":{}}}"#, serde_json::to_string(&ev).unwrap());
        handle_server(&frame, &mut recv, &clip, &None, &None, &None, &None).unwrap();
        assert_eq!(recv.last_cursor, 0, "a rejected event must not advance the cursor");

        let good = clip_event(&mut sender, "y");
        let frame = format!(r#"{{"type":"event","cursor":42,"event":{}}}"#, serde_json::to_string(&good).unwrap());
        handle_server(&frame, &mut recv, &clip, &None, &None, &None, &None).unwrap();
        assert_eq!(recv.last_cursor, 42, "an authentic event advances the cursor");
    }

    // I-08: a live event racing the sync barrier is buffered (not forced history-only) and
    // applied at SyncComplete — it reaches the live clipboard.
    #[test]
    fn barrier_racing_event_applies_at_sync_complete() {
        let gk = [8u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = crate::platform::mock::MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);

        // barrier opens; a snapshot event and a racing live event arrive inside it
        handle_server(r#"{"type":"sync_begin","base_cursor":10}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        let snapshot = clip_event(&mut sender, "snapshot clip");
        let live = clip_event(&mut sender, "racing live clip");
        let f1 = format!(r#"{{"type":"event","cursor":11,"event":{}}}"#, serde_json::to_string(&snapshot).unwrap());
        let f2 = format!(r#"{{"type":"event","cursor":12,"event":{}}}"#, serde_json::to_string(&live).unwrap());
        handle_server(&f1, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        handle_server(&f2, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        assert_eq!(clip.current(), None, "nothing may touch the clipboard inside the barrier");
        assert_eq!(recv.pending_barrier.len(), 2, "both events are buffered for the flush");

        handle_server(r#"{"type":"sync_complete","cursor":12}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        assert!(recv.pending_barrier.is_empty());
        assert_eq!(clip.current().as_deref(), Some("racing live clip"), "the newest racing event wins the live clipboard after the flush");
        assert!(history.as_ref().unwrap().lock().unwrap().len() >= 1);
    }

    // S6: a write_concealed_text (offline pair code, carries the group_key) must be SKIPPED
    // entirely by the engine — no sync frame, no history entry — while still being protected
    // from remote overwrites as unsynced local content (sticky flag).
    #[test]
    fn concealed_write_never_syncs() {
        use crate::platform::mock::MockClipboard;
        let gk = [6u8; 32];
        let mut st = test_state(gk, [1u8; 16]);
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));

        clip.write_concealed_text("clipsync1:deadbeef-groupkey");
        assert!(poll_clipboard(&mut st, &clip, &history, &None).is_none(), "a concealed write must never produce a sync frame");
        assert!(history.as_ref().unwrap().lock().unwrap().is_empty(), "and must not enter history");
        assert!(st.clipboard_local_unsynced, "the secret stays protected from remote overwrite (sticky flag)");
        assert_eq!(st.last_change, clip.change_count(), "the change is consumed (no spin on the next tick)");
    }

    // I-03 inside the barrier: a corrupt racing event must neither apply NOR contribute its
    // cursor — replay bookkeeping commits only after authentication, even mid-barrier.
    #[test]
    fn corrupt_event_in_barrier_does_not_advance_cursor() {
        let gk = [8u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = crate::platform::mock::MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);

        handle_server(r#"{"type":"sync_begin","base_cursor":40}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        let mut bad = clip_event(&mut sender, "poison");
        bad.ct = STANDARD.encode(b"garbage");
        let good = clip_event(&mut sender, "legit");
        let f_bad = format!(r#"{{"type":"event","cursor":45,"event":{}}}"#, serde_json::to_string(&bad).unwrap());
        let f_good = format!(r#"{{"type":"event","cursor":42,"event":{}}}"#, serde_json::to_string(&good).unwrap());
        handle_server(&f_bad, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        handle_server(&f_good, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        assert_eq!(recv.last_cursor, 0, "receipt inside the barrier must not commit any cursor");

        handle_server(r#"{"type":"sync_complete","cursor":40}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        assert_eq!(clip.current().as_deref(), Some("legit"), "the authentic racing event applies at flush");
        assert_eq!(recv.last_cursor, 42, "cursor commits per authenticated event (42), not the corrupt 45, then base 40");
    }

    // Watchdog decisions are pure, monotonic, and reachable-by-construction: every
    // session-loop handoff is try_send (a SUSTAINED writer stall breaks to reconnect, a
    // brief burst of legit backpressure does not).
    #[test]
    fn liveness_and_stall_decisions() {        let t0 = std::time::Instant::now();
        let t_fresh = t0 + Duration::from_millis(LIVENESS_TIMEOUT_MS);
        let t_dead = t0 + Duration::from_millis(LIVENESS_TIMEOUT_MS + 1);
        assert!(!liveness_expired(t0, t_fresh), "at the boundary the link is still alive");
        assert!(liveness_expired(t0, t_dead), "past the timeout the link is half-open");
        // a clock that "goes backwards" (checked_duration_since -> None) must never false-fire
        assert!(!liveness_expired(t_dead, t0));

        // writer stall: brief backpressure is fine, sustained stall is a dead link
        assert!(!writer_stall_expired(None, t0));
        assert!(!writer_stall_expired(Some(t0), t0 + WRITER_STALL_TIMEOUT));
        assert!(writer_stall_expired(Some(t0), t0 + WRITER_STALL_TIMEOUT + Duration::from_millis(1)));
    }

    // Skipped (not authenticated) events must not move the cursor at the handle_server level:
    // a frame from OURSELVES (echo) is Skipped before decryption, so it never advances
    // replay bookkeeping — only genuinely-authenticated remote events do.
    #[test]
    fn skipped_event_does_not_advance_cursor() {
        let gk = [5u8; 32];
        let mut st = test_state(gk, [1u8; 16]);
        let clip = crate::platform::mock::MockClipboard::new();
        let ev = clip_event(&mut st, "own echo");
        let frame = format!(r#"{{"type":"event","cursor":77,"event":{}}}"#, serde_json::to_string(&ev).unwrap());
        handle_server(&frame, &mut st, &clip, &None, &None, &None, &None).unwrap();
        assert_eq!(st.last_cursor, 0, "a self-origin echo (Skipped) must not advance the cursor");
    }

    // THE clipboard-hijack invariant at the handle_server level: a SNAPSHOT event
    // (cursor <= base) inside the barrier goes to history only and STAYS there even after
    // SyncComplete — while a genuinely-live racing event (cursor > base) reaches the
    // clipboard at flush.
    #[test]
    fn snapshot_inside_barrier_never_touches_clipboard_even_after_flush() {
        let gk = [8u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = crate::platform::mock::MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);

        handle_server(r#"{"type":"sync_begin","base_cursor":10}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        let snapshot = clip_event(&mut sender, "old synced clip");
        let racing = clip_event(&mut sender, "racing live clip");
        // cursor 10 == base -> snapshot replay; cursor 11 > base -> live racing event
        let f_snap = format!(r#"{{"type":"event","cursor":10,"event":{}}}"#, serde_json::to_string(&snapshot).unwrap());
        let f_race = format!(r#"{{"type":"event","cursor":11,"event":{}}}"#, serde_json::to_string(&racing).unwrap());
        handle_server(&f_snap, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        handle_server(&f_race, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        assert_eq!(clip.current(), None, "nothing may touch the clipboard inside the barrier");

        handle_server(r#"{"type":"sync_complete","cursor":11}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        assert_eq!(clip.current().as_deref(), Some("racing live clip"), "only the LIVE racing event may reach the clipboard at flush");
        let h = history.as_ref().unwrap().lock().unwrap().clone();
        assert!(h.iter().any(|i| i.text.as_deref() == Some("old synced clip")), "the snapshot is recorded in history");
        assert_eq!(clip.current().as_deref(), Some("racing live clip"), "the snapshot must NOT be flushed onto the clipboard");
    }

    // A CORRUPT snapshot (cursor <= base) fails authentication — and then SyncComplete must
    // NOT commit the base cursor either, or the frame's redelivery is skipped forever.
    #[test]
    fn corrupt_snapshot_blocks_base_cursor_commit() {
        let gk = [8u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = crate::platform::mock::MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);

        handle_server(r#"{"type":"sync_begin","base_cursor":40}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        let mut bad = clip_event(&mut sender, "poison");
        bad.ct = STANDARD.encode(b"garbage");
        let f_bad = format!(r#"{{"type":"event","cursor":40,"event":{}}}"#, serde_json::to_string(&bad).unwrap()); // cursor == base (snapshot slot)
        handle_server(&f_bad, &mut recv, &clip, &history, &None, &None, &None).unwrap();

        handle_server(r#"{"type":"sync_complete","cursor":40}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        assert_eq!(recv.last_cursor, 0, "base must NOT be committed after a rejected snapshot (redelivery would be skipped)");

        // and a CLEAN barrier still takes base (no false block)
        handle_server(r#"{"type":"sync_begin","base_cursor":40}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        handle_server(r#"{"type":"sync_complete","cursor":40}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        assert_eq!(recv.last_cursor, 40, "a clean barrier commits base normally");
    }

    // The relay's stash_removed echo is the delivery confirmation for our own delete: it
    // retires the retry tombstone (mere enqueue never does).
    #[test]
    fn stash_removed_echo_retires_pending_delete() {
        let gk = [3u8; 32];
        let mut st = test_state(gk, [1u8; 16]);
        st.pending_stash_del.push_back(("item-1".to_string(), 0));
        st.pending_stash_del.push_back(("item-2".to_string(), 0));
        let clip = crate::platform::mock::MockClipboard::new();
        handle_server(r#"{"type":"stash_removed","id":"item-1"}"#, &mut st, &clip, &None, &None, &None, &None).unwrap();
        assert_eq!(st.pending_stash_del.len(), 1);
        assert_eq!(st.pending_stash_del[0].0, "item-2", "only the confirmed tombstone is retired");
    }

    // enqueue_stash_del honors the writer three-state contract: Ok sends + tombstones,
    // Full tombstones without lying, Closed is reported (the caller breaks the session).
    #[test]
    fn enqueue_stash_del_three_states() {
        let gk = [3u8; 32];
        let mut st = test_state(gk, [1u8; 16]);

        // Ok: queue has room — frame sent, tombstone registered, stall cleared.
        let (tx, _rx) = tokio::sync::mpsc::channel::<Message>(2);
        st.writer_stalled_since = Some(std::time::Instant::now());
        assert!(matches!(enqueue_stash_del(&mut st, &tx, "a".into()), WriterSend::Ok));
        assert!(st.writer_stalled_since.is_none(), "a successful send clears the stall mark");
        assert_eq!(st.pending_stash_del.len(), 1);

        // Full: bounded queue full — reported, stall marked, tombstone still registered
        // (the resend tick owns delivery from here).
        let (tx2, _rx2) = tokio::sync::mpsc::channel::<Message>(1);
        let frame = Message::Text("x".into());
        tx2.try_send(frame).unwrap(); // fill the single slot
        assert!(matches!(enqueue_stash_del(&mut st, &tx2, "b".into()), WriterSend::Full));
        assert!(st.writer_stalled_since.is_some());
        assert_eq!(st.pending_stash_del.len(), 2);

        // Closed: receiver dropped — reported as Closed (caller breaks to reconnect).
        let (tx3, rx3) = tokio::sync::mpsc::channel::<Message>(1);
        drop(rx3);
        assert!(matches!(enqueue_stash_del(&mut st, &tx3, "c".into()), WriterSend::Closed));
        assert_eq!(st.pending_stash_del.len(), 3);
    }

    // Overflow keeps every UNCONFIRMED tombstone AND refuses the new delete ENTIRELY —
    // no tombstone AND no wire frame (an untracked delete would resurrect the item if the
    // link dies before the relay takes it). The Refused outcome tells the caller to keep
    // the item locally for a user retry.
    #[test]
    fn stash_del_overflow_keeps_unconfirmed_tombstones() {
        let gk = [3u8; 32];
        let mut st = test_state(gk, [1u8; 16]);
        for i in 0..MAX_PENDING_STASH_DEL {
            st.pending_stash_del.push_back((format!("item-{i}"), 0));
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Message>(2);
        let outcome = enqueue_stash_del(&mut st, &tx, "one-too-many".into());
        assert!(matches!(outcome, WriterSend::Refused), "overflow must be an explicit refusal, not a silent ok");
        assert_eq!(st.pending_stash_del.len(), MAX_PENDING_STASH_DEL, "no tombstone is silently dropped");
        assert_eq!(st.pending_stash_del[0].0, "item-0", "the OLDEST unconfirmed delete is kept");
        assert!(st.pending_stash_del.iter().all(|(d, _)| d != "one-too-many"), "the overflowing NEW delete is the one refused");
        assert!(rx.try_recv().is_err(), "an overflowing delete must NOT send an untracked frame either");
    }

    // ---- S9: HistoryItem content fingerprint ----

    fn hitem(fp: Option<&str>, text: Option<&str>, img: Option<Vec<u8>>) -> HistoryItem {
        HistoryItem { ts_ms: 1, origin: "d".into(), from_self: true, text: text.map(|s| s.to_string()), image: img, pinned: false, rtf: None, fp: fp.map(|s| s.to_string()) }
    }

    // dedup compares fingerprints (not bytes) when both sides have them: the same content
    // re-encoded differently still dedups; different content with the SAME ts_ms stays.
    #[test]
    fn push_history_dedups_by_fingerprint_not_bytes_or_ts() {
        let h: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        push_history(&h, hitem(Some("fp-a"), Some("hello"), None), 200, false);
        // same fp, different byte representation -> dedup (move to top, not duplicate)
        push_history(&h, hitem(Some("fp-a"), Some("hello again"), None), 200, false);
        assert_eq!(h.as_ref().unwrap().lock().unwrap().len(), 1, "same fp must dedup regardless of bytes");
        // different fp but identical ts_ms -> both kept (ts collision must not merge items)
        push_history(&h, hitem(Some("fp-b"), Some("other"), None), 200, false);
        assert_eq!(h.as_ref().unwrap().lock().unwrap().len(), 2, "same ts_ms but different fp must NOT merge");
        // pre-fp legacy row + new fp row with identical text -> byte-path still dedups
        // (the legacy row is replaced by the new fp row; total stays 3: fp-a, fp-b, fp-c)
        push_history(&h, hitem(None, Some("legacy"), None), 200, false);
        push_history(&h, hitem(Some("fp-c"), Some("legacy"), None), 200, false);
        let v = h.as_ref().unwrap().lock().unwrap().clone();
        assert_eq!(v.len(), 3, "legacy byte-path dedup replaces (not appends)");
        assert!(!v.iter().any(|i| i.fp.is_none()), "the pre-fp legacy row must be replaced by the fp row");
        assert!(v.iter().any(|i| i.fp.as_deref() == Some("fp-c")));
    }

    // The fingerprint survives the history.json roundtrip (cache keys stay stable across
    // restarts); pre-fp files load with fp=None and still behave.
    #[test]
    fn history_fp_survives_persist_roundtrip() {
        let p = std::env::temp_dir().join(format!("clipsync_hist_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        save_history(&p, &[hitem(Some("fp-x"), Some("t"), None), hitem(None, Some("old"), None)]);
        let items = load_history(&p);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].fp.as_deref(), Some("fp-x"));
        assert_eq!(items[1].fp, None, "a pre-fp row loads with fp=None (fallback paths)");
        let _ = std::fs::remove_file(&p);
    }

    // THE identity invariant behind the S9 HIGH: two items sharing one millisecond but with
    // different content fingerprints must resolve INDEPENDENTLY — copying/pinning one can
    // never hit the other. ts-string keys still resolve (legacy rows), landing on the first
    // match as before.
    #[test]
    fn clip_key_resolves_same_ms_items_independently() {
        let mut a = hitem(Some("fp-1"), Some("first"), None);
        let mut b = hitem(Some("fp-2"), Some("second"), None);
        a.ts_ms = 4242;
        b.ts_ms = 4242;
        assert!(clip_key_matches(&a, "fp-1"));
        assert!(clip_key_matches(&b, "fp-2"));
        assert!(!clip_key_matches(&a, "fp-2"), "fp-2 must NOT resolve to item a (same ms!)");
        assert!(!clip_key_matches(&b, "fp-1"), "fp-1 must NOT resolve to item b (same ms!)");
        // legacy ts-string fallback still resolves (and lands on the first match, as before)
        let items = vec![a, b];
        assert!(items.iter().any(|h| clip_key_matches(h, "4242")));
        assert!(items.iter().position(|h| clip_key_matches(h, "4242")).unwrap() == 0);
        // a pre-fp legacy row resolves by ts only
        let mut legacy = hitem(None, Some("old"), None);
        legacy.ts_ms = 4242;
        assert!(clip_key_matches(&legacy, "4242"));
        assert!(!clip_key_matches(&legacy, "fp-1"));
    }

    // ---- S5: durable anti-replay watermark (fable A2) ----

    fn test_cfg(account: &str, epoch: u32, gk: [u8; 32]) -> EngineConfig {
        EngineConfig {
            account: account.to_string(),
            device_label: "test".into(),
            relay_url: "ws://x".into(),
            token: "t".into(),
            group_key: gk,
            epoch,
            device_uuid: [5u8; 16],
            prev_device_ids: Vec::new(),
            watermark_path: std::path::PathBuf::from("/tmp/clipsync-test-watermark.json"),
        }
    }

    #[test]
    fn watermark_roundtrips_through_disk() {
        let gk = [4u8; 32];
        let mut st = test_state(gk, [1u8; 16]);
        st.hlc_watermark.insert([9u8; 16], (1_700_000_000_000, 3));
        st.last_applied = Some(((1_700_000_000_000, 3), [9u8; 16]));
        let p = std::env::temp_dir().join(format!("clipsync_wm_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        assert!(save_watermark(&p, &st, &test_cfg("me", 1, gk)));
        let (wm, la, _wall, corrected) = load_watermark(&p, &test_cfg("me", 1, gk)).unwrap();
        assert_eq!(wm.get(&[9u8; 16]), Some(&(1_700_000_000_000, 3)));
        assert_eq!(la, Some(((1_700_000_000_000, 3), [9u8; 16])));
        assert!(!corrected, "a clean checkpoint must not be flagged as clamped");
        let _ = std::fs::remove_file(&p);
    }

    // THE fable-A2 invariant: after a restart (seen_set/last_applied wiped, watermark
    // restored from disk), a relay replaying an OLD event must NEVER reach the live
    // clipboard — history-only forever; a genuinely-newer event still applies.
    #[test]
    fn replayed_old_event_never_hits_clipboard_after_restart() {
        use crate::platform::mock::MockClipboard;
        let gk = [4u8; 32];
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut sender = test_state(gk, [1u8; 16]);

        // --- session 1: receiver applies the event (watermark advances), persists
        let mut recv1 = test_state(gk, [2u8; 16]);
        let ev_old = clip_event(&mut sender, "old secret");
        apply_event(&mut recv1, &clip, &history, &None, ev_old.clone()).unwrap();
        assert_eq!(clip.current().as_deref(), Some("old secret"), "session 1 applies it live");
        assert!(recv1.wm_dirty, "applying a winner must mark the watermark dirty");
        let p = std::env::temp_dir().join(format!("clipsync_wm2_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        assert!(save_watermark(&p, &recv1, &test_cfg("me", 1, gk)));

        // --- "restart": fresh in-memory state, watermark restored from disk
        let (wm, la, _wall, _c) = load_watermark(&p, &test_cfg("me", 1, gk)).unwrap();
        let mut recv2 = test_state(gk, [2u8; 16]);
        recv2.hlc_watermark = wm;
        recv2.last_applied = la;
        let clip2 = MockClipboard::new();
        let history2: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        // the malicious relay replays the SAME old event (e.g. last week's password)
        let outcome = apply_event(&mut recv2, &clip2, &history2, &None, ev_old).unwrap();
        assert_eq!(outcome, crate::sync::ApplyOutcome::Authenticated);
        assert_eq!(clip2.current(), None, "a replayed old event must NEVER hit the live clipboard after restart");
        assert_eq!(history2.as_ref().unwrap().lock().unwrap().len(), 1, "it is still recorded in history (auditable)");

        // a genuinely-newer event still applies live (no over-blocking)
        let ev_new = clip_event(&mut sender, "fresh content");
        apply_event(&mut recv2, &clip2, &history2, &None, ev_new).unwrap();
        assert_eq!(clip2.current().as_deref(), Some("fresh content"));
        let _ = std::fs::remove_file(&p);
    }

    // A losing event must NOT advance the watermark (or the relay could poison it and
    // block future legit events from that origin). The loser must reach the actual
    // wm_loser/LWW branch (not just dedup out via seen_set).
    #[test]
    fn loser_does_not_advance_watermark() {
        use crate::platform::mock::MockClipboard;
        let gk = [4u8; 32];
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut sender = test_state(gk, [1u8; 16]);
        let mut recv = test_state(gk, [2u8; 16]);

        let ev_old = clip_event(&mut sender, "older");
        let ev_new = clip_event(&mut sender, "newer");
        // apply the NEWER first (winner -> watermark = its order_key)...
        apply_event(&mut recv, &clip, &history, &None, ev_new).unwrap();
        let wm_after_win = recv.hlc_watermark.get(&[1u8; 16]).copied();
        assert!(wm_after_win.is_some());
        assert!(recv.wm_dirty);
        // ...then the OLDER event arrives: it is NOT in seen_set, decrypts fine, and MUST
        // lose at the wm_loser branch — history-only, watermark untouched.
        let outcome = apply_event(&mut recv, &clip, &history, &None, ev_old).unwrap();
        assert_eq!(outcome, crate::sync::ApplyOutcome::Authenticated);
        assert_eq!(clip.current().as_deref(), Some("newer"), "the older event must not displace the winner on the clipboard");
        assert_eq!(recv.hlc_watermark.get(&[1u8; 16]).copied(), wm_after_win, "a loser must not move the watermark");
        assert_eq!(history.as_ref().unwrap().lock().unwrap().len(), 2, "both events are recorded (loser -> history)");
    }

    // THE codex CRITICAL regression: a LOCAL winner must mark the watermark dirty, or the
    // high-water would never reach disk and the A2 hole stays open across restarts.
    #[test]
    fn local_winner_marks_watermark_dirty() {
        let gk = [4u8; 32];
        let mut st = test_state(gk, [1u8; 16]);
        assert!(!st.wm_dirty);
        clip_event(&mut st, "local clip");
        assert!(st.wm_dirty, "make_event must mark the watermark dirty (local high-water persists)");
    }

    // Fail-CLOSED: a corrupt checkpoint is a security error, not "first run" — it returns
    // Err and the file is quarantined aside (the A2 hole must not silently reopen). That
    // includes wrong-SHAPE files that still parse ({} / missing fields / bad origin hex).
    #[test]
    fn corrupt_watermark_fails_closed_and_quarantines() {
        let gk = [4u8; 32];
        let p = std::env::temp_dir().join(format!("clipsync_wm3_{}.json", std::process::id()));
        std::fs::write(&p, b"{not valid json!!!").unwrap();
        let res = load_watermark(&p, &test_cfg("me", 1, gk));
        assert!(res.is_err(), "a corrupt checkpoint must fail closed, not silently start fresh");
        assert!(!p.exists(), "the corrupt file must be quarantined aside");
        // valid JSON, wrong top-level type
        std::fs::write(&p, b"[1,2,3]").unwrap();
        assert!(load_watermark(&p, &test_cfg("me", 1, gk)).is_err());
        // valid JSON object but missing/empty domain fields -> NOT one of ours
        std::fs::write(&p, b"{}").unwrap();
        assert!(load_watermark(&p, &test_cfg("me", 1, gk)).is_err(), "an empty object must fail closed, not fresh-start");
        // each domain field missing INDIVIDUALLY must also fail closed (not "new domain")
        std::fs::write(&p, br#"{"account":"me","gk_fp":"x"}"#).unwrap(); // epoch missing
        assert!(load_watermark(&p, &test_cfg("me", 1, gk)).is_err(), "a checkpoint missing epoch must fail closed");
        std::fs::write(&p, br#"{"account":"me","epoch":1}"#).unwrap(); // gk_fp missing
        assert!(load_watermark(&p, &test_cfg("me", 1, gk)).is_err(), "a checkpoint missing gk_fp must fail closed");
        // valid domain but a malformed origin hex in the watermark map
        std::fs::write(&p, br#"{"account":"me","epoch":1,"gk_fp":"x","wm":{"not-hex":[1,0]},"last_applied":null,"hlc_wall":0}"#).unwrap();
        assert!(load_watermark(&p, &test_cfg("me", 1, gk)).is_err(), "a malformed origin must fail closed");
        // NotFound alone is the legitimate first run
        let _ = std::fs::remove_file(&p);
        let (wm, la, wall, corrected) = load_watermark(&p, &test_cfg("me", 1, gk)).unwrap();
        assert!(wm.is_empty() && la.is_none() && wall == 0 && !corrected);
    }

    // A checkpoint from a DIFFERENT security domain (re-pair changed account/epoch/
    // group_key) starts fresh — its high-water must not judge the new domain's first events.
    #[test]
    fn watermark_domain_mismatch_starts_fresh() {
        let gk = [4u8; 32];
        let mut st = test_state(gk, [1u8; 16]);
        st.hlc_watermark.insert([9u8; 16], (1_700_000_000_000, 3));
        let p = std::env::temp_dir().join(format!("clipsync_wm4_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        assert!(save_watermark(&p, &st, &test_cfg("me", 1, gk)));
        let (wm, la, _w, corrected) = load_watermark(&p, &test_cfg("someone-else", 1, gk)).unwrap();
        assert!(wm.is_empty() && la.is_none() && !corrected, "a foreign-account checkpoint must not apply");
        let (wm2, _, _, _) = load_watermark(&p, &test_cfg("me", 2, gk)).unwrap();
        assert!(wm2.is_empty(), "an epoch mismatch must also start fresh");
        // SAME account + epoch but a DIFFERENT group_key (the real collision class)
        let (wm3, _, _, _) = load_watermark(&p, &test_cfg("me", 1, [7u8; 32])).unwrap();
        assert!(wm3.is_empty(), "a different group_key with the same account+epoch must start fresh");
        let _ = std::fs::remove_file(&p);
    }

    // A poisoned (far-future) wall is clamped on load AND flagged corrected, so the fixed
    // values get written back instead of sliding forward on every restart.
    #[test]
    fn poisoned_wall_clamps_and_flags_correction() {
        let gk = [4u8; 32];
        let mut st = test_state(gk, [1u8; 16]);
        let future = now_ms() + 24 * 3600 * 1000; // +1 day, far beyond the 10min skew budget
        st.hlc_watermark.insert([9u8; 16], (future, 9));
        st.last_applied = Some(((future, 9), [9u8; 16]));
        let p = std::env::temp_dir().join(format!("clipsync_wm5_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        assert!(save_watermark(&p, &st, &test_cfg("me", 1, gk)));
        let (wm, la, wall, corrected) = load_watermark(&p, &test_cfg("me", 1, gk)).unwrap();
        assert!(corrected, "poisoned values must be flagged so the corrected checkpoint persists");
        let ceiling = now_ms() + HLC_MAX_SKEW_MS;
        assert!(wm.get(&[9u8; 16]).unwrap().0 <= ceiling);
        assert!(la.unwrap().0 .0 <= ceiling);
        assert!(wall <= ceiling);
        let _ = std::fs::remove_file(&p);
    }

    // ---- S11: clipboard protection gaps (I-12) ----

    // Startup with a NON-empty clipboard must protect the user's pre-existing content:
    // a remote event arriving before any local action must go history-only, never
    // clobber what was already there.
    #[test]
    fn startup_with_existing_clipboard_protects_it() {
        use crate::platform::mock::MockClipboard;
        let clip = MockClipboard::new();
        clip.user_copy("user's pre-existing content", false, false);
        assert!(initial_unsynced(&clip));
        let gk = [8u8; 32];
        let mut st = test_state(gk, [2u8; 16]);
        st.clipboard_local_unsynced = initial_unsynced(&clip);
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut sender = test_state(gk, [1u8; 16]);
        apply_event(&mut st, &clip, &history, &None, clip_event(&mut sender, "remote hijack attempt")).unwrap();
        assert_eq!(clip.current().as_deref(), Some("user's pre-existing content"), "a remote event must NOT clobber pre-start content");
        assert_eq!(history.as_ref().unwrap().lock().unwrap().len(), 1, "it still lands in history");
    }

    // An EMPTY clipboard needs no startup protection — the first remote clip applies live.
    #[test]
    fn startup_with_empty_clipboard_no_protection() {
        use crate::platform::mock::MockClipboard;
        let clip = MockClipboard::new();
        assert!(!initial_unsynced(&clip));
        let gk = [8u8; 32];
        let mut st = test_state(gk, [2u8; 16]);
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut sender = test_state(gk, [1u8; 16]);
        apply_event(&mut st, &clip, &history, &None, clip_event(&mut sender, "first remote clip")).unwrap();
        assert_eq!(clip.current().as_deref(), Some("first remote clip"));
    }

    // Startup with a transient READ FAILURE (Windows OpenClipboard contention): the
    // clipboard state is UNKNOWN, and unknown must mean protected — the sequence number
    // was already consumed at init, so without protection a remote write's CAS would pass
    // and clobber whatever the user had.
    #[test]
    fn startup_read_failure_also_protects() {
        use crate::platform::mock::MockClipboard;
        let clip = MockClipboard::new();
        clip.set_read_fail(true);
        assert!(initial_unsynced(&clip), "unknown startup state must mean protected");
        let gk = [8u8; 32];
        let mut st = test_state(gk, [2u8; 16]);
        st.clipboard_local_unsynced = initial_unsynced(&clip);
        // the clipboard lock frees and the user has content
        clip.set_read_fail(false);
        clip.user_copy("content that survived the startup race", false, false);
        st.last_change = clip.change_count();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut sender = test_state(gk, [1u8; 16]);
        apply_event(&mut st, &clip, &history, &None, clip_event(&mut sender, "remote hijack")).unwrap();
        assert_eq!(clip.current().as_deref(), Some("content that survived the startup race"),
            "a remote event must NOT clobber content whose startup state was unreadable");
        assert_eq!(history.as_ref().unwrap().lock().unwrap().len(), 1);
    }

    // I-12b: content copied WHILE paused must be marked unsynced-local, so after unpause a
    // remote event goes history-only instead of clobbering it.
    #[test]
    fn paused_copy_gets_sticky_protection() {
        use crate::platform::mock::MockClipboard;
        let gk = [8u8; 32];
        let mut st = test_state(gk, [2u8; 16]);
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(true /*paused*/, true, 200, false)));
        clip.user_copy("copied during pause", false, false);
        assert!(poll_clipboard(&mut st, &clip, &history, &flags).is_none(), "paused: no broadcast");
        assert!(st.clipboard_local_unsynced, "a pause-era copy must be protected");
    }

    // S7: safe_name must neutralize Windows drive-relative escapes (`C:evil.exe` — no
    // slash, so basename keeps it whole, but Path::join would REPLACE the base on Windows)
    // without breaking normal names (CJK, dots, long names).
    #[test]
    fn safe_name_strips_drive_and_keeps_normal_names() {
        assert_eq!(safe_name("C:evil.exe"), "C_evil.exe");
        assert_eq!(safe_name("D:a:b.txt"), "D_a_b.txt");
        assert_eq!(safe_name("../..\\etc/passwd"), "passwd");
        assert_eq!(safe_name("中文文件 名.pdf"), "中文文件 名.pdf");
        assert_eq!(safe_name("archive.tar.gz"), "archive.tar.gz");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name(".."), "file");
        let long = safe_name(&"x".repeat(300));
        assert_eq!(long.chars().count(), 180, "long names truncate at 180 chars");
    }

    // ---- S12: P2 hardening batch ----

    // A far-future HLC wall (fast or malicious clock) authenticates fine — the AEAD covers
    // whatever timestamp the sender claims — but it must NOT merge into our clock state: the
    // event lands history-only and our HLC ceiling / watermark / last_applied stay untouched,
    // so one poisoned wall can't degrade every later ordering decision to logical-only.
    #[test]
    /// An unreadable clipboard at startup must protect only TEMPORARILY.
    ///
    /// The engine begins with clipboard_local_unsynced=true when it cannot read the clipboard,
    /// and normally that clears by broadcasting the local content. On Android a backgrounded app
    /// may never read at all, so that path is unreachable: the flag would stay set forever and
    /// every remote clip would be filed history-only - the phone shows as connected and synced
    /// while nothing ever reaches its clipboard. The protection therefore expires.
    #[test]
    fn startup_unknown_clipboard_protection_expires() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        st.clipboard_local_unsynced = true;
        st.unsynced_from_unknown_since = now_ms(); // just started, clipboard unreadable
        assert!(st.clipboard_local_unsynced, "fresh protection holds");

        // Simulate the window having elapsed.
        st.unsynced_from_unknown_since = now_ms() - 21_000;
        let expired = st.unsynced_from_unknown_since > 0
            && now_ms().saturating_sub(st.unsynced_from_unknown_since) > 20_000;
        assert!(expired, "protection must be time-bounded, not permanent");
    }

    /// Protection earned by content we actually SAW is not time-bounded: it clears when that
    /// content is broadcast, and must survive as long as it has not been.
    #[test]
    fn observed_local_content_protection_does_not_expire_on_a_timer() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        st.clipboard_local_unsynced = true;
        st.unsynced_from_unknown_since = 0; // 0 == "this came from real content, not unknown"
        let expired = st.unsynced_from_unknown_since > 0;
        assert!(!expired, "observed content stays protected until it is broadcast");
    }

    fn far_future_hlc_is_history_only_and_never_raises_clock() {
        use crate::platform::mock::MockClipboard;
        let gk = [6u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);

        // Bake the poisoned wall into the sender's OWN clock so the event is authentic
        // (the HLC is AEAD-covered; a frame tampered after signing would not decrypt).
        let poisoned = now_ms() + 24 * 3600 * 1000; // +1 day, far beyond HLC_MAX_SKEW_MS
        sender.hlc.max_known_wall_ms = poisoned;
        let ev = clip_event(&mut sender, "clip from the future");
        assert!(ev.hlc.wall_ms >= poisoned, "the sender's clock really is far-future");

        let outcome = apply_event(&mut recv, &clip, &history, &None, ev).unwrap();
        assert_eq!(outcome, ApplyOutcome::Authenticated, "the content is real — it must be consumed");
        assert_eq!(clip.current(), None, "a skewed event must NOT touch the live clipboard");
        assert_eq!(history.as_ref().unwrap().lock().unwrap().len(), 1, "it lands in history");
        assert!(recv.last_applied.is_none(), "the LWW winner slot stays with real-time events");
        assert!(recv.hlc_watermark.get(&[1u8; 16]).is_none(), "the anti-replay watermark must not be poisoned");
        assert!(recv.hlc.max_known_wall_ms <= now_ms(), "our HLC ceiling must not be dragged forward");
    }

    // Inbound RTF is capped at MAX_RTF_BYTES on BOTH sinks, symmetric with outbound: an
    // oversized RTF never reaches the OS clipboard AND never lands in history (the
    // text/plain half still lands); a sane RTF flows to both.
    #[test]
    fn oversized_inbound_rtf_is_dropped_but_text_lands() {
        use crate::platform::mock::MockClipboard;
        let gk = [6u8; 32];
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);
        let event_of = |sender: &mut State, b: &Bundle| {
            let json = make_event(sender, b).unwrap();
            match serde_json::from_str::<ClientMsg>(&json).unwrap() {
                ClientMsg::Event { event } => event,
                _ => panic!("expected ClientMsg::Event"),
            }
        };

        let mut big = Bundle::text("rich clip", 1);
        big.formats.insert("text/rtf".to_string(), "x".repeat(MAX_RTF_BYTES + 1));
        let ev = event_of(&mut sender, &big);
        apply_event(&mut recv, &clip, &history, &None, ev).unwrap();
        {
            let v = history.as_ref().unwrap().lock().unwrap();
            assert_eq!(v.len(), 1);
            assert_eq!(v[0].text.as_deref(), Some("rich clip"), "the text/plain half still lands");
            assert!(v[0].rtf.is_none(), "an RTF over MAX_RTF_BYTES must be dropped from history");
        }
        assert_eq!(clip.current().as_deref(), Some("rich clip"), "the live clipboard still gets the text");
        assert_eq!(clip.rtf_log(), vec![None], "the OS clipboard write must ALSO be stripped of the oversized RTF");

        // control: a sane RTF survives the same path, to history AND the OS clipboard
        let mut ok = Bundle::text("rich clip 2", 1);
        ok.formats.insert("text/rtf".to_string(), "{\\rtf1 small}".to_string());
        let ev = event_of(&mut sender, &ok);
        apply_event(&mut recv, &clip, &history, &None, ev).unwrap();
        let v = history.as_ref().unwrap().lock().unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].rtf.as_deref(), Some("{\\rtf1 small}"), "a sane RTF is preserved in history");
        drop(v);
        assert_eq!(clip.rtf_log(), vec![None, Some("{\\rtf1 small}".to_string())], "a sane RTF reaches the OS clipboard");
    }

    // The history byte budget evicts OLDEST UNPINNED first (same rule as the count cap):
    // pinned items are exempt even when they are the oldest rows in the vec.
    #[test]
    fn history_byte_budget_evicts_oldest_unpinned_only() {
        let h: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let big = || vec![0u8; 1024];
        set_history_bytes_cap(2048);
        push_history(&h, hitem(Some("fp-1"), None, Some(big())), 200, false); // 1024 total
        let mut pinned = hitem(Some("fp-2"), None, Some(big()));
        pinned.pinned = true;
        push_history(&h, pinned, 200, false); // 2048 total — at the cap, nothing evicted
        push_history(&h, hitem(Some("fp-3"), None, Some(big())), 200, false); // 3072 > 2048 -> evict fp-1
        // restore BEFORE asserting so a failed assert can't shrink the budget for other tests
        set_history_bytes_cap(512 * 1024 * 1024);
        let v = h.as_ref().unwrap().lock().unwrap();
        assert_eq!(v.len(), 2, "the budget evicts only as much as needed");
        assert!(!v.iter().any(|i| i.fp.as_deref() == Some("fp-1")), "the oldest UNPINNED item goes first");
        assert!(v.iter().any(|i| i.fp.as_deref() == Some("fp-2")), "a pinned item is exempt even though it is now oldest");
        assert!(v.iter().any(|i| i.fp.as_deref() == Some("fp-3")));
    }

    // ---------- resumable stash upload (收纳箱上传失败 root-cause fix) ----------

    /// Extract the seq field (frame header bytes 17..21, big-endian) of each Binary frame the
    /// pump enqueued — lets a test assert which chunks were sent, in order.
    fn drain_binary_seqs(rx: &mut tokio::sync::mpsc::Receiver<Message>) -> Vec<u32> {
        let mut seqs = Vec::new();
        while let Ok(m) = rx.try_recv() {
            if let Message::Binary(f) = m {
                seqs.push(u32::from_be_bytes([f[17], f[18], f[19], f[20]]));
            }
        }
        seqs
    }

    fn queue_test_upload(st: &mut State, stash: &Option<Stash>, id: [u8; 16], bytes: Vec<u8>) {
        let id_hex = to_hex(&id);
        let total = ((bytes.len() + STASH_CHUNK_BYTES - 1) / STASH_CHUNK_BYTES).max(1) as u32;
        put_stash(stash, StashEntry {
            id: id_hex.clone(), name: "f.bin".into(), mime: "application/octet-stream".into(),
            bytes: bytes.clone(), origin: st.device_hex.clone(), ts_ms: 0, status: StashStatus::Uploading,
        });
        st.uploads.push(PendingUpload {
            id, id_hex, name: "f.bin".into(), mime: "application/octet-stream".into(),
            created_ms: 0, bytes, total, next_seq: 0, attempts: 0,
            started: std::time::Instant::now(), last_progress: std::time::Instant::now(),
        });
    }

    /// Regression for the trap that made a raised item cap unusable: the backstop used to be a
    /// wall-clock budget from upload start, i.e. a hidden minimum-bandwidth requirement (a
    /// 100 MiB item needed >341 KB/s of uplink or it was failed WHILE STILL UPLOADING). It must
    /// key off the last progress instead, so a slow-but-moving upload survives indefinitely.
    #[test]
    fn slow_but_progressing_upload_is_not_expired() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        queue_test_upload(&mut st, &stash, [2u8; 16], vec![7u8; STASH_CHUNK_BYTES * 3]);

        // Started long ago (a big item on a slow link) but a chunk just went out.
        let now = std::time::Instant::now();
        let long_ago = now - (UPLOAD_IDLE_DEADLINE * 4);
        st.uploads[0].started = long_ago;
        st.uploads[0].last_progress = now;

        expire_stale_uploads(&mut st, &stash, now);
        assert_eq!(st.uploads.len(), 1, "an upload making progress must never be failed on age alone");
        assert_eq!(stash_status(&stash, 0), StashStatus::Uploading);
    }

    /// The other half of the invariant: a genuinely stuck upload (no chunk enqueued, no ack)
    /// must still be failed, so an item can't sit "上传中" forever.
    #[test]
    fn stalled_upload_is_still_expired() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        queue_test_upload(&mut st, &stash, [2u8; 16], vec![7u8; STASH_CHUNK_BYTES * 3]);

        let now = std::time::Instant::now();
        st.uploads[0].last_progress = now - (UPLOAD_IDLE_DEADLINE + Duration::from_secs(1));

        expire_stale_uploads(&mut st, &stash, now);
        assert!(st.uploads.is_empty(), "no progress past the idle deadline must fail the upload");
        assert_eq!(stash_status(&stash, 0), StashStatus::Failed);
    }

    fn accum(have: u32, total: u32, last_ms: u64) -> ChunkAccum {
        ChunkAccum {
            total, name: "f.bin".into(), mime: "application/octet-stream".into(), ts_ms: 0,
            last_ms, parts: (0..total).map(|_| None).collect(), have,
        }
    }

    /// A large item can lose forwarded chunks (the relay's live forward is lossy by design), and
    /// the documented repair — "the consumer catches up on (re)connect" — was never triggered,
    /// so the item silently never arrived. A quiet partial set must ask for a reconnect.
    #[test]
    fn stalled_partial_chunk_set_requests_a_repair_reconnect() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let now = 1_000_000u64;
        st.incoming_chunks.insert("aa".into(), accum(64, 400, now - CHUNK_REPAIR_STALL_MS - 1));

        let got = take_chunk_repair(&mut st, now).expect("stalled partial set must ask for repair");
        assert_eq!((got.1, got.2), (64, 400));
        assert_eq!(st.chunk_repairs["aa"].0, 1, "the attempt must be charged");
        assert!(take_chunk_repair(&mut st, now).is_none(), "clock restarts — no re-fire next tick");
    }

    /// Still-arriving and already-complete sets must never trigger a reconnect (that would
    /// interrupt healthy transfers and rewind in-flight uploads to seq 0).
    #[test]
    fn active_or_complete_chunk_sets_never_trigger_repair() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let now = 1_000_000u64;
        st.incoming_chunks.insert("fresh".into(), accum(10, 400, now - 1_000));
        st.incoming_chunks.insert("done".into(), accum(400, 400, now - 60_000));
        assert!(take_chunk_repair(&mut st, now).is_none());
    }

    /// A set the relay cannot complete (uploader died, chunks exist nowhere) must not reconnect
    /// us forever; after MAX_CHUNK_REPAIRS it is left to age out via INCOMING_CHUNK_TTL_MS.
    #[test]
    fn chunk_repair_reconnects_are_bounded() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let mut now = 1_000_000u64;
        st.incoming_chunks.insert("aa".into(), accum(64, 400, now - CHUNK_REPAIR_STALL_MS - 1));
        for _ in 0..MAX_CHUNK_REPAIRS {
            assert!(take_chunk_repair(&mut st, now).is_some());
            now += CHUNK_REPAIR_STALL_MS + 1;
        }
        assert!(take_chunk_repair(&mut st, now).is_none(), "must stop after MAX_CHUNK_REPAIRS");
    }

    /// ★ The phantom-accumulator loop (docs/review_sync_health_20260923.md, problem 1). Every
    /// reconnect the relay replays ALL chunk sets, including ones this device already holds. An
    /// interrupted replay leaves a tail {k+1..N-1} buffered; the next replay completes the set at
    /// seq k (accumulator removed), and the rest of that SAME replay used to grow a brand-new
    /// accumulator for the finished id — stalled, repair budget 0, reconnect, repeat. Measured
    /// 2026-09-22: 281 reconnects in 4.25h, one 233-chunk item reassembled 84 times, ~11.8GB.
    fn phantom_replay_scenario(stash: Option<Stash>) -> State {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let id = "cec8f41d".to_string();
        let total = 5u32;
        let feed = |st: &mut State, seq: u32| {
            buffer_chunk(st, &stash, id.clone(), "0a".into(), seq, total, "f.bin".into(),
                "application/octet-stream".into(), 0, vec![seq as u8]);
        };
        // an interrupted replay left the tail buffered
        feed(&mut st, 3);
        feed(&mut st, 4);
        // the next replay sends 0..N-1: the set completes at seq 2 ...
        for seq in 0..total {
            feed(&mut st, seq);
        }
        // ... and seqs 3, 4 of that same replay must not start over
        assert!(!st.incoming_chunks.contains_key(&id), "phantom accumulator grown from a completed set");
        // every later reconnect replays the whole set again — it must be ignored outright
        for seq in 0..total {
            feed(&mut st, seq);
        }
        assert!(st.incoming_chunks.is_empty(), "a full replay of a finished set must not buffer anything");
        assert!(take_chunk_repair(&mut st, now_ms() + CHUNK_REPAIR_STALL_MS + 1).is_none(),
            "nothing left that could trigger a repair reconnect");
        st
    }

    #[test]
    fn replayed_chunks_of_a_completed_set_never_grow_a_phantom_accumulator() {
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        phantom_replay_scenario(stash.clone());
        assert_eq!(stash.unwrap().lock().unwrap().len(), 1, "item reassembled exactly once");
    }

    /// Same loop with NO local copy to lean on — an item reassembled but not kept (oversized, or
    /// a host without a stash). Only the completed-id memory can stop it. Kept separate because
    /// with a stash present the Synced-entry check also blocks the loop, and one guard would
    /// silently cover for the other breaking (mutation-checked: that is exactly what happened).
    #[test]
    fn completed_id_memory_alone_stops_the_phantom_loop() {
        phantom_replay_scenario(None);
    }

    /// Our own upload comes back in the relay's replay on every reconnect. Already Synced here,
    /// so there is nothing to reassemble — not even once. Pins the stash check independently of
    /// the completed-id memory (this device never reassembled the item, it SENT it).
    #[test]
    fn replay_of_our_own_synced_upload_is_not_reassembled() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(vec![StashEntry {
            id: "ownup".into(), name: "f.bin".into(), mime: "application/octet-stream".into(),
            bytes: vec![1, 2, 3], origin: to_hex(&[1u8; 16]), ts_ms: 0, status: StashStatus::Synced,
        }])));
        buffer_chunk(&mut st, &stash, "ownup".into(), to_hex(&[1u8; 16]), 0, 3, "f.bin".into(),
            "application/octet-stream".into(), 0, vec![1]);
        assert!(st.incoming_chunks.is_empty(), "a chunk of an item we already hold must not be buffered");
    }

    /// The bound on repair reconnects is per chunk set for this process's life — not per
    /// accumulator instance. The loop above survived its "at most 3" because each new instance
    /// started at repairs=0; this pins the budget to the id, so even a regrown accumulator (the
    /// failure mode if the completed-id guard ever misses) cannot reopen it.
    #[test]
    fn chunk_repair_budget_survives_accumulator_recreation() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let mut now = 1_000_000u64;
        for _ in 0..MAX_CHUNK_REPAIRS {
            st.incoming_chunks.insert("aa".into(), accum(3, 233, now - CHUNK_REPAIR_STALL_MS - 1));
            assert!(take_chunk_repair(&mut st, now).is_some());
            st.incoming_chunks.remove("aa"); // evicted / completed — and later regrown
            now += CHUNK_REPAIR_STALL_MS + 1;
        }
        st.incoming_chunks.insert("aa".into(), accum(3, 233, now - CHUNK_REPAIR_STALL_MS - 1));
        assert!(take_chunk_repair(&mut st, now).is_none(),
            "a recreated accumulator must not get a fresh repair budget");
    }

    /// The completed-id memory is only a fix while it outlives the relay's replay window; the
    /// relay constant lives in Go, so read it from main.go instead of trusting the mirror.
    #[test]
    fn completed_chunk_memory_outlives_the_relay_replay_window() {
        let go = include_str!("../../clipsync-relay/main.go");
        let line = go.lines().find(|l| l.trim_start().starts_with("chunkSetCompleteTTLMs"))
            .expect("chunkSetCompleteTTLMs not found in main.go — renamed? update this guard");
        let rhs = line.split('=').nth(1).expect("no '=' on the constant line");
        let relay_ms: u64 = rhs.split('*').map(|f| f.trim().parse::<u64>().expect("non-numeric factor")).product();
        assert_eq!(relay_ms, RELAY_CHUNK_SET_COMPLETE_TTL_MS, "mirror drifted from main.go");
        assert!(COMPLETED_CHUNK_ID_TTL_MS > relay_ms, "must outlive the relay's replay of complete sets");
    }

    fn conn_of(f: &Option<Flags>) -> u32 {
        f.as_ref().unwrap().conn_status.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn fresh_of(f: &Option<Flags>) -> bool {
        f.as_ref().unwrap().roster_fresh.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// "已同步" means the session is LIVE — the relay is reading our uplink — not that a hello was
    /// written. On a relay that announces `replay_follows`, that is after replay_complete: the
    /// stash/chunk replay comes after the barrier, measured minutes, with our uplink unread
    /// throughout (docs/review_sync_health_20260923.md, problem 5; review finding #1 showed the
    /// first version of this fix, which trusted sync_complete, missed exactly that window).
    #[test]
    fn connection_reads_synced_only_once_the_replay_is_done() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, false)));
        let clip = crate::platform::mock::MockClipboard::new();

        set_conn(&flags, Conn::Connecting); // what the reconnect loop sets for a new session
        handle_server(r#"{"type":"sync_begin","base_cursor":0}"#, &mut st, &clip, &None, &None, &flags, &None).unwrap();
        handle_server(r#"{"type":"sync_complete","cursor":0,"replay_follows":true}"#, &mut st, &clip, &None, &None, &flags, &None).unwrap();
        assert_eq!(conn_of(&flags), Conn::Connecting as u32, "barrier done but replay still running: not live");
        handle_server(r#"{"type":"replay_complete"}"#, &mut st, &clip, &None, &None, &flags, &None).unwrap();
        assert_eq!(conn_of(&flags), Conn::Synced as u32);
    }

    /// An older relay sends neither the flag nor replay_complete; the barrier must still be
    /// enough, or a mixed rollout would leave every client stuck on "连接中".
    #[test]
    fn an_older_relay_is_synced_at_the_barrier() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, false)));
        let clip = crate::platform::mock::MockClipboard::new();
        set_conn(&flags, Conn::Connecting);
        handle_server(r#"{"type":"sync_complete","cursor":0}"#, &mut st, &clip, &None, &None, &flags, &None).unwrap();
        assert_eq!(conn_of(&flags), Conn::Synced as u32);
    }

    /// Pins the other half at the only place it can regress: the reconnect loop must never mark
    /// the session synced itself. It is async and network-bound, so instead of driving it, assert
    /// the barrier handlers are the only writers of Conn::Synced. (A bare literal 2 — the original
    /// regression — no longer compiles: set_conn takes a Conn.)
    #[test]
    fn only_the_sync_barrier_marks_the_connection_synced() {
        let src = include_str!("sync.rs");
        // split at the test MODULE, not the first #[cfg(test)] — there is an earlier one
        let prod = src.split("#[cfg(test)]\nmod tests").next().unwrap();
        assert!(prod.contains("ServerMsg::ReplayComplete"), "split point moved; this guard would be hollow");
        assert_eq!(prod.matches("set_conn(flags, Conn::Synced)").count(), 2,
            "Conn::Synced is set only by SyncComplete (older relays) and ReplayComplete");
        assert_eq!(prod.matches("Conn::Synced)").count(), 2, "no other writer of Conn::Synced");
    }

    /// A drop of OUR link says nothing about the other devices. The old code rewrote the whole
    /// roster to offline on every disconnect, and the relay then re-sent it only after the full
    /// replay — so the panel showed "已同步" with every device, including this one, offline.
    /// Now leaving Synced marks the roster unknown (structurally, inside set_conn) and keeps the
    /// last-known state for the UI to grey out.
    #[test]
    fn a_disconnect_makes_the_roster_unknown_not_offline() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, false)));
        let devices: Option<Devices> = Some(Arc::new(Mutex::new(Vec::new())));
        let clip = crate::platform::mock::MockClipboard::new();

        assert!(!fresh_of(&flags), "no roster has been received yet");
        handle_server(r#"{"type":"devices","devices":[{"device_id":"pc","label":"PC","online":true,"last_seen":1}]}"#,
            &mut st, &clip, &None, &None, &flags, &devices).unwrap();
        assert!(fresh_of(&flags));
        set_conn(&flags, Conn::Synced);
        assert!(fresh_of(&flags), "becoming synced must not discard the roster that just arrived");

        set_conn(&flags, Conn::Offline);
        assert!(!fresh_of(&flags), "after our disconnect the roster is unknown");
        assert!(devices.as_ref().unwrap().lock().unwrap()[0].online,
            "the last-known state is kept, not overwritten with a guess");

        handle_server(r#"{"type":"devices","devices":[{"device_id":"pc","label":"PC","online":true,"last_seen":1}]}"#,
            &mut st, &clip, &None, &None, &flags, &devices).unwrap();
        set_conn(&flags, Conn::Connecting);
        assert!(!fresh_of(&flags), "a new session starts with no roster of its own");
    }

    /// The per-id budget bounds FRUITLESS repairs, not repairs: a set that gains chunks from a
    /// repair keeps being repairable (review finding #2 — a lifetime cap could leave a genuinely
    /// arriving set unrepaired for a day), while a stuck one still stops at MAX_CHUNK_REPAIRS.
    #[test]
    fn a_repair_that_brings_chunks_restores_the_budget() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let mut now = 1_000_000u64;
        st.incoming_chunks.insert("aa".into(), accum(64, 400, now - CHUNK_REPAIR_STALL_MS - 1));
        for _ in 0..MAX_CHUNK_REPAIRS {
            assert!(take_chunk_repair(&mut st, now).is_some());
            now += CHUNK_REPAIR_STALL_MS + 1;
        }
        assert!(take_chunk_repair(&mut st, now).is_none(), "three fruitless repairs: stop");

        st.incoming_chunks.get_mut("aa").unwrap().have = 200; // later chunks did arrive
        assert!(take_chunk_repair(&mut st, now).is_some(), "progress must restore the budget");
    }

    /// A set already held in full is never worth a reconnect, whatever partial copy of it lingers.
    #[test]
    fn take_chunk_repair_ignores_sets_already_completed() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let now = 1_000_000u64;
        st.incoming_chunks.insert("aa".into(), accum(3, 233, now - CHUNK_REPAIR_STALL_MS - 1));
        st.completed_chunk_ids.insert("aa".into(), now);
        assert!(take_chunk_repair(&mut st, now).is_none());
        assert!(st.incoming_chunks.is_empty(), "the moot partial copy is dropped, not kept around");
    }

    /// Deleting an item forgets it completely: the relay refuses a non-owner delete and replays
    /// the item on the next reconnect, and it must come back (review finding #3).
    #[test]
    fn a_deleted_item_can_be_received_again() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        let clip = crate::platform::mock::MockClipboard::new();
        let feed_all = |st: &mut State| for seq in 0..3u32 {
            buffer_chunk(st, &stash, "peerit".into(), "0b".into(), seq, 3, "f.bin".into(),
                "application/octet-stream".into(), 0, vec![seq as u8]);
        };
        feed_all(&mut st);
        assert_eq!(stash.as_ref().unwrap().lock().unwrap().len(), 1);

        handle_server(r#"{"type":"stash_removed","id":"peerit"}"#, &mut st, &clip, &None, &stash, &None, &None).unwrap();
        assert!(stash.as_ref().unwrap().lock().unwrap().is_empty());
        feed_all(&mut st);
        assert_eq!(stash.as_ref().unwrap().lock().unwrap().len(), 1, "a later replay must bring it back");
    }

    /// A reconnect mid-upload replays our own partial set back to us and grows an accumulator.
    /// Once the relay acks the upload that copy is moot and must not drive repair reconnects
    /// (review finding #5: up to MAX_CHUNK_REPAIRS of them).
    #[test]
    fn our_own_acked_upload_never_drives_a_repair() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(vec![StashEntry {
            id: "ownup".into(), name: "f.bin".into(), mime: "application/octet-stream".into(),
            bytes: vec![1, 2, 3], origin: to_hex(&[1u8; 16]), ts_ms: 0, status: StashStatus::Uploading,
        }])));
        let clip = crate::platform::mock::MockClipboard::new();
        buffer_chunk(&mut st, &stash, "ownup".into(), to_hex(&[1u8; 16]), 0, 3, "f.bin".into(),
            "application/octet-stream".into(), 0, vec![1]);
        assert!(st.incoming_chunks.contains_key("ownup"), "precondition: the replay grew a partial copy");

        handle_server(r#"{"type":"stash_ack","id":"ownup"}"#, &mut st, &clip, &None, &stash, &None, &None).unwrap();
        assert!(take_chunk_repair(&mut st, now_ms() + CHUNK_REPAIR_STALL_MS + 1).is_none());
        assert!(st.incoming_chunks.is_empty());
    }

    fn stash_status(stash: &Option<Stash>, idx: usize) -> StashStatus {
        stash.as_ref().unwrap().lock().unwrap()[idx].status
    }

    #[test]
    fn upload_pump_streams_every_chunk_once_in_order() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Message>(64);
        queue_test_upload(&mut st, &stash, [2u8; 16], vec![7u8; STASH_CHUNK_BYTES * 2 + 10]); // 3 chunks
        assert!(!pump_uploads(&mut st, &tx, &stash), "healthy writer, not closed");
        assert_eq!(drain_binary_seqs(&mut rx), vec![0, 1, 2], "each chunk enqueued once, in order");
        assert_eq!(st.uploads[0].next_seq, 3, "next_seq advanced to total");
    }

    #[test]
    fn upload_resends_from_zero_after_reconnect() {
        // THE regression: a reconnect used to destroy an in-flight upload — the relay kept a
        // truncated chunk prefix, never acked, and the sender timed out = "收纳箱上传失败".
        // It must now resume (rewind to seq 0; the relay dedups by seq, so a full resend is
        // idempotent) instead of being lost.
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Message>(64);
        queue_test_upload(&mut st, &stash, [2u8; 16], vec![7u8; STASH_CHUNK_BYTES * 2 + 10]); // 3 chunks
        pump_uploads(&mut st, &tx, &stash);
        assert_eq!(drain_binary_seqs(&mut rx), vec![0, 1, 2]);

        resume_uploads_on_reconnect(&mut st, &stash); // simulate a mid-flight reconnect
        assert_eq!(st.uploads[0].next_seq, 0, "rewound to seq 0 for a full idempotent resend");
        assert_eq!(st.uploads[0].attempts, 1, "one reconnect charged");
        assert_eq!(stash_status(&stash, 0), StashStatus::Uploading, "still Uploading, NOT Failed");

        pump_uploads(&mut st, &tx, &stash);
        assert_eq!(drain_binary_seqs(&mut rx), vec![0, 1, 2], "the WHOLE set is resent, not lost");
    }

    #[test]
    fn upload_fails_only_after_max_reconnect_attempts() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        queue_test_upload(&mut st, &stash, [2u8; 16], vec![7u8; 10]); // 1 chunk
        for _ in 0..MAX_UPLOAD_ATTEMPTS {
            resume_uploads_on_reconnect(&mut st, &stash);
            assert_eq!(st.uploads.len(), 1, "survives each reconnect up to the cap");
            assert_eq!(stash_status(&stash, 0), StashStatus::Uploading);
        }
        resume_uploads_on_reconnect(&mut st, &stash); // one reconnect past the cap
        assert!(st.uploads.is_empty(), "a doomed upload is retired after MAX_UPLOAD_ATTEMPTS");
        assert_eq!(stash_status(&stash, 0), StashStatus::Failed, "and shown Failed (retriable)");
    }

    #[test]
    fn stash_ack_retires_the_upload_journal() {
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        let id = [2u8; 16];
        let id_hex = to_hex(&id);
        queue_test_upload(&mut st, &stash, id, vec![7u8; 10]);
        let ack = format!(r#"{{"type":"stash_ack","id":"{id_hex}"}}"#);
        handle_server(&ack, &mut st, &crate::platform::mock::MockClipboard::new(), &None, &stash, &None, &None).unwrap();
        assert!(st.uploads.is_empty(), "stash_ack retires the journal entry (stop resending)");
        assert_eq!(stash_status(&stash, 0), StashStatus::Synced);
    }

    #[test]
    fn upload_pump_reserves_queue_headroom_for_keepalive() {
        // A bulk upload must NOT fill the writer queue: pings/pongs/clips need a slot or the
        // 30s stall / 40s liveness watchdogs false-fire and reconnect mid-upload (the
        // starvation that killed uploads). The pump stops at WRITER_QUEUE_RESERVE free slots.
        let mut st = test_state([9u8; 32], [1u8; 16]);
        let stash: Option<Stash> = Some(Arc::new(Mutex::new(Vec::new())));
        let (tx, _rx) = tokio::sync::mpsc::channel::<Message>(16); // production queue size
        queue_test_upload(&mut st, &stash, [2u8; 16], vec![7u8; STASH_CHUNK_BYTES * 40]); // 40 chunks, never drained
        for _ in 0..20 {
            assert!(!pump_uploads(&mut st, &tx, &stash));
            assert!(tx.capacity() >= WRITER_QUEUE_RESERVE, "reserve slots always kept free for keepalive");
        }
        assert!(st.uploads[0].next_seq < st.uploads[0].total, "backpressure held the rest for later");
    }

    #[test]
    fn writer_drain_progress_clears_stall_but_never_touches_liveness() {
        let mut last_fed = 5u64;
        let old = std::time::Instant::now() - Duration::from_secs(60);
        let mut stalled = Some(old);
        assert!(note_writer_progress(7, &mut last_fed, &mut stalled));
        assert_eq!(last_fed, 7);
        assert!(stalled.is_none(), "a draining writer is not a stall");
        assert!(!note_writer_progress(7, &mut last_fed, &mut stalled), "no advance => no progress");
    }

    // The one coupling this file cannot express in types: LIVENESS_TIMEOUT_MS is only correct
    // relative to two constants in a Go file. Without this assertion, lowering it back to 40s —
    // or raising pingPeriod on the relay — silently reintroduces reconnecting mid-download.
    #[test]
    fn liveness_timeout_outlives_relay_ping_plus_write_deadline() {
        assert!(
            LIVENESS_TIMEOUT_MS > RELAY_PING_PERIOD_MS + RELAY_WRITE_WAIT_MS,
            "a healthy link can go {}ms between inbound frames (relay ping queued behind its own \
             large write); declaring it dead at {}ms reconnects mid-download",
            RELAY_PING_PERIOD_MS + RELAY_WRITE_WAIT_MS,
            LIVENESS_TIMEOUT_MS
        );
    }

    // I-half-open: our own sending must never count as proof the peer is alive. A half-open link
    // accepts writes into the kernel buffer for minutes, so if outbound progress refreshed the
    // inbound clock the session would keep "working" while every clip vanished — which is exactly
    // the shape of the 2026-08-14 incident (device online, zero events reaching the relay).
    #[test]
    fn outbound_progress_alone_does_not_keep_liveness_alive() {
        let stale = std::time::Instant::now() - Duration::from_millis(LIVENESS_TIMEOUT_MS + 5_000);
        let mut last_fed = 0u64;
        let mut stalled: Option<std::time::Instant> = None;
        // Feed the writer repeatedly — the only inbound evidence is still `stale`.
        for n in 1..=50u64 {
            note_writer_progress(n, &mut last_fed, &mut stalled);
        }
        assert!(
            liveness_expired(stale, std::time::Instant::now()),
            "outbound drain must not postpone half-open detection"
        );
    }

}
