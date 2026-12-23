use super::*;
use crate::crypto::{self, SubKeys};
use crate::model::*;
use crate::platform::Clipboard;
use futures_util::{SinkExt, StreamExt};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};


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
    /// Persists a rotated (group_key, epoch) before the engine switches to it.
    pub key_sink: Option<KeySink>,
}

pub(super) struct State {
    pub(super) device_id: [u8; 16],
    pub(super) device_hex: String,
    pub(super) keys: SubKeys,
    pub(super) epoch: u32,
    pub(super) hlc: HlcState,
    pub(super) seq: u64,
    pub(super) recent_writes: VecDeque<([u8; 16], String, u64)>,
    pub(super) seen: VecDeque<[u8; 16]>,
    pub(super) seen_set: HashSet<[u8; 16]>,
    pub(super) last_applied: Option<((u64, u32), [u8; 16])>,
    pub(super) last_cursor: u64,
    pub(super) last_change: i64,
    /// Ticks since the last producer heartbeat log (poll tick is 250ms; 240 ≈ 60s).
    pub(super) producer_ticks: u32,
    /// Timestamp (ms) of the last clip the user copied locally and we broadcast.
    /// Used to protect the clipboard from being overwritten by remote events
    /// while the user is actively copying on this device.
    pub(super) last_local_copy_at: u64,
    /// True while catching up inside a relay sync barrier (SyncBegin..SyncComplete).
    /// Snapshot clips replayed during catch-up go to history ONLY, never the live
    /// clipboard — otherwise every reconnect re-writes the last synced clip and steals
    /// whatever the user just copied. Reset at each session start for safety.
    pub(super) syncing: bool,
    /// The clipboard currently holds LOCAL user content we have NOT broadcast (sensitive,
    /// oversized, un-canonicalizable, or unreadable — anything poll_clipboard saw but
    /// couldn't send). Remote clips must not overwrite it. Sticky (unlike the 3s grace):
    /// stays true until the user's content IS broadcast or clipsync itself writes the
    /// clipboard. Closes the "my copy silently disappears" class the grace window missed.
    pub(super) clipboard_local_unsynced: bool,
    /// Set when the startup protection above came from an UNREADABLE clipboard rather than from
    /// content we actually saw. That distinction matters on Android, where a background app is
    /// never allowed to read: unknown is the normal state there, not a transient lock race, and
    /// the only thing that clears the flag - broadcasting the local content - can never happen
    /// because we cannot read that content in the first place. Left permanent, the phone protects
    /// a clipboard nobody has ever looked at and files EVERY incoming clip as history-only:
    /// connected, listed in the roster, and silently synchronising nothing.
    /// So this particular protection expires (see STARTUP_UNKNOWN_PROTECT_MS).
    pub(super) unsynced_from_unknown_since: u64,
    /// A clipboard change seen but not read yet, and when it was first seen (settle debounce).
    pub(super) pending_change: Option<(i64, std::time::Instant)>,
    /// Settle time before a new change is read. Zero = read at once (tests).
    pub(super) clip_settle: Duration,
    /// Off-thread reads (see clipboard_io::start_read): generation of the newest read, the OS
    /// change it was started for (None once taken), and how many reader threads are still running.
    pub(super) read_gen: u64,
    pub(super) read_for: Option<i64>,
    pub(super) reads_in_flight: usize,
    /// A change whose read was not answered and is due again (see poll_finish).
    pub(super) reread: Option<Reread>,
    /// The last image we broadcast: (fingerprint, when). Only for the repeat diagnostic.
    pub(super) last_image_sent: Option<(String, u64)>,
    /// Canonical fingerprint (pixel-level for images, canonical text hash for text) of the
    /// content we last put on / observed on the live clipboard, plus the timestamp we did so.
    /// The loop guard: a freshly-observed clip whose fingerprint equals this WITHIN
    /// `CURRENT_FP_WINDOW_MS` is a bounce-back (the OS re-wrote the same content, stripping
    /// our marker and re-encoding the image) and is not re-broadcast. A single current value
    /// (not a set) so X→Y→X still broadcasts the second X (current is Y); time-bounded so a
    /// deliberate re-copy of the same content later still syncs (spec requirement).
    pub(super) current_content_fp: Option<(String, u64)>,
    /// Inbound chunked-stash reassembly buffers, keyed by stash id.
    pub(super) incoming_chunks: HashMap<String, ChunkAccum>,
    /// Ids this process has fully reassembled -> when. Every (re)join the relay replays ALL
    /// chunk sets it holds, finished ones included; without this, the tail of such a replay grew
    /// a fresh accumulator for an item we already had (see COMPLETED_CHUNK_ID_TTL_MS).
    pub(super) completed_chunk_ids: HashMap<String, u64>,
    /// Repair reconnects per chunk-set id -> (fruitless repairs in a row, last charge, `have` at
    /// that charge). Keyed by id, NOT stored on the accumulator: the budget used to die with each
    /// accumulator instance, so a regrown one started over at zero and "at most 3" never bound
    /// anything. It resets only on REAL progress (more chunks than at the last charge), so a set
    /// that is genuinely arriving can keep being repaired while a stuck one stays bounded.
    pub(super) chunk_repairs: HashMap<String, (u32, u64, u32)>,
    /// Durable per-origin high-water of APPLIED events (fable A2 anti-replay): an event at
    /// or below this mark is history-only FOREVER — including after a restart, when the
    /// in-memory seen_set/last_applied are gone and a malicious relay could otherwise
    /// replay an old clip (last week's password) into the LIVE clipboard.
    pub(super) hlc_watermark: HashMap<[u8; 16], (u64, u32)>,
    /// Set when the watermark advanced; the poll loop persists it (~4s cadence + session end).
    pub(super) wm_dirty: bool,
    pub(super) wm_ticks: u8,
    /// Outbound clip events not yet confirmed by the relay's Ack (bounded FIFO). Relay
    /// delivery is confirmed ONLY by Ack — so an event whose frame was lost between enqueue
    /// and the relay store (dead writer / dropped socket mid-send) is resent until Aced.
    /// `sent` marks "handed to the writer in THIS session" so the periodic resend tick only
    /// retries frames that never made it out — no duplicate traffic from healthy sessions.
    pub(super) outbox: VecDeque<(String, String, bool)>, // (event_id, wire frame, sent_this_session)
    /// stash_del frames that haven't been CONFIRMED by the relay's stash_removed echo
    /// (bounded tombstones with attempt counters). Enqueueing is NOT confirmation — the
    /// socket can die between queue and write — so retirement happens on the echo; the
    /// resend tick retries in between (give up after MAX_DEL_ATTEMPTS with a warn).
    pub(super) pending_stash_del: VecDeque<(String, u8)>,
    /// Protocol-2 state: gap detection / fetch and clip-chunk images (see reliable.rs).
    pub(super) rel: Reliable,
    /// First moment the bounded writer queue was seen FULL without draining. A Full queue
    /// can be LEGIT backpressure (a 50 MiB stash upload is ~200 chunks) — it only counts as
    /// a dead link after WRITER_STALL_TIMEOUT of continuous stall.
    pub(super) writer_stalled_since: Option<std::time::Instant>,
    /// base_cursor from the current sync barrier's SyncBegin: events with cursor <= base are
    /// the relay's SNAPSHOT replay (history-only, even at flush — see SyncComplete); only
    /// cursor > base are genuinely LIVE racing events eligible for the clipboard at flush.
    pub(super) barrier_base_cursor: u64,
    /// Any event REJECTED (auth failure) inside the current barrier. SyncComplete's base
    /// cursor is relay-authoritative bookkeeping — but taking it after a rejection would
    /// skip the redelivery of the frame we just failed to authenticate, so base is only
    /// committed when the barrier was clean (I-03, uniform AEAD-then-commit rule).
    pub(super) barrier_had_rejections: bool,
    /// Live events that arrived while inside a sync barrier (syncing=true), as (cursor,
    /// event) pairs. A live event racing the barrier is NEWER than the snapshot — forcing
    /// it history-only at arrival would keep it off the live clipboard forever, so it's
    /// buffered and re-evaluated at SyncComplete (I-08). The cursor travels WITH the event
    /// and is committed ONLY when that event authenticates at flush (I-03) — never at
    /// receipt, or a corrupt frame inside the barrier would poison replay bookkeeping.
    pub(super) pending_barrier: Vec<(u64, ClipEvent)>,
    /// The newest clip this barrier's snapshot filed history-only only because of the barrier;
    /// see `land_barrier_newest` (user decision 2026-11-02).
    pub(super) barrier_newest: Option<BarrierNewest>,
    /// When observed-but-unbroadcast local content started its protection (0 = not running:
    /// none, unknown-startup, or a pause-era copy). See `expire_protection`.
    pub(super) unsynced_seen_at: u64,
    /// Last time any frame arrived from the relay — the liveness watchdog input. MONOTONIC
    /// (std::time::Instant): a wall-clock jump (NTP/manual set) must not be able to freeze
    /// or fast-forward the half-open detection. Also refreshed by writer DRAIN progress: a
    /// full-but-draining queue during a big upload is a live link, not a half-open one.
    pub(super) last_rx: std::time::Instant,
    /// In-flight stash uploads, journaled so they survive a mid-flight reconnect (rewound to
    /// seq 0 and resent — the relay dedups by seq). Retired by stash_ack; Failed after
    /// MAX_UPLOAD_ATTEMPTS reconnects or UPLOAD_DEADLINE. Bounded by MAX_PENDING_UPLOADS.
    pub(super) uploads: Vec<PendingUpload>,
}

