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
use tracing::{debug, info, warn};

const RECENT_WRITES_CAP: usize = 8;
const SEEN_CAP: usize = 1000;
/// How long after WE last put content on the clipboard a re-observation of that same
/// content is treated as a bounce-back (OS re-copy that stripped our marker + re-encoded
/// the image) and suppressed, rather than a fresh user copy. Bounded, NOT permanent: the
/// spec requires that deliberately re-copying the same content later still syncs, so past
/// this window `fp == current` no longer suppresses. Long enough to cover the ~1/s image
/// bounce loop; a rare delayed bounce past it costs at most one extra broadcast, not a loop.
const CURRENT_FP_WINDOW_MS: u64 = 5_000;
const MAX_TEXT_BYTES: usize = 256 * 1024;
/// A clipboard image syncs as a SINGLE clip frame, so this ceiling is bounded by the relay's
/// per-connection WS read limit: a PNG inflates ~1.8x on the wire (base64 -> encrypt -> base64),
/// so 30 MB -> ~54 MB, which fits the relay's 64 MiB read limit (`ws.SetReadLimit` in the relay)
/// with headroom. Raising this REQUIRES raising that relay limit in lockstep, or an oversized
/// frame trips the read limit and drops the whole connection. (Bigger-than-this images are not
/// synced — chunked transient transport is a separate, larger piece of work.)
const MAX_IMAGE_BYTES: usize = 30 * 1024 * 1024;
const HISTORY_CAP: usize = 200;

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
}

pub type History = Arc<Mutex<Vec<HistoryItem>>>;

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
    /// Engine connection state for the UI: 0=offline, 1=connecting, 2=online.
    /// Written by the engine thread, read by the Tauri command thread (SeqCst).
    pub conn_status: std::sync::atomic::AtomicU32,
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
        }
    }
}

const SEVEN_DAYS_MS: u64 = 7 * 24 * 60 * 60 * 1000;

pub type Flags = Arc<EngineFlags>;

fn flag(flags: &Option<Flags>, f: impl Fn(&EngineFlags) -> bool, default: bool) -> bool {
    flags.as_ref().map(|x| f(x)).unwrap_or(default)
}

