use super::*;
use crate::crypto::{self};
use crate::model::*;
use crate::platform::{ClipSnapshot, Clipboard, ReadScope, WriteOutcome};
use std::sync::Arc;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tracing::{debug, error, info, warn};

/// Build a clip-event from a Bundle and update engine state. Returns the wire frame.
pub(super) fn make_event(st: &mut State, bundle: &Bundle) -> Option<String> {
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

/// The flag values one poll reads under. ★ One sample per poll: the same values decide what the
/// backend may read (`scope`) and what `poll_finish` drops, so a setting toggled while a read is in
/// flight cannot send the result down the wrong path. `change` = the OS change count it saw.
#[derive(Debug, Clone, Copy)]
pub(super) struct PollSample {
    pub(super) change: i64,
    pub(super) paused: bool,
    pub(super) forward_uc: bool,
    pub(super) allow_image: bool,
}

impl PollSample {
    pub(super) fn scope(&self) -> ReadScope {
        // Paused content is dropped anyway, so it is never read (nor a UC item).
        ReadScope { remote: self.forward_uc && !self.paused, payload: !self.paused, image: self.allow_image }
    }
}

/// Synchronous poll: begin, read, finish on the calling task (tests, and backends that do not read
/// off-thread).
pub(super) fn poll_clipboard(
    st: &mut State,
    clip: &dyn Clipboard,
    history: &Option<History>,
    flags: &Option<Flags>,
) -> Option<String> {
    let sample = poll_begin(st, clip, flags)?;
    let snap = clip.snapshot_scoped(sample.scope());
    poll_finish(st, snap, None, sample, history, flags)
}

/// Cheap part of a poll: did the clipboard change, has the change settled, is it not already being
/// read? Returns the sample to read under, or None.
pub(super) fn poll_begin(st: &mut State, clip: &dyn Clipboard, flags: &Option<Flags>) -> Option<PollSample> {
    use std::sync::atomic::Ordering;
    // Cheap gate first: change_count() is a bare GetClipboardSequenceNumber /
    // NSPasteboard.changeCount — no OpenClipboard. Only take the full snapshot (which
    // on Windows opens the global clipboard and can back off for ~200ms under
    // contention) when something actually changed. Previously the full snapshot ran
    // every 250ms tick, opening the Windows clipboard 4x/sec; under contention its
    // backoff sleeps stalled this select loop and delayed incoming stash/clip frames.
    let os_change = clip.change_count();
    if os_change == st.last_change {
        st.pending_change = None;
        return None;
    }
    if st.read_for == Some(os_change) {
        return None; // an off-thread read of this very change is in flight
    }
    match &st.reread {
        Some(r) if r.change == os_change => {
            if std::time::Instant::now() < r.at {
                return None; // not answered last time; asked again a little later
            }
        }
        Some(_) => st.reread = None, // the user copied something else
        None => {}
    }
    // Let a new change settle before reading it: the copying app (or a tool rewriting the
    // clipboard right after it) may still be filling the board, and a read in that moment makes
    // it render data early, then gets discarded and repeated. Unread content stays safe from
    // remote writes meanwhile: their CAS is on last_change, which has not moved.
    if !st.clip_settle.is_zero() {
        match st.pending_change {
            Some((c, since)) if c == os_change => {
                if since.elapsed() < st.clip_settle {
                    return None;
                }
            }
            _ => {
                st.pending_change = Some((os_change, std::time::Instant::now()));
                return None;
            }
        }
    }
    // ★ One sample per poll. The same values decide whether macOS may read a Universal Clipboard
    // item (reading it opens the blocking "Connecting…" window) and whether it is dropped below.
    // Paused content is dropped anyway, so it is never read either. A poisoned lock = off.
    let paused = flag(flags, |f| f.paused.load(Ordering::Relaxed), false);
    let forward_uc = flag(flags, |f| f.filters.read().map(|x| x.forward_universal_clipboard).unwrap_or(false), false);
    let allow_image = flag(flags, |f| f.image_sync.load(Ordering::Relaxed), true);
    st.pending_change = None; // read (or failed): the next attempt settles again
    Some(PollSample { change: os_change, paused, forward_uc, allow_image })
}

/// A change the source app offered but did not deliver, waiting to be read again.
pub(super) struct Reread {
    pub(super) change: i64,
    /// Reads of this change that brought nothing.
    pub(super) failed: usize,
    pub(super) at: std::time::Instant,
}

/// Waits before reading an unanswered change again. After the last one it is given up.
/// ★ Measured 2026-12-08..23: 53 reads waited the 10 s provider timeout, got nil for a format the
/// board offered, and were consumed as "nothing syncable" — a copy lost without a trace.
pub(super) const REREAD_DELAYS: [std::time::Duration; 2] =
    [std::time::Duration::from_secs(1), std::time::Duration::from_secs(3)];

/// Concurrent off-thread reads. A read the source app never answers holds its thread for the
/// pasteboard's provider timeout (10 s, seen 63 s); a new copy must not queue behind it.
pub(super) const MAX_READS_IN_FLIGHT: usize = 3;

/// A finished off-thread read. `fp` = image_fp of the image, computed on the reader thread.
pub(super) struct ReadDone {
    pub(super) gen: u64,
    pub(super) sample: PollSample,
    pub(super) snap: ClipSnapshot,
    pub(super) fp: Option<String>,
}

pub(super) type ReadTx = tokio::sync::mpsc::UnboundedSender<ReadDone>;

pub(super) enum ReadStart {
    Started,
    /// MAX_READS_IN_FLIGHT reached: the next poll tries again.
    Busy,
    /// The thread could not be created: read on the caller instead.
    Failed,
}

/// Read the clipboard on its own thread; the result comes back on `tx` as a ReadDone. Only the
/// newest read counts (see finish_read). Pasteboard writes stay on the session: while a change is
/// unread, last_change has not moved, so a remote write's CAS fails without touching the board.
pub(super) fn start_read(st: &mut State, clip: &Arc<dyn Clipboard>, sample: PollSample, tx: &ReadTx) -> ReadStart {
    if st.reads_in_flight >= MAX_READS_IN_FLIGHT {
        debug!(in_flight = st.reads_in_flight, "clipboard read deferred: readers busy");
        return ReadStart::Busy;
    }
    let gen = st.read_gen + 1;
    let (cb, tx, scope) = (clip.clone(), tx.clone(), sample.scope());
    let spawned = std::thread::Builder::new().name("clipsync-read".into()).spawn(move || {
        let snap = cb.snapshot_scoped(scope);
        let fp = snap.image.as_deref().and_then(image_fp);
        let _ = tx.send(ReadDone { gen, sample, snap, fp });
    });
    match spawned {
        Ok(_) => {
            st.read_gen = gen;
            st.reads_in_flight += 1;
            st.read_for = Some(sample.change);
            ReadStart::Started
        }
        Err(e) => {
            warn!("clipboard reader thread not started: {e}");
            ReadStart::Failed
        }
    }
}

/// Take an off-thread result. An older read overtaken by a newer change is dropped: the newer read
/// covers the board as it is now.
pub(super) fn finish_read(st: &mut State, done: ReadDone, history: &Option<History>, flags: &Option<Flags>) -> Option<String> {
    st.reads_in_flight = st.reads_in_flight.saturating_sub(1);
    if done.gen != st.read_gen {
        debug!(gen = done.gen, newest = st.read_gen, "clipboard read overtaken by a newer change; dropped");
        return None;
    }
    st.read_for = None;
    poll_finish(st, done.snap, done.fp, done.sample, history, flags)
}

/// Everything after the read: consume the change, apply the filters, build and record the clip.
pub(super) fn poll_finish(
    st: &mut State,
    snap: ClipSnapshot,
    fp_hint: Option<String>,
    sample: PollSample,
    history: &Option<History>,
    flags: &Option<Flags>,
) -> Option<String> {
    let PollSample { paused, forward_uc, allow_image, .. } = sample;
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
    let failed = st.reread.take().filter(|r| r.change == snap.change_count).map_or(0, |r| r.failed);
    if snap.unanswered {
        // Same rule as a failed read: last_change stays, so the change is read again and a remote
        // write cannot land on it (CAS). Bounded, or a dead source app would be asked forever.
        if let Some(wait) = REREAD_DELAYS.get(failed) {
            warn!(attempt = failed + 1, "clipboard content offered but not delivered; reading again");
            st.reread = Some(Reread { change: snap.change_count, failed: failed + 1, at: std::time::Instant::now() + *wait });
            return None;
        }
        warn!(attempts = failed + 1, "clipboard content never delivered; this copy is not synced");
        if let Some(f) = flags {
            f.unread_copy_at.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
        }
        ui_changed().notify_one();
    } else if failed > 0 {
        info!(attempts = failed + 1, "clipboard content delivered on a later read");
    }
    st.last_change = snap.change_count;
    // We can see the clipboard now: whatever protection follows is earned by real content and
    // must not expire on the startup-unknown timer (concealed / UC / filtered copies included).
    st.unsynced_from_unknown_since = 0;
    if paused {
        // Content copied WHILE paused must also be protected after unpause (I-12b): mark
        // it unsynced-local so the next remote event goes history-only instead of
        // clobbering what the user copied during the pause.
        st.clipboard_local_unsynced = true;
        st.unsynced_seen_at = 0; // ★ a pause-era copy stays protected until the next local copy
        debug!(change = snap.change_count, "clipboard change ignored: sync paused");
        return None; // sync paused
    }
    // Any user clipboard change is provisionally "unsynced local content" that remote clips
    // must NOT overwrite — cleared below only when we successfully broadcast it or recognize
    // it as our own write. This sticky flag outlives the 3s grace and covers every early-
    // return path (sensitive / oversized / un-canonicalizable / unreadable) that the grace
    // window missed, which is what let the hijack through.
    st.clipboard_local_unsynced = true;
    st.unsynced_seen_at = now_ms(); // the protection holds LOCAL_UNSYNCED_PROTECT_MS, see expire_protection
    if snap.concealed || snap.transient {
        debug!("skip sensitive clipboard content");
        return None;
    }
    // ★ Decided by the sample that withheld the payload, not by a second read of the setting:
    // a toggle (or a poisoned lock) in between must not send it to the "nothing syncable" path.
    if snap.remote && !forward_uc {
        debug!("skip Universal Clipboard item: forwarding off");
        return None;
    }
    // ★ Same path as concealed content, on purpose (see filters.rs).
    if let Some(reason) = flags.as_ref().and_then(|f| f.filters.read().ok().and_then(|x| x.check(&snap))) {
        debug!(reason, source_app = ?snap.source_app, "skip filtered clipboard content");
        return None;
    }

    // Captured before the bundle build consumes the snapshot. Only the guard-miss diagnostic
    // reads it: RTF rides along with text we write ourselves, so "did this snapshot carry RTF"
    // is one of the few content-shaped differences that could explain an origin-dependent echo
    // rate. Cheap enough to take unconditionally; a bool is not worth a second read path.
    let had_rtf = snap.rtf.is_some();
    let mut chunked = false;
    // image takes precedence (a copied image often also carries a tiny text rep)
    let (bundle, fp, hist) = if let (true, Some(png)) = (allow_image, snap.image) {
        if png.len() > MAX_IMAGE_BYTES {
            warn!("skip oversized image ({} bytes)", png.len());
            return None;
        }
        // Canonical PIXEL fingerprint, not the raw-PNG-byte hash: a remote image we
        // wrote comes back re-encoded (CF_DIB -> PNG) with different bytes, so a byte
        // hash never matches and the clip is re-broadcast forever. See image_fp.
        let h = fp_hint.or_else(|| image_fp(&png)).unwrap_or_else(|| bundle_hash_bytes(&png));
        // ★ Before the chunks are queued: a bounce-back must not upload an image no event will
        // reference (measured 2026-12-08..23: 63 of 533 chunk sets, 42 MB).
        if own_write(st, snap.our_marker, &h) {
            return None;
        }
        // Large image + a protocol-2 room: stream it as clip chunks and send a reference, so no
        // single frame can outlast the relay's ping period on a slow link (P4).
        let bundle = match want_clip_chunks(st, png.len()).then(|| queue_clip_chunks(st, &png)).flatten() {
            Some(r) => {
                info!(id = %r.id, chunks = r.total, bytes = png.len(), "image queued as clip chunks");
                chunked = true;
                Bundle::image_ref(&r, now_ms())
            }
            None => Bundle::image_png(&png, now_ms()),
        };
        (
            bundle,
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

    if !bundle.is_image() && own_write(st, snap.our_marker, &fp) {
        return None; // images were checked above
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
    if chunked {
        if let Some(id) = st.outbox.back().map(|e| e.0.clone()) {
            hold_until_chunks_sent(st, &id);
        }
    }
    st.last_local_copy_at = now_ms(); // protect clipboard from remote overwrites for a grace window
    st.clipboard_local_unsynced = false; // successfully broadcast -> the local content is now synced
    st.set_current(&fp); // the clipboard now holds this; a bounce-back must not re-broadcast
    push_history(history, hist, current_cap(flags), current_retention_days(flags));
    info!("broadcast local clip (seq={})", st.seq);
    if bundle.is_image() {
        // Diagnostic: 135 of 470 images went out again within 60 s, mostly 5-14 s later, just past
        // the bounce-back window. The fields say who put the same picture back. Decides nothing.
        let now = now_ms();
        if let Some((_, at)) = st.last_image_sent.as_ref().filter(|(f, at)| *f == fp && now.saturating_sub(*at) < 60_000) {
            info!(gap_ms = now - at, change = snap.change_count, marker = snap.our_marker.is_some(), source_app = ?snap.source_app, "same image broadcast again");
        }
        st.last_image_sent = Some((fp, now));
    }
    Some(frame)
}

/// Loop guard: the clipboard shows content we wrote or just handled. True = do not broadcast.
fn own_write(st: &mut State, marker: Option<[u8; 16]>, fp: &str) -> bool {
    if !st.is_own_write(marker, fp) {
        return false;
    }
    st.clipboard_local_unsynced = false; // our own write = synced remote content, not unsynced local
    st.set_current(fp); // the clipboard shows a clip we already handled
    debug!("loop-guard: own write / bounce-back, not broadcasting");
    true
}
/// Whether apply_event actually AEAD-authenticated the event. Cursor/dedup bookkeeping may
/// advance ONLY on Authenticated — the early-skip paths (paused / self-origin / duplicate)
/// return Ok WITHOUT decrypting, so a bare `Ok` is not proof of authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ApplyOutcome {
    /// AEAD-verified and consumed (applied to the live clipboard, or recorded history-only).
    Authenticated,
    /// Skipped BEFORE decryption (paused / self-origin / already-seen duplicate).
    Skipped,
}

pub(super) fn apply_event(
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
        note_epoch(flags, ev.epoch, st.epoch);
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
    let mut bundle = Bundle::from_plaintext_bytes(&pt)?;
    // A chunked image: the event carries a reference, the bytes arrive as clip chunks. Until
    // they are all in, park the event — authenticated (the cursor commits) but NOT yet seen, so
    // completing it later runs this whole path, LWW included, on the real image.
    if let Some(r) = bundle.image_ref_of() {
        match take_ready(st, &r)? {
            Some(png) => bundle = Bundle::image_png(&png, bundle.created_ms),
            None => {
                park(st, &r, ev.clone());
                return Ok(ApplyOutcome::Authenticated);
            }
        }
    }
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

    // history-only (don't touch the live clipboard) when the user just copied (grace),
    // we're replaying a reconnect snapshot (syncing), we hold unbroadcast local content,
    // or the clipboard already shows this exact content (already_current).
    let in_grace = in_grace(st);
    expire_protection(st);
    let history_only = in_grace || st.syncing || st.clipboard_local_unsynced || already_current || lww_loser;
    // ★ The newest snapshot clip that lost ONLY to the reconnect barrier may still land at
    // SyncComplete if nothing local happened meanwhile (user decision 2026-11-02, I-08).
    let barrier_candidate = st.syncing && !(in_grace || st.clipboard_local_unsynced || already_current || lww_loser);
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
            push_history(history, HistoryItem { ts_ms: now_ms(), origin: ev.origin.clone(), from_self: false, text: None, image: Some(png.clone()), pinned: false, rtf: None, fp: Some(fp.clone()) }, current_cap(flags), current_retention_days(flags));
            // respect the image-sync toggle on inbound too (was outbound-only): don't write
            // a remote image to the live clipboard when image sync is off.
            let img_off = !flag(flags, |f| f.image_sync.load(std::sync::atomic::Ordering::Relaxed), true);
            if barrier_candidate && !img_off {
                st.barrier_newest = Some(BarrierNewest { key: incoming, origin: ev.origin.clone(), fp: fp.clone(), text: None, rtf: None, png: Some(png.clone()) });
            }
            if history_only || img_off {
                debug!(from = %ev.origin, "remote image -> history only (grace/sync-barrier/image-off)");
            } else {
                write_live(st, clip, &ev.origin, &fp, Live::Image(&png));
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
        push_history(history, HistoryItem { ts_ms: now_ms(), origin: ev.origin.clone(), from_self: false, text: Some(text.to_string()), image: None, pinned: false, rtf: rtf.map(|s| s.to_string()), fp: Some(fp.clone()) }, current_cap(flags), current_retention_days(flags));
        if barrier_candidate {
            st.barrier_newest = Some(BarrierNewest { key: incoming, origin: ev.origin.clone(), fp: fp.clone(), text: Some(text.to_string()), rtf: rtf.map(|s| s.to_string()), png: None });
        }
        if history_only {
            debug!(from = %ev.origin, bytes = text.len(), "remote text -> history only (grace/sync-barrier)");
        } else {
            write_live(st, clip, &ev.origin, &fp, Live::Text(text, rtf));
        }
    }
    Ok(ApplyOutcome::Authenticated)
}

/// Grace window: the user copied something locally within LOCAL_COPY_PROTECT_MS, so a remote clip
/// must not replace it ("clipboard theft"); it still lands in history.
/// A clipboard poll or write at least this slow is logged (sizes and timings only).
pub(super) const SLOW_STEP_MS: u128 = 100;
/// How long a new clipboard change must stay unchanged before it is read (see poll_begin). An app
/// writes all its types right after clearing the board, so a short wait covers it. 200 ms (v0.10.3)
/// merged nothing in the measured data (third-party rewrites came 1.0 s and 1.8 s later) and added
/// 200 ms to every copy.
pub(super) const CLIP_SETTLE: std::time::Duration = std::time::Duration::from_millis(50);
const LOCAL_COPY_PROTECT_MS: u64 = 3_000;
fn in_grace(st: &State) -> bool {
    st.last_local_copy_at > 0 && now_ms().saturating_sub(st.last_local_copy_at) < LOCAL_COPY_PROTECT_MS
}

/// ★ Protection of local content that was never broadcast is TIME-BOUNDED (user decision
/// 2026-11-02, I-12): content we saw (the clipboard at startup, a password, a filtered copy, an
/// unsupported format) holds LOCAL_UNSYNCED_PROTECT_MS, an unreadable clipboard
/// STARTUP_UNKNOWN_PROTECT_MS. The sticky version kept every remote clip off the clipboard until
/// the user copied something syncable — measured 2026-11-02 on the Mac Studio: 44 minutes, 26
/// remote clips history-only. A pause-era copy (both clocks 0) stays protected (I-12b).
pub(super) const LOCAL_UNSYNCED_PROTECT_MS: u64 = 60_000;
pub(super) const STARTUP_UNKNOWN_PROTECT_MS: u64 = 20_000;
pub(super) fn expire_protection(st: &mut State) {
    if !st.clipboard_local_unsynced {
        return;
    }
    let now = now_ms();
    if st.unsynced_from_unknown_since > 0 {
        if now.saturating_sub(st.unsynced_from_unknown_since) > STARTUP_UNKNOWN_PROTECT_MS {
            info!("startup clipboard-unknown protection expired; remote clips may apply again");
            st.clipboard_local_unsynced = false;
            st.unsynced_from_unknown_since = 0;
        }
    } else if st.unsynced_seen_at > 0 && now.saturating_sub(st.unsynced_seen_at) > LOCAL_UNSYNCED_PROTECT_MS {
        info!("local-content protection expired; remote clips may apply again");
        st.clipboard_local_unsynced = false;
        st.unsynced_seen_at = 0;
    }
}

pub(super) enum Live<'a> {
    Text(&'a str, Option<&'a str>),
    Image(&'a [u8]),
}

/// Put remote content on the live clipboard (CAS on last_change) and record it for the loop guard.
fn write_live(st: &mut State, clip: &dyn Clipboard, origin: &str, fp: &str, what: Live<'_>) -> bool {
    let token = crypto::random_bytes::<16>();
    let t_write = std::time::Instant::now();
    let (outcome, kind, bytes) = match what {
        Live::Image(png) => (clip.write_image(png, token, st.last_change), "image", png.len()),
        Live::Text(t, rtf) => (clip.write_rich(t, rtf, token, st.last_change), "text", t.len()),
    };
    let ms = t_write.elapsed().as_millis();
    if ms >= SLOW_STEP_MS {
        warn!(ms, kind, bytes, "slow clipboard write");
    }
    match outcome {
        WriteOutcome::Written(seq) => {
            st.record_write(token, fp.to_string()); // marker fast-path
            st.last_change = seq; // exact post-write seq (no racy re-read TOCTOU)
            st.clipboard_local_unsynced = false;
            st.set_current(fp);
            if kind == "image" {
                info!(from = %origin, "applied remote image clip");
            } else {
                info!(from = %origin, bytes, "applied remote text clip");
            }
            true
        }
        WriteOutcome::Abandoned => {
            // A user copy, or a second instance sharing this OS clipboard applying the same clip,
            // changed it under us. Track this content as current so its bounce-back is not
            // re-broadcast — the cross-instance fix — while the next poll re-derives the actual
            // clipboard state if it was a user copy.
            st.set_current(fp);
            debug!(from = %origin, "{kind} write abandoned (clipboard changed under us); kept in history");
            false
        }
        WriteOutcome::Failed => {
            // The clipboard was NOT updated — do NOT claim this as current, or a later legitimate
            // re-apply of the same content would be wrongly skipped.
            debug!(from = %origin, "{kind} write failed; kept in history");
            false
        }
    }
}

/// The newest clip a reconnect snapshot delivered history-only only because of the barrier.
pub(super) struct BarrierNewest {
    pub(super) key: ((u64, u32), [u8; 16]),
    pub(super) origin: String,
    pub(super) fp: String,
    pub(super) text: Option<String>,
    pub(super) rtf: Option<String>,
    pub(super) png: Option<Vec<u8>>,
}

/// ★ At SyncComplete: put the newest clip missed while offline on the clipboard — but only if it
/// is still the LWW winner (nothing newer, our own broadcasts included, has been applied), the
/// clipboard has not changed since we last saw it, and no local content is protected. Otherwise
/// it stays in history (the clipboard-hijack rule, I-08, is about exactly those cases).
pub(super) fn land_barrier_newest(st: &mut State, clip: &dyn Clipboard, flags: &Option<Flags>) {
    let Some(c) = st.barrier_newest.take() else { return };
    if st.last_applied != Some(c.key) {
        debug!("reconnect: newest missed clip superseded; history only");
        return;
    }
    expire_protection(st);
    let paused = flag(flags, |f| f.paused.load(std::sync::atomic::Ordering::Relaxed), false);
    if paused || in_grace(st) || st.clipboard_local_unsynced || clip.change_count() != st.last_change || st.is_current(&c.fp) {
        debug!(paused, unsynced = st.clipboard_local_unsynced, "reconnect: local content wins; newest missed clip stays history only");
        return;
    }
    info!(from = %c.origin, "reconnect: landing the newest clip missed while offline");
    match (&c.text, &c.png) {
        (Some(t), _) => {
            write_live(st, clip, &c.origin, &c.fp, Live::Text(t, c.rtf.as_deref()));
        }
        (None, Some(png)) => {
            write_live(st, clip, &c.origin, &c.fp, Live::Image(png));
        }
        (None, None) => {}
    }
}

/// ★ The clipboard as it was when Clipsync started goes into history (so the time-bounded startup
/// protection can never lose it), unless it is concealed / transient / UC / filtered / unusable,
/// or already in history (the usual case — it was recorded before the restart; order untouched).
pub(super) fn record_startup_clip(st: &State, snap: &crate::platform::ClipSnapshot, history: &Option<History>, flags: &Option<Flags>) {
    if !snap.read_ok || snap.concealed || snap.transient || snap.remote {
        return;
    }
    let filtered = flags.as_ref().is_some_and(|f| match f.filters.read() {
        Ok(x) => x.check(snap).is_some(),
        Err(_) => true, // cannot tell -> treat as filtered
    });
    if filtered {
        return;
    }
    let allow_image = flag(flags, |f| f.image_sync.load(std::sync::atomic::Ordering::Relaxed), true);
    let item = if let (true, Some(png)) = (allow_image, &snap.image) {
        if png.len() > MAX_IMAGE_BYTES {
            return;
        }
        let h = image_fp(png).unwrap_or_else(|| bundle_hash_bytes(png));
        HistoryItem { ts_ms: now_ms(), origin: st.device_hex.clone(), from_self: true, text: None, image: Some(png.clone()), pinned: false, rtf: None, fp: Some(h) }
    } else if let Some(t) = &snap.text {
        let Ok(lf) = canonicalize_text(t) else { return };
        if lf.is_empty() || lf.len() > MAX_TEXT_BYTES {
            return;
        }
        let h = bundle_hash(&lf);
        HistoryItem { ts_ms: now_ms(), origin: st.device_hex.clone(), from_self: true, text: Some(lf), image: None, pinned: false, rtf: snap.rtf.clone().filter(|r| r.len() <= MAX_RTF_BYTES), fp: Some(h) }
    } else {
        return;
    };
    let known = history.as_ref().map(|h| h.lock().map(|v| v.iter().any(|e| e.fp == item.fp)).unwrap_or(true)).unwrap_or(true);
    if !known {
        push_history(history, item, current_cap(flags), current_retention_days(flags));
    }
}