impl State {
    pub(super) fn record_write(&mut self, token: [u8; 16], hash: String) {
        if self.recent_writes.len() >= RECENT_WRITES_CAP {
            self.recent_writes.pop_front();
        }
        self.recent_writes.push_back((token, hash, now_ms()));
    }

    pub(super) fn mark_seen(&mut self, id: [u8; 16]) {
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
    pub(super) fn is_own_write(&self, snap_marker: Option<[u8; 16]>, fp: &str) -> bool {
        if let Some(m) = snap_marker {
            if self.recent_writes.iter().any(|(t, _, _)| *t == m) {
                return true;
            }
        }
        self.is_current(fp)
    }

    /// Record that the live clipboard now (as far as we know) holds `fp`, stamping the time.
    pub(super) fn set_current(&mut self, fp: &str) {
        self.current_content_fp = Some((fp.to_string(), now_ms()));
    }

    /// True if `fp` is what we last put on the clipboard AND that was recent enough
    /// (`CURRENT_FP_WINDOW_MS`) to still count as a bounce-back rather than a fresh copy.
    pub(super) fn is_current(&self, fp: &str) -> bool {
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
    pub(super) fn ms_since_we_wrote_clipboard(&self) -> Option<u64> {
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
    pub(super) fn diagnose_guard_miss(&self, snap_marker: Option<[u8; 16]>, fp: &str) -> GuardMiss {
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
pub(super) struct GuardMiss {
    pub(super) marker_present: bool,
    pub(super) marker_known: bool,
    pub(super) fp_matches_current: bool,
    pub(super) current_fp_age_ms: Option<u64>,
    pub(super) ms_since_write: Option<u64>,
}

/// I-12 startup gap helper: whatever the user ALREADY had on the clipboard before clipsync
/// started is unsynced local content (protect it). A transient READ FAILURE means the
/// clipboard state is UNKNOWN — and unknown must also mean protected: with read_ok=false
/// we still consumed `last_change` at startup, so the poll gate would never re-snapshot,
/// and a remote write's CAS would pass on the unchanged sequence and clobber whatever was
/// there. (An EMPTY, readable clipboard needs no protection.)
///
/// ★ Concealed, transient and Universal Clipboard content arrives as flags with no payload (the
/// backends never read it, see `MacosClipboard::read_board`), so the flags count as content.
/// Startup never reads a Universal Clipboard payload: the flag alone is enough to protect it.
/// Everything comes from ONE snapshot, `last_change` included. An unreadable startup sets
/// `last_change` to [`UNKNOWN_CHANGE`], so the first poll re-reads the clipboard and resolves
/// the unknown by observation instead of waiting for the 20 s expiry.
pub(super) fn initial_unsynced(clip: &dyn Clipboard) -> StartupClip {
    let snap = clip.snapshot_scoped(crate::platform::ReadScope { remote: false, payload: true, image: true });
    let protect = !snap.read_ok
        || snap.text.is_some()
        || snap.image.is_some()
        || snap.concealed
        || snap.transient
        || snap.remote;
    StartupClip {
        protect,
        read_ok: snap.read_ok,
        last_change: if snap.read_ok { snap.change_count } else { UNKNOWN_CHANGE },
        snap,
    }
}

/// A change counter no backend reports (macOS/Windows/mock count up from >= 0; the macOS nil
/// probe counts up from i64::MIN), so the poll gate always lets the next tick re-read.
pub(super) const UNKNOWN_CHANGE: i64 = -1;

pub(super) struct StartupClip {
    pub(super) protect: bool,
    pub(super) read_ok: bool,
    pub(super) last_change: i64,
    pub(super) snap: crate::platform::ClipSnapshot,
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
    let startup = initial_unsynced(clipboard.as_ref());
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
        last_cursor: load_cursor(&config.watermark_path, &config),
        last_change: startup.last_change,
        producer_ticks: 0,
        // I-12 startup gap: whatever the user ALREADY had on the clipboard before clipsync
        // started is unsynced local content — and an UNREADABLE clipboard is unknown state,
        // which must also mean protected (we consumed last_change already, so a remote
        // write's CAS would otherwise pass on the unchanged sequence and clobber it).
        clipboard_local_unsynced: startup.protect,
        // Only an UNREADABLE clipboard starts the expiry clock; content we could actually read
        // stays protected until it is broadcast, exactly as before.
        unsynced_from_unknown_since: if startup.read_ok { 0 } else { now_ms() },
        pending_change: None,
        clip_settle: CLIP_SETTLE,
        read_gen: 0,
        read_for: None,
        reads_in_flight: 0,
        reread: None,
        last_image_sent: None,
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
        rel: Reliable::default(),
        writer_stalled_since: None,
        barrier_base_cursor: 0,
        barrier_had_rejections: false,
        pending_barrier: Vec::new(),
        barrier_newest: None,
        unsynced_seen_at: if startup.protect && startup.read_ok { now_ms() } else { 0 },
        last_rx: std::time::Instant::now(),
        uploads: Vec::new(),
    };

    record_startup_clip(&st, &startup.snap, &history, &flags);
    st.rel.saved_cursor = st.last_cursor;
    let legacy_path = config.watermark_path.with_file_name("legacy_peers.json");
    st.rel.legacy = load_legacy(&legacy_path);
    st.rel.legacy_path = Some(legacy_path);
    if let Some(f) = &flags {
        f.needs_repair.store(false, std::sync::atomic::Ordering::SeqCst); // re-learned from events
    }
    let mut config = config;
    let change_notifier = clipboard.change_notifier();
    // Off-thread clipboard reads report back here. Created once: a read still running when a
    // session drops lands in the next one.
    let off_thread = clipboard.read_off_thread();
    let (read_tx, mut read_rx) = tokio::sync::mpsc::unbounded_channel::<ReadDone>();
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
            last_cursor: resume_cursor(&st),
            proto: PROTO_RELIABLE,
            have_sets: have_sets(&st, &stash),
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
        st.barrier_newest = None;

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
        // A slow tick (a big image read) must not be followed by a burst of catch-up ticks.
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Clipboard change detection has its own cadence: the 250 ms tick above also paces the
        // chunk pumps (relay rate limit), so it must not speed up with it.
        let mut clip_poll = tokio::time::interval(clipboard.poll_interval());
        clip_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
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
            let settle_at = st.pending_change.map(|(_, since)| tokio::time::Instant::from_std(since + st.clip_settle));
            tokio::select! {
                msg = read.next() => {
                    st.last_rx = std::time::Instant::now(); // any inbound frame proves the link is alive
                    match msg {
                        Some(Ok(Message::Text(t))) => {
                            if let Err(e) = handle_server(&t, &mut st, clipboard.as_ref(), &history, &stash, &flags, &devices) {
                                warn!("server msg error: {e}");
                            }
                        }
                        Some(Ok(Message::Binary(b))) if b.first() == Some(&CLIP_CHUNK_BIN_VER) => {
                            accept_clip_chunk(&mut st, clipboard.as_ref(), &history, &flags, &b)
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
                    if pump_reliable(&mut st, &out_tx) {
                        warn!("writer gone; reconnecting");
                        break;
                    }
                    if let Some((gk, epoch)) = st.rel.key_switched.take() {
                        // The watermark file is bound to (account, epoch, group-key fingerprint):
                        // save it under the new domain from now on.
                        config.group_key = gk;
                        config.epoch = epoch;
                        st.wm_dirty = true;
                    }
                    // Persist the anti-replay watermark and the cursor (~4s cadence, only when
                    // either advanced).
                    st.wm_ticks = st.wm_ticks.wrapping_add(1);
                    if st.wm_ticks >= 16 && (st.wm_dirty || resume_cursor(&st) != st.rel.saved_cursor) {
                        // The dirty flag clears ONLY on a confirmed write (failures retry).
                        st.wm_dirty = !save_watermark(&wm_path, &st, &config);
                        if !st.wm_dirty {
                            st.rel.saved_cursor = resume_cursor(&st);
                        }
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
                }
                _ = clip_poll.tick() => {
                    if poll_and_send(&mut st, &clipboard, off_thread, &read_tx, &history, &flags, &out_tx) {
                        break;
                    }
                }
                // A change waiting to settle is read the moment the settle time ends.
                _ = async { match settle_at { Some(t) => tokio::time::sleep_until(t).await, None => std::future::pending().await } } => {
                    if poll_and_send(&mut st, &clipboard, off_thread, &read_tx, &history, &flags, &out_tx) {
                        break;
                    }
                }
                // Windows: WM_CLIPBOARDUPDATE wakes us at once instead of at the next poll tick.
                _ = async { match &change_notifier { Some(n) => n.notified().await, None => std::future::pending().await } } => {
                    if poll_and_send(&mut st, &clipboard, off_thread, &read_tx, &history, &flags, &out_tx) {
                        break;
                    }
                }
                // An off-thread clipboard read finished.
                Some(done) = read_rx.recv() => {
                    let t = std::time::Instant::now();
                    let frame = finish_read(&mut st, done, &history, &flags);
                    let ms = t.elapsed().as_millis();
                    if ms >= SLOW_STEP_MS {
                        warn!(ms, broadcast = frame.is_some(), "slow clipboard poll");
                    }
                    if send_local_frame(&mut st, frame, &out_tx) {
                        break;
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
                    let mut dead = resend_outbox(&mut st, &out_tx);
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
                        Some(EngineCmd::RemoveDevice { device_id, reply }) => {
                            let roster: Vec<String> = devices.as_ref()
                                .and_then(|d| d.lock().ok().map(|v| v.iter().map(|x| x.device_id.clone()).collect()))
                                .unwrap_or_default();
                            let _ = reply.send(remove_device(&mut st, &config.key_sink, &device_id, &roster));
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
        if st.wm_dirty || resume_cursor(&st) != st.rel.saved_cursor {
            st.wm_dirty = !save_watermark(&wm_path, &st, &config);
            if !st.wm_dirty {
                st.rel.saved_cursor = resume_cursor(&st);
            }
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

/// Retry outbox frames not yet sent THIS session (backpressure merely defers to the next tick;
/// the relay's Ack retires entries concurrently). An image reference still waiting for its chunks
/// is skipped: pump_reliable releases it. Returns true when the writer is gone.
pub(super) fn resend_outbox(st: &mut State, out_tx: &tokio::sync::mpsc::Sender<Message>) -> bool {
    for entry in st.outbox.iter_mut() {
        if entry.2 || st.rel.held.contains(&entry.0) {
            continue;
        }
        match writer_try_send(out_tx, Message::Text(entry.1.clone()), &mut st.writer_stalled_since) {
            WriterSend::Ok => entry.2 = true,
            WriterSend::Full => break,
            WriterSend::Closed => return true,
            WriterSend::Refused => {} // enqueue_stash_del-only outcome
        }
    }
    false
}

/// Read the clipboard and hand a new local clip to the writer. Returns true when the session
/// must reconnect (writer gone, or stalled past WRITER_STALL_TIMEOUT).
pub(super) fn poll_and_send(
    st: &mut State,
    clipboard: &Arc<dyn Clipboard>,
    off_thread: bool,
    read_tx: &ReadTx,
    history: &Option<History>,
    flags: &Option<Flags>,
    out_tx: &tokio::sync::mpsc::Sender<Message>,
) -> bool {
    // Whole poll on the session task. Off-thread backends spend only the cheap gate here; the read
    // returns through finish_read. The platform logs slow reads on its own.
    let t_poll = std::time::Instant::now();
    let frame = if off_thread {
        match poll_begin(st, clipboard.as_ref(), flags) {
            None => None,
            Some(sample) => match start_read(st, clipboard, sample, read_tx) {
                ReadStart::Started | ReadStart::Busy => None,
                ReadStart::Failed => {
                    let snap = clipboard.snapshot_scoped(sample.scope());
                    poll_finish(st, snap, None, sample, history, flags)
                }
            },
        }
    } else {
        poll_clipboard(st, clipboard.as_ref(), history, flags)
    };
    let ms = t_poll.elapsed().as_millis();
    if ms >= SLOW_STEP_MS {
        warn!(ms, broadcast = frame.is_some(), "slow clipboard poll");
    }
    send_local_frame(st, frame, out_tx)
}

/// Hand a new local clip frame to the writer. Returns true when the session must reconnect.
pub(super) fn send_local_frame(st: &mut State, frame: Option<String>, out_tx: &tokio::sync::mpsc::Sender<Message>) -> bool {
    let Some(frame) = frame else { return false };
    if st.outbox.back().is_some_and(|e| st.rel.held.contains(&e.0)) {
        // A chunked image: the reference goes out after its chunks. Start them now, on what is
        // left of this tick's budget, instead of waiting up to 250 ms for the next tick.
        return pump_clip_out(st, out_tx);
    }
    // try_send, NEVER .await (watchdog starvation rule). A Full queue is NOT automatically a
    // dead link — a big stash upload is LEGIT backpressure — so the frame stays unsent in the
    // outbox for the resend tick, and only a SUSTAINED stall breaks the session.
    match writer_try_send(out_tx, Message::Text(frame), &mut st.writer_stalled_since) {
        WriterSend::Ok => {
            if let Some(last) = st.outbox.back_mut() {
                last.2 = true;
            }
            false
        }
        WriterSend::Full => {
            let stalled = writer_stall_expired(st.writer_stalled_since, std::time::Instant::now());
            if stalled {
                warn!("writer stalled for >{WRITER_STALL_TIMEOUT:?}; reconnecting");
            }
            stalled
        }
        WriterSend::Closed => {
            warn!("writer gone; reconnecting");
            true
        }
        WriterSend::Refused => false, // enqueue_stash_del-only outcome; writer_try_send never yields it
    }
}

pub(super) async fn connect_retry(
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


pub(super) fn handle_server(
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
            on_devices(st, &list);
            if let Some(d) = devices {
                if let Ok(mut v) = d.lock() {
                    *v = list;
                }
            }
            if let Some(f) = flags {
                f.roster_fresh.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        ServerMsg::SyncBegin { base_cursor, features } => {
            on_sync_begin(st, &features);
            st.syncing = true;
            st.barrier_newest = None;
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
                st.rel.cur_cursor = c;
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
            land_barrier_newest(st, clip, flags);
            on_sync_complete(st, cursor);
        }
        ServerMsg::Ack { event_id, cursor } => {
            note_rx(st, cursor);
            st.last_cursor = st.last_cursor.max(cursor);
            // Relay confirmed delivery: retire the event from the resend journal (I-02).
            if let Some(pos) = st.outbox.iter().position(|(id, _, _)| *id == event_id) {
                st.outbox.remove(pos);
            }
        }
        ServerMsg::ReplayComplete => set_conn(flags, Conn::Synced),
        ServerMsg::Pong { head, .. } => note_head(st, head),
        ServerMsg::ClipGone { id } => on_clip_gone(st, &id),
        ServerMsg::ClipBusy { id } => on_clip_busy(st, &id),
        ServerMsg::FetchDone { after, head, first } => on_fetch_done(st, after, head, first),
        ServerMsg::Error { message } => warn!("relay error: {message}"),
        ServerMsg::Event { cursor, event } => {
            note_rx(st, cursor);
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
