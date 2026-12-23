//! Sync engine (spec v1.1 §4-§6): WS control plane, encrypted clip-events,
//! loop guard, event_id dedup, HLC last-writer-wins. Now carries text OR image
//! (PNG) clips, and exposes a shared history buffer for the UI.

mod transport;
mod stash;
mod history;
mod upload;
mod watermark;
mod session;
mod clipboard_io;
mod reliable;
mod rekey;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use transport::*;
#[allow(unused_imports)]
pub use stash::*;
#[allow(unused_imports)]
pub use history::*;
#[allow(unused_imports)]
pub use upload::*;
#[allow(unused_imports)]
pub use watermark::*;
#[allow(unused_imports)]
pub use session::*;
#[allow(unused_imports)]
pub use clipboard_io::*;
#[allow(unused_imports)]
pub use reliable::*;
#[allow(unused_imports)]
pub use rekey::*;

use std::sync::{Arc, Mutex};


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

/// Device presence list (from the relay), shown in the config panel.
pub type Devices = Arc<Mutex<Vec<crate::model::DeviceInfo>>>;

/// Commands from the UI thread to the engine (sent over WS).
pub enum EngineCmd {
    AddStash { name: String, mime: String, bytes: Vec<u8> },
    DelStash { id: String },
    /// Remove a device: this device switches to a fresh group key (see rekey.rs). Replies with
    /// the other devices, which must pair again, or why it failed.
    RemoveDevice { device_id: String, reply: tokio::sync::oneshot::Sender<Result<Vec<String>, String>> },
}

pub type CmdRx = tokio::sync::mpsc::UnboundedReceiver<EngineCmd>;
pub type CmdTx = tokio::sync::mpsc::UnboundedSender<EngineCmd>;

/// Live, UI-tunable engine flags (set from the config panel).
pub struct EngineFlags {
    pub paused: std::sync::atomic::AtomicBool,
    pub image_sync: std::sync::atomic::AtomicBool,
    pub history_cap: std::sync::atomic::AtomicUsize,
    /// Unpinned history older than this many days is dropped (0 = keep until the count cap).
    pub retention_days: std::sync::atomic::AtomicU32,
    /// Engine connection state for the UI: a `Conn` as u32 (0 offline / 1 connecting / 2 synced).
    /// Written by the engine thread, read by the Tauri command thread (SeqCst).
    pub conn_status: std::sync::atomic::AtomicU32,
    /// True once THIS session has received the relay's roster. False from startup and after
    /// every disconnect: our link dropping says nothing about the other devices, so the last
    /// known roster is kept but must be shown as unknown, not rewritten to "offline".
    pub roster_fresh: std::sync::atomic::AtomicBool,
    /// An event of a newer epoch arrived: another device replaced the group key (a device
    /// removal), so this one must pair again. Cleared when the engine starts.
    pub needs_repair: std::sync::atomic::AtomicBool,
    /// When a local copy was given up because the source app never delivered it (ms; 0 = never).
    pub unread_copy_at: std::sync::atomic::AtomicU64,
    /// What never syncs (ignored apps / patterns / credentials / Universal Clipboard items).
    pub filters: std::sync::RwLock<crate::filters::Filters>,
}

impl EngineFlags {
    pub fn new(paused: bool, image_sync: bool, cap: usize, retention_days: u32) -> Self {
        use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};
        Self {
            paused: AtomicBool::new(paused),
            image_sync: AtomicBool::new(image_sync),
            history_cap: AtomicUsize::new(cap.max(1)),
            retention_days: AtomicU32::new(retention_days),
            conn_status: AtomicU32::new(0),
            roster_fresh: AtomicBool::new(false),
            needs_repair: AtomicBool::new(false),
            unread_copy_at: std::sync::atomic::AtomicU64::new(0),
            filters: std::sync::RwLock::new(crate::filters::Filters::default()),
        }
    }
}

/// Signalled whenever something the panel lists has changed (history, stash, connection state), so
/// the UI refreshes at once instead of polling for it. Changes that pile up count as one.
pub fn ui_changed() -> &'static tokio::sync::Notify {
    static N: tokio::sync::Notify = tokio::sync::Notify::const_new();
    &N
}

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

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
        ui_changed().notify_one();
    }
}