/// Surface the engine connection state to the UI: 0=offline, 1=connecting, 2=online.
fn set_conn(flags: &Option<Flags>, v: u32) {
    if let Some(f) = flags {
        f.conn_status.store(v, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Max size of a single stash (收纳箱) item. Single source of truth — the Tauri
/// UI references this same constant so the pre-send check can't drift.
pub const MAX_STASH_BYTES: usize = 50 * 1024 * 1024;
/// If the relay's stash_ack hasn't flipped an upload to Synced within this window, the sender
/// stops showing "Uploading" and marks it Failed (retriable) instead of hanging forever.
const UPLOAD_ACK_TIMEOUT_SECS: u64 = 90;
/// Plaintext bytes per stash chunk (protocol-v2). Small frames let clip/ping
/// interleave between chunks in the writer task — no head-of-line stall, no PONG
/// starvation, and no big single-frame CPU spike.
pub const STASH_CHUNK_BYTES: usize = 256 * 1024;
/// WebSocket message/frame cap. tungstenite defaults (64 MiB message, 16 MiB
/// frame) reject a large stash item: a MAX_STASH_BYTES file inflates to ~1.8x on
/// the wire (StashPlain.data base64 -> encrypt -> ct base64 again). 128 MiB
/// comfortably carries a 50 MiB file (~89 MiB wire) with headroom.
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

fn push_history(hist: &Option<History>, mut item: HistoryItem, cap: usize, autoclean_7d: bool) {
    if let Some(h) = hist {
        if let Ok(mut v) = h.lock() {
            // move-to-top dedup: drop any existing entry with identical content, then
            // append the fresh one. Re-copying the same text/image moves it to the top
            // instead of duplicating (Maccy/Paste behaviour). Carry a pin across the
            // dedup so re-copying a pinned clip stays pinned.
            let same = |e: &HistoryItem| {
                let same_text = matches!((&e.text, &item.text), (Some(a), Some(b)) if a == b);
                let same_image = matches!((&e.image, &item.image), (Some(a), Some(b)) if a == b);
                same_text || same_image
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

pub struct EngineConfig {
    pub account: String,
    pub device_label: String,
    pub relay_url: String,
    pub token: String,
    pub group_key: [u8; 32],
    pub epoch: u32,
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
    let device_id = {
        let h = blake3::hash(config.device_label.as_bytes());
        let mut d = [0u8; 16];
        d.copy_from_slice(&h.as_bytes()[..16]);
        d
    };
    let mut st = State {
        device_id,
        device_hex: to_hex(&device_id),
        keys: crypto::derive_subkeys(&config.group_key),
        epoch: config.epoch,
        hlc: HlcState::new(now_ms()),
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
        last_applied: None,
        last_cursor: 0,
        last_change: clipboard.change_count(),
        last_local_copy_at: 0,
        syncing: false,
        clipboard_local_unsynced: false,
        current_content_fp: None,
        incoming_chunks: HashMap::new(),
    };

    let mut cmd_rx = cmd_rx;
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
        set_conn(&flags, 1);
        info!(relay = %config.relay_url, device = %config.device_label, "connecting to relay");
        let ws = match connect_retry(&config.relay_url, 6).await {
            Ok(ws) => ws,
            Err(e) => {
                warn!("relay unreachable: {e}; retry in {backoff_ms}ms");
                set_devices_offline(&devices);
                set_conn(&flags, 0);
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
        };
        if let Err(e) = write.send(Message::Text(serde_json::to_string(&hello)?)).await {
            warn!("hello send failed: {e}; reconnecting");
            set_devices_offline(&devices);
            set_conn(&flags, 0);
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = backoff_ms.saturating_mul(2).min(20_000);
            continue;
        }
        info!(device = %config.device_label, "connected + hello sent");
        set_conn(&flags, 2);
        st.syncing = false; // clear any stuck catch-up flag from a session that dropped mid-barrier

        // Dedicated writer task owns the SplitSink; clip/ping/stash enqueue frames on a
        // BOUNDED channel (never unbounded -> no OOM under a burst of large uploads). A
        // large stash frame now only blocks this writer task's own send, not the select
        // loop's read.next() — so remote clips keep arriving during a big upload (as long
        // as the small queue doesn't fill, which chunking keeps true by sending small
        // frames). The task is scoped to this session: dropped + aborted on disconnect.
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Message>(16);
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
                loop {
                    match out_rx.try_recv() {
                        Ok(next) => {
                            if write.feed(next).await.is_err() {
                                return;
                            }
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

        // Inner session loop: breaks (does NOT return) when the link drops, so the
        // outer loop reconnects. Every send error also breaks to reconnect.
        loop {
            tokio::select! {
                msg = read.next() => {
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
                    if let Some(frame) = poll_clipboard(&mut st, clipboard.as_ref(), &history, &flags) {
                        if out_tx.send(Message::Text(frame)).await.is_err() { warn!("send failed (writer gone); reconnecting"); break; }
                    }
                }
                _ = ping.tick() => {
                    let p = ClientMsg::Ping { t: now_ms() };
                    if let Ok(s) = serde_json::to_string(&p) {
                        if out_tx.send(Message::Text(s)).await.is_err() { warn!("ping send failed (writer gone); reconnecting"); break; }
                    }
                }
                cmd = async { match cmd_rx.as_mut() { Some(rx) => rx.recv().await, None => std::future::pending().await } } => {
                    match cmd {
                        Some(EngineCmd::AddStash { name, mime, bytes }) => {
                            if bytes.len() > MAX_STASH_BYTES {
                                warn!("stash item too large ({} bytes), skipped", bytes.len());
                            } else {
                                let id = crypto::random_bytes::<16>();
                                let id_hex = to_hex(&id);
                                // Optimistic local insert (Uploading) so the item shows
                                // instantly; the relay's stash_ack on the final chunk flips
                                // it to Synced, a send error flips it to Failed.
                                put_stash(&stash, StashEntry { id: id_hex.clone(), name: name.clone(), mime: mime.clone(), bytes: bytes.clone(), origin: st.device_hex.clone(), ts_ms: now_ms(), status: StashStatus::Uploading });
                                // Chunk + send in a DETACHED task so the select loop keeps
                                // polling read.next(): the writer task drains 1 MiB chunks
                                // concurrently and clip/ping interleave between them (no HOL,
                                // no PONG starvation, no big single-frame CPU spike).
                                let producer = out_tx.clone();
                                let (k_clip, dev_id) = (st.keys.k_clip, st.device_id);
                                let stash_h = stash.clone();
                                let created_ms = now_ms(); // one timestamp for the whole item, on every chunk
                                tokio::spawn(async move {
                                    let total = ((bytes.len() + STASH_CHUNK_BYTES - 1) / STASH_CHUNK_BYTES).max(1) as u32;
                                    for seq in 0..total {
                                        let lo = seq as usize * STASH_CHUNK_BYTES;
                                        let hi = ((seq as usize + 1) * STASH_CHUNK_BYTES).min(bytes.len());
                                        match build_stash_chunk(&dev_id, &k_clip, &id, seq, total, &name, &mime, created_ms, &bytes[lo..hi]) {
                                            Some(f) => {
                                                if producer.send(Message::Binary(f)).await.is_err() {
                                                    set_stash_status(&stash_h, &id_hex, StashStatus::Failed);
                                                    return;
                                                }
                                            }
                                            None => { set_stash_status(&stash_h, &id_hex, StashStatus::Failed); return; }
                                        }
                                    }
                                    // Upload ACK timeout: the relay's stash_ack (via the read loop) flips us to
                                    // Synced once all chunks land. If it never arrives — a dropped chunk, a dead
                                    // link, or an old relay that ignores binary frames — don't sit at "Uploading"
                                    // forever; flag Failed so the item is visibly retriable.
                                    tokio::time::sleep(Duration::from_secs(UPLOAD_ACK_TIMEOUT_SECS)).await;
                                    fail_if_uploading(&stash_h, &id_hex); // no-op if a stash_ack already flipped it Synced
                                });
                            }
                        }
                        Some(EngineCmd::DelStash { id }) => {
                            remove_stash(&stash, &id);
                            if let Ok(f) = serde_json::to_string(&ClientMsg::StashDel { id }) {
                                if out_tx.send(Message::Text(f)).await.is_err() { warn!("stash del send failed (writer gone); reconnecting"); break; }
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

        // link dropped — show devices offline, back off, then reconnect. Reset the
        // backoff only if the session was healthy (>5s), so a connection that dies
        // instantly escalates instead of hot-looping.
        set_devices_offline(&devices);
        set_conn(&flags, 0);
        let lived = now_ms().saturating_sub(session_start);
        backoff_ms = if lived > 5_000 { 800 } else { backoff_ms.saturating_mul(2).min(20_000) };
        warn!("disconnected after {lived}ms; reconnecting in {backoff_ms}ms");
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
    }
}

/// Mark every known device offline in the UI list (called on disconnect so the
/// config panel stops showing a stale "online" dot during an outage).
fn set_devices_offline(devices: &Option<Devices>) {
    if let Some(d) = devices {
        if let Ok(mut v) = d.lock() {
            for dev in v.iter_mut() {
                dev.online = false;
            }
        }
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
                warn!("connect attempt {i} failed: {e}");
                last = Some(e.to_string());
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
    st.mark_seen(eid);
    serde_json::to_string(&ClientMsg::Event { event: ev }).ok()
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
            h,
            HistoryItem { ts_ms: now_ms(), origin: st.device_hex.clone(), from_self: true, text: None, image: Some(png), pinned: false, rtf: None },
        )
    } else if let Some(text) = snap.text {
        let lf = match canonicalize_text(&text) {
            Ok(s) => s,
            Err(e) => { warn!("skip non-canonical text: {e}"); return None; }
        };
        if lf.is_empty() || lf.len() > MAX_TEXT_BYTES {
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
        let item = HistoryItem { ts_ms: now_ms(), origin: st.device_hex.clone(), from_self: true, text: Some(lf.clone()), image: None, pinned: false, rtf: snap.rtf };
        (bundle, h, item)
    } else {
        // A clipboard change whose sequence we saw but that yielded no syncable Bundle: image
        // sync off, an unsupported format, or a decode failure (both platforms DO read PNG/CF_DIB
        // now; a transient read failure is caught earlier by the read_ok check and never reaches
        // here). Usually user-originated, so protect it from remote overwrite via the grace window
        // rather than letting the next remote clip silently replace it.
        st.last_local_copy_at = now_ms();
        return None;
    };

    if st.is_own_write(snap.our_marker, &fp) {
        st.clipboard_local_unsynced = false; // our own write = synced remote content, not unsynced local
        st.set_current(&fp); // the clipboard shows a clip we already handled
        debug!("loop-guard: own write / bounce-back, not broadcasting");
        return None;
    }

    let frame = make_event(st, &bundle)?;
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
        }
        ServerMsg::SyncBegin { .. } => st.syncing = true,
        ServerMsg::SyncComplete { cursor } => {
            st.syncing = false;
            st.last_cursor = st.last_cursor.max(cursor);
        }
        ServerMsg::Ack { cursor, .. } => st.last_cursor = st.last_cursor.max(cursor),
        ServerMsg::Pong { .. } => {}
        ServerMsg::Error { message } => warn!("relay error: {message}"),
        ServerMsg::Event { cursor, event } => {
            st.last_cursor = st.last_cursor.max(cursor);
            apply_event(st, clip, history, flags, event)?;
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
            st.incoming_chunks.remove(&id); // drop any partial reassembly for a deleted item
        }
        ServerMsg::StashChunk { item } => accept_chunk_json(st, stash, &item),
        ServerMsg::StashAck { id } => set_stash_status(stash, &id, StashStatus::Synced),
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
/// download path from traversal / absolute-path escape).
fn safe_name(n: &str) -> String {
    let base = n.rsplit(['/', '\\']).next().unwrap_or("file").trim();
    if base.is_empty() || base == "." || base == ".." {
        "file".to_string()
    } else {
        base.chars().take(180).collect()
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

fn apply_event(
    st: &mut State,
    clip: &dyn Clipboard,
    history: &Option<History>,
    flags: &Option<Flags>,
    ev: ClipEvent,
) -> Result<(), String> {
    if flag(flags, |f| f.paused.load(std::sync::atomic::Ordering::Relaxed), false) {
        return Ok(()); // sync paused: don't apply remote clips
    }
    let origin = from_hex16(&ev.origin)?;
    if origin == st.device_id {
        return Ok(());
    }
    if ev.epoch != st.epoch {
        return Err(format!("epoch mismatch {} != {}", ev.epoch, st.epoch));
    }
    let eid = from_hex16(&ev.event_id)?;
    if st.seen_set.contains(&eid) {
        return Ok(());
    }
    st.mark_seen(eid);

    let nonce_v = STANDARD.decode(&ev.nonce).map_err(|e| e.to_string())?;
    let nonce: [u8; 24] = nonce_v.try_into().map_err(|_| "bad nonce len".to_string())?;
    let ct = STANDARD.decode(&ev.ct).map_err(|e| e.to_string())?;
    let aad = aad_bytes(ev.v, MSG_TYPE_CLIP, ev.epoch, &origin, ev.seq, &ev.hlc, &eid);
    let pt = crypto::decrypt(&st.keys.k_clip, &nonce, &aad, &ct)?;
    let bundle = Bundle::from_plaintext_bytes(&pt)?;

    let incoming = (ev.hlc.order_key(), origin);
    // LWW loser = an event that is not newer than what we last applied (stale, or the
    // losing side of two near-simultaneous copies). It must NOT touch the live clipboard,
    // but it IS real content from another device — record it in history (forced history_only
    // below) instead of dropping it, so a near-tie doesn't make the loser's clip vanish
    // entirely on the receiver. It does not advance the HLC / last_applied (the winner stays).
    let lww_loser = matches!(st.last_applied, Some(last) if incoming <= last);
    if lww_loser {
        debug!("LWW: loser -> history only (not applied to clipboard)");
    } else {
        st.hlc.merge(ev.hlc);
        st.last_applied = Some(incoming);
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
    let history_only = in_grace || st.syncing || st.clipboard_local_unsynced || already_current || lww_loser;

    if bundle.is_image() {
        if let Some(png) = bundle.image_png_bytes() {
            push_history(history, HistoryItem { ts_ms: now_ms(), origin: ev.origin.clone(), from_self: false, text: None, image: Some(png.clone()), pinned: false, rtf: None }, current_cap(flags), current_autoclean(flags));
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
            return Ok(());
        }
        let rtf = bundle.rtf();
        push_history(history, HistoryItem { ts_ms: now_ms(), origin: ev.origin.clone(), from_self: false, text: Some(text.to_string()), image: None, pinned: false, rtf: rtf.map(|s| s.to_string()) }, current_cap(flags), current_autoclean(flags));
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
            last_local_copy_at: 0,
            syncing: false,
            clipboard_local_unsynced: false,
            current_content_fp: None,
            incoming_chunks: HashMap::new(),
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
}
