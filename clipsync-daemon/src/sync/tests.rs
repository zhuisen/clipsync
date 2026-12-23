#![allow(unused_imports)]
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
        pending_change: None,
        clip_settle: Duration::ZERO,
        read_gen: 0,
        read_for: None,
        reads_in_flight: 0,
        reread: None,
        last_image_sent: None,
        current_content_fp: None,
        incoming_chunks: HashMap::new(),
        completed_chunk_ids: HashMap::new(),
        chunk_repairs: HashMap::new(),
        hlc_watermark: HashMap::new(),
        wm_dirty: false,
        wm_ticks: 0,
        outbox: VecDeque::new(),
        pending_stash_del: VecDeque::new(),
        rel: Reliable::default(),
        writer_stalled_since: None,
        barrier_base_cursor: 0,
        barrier_had_rejections: false,
        pending_barrier: Vec::new(),
        barrier_newest: None,
        unsynced_seen_at: 0,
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
    push_history(&h, hitem(Some("fp-a"), Some("hello"), None), 200, 0);
    // same fp, different byte representation -> dedup (move to top, not duplicate)
    push_history(&h, hitem(Some("fp-a"), Some("hello again"), None), 200, 0);
    assert_eq!(h.as_ref().unwrap().lock().unwrap().len(), 1, "same fp must dedup regardless of bytes");
    // different fp but identical ts_ms -> both kept (ts collision must not merge items)
    push_history(&h, hitem(Some("fp-b"), Some("other"), None), 200, 0);
    assert_eq!(h.as_ref().unwrap().lock().unwrap().len(), 2, "same ts_ms but different fp must NOT merge");
    // pre-fp legacy row + new fp row with identical text -> byte-path still dedups
    // (the legacy row is replaced by the new fp row; total stays 3: fp-a, fp-b, fp-c)
    push_history(&h, hitem(None, Some("legacy"), None), 200, 0);
    push_history(&h, hitem(Some("fp-c"), Some("legacy"), None), 200, 0);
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
    save_history_json_for_tests(&p, &[hitem(Some("fp-x"), Some("t"), None), hitem(None, Some("old"), None)]);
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
        key_sink: None,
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
    assert!(initial_unsynced(&clip).protect);
    let gk = [8u8; 32];
    let mut st = test_state(gk, [2u8; 16]);
    st.clipboard_local_unsynced = initial_unsynced(&clip).protect;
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
    assert!(!initial_unsynced(&clip).protect);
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
    assert!(initial_unsynced(&clip).protect, "unknown startup state must mean protected");
    let gk = [8u8; 32];
    let mut st = test_state(gk, [2u8; 16]);
    st.clipboard_local_unsynced = initial_unsynced(&clip).protect;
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
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(true /*paused*/, true, 200, 0)));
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

/// An unreadable clipboard at startup protects only TEMPORARILY: on Android a backgrounded app
/// may never read at all, and a permanent flag would file every remote clip history-only.
#[test]
fn startup_unknown_clipboard_protection_expires() {
    use crate::platform::mock::MockClipboard;
    let gk = [9u8; 32];
    let clip = MockClipboard::new();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let mut st = test_state(gk, [2u8; 16]);
    st.clipboard_local_unsynced = true;
    st.unsynced_from_unknown_since = now_ms() - 21_000; // unreadable since startup, window elapsed
    let mut sender = test_state(gk, [1u8; 16]);
    apply_event(&mut st, &clip, &history, &None, clip_event(&mut sender, "remote")).unwrap();
    assert_eq!(clip.current().as_deref(), Some("remote"), "expired unknown protection lets it land");
}

/// ★ Protection earned by content we SAW never expires on the startup-unknown timer — also when
/// that content is concealed / UC / filtered and startup had failed to read (review 2026-11-02).
#[test]
fn observed_local_content_protection_does_not_expire_on_a_timer() {
    use crate::platform::mock::MockClipboard;
    let gk = [9u8; 32];
    let clip = MockClipboard::new();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let mut st = test_state(gk, [2u8; 16]);
    st.clipboard_local_unsynced = true;
    st.unsynced_from_unknown_since = now_ms() - 60_000; // startup could not read, long ago
    clip.user_copy("hunter2", true, false); // then the user copies a password
    assert!(poll_clipboard(&mut st, &clip, &history, &None).is_none());
    assert_eq!(st.unsynced_from_unknown_since, 0, "seen content ends the unknown clock");
    let mut sender = test_state(gk, [1u8; 16]);
    apply_event(&mut st, &clip, &history, &None, clip_event(&mut sender, "remote")).unwrap();
    assert_eq!(clip.current().as_deref(), Some("hunter2"), "the password must not be overwritten");
}

/// An unreadable startup does not consume the change: the first poll re-reads the clipboard.
#[test]
fn unreadable_startup_rereads_on_the_first_poll() {
    use crate::platform::mock::MockClipboard;
    let clip = MockClipboard::new();
    clip.user_copy("there before startup", false, false);
    clip.set_read_fail(true);
    let s = initial_unsynced(&clip);
    assert!(s.protect && !s.read_ok);
    assert_eq!(s.last_change, UNKNOWN_CHANGE);
    clip.set_read_fail(false);
    let mut st = test_state([9u8; 32], [1u8; 16]);
    st.last_change = s.last_change;
    st.clipboard_local_unsynced = s.protect;
    st.unsynced_from_unknown_since = now_ms();
    let _ = poll_clipboard(&mut st, &clip, &None, &None);
    assert_eq!(st.last_change, clip.change_count(), "the content was read");
    assert_eq!(st.unsynced_from_unknown_since, 0, "unknown resolved by observation");
    // a readable startup takes last_change from the same snapshot
    let r = initial_unsynced(&clip);
    assert!(r.read_ok && r.last_change == clip.change_count());
}

// A far-future HLC wall (fast or malicious clock) authenticates fine — the AEAD covers
// whatever timestamp the sender claims — but it must NOT merge into our clock state: the
// event lands history-only and our HLC ceiling / watermark / last_applied stay untouched,
// so one poisoned wall can't degrade every later ordering decision to logical-only.
#[test]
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
    push_history(&h, hitem(Some("fp-1"), None, Some(big())), 200, 0); // 1024 total
    let mut pinned = hitem(Some("fp-2"), None, Some(big()));
    pinned.pinned = true;
    push_history(&h, pinned, 200, 0); // 2048 total — at the cap, nothing evicted
    push_history(&h, hitem(Some("fp-3"), None, Some(big())), 200, 0); // 3072 > 2048 -> evict fp-1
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
    let go = include_str!("../../../clipsync-relay/main.go");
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
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, 0)));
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
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, 0)));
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
    // every production file of the engine; the tests live in their own file, so no split needed
    let prod = [
        include_str!("mod.rs"), include_str!("session.rs"), include_str!("clipboard_io.rs"),
        include_str!("stash.rs"), include_str!("upload.rs"), include_str!("history.rs"),
        include_str!("watermark.rs"), include_str!("transport.rs"),
    ].concat();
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
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, 0)));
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

// ---------- protocol 2: gap detection / fetch / clip chunks ----------

fn ev_frame(cursor: u64, ev: &ClipEvent) -> String {
    format!(r#"{{"type":"event","cursor":{cursor},"event":{}}}"#, serde_json::to_string(ev).unwrap())
}

/// A receiver past a clean barrier at cursor `base` on a protocol-2 relay.
fn reliable_recv(gk: [u8; 32], base: u64) -> (State, crate::platform::mock::MockClipboard, Option<History>) {
    let mut st = test_state(gk, [2u8; 16]);
    let clip = crate::platform::mock::MockClipboard::new();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let begin = format!(r#"{{"type":"sync_begin","base_cursor":{base},"features":["fetch","clip_chunk"]}}"#);
    handle_server(&begin, &mut st, &clip, &history, &None, &None, &None).unwrap();
    handle_server(&format!(r#"{{"type":"sync_complete","cursor":{base}}}"#), &mut st, &clip, &history, &None, &None, &None).unwrap();
    (st, clip, history)
}

/// ★ The lossy fanout is only safe because a jump in cursors is noticed and fetched.
#[test]
fn gap_triggers_fetch() {
    let gk = [11u8; 32];
    let mut sender = test_state(gk, [1u8; 16]);
    let (mut st, clip, history) = reliable_recv(gk, 10);
    handle_server(&ev_frame(11, &clip_event(&mut sender, "a")), &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.rel.fetch_after, None, "consecutive cursors are no gap");
    handle_server(&ev_frame(14, &clip_event(&mut sender, "d")), &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.rel.fetch_after, Some(11), "12 and 13 were dropped: fetch everything after 11");

    // an older relay without `fetch` gets no fetch frames it cannot parse
    let mut old = test_state(gk, [3u8; 16]);
    handle_server(r#"{"type":"sync_begin","base_cursor":10}"#, &mut old, &clip, &history, &None, &None, &None).unwrap();
    handle_server(r#"{"type":"sync_complete","cursor":10}"#, &mut old, &clip, &history, &None, &None, &None).unwrap();
    handle_server(&ev_frame(14, &clip_event(&mut sender, "e")), &mut old, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(old.rel.fetch_after, None);
}

/// A pong whose head is past what we have = the LAST event was dropped (no later cursor shows it).
#[test]
fn pong_head_past_rx_high_fetches() {
    let (mut st, clip, history) = reliable_recv([12u8; 32], 20);
    handle_server(r#"{"type":"pong","t":1,"head":20}"#, &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.rel.fetch_after, None);
    handle_server(r#"{"type":"pong","t":2,"head":21}"#, &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.rel.fetch_after, Some(20));
}

/// ★ An event rejected for its epoch (after a key rotation) is still a cursor we have SEEN; if it
/// did not count, the client would fetch it again forever.
#[test]
fn epoch_mismatch_advances_rx_high() {
    let gk = [13u8; 32];
    let mut sender = test_state(gk, [1u8; 16]);
    sender.epoch = 7;
    let (mut st, clip, history) = reliable_recv(gk, 30);
    handle_server(&ev_frame(31, &clip_event(&mut sender, "other epoch")), &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.rel.rx_high, 31);
    assert_eq!(st.last_cursor, 30, "a rejected event still does not commit the cursor (I-03)");
    let mut good = test_state(gk, [4u8; 16]);
    handle_server(&ev_frame(32, &clip_event(&mut good, "next")), &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.rel.fetch_after, None, "31 was seen: no gap, no fetch");
}

fn chunked_image(sender: &mut State, png: &[u8]) -> (ClipEvent, Vec<Vec<u8>>) {
    let r = queue_clip_chunks(sender, png).unwrap();
    let frames: Vec<Vec<u8>> = sender.rel.clip_out.drain(..).filter_map(|o| match o {
        ClipOut::Chunk(f) => Some(f),
        ClipOut::Release(_) => None,
    }).collect();
    let json = make_event(sender, &Bundle::image_ref(&r, 1)).unwrap();
    match serde_json::from_str::<ClientMsg>(&json).unwrap() {
        ClientMsg::Event { event } => (event, frames),
        _ => panic!("expected ClientMsg::Event"),
    }
}

fn noisy_png(w: u32, h: u32) -> Vec<u8> {
    let mut img = image::RgbImage::new(w, h);
    let mut x: u32 = 12345;
    for p in img.pixels_mut() {
        x = x.wrapping_mul(1103515245).wrapping_add(12345);
        *p = image::Rgb([(x >> 16) as u8, (x >> 8) as u8, x as u8]);
    }
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img).write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
    out
}

/// A reference event waits for its chunks, in either arrival order, then applies like any image.
#[test]
fn ref_event_waits_for_chunks() {
    let gk = [14u8; 32];
    let mut sender = test_state(gk, [1u8; 16]);
    let png = noisy_png(400, 300);
    assert!(png.len() > CLIP_CHUNK_THRESHOLD, "fixture must be big enough to chunk ({} bytes)", png.len());
    let (ev, frames) = chunked_image(&mut sender, &png);
    assert!(frames.len() >= 2);

    let (mut st, clip, history) = reliable_recv(gk, 1);
    handle_server(&ev_frame(2, &ev), &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.last_cursor, 2, "the reference authenticated: its cursor commits");
    assert!(history.as_ref().unwrap().lock().unwrap().is_empty(), "nothing to show before the bytes arrive");
    assert_eq!(st.rel.parked.len(), 1);
    for f in &frames {
        accept_clip_chunk(&mut st, &clip, &history, &None, f);
    }
    assert!(st.rel.parked.is_empty());
    assert_eq!(clip.current_image().as_deref(), Some(png.as_slice()), "the completed image reaches the clipboard");
    assert_eq!(history.as_ref().unwrap().lock().unwrap().len(), 1);

    // chunks first, reference second
    let png2 = noisy_png(420, 300);
    let (ev2, frames2) = chunked_image(&mut sender, &png2);
    for f in &frames2 {
        accept_clip_chunk(&mut st, &clip, &history, &None, f);
    }
    handle_server(&ev_frame(3, &ev2), &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(clip.current_image().as_deref(), Some(png2.as_slice()));
}

/// A reference replayed inside the join barrier stays history-only when its chunks complete
/// later (I-08), and asks the relay for them at once (they are never pushed on join).
#[test]
fn ref_in_barrier_completes_history_only() {
    let gk = [15u8; 32];
    let mut sender = test_state(gk, [1u8; 16]);
    let png = noisy_png(400, 300);
    let (ev, frames) = chunked_image(&mut sender, &png);
    let mut st = test_state(gk, [2u8; 16]);
    let clip = crate::platform::mock::MockClipboard::new();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    handle_server(r#"{"type":"sync_begin","base_cursor":5,"features":["fetch","clip_chunk"]}"#, &mut st, &clip, &history, &None, &None, &None).unwrap();
    handle_server(&ev_frame(5, &ev), &mut st, &clip, &history, &None, &None, &None).unwrap();
    handle_server(r#"{"type":"sync_complete","cursor":5}"#, &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.rel.parked.values().next().map(|p| p.since), Some(0), "parked in a barrier: clip_fetch on the next tick");
    for f in &frames {
        accept_clip_chunk(&mut st, &clip, &history, &None, f);
    }
    assert_eq!(clip.current_image(), None, "a snapshot image never reaches the live clipboard");
    assert_eq!(history.as_ref().unwrap().lock().unwrap().len(), 1, "but it lands in history");
}

/// A room with any pre-v0.10 device keeps sending images inline: that device could not resolve
/// a reference. So does a relay without clip_chunk.
#[test]
fn legacy_peer_forces_single_frame_image() {
    let (mut st, _clip, _h) = reliable_recv([16u8; 32], 1);
    let big = CLIP_CHUNK_THRESHOLD + 1;
    let peer = |id: &str, proto: u8| DeviceInfo { device_id: id.into(), label: id.into(), online: true, last_seen: 1, proto };
    let me = st.device_hex.clone();
    on_devices(&mut st, &[peer(&me, 0), peer("new", 2)]);
    assert!(want_clip_chunks(&st, big));
    assert!(!want_clip_chunks(&st, CLIP_CHUNK_THRESHOLD), "small images stay inline");
    on_devices(&mut st, &[peer("new", 2), peer("old", 0)]);
    assert!(!want_clip_chunks(&st, big), "an old peer in the roster forces inline images");
    on_devices(&mut st, &[peer("new", 2)]);
    st.rel.relay_clip_chunk = false;
    assert!(!want_clip_chunks(&st, big), "an old relay forces inline images");
}

/// A tampered or mismatched reassembly is rejected, never applied.
#[test]
fn ref_hash_mismatch_is_rejected() {
    let gk = [17u8; 32];
    let mut sender = test_state(gk, [1u8; 16]);
    let png = noisy_png(400, 300);
    let r = queue_clip_chunks(&mut sender, &png).unwrap();
    let mut st = test_state(gk, [2u8; 16]);
    st.rel.clip_ready.insert(r.id.clone(), (b"not the image".to_vec(), now_ms()));
    assert!(take_ready(&mut st, &r).is_err());
}

/// The relay cursor survives a restart, so the next hello asks only for what was missed.
#[test]
fn cursor_persists_with_the_watermark() {
    let dir = std::env::temp_dir().join(format!("clipsync-cursor-{}", now_ms()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("watermark.json");
    let gk = [18u8; 32];
    let cfg = test_cfg("me", 1, gk);
    let mut st = test_state(gk, [2u8; 16]);
    st.last_cursor = 1_234_567;
    assert!(save_watermark(&p, &st, &cfg));
    assert_eq!(load_cursor(&p, &cfg), 1_234_567);
    assert_eq!(load_cursor(&p, &test_cfg("me", 2, gk)), 0, "another epoch is another domain");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Time-based retention drops old unpinned items only; 0 days keeps everything.
#[test]
fn pinned_survives_retention() {
    let day = 24 * 60 * 60 * 1000u64;
    let now = 100 * day;
    let mut v = vec![
        HistoryItem { ts_ms: now - 10 * day, pinned: true, ..hitem(Some("old-pinned"), Some("a"), None) },
        HistoryItem { ts_ms: now - 10 * day, ..hitem(Some("old"), Some("b"), None) },
        HistoryItem { ts_ms: now - day / 2, ..hitem(Some("fresh"), Some("c"), None) },
    ];
    drop_expired(&mut v, 0, now);
    assert_eq!(v.len(), 3, "0 days = no time limit");
    drop_expired(&mut v, 7, now);
    let keys: Vec<_> = v.iter().map(|h| h.fp.clone().unwrap()).collect();
    assert_eq!(keys, vec!["old-pinned", "fresh"]);
}

/// ★ A filtered copy takes the concealed path: nothing broadcast, nothing in history, the change
/// consumed, and the content protected from a remote overwrite.
#[test]
fn filtered_equals_concealed_path() {
    let gk = [19u8; 32];
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, 0)));
    *flags.as_ref().unwrap().filters.write().unwrap() =
        crate::filters::Filters::new(&["com.agilebits.onepassword7".into()], &[], true, false).0;
    let cases: Vec<Box<dyn Fn(&crate::platform::mock::MockClipboard)>> = vec![
        Box::new(|c| c.user_copy("hunter2", true, false)), // the concealed baseline
        Box::new(|c| c.user_copy_from("from the password app", "com.agilebits.onepassword7")),
        Box::new(|c| c.universal_clipboard_copy("from my iPhone")),
        Box::new(|c| c.user_copy(&format!("{}{}", "-----BEGIN PRIVATE ", "KEY-----"), false, false)),
    ];
    for (i, copy) in cases.iter().enumerate() {
        let mut st = test_state(gk, [1u8; 16]);
        let clip = crate::platform::mock::MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        copy(&clip);
        assert!(poll_clipboard(&mut st, &clip, &history, &flags).is_none(), "case {i}: must not broadcast");
        assert!(history.as_ref().unwrap().lock().unwrap().is_empty(), "case {i}: must not enter history");
        assert_eq!(st.last_change, clip.change_count(), "case {i}: the change is consumed");
        assert!(st.clipboard_local_unsynced, "case {i}: protected from a remote overwrite");
    }
    // and a normal copy from another app still syncs
    let mut st = test_state(gk, [1u8; 16]);
    let clip = crate::platform::mock::MockClipboard::new();
    clip.user_copy_from("hello", "com.apple.Notes");
    assert!(poll_clipboard(&mut st, &clip, &None, &flags).is_some());
}

/// Universal Clipboard items sync when the user turns forwarding on.
#[test]
fn remote_item_not_broadcast_when_off() {
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, 0)));
    let clip = crate::platform::mock::MockClipboard::new();
    let mut st = test_state([20u8; 32], [1u8; 16]);
    clip.universal_clipboard_copy("from my iPhone");
    assert!(poll_clipboard(&mut st, &clip, &None, &flags).is_none());
    flags.as_ref().unwrap().filters.write().unwrap().forward_universal_clipboard = true;
    clip.universal_clipboard_copy("again from my iPhone");
    assert!(poll_clipboard(&mut st, &clip, &None, &flags).is_some());
}

// ---- review 2026-10-24: a cursor watermark only moves past what actually arrived ----

fn sent_texts(rx: &mut tokio::sync::mpsc::Receiver<Message>) -> Vec<String> {
    let mut v = Vec::new();
    while let Ok(m) = rx.try_recv() {
        if let Message::Text(t) = m {
            v.push(t.to_string());
        }
    }
    v
}

/// ★ Sending a fetch proves nothing (the reply can die with the link): rx_high and the resume
/// cursor stay put until fetch_done, and an unanswered fetch is asked again.
#[test]
fn fetch_counts_only_when_answered() {
    let (mut st, clip, history) = reliable_recv([21u8; 32], 20);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Message>(64);
    handle_server(r#"{"type":"pong","t":1,"head":23}"#, &mut st, &clip, &history, &None, &None, &None).unwrap();
    st.rel.last_fetch_ms = 0;
    assert!(!pump_reliable(&mut st, &tx));
    assert!(sent_texts(&mut rx).iter().any(|t| t.contains(r#""type":"fetch""#)));
    assert_eq!(st.rel.rx_high, 20, "a SENT fetch must not advance rx_high");
    assert_eq!(resume_cursor(&st), 20);
    // no answer within the timeout: asked again
    st.rel.fetch_inflight = Some((20, now_ms() - FETCH_REPLY_TIMEOUT_MS - 1));
    st.rel.last_fetch_ms = 0;
    pump_reliable(&mut st, &tx);
    assert!(sent_texts(&mut rx).iter().any(|t| t.contains(r#""after":20"#)), "an unanswered fetch is re-sent");
    handle_server(r#"{"type":"fetch_done","after":20,"head":23,"first":1}"#, &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.rel.rx_high, 23);
    assert_eq!(st.rel.fetch_inflight, None);
}

/// ★ A gap still being fetched holds back the cursor we persist and resume from, even though a
/// later event (or our own ack) already committed last_cursor past it.
#[test]
fn resume_cursor_stays_below_an_open_gap() {
    let gk = [22u8; 32];
    let mut sender = test_state(gk, [1u8; 16]);
    let (mut st, clip, history) = reliable_recv(gk, 10);
    handle_server(&ev_frame(13, &clip_event(&mut sender, "c")), &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.last_cursor, 13);
    assert_eq!(resume_cursor(&st), 10, "11 and 12 are not here yet: resume from 10");
    handle_server(&ev_frame(11, &clip_event(&mut sender, "a")), &mut st, &clip, &history, &None, &None, &None).unwrap();
    handle_server(&ev_frame(12, &clip_event(&mut sender, "b")), &mut st, &clip, &history, &None, &None, &None).unwrap();
    st.rel.fetch_inflight = st.rel.fetch_after.take().map(|a| (a, now_ms()));
    handle_server(r#"{"type":"fetch_done","after":10,"head":13,"first":1}"#, &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(resume_cursor(&st), 13);
}

/// ★ Live events that race the join barrier are not gap-checked one by one (and the buffer can
/// overflow), so any of them means one fetch after the base.
#[test]
fn live_events_during_barrier_trigger_a_fetch() {
    let gk = [23u8; 32];
    let mut sender = test_state(gk, [1u8; 16]);
    let mut st = test_state(gk, [2u8; 16]);
    let clip = crate::platform::mock::MockClipboard::new();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    handle_server(r#"{"type":"sync_begin","base_cursor":10,"features":["fetch","clip_chunk"]}"#, &mut st, &clip, &history, &None, &None, &None).unwrap();
    handle_server(&ev_frame(13, &clip_event(&mut sender, "live")), &mut st, &clip, &history, &None, &None, &None).unwrap();
    handle_server(r#"{"type":"sync_complete","cursor":10}"#, &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.rel.rx_high, 10, "rx_high starts at the base, not at the racing event");
    assert_eq!(st.rel.fetch_after, Some(10), "11 and 12 may have been dropped while we were in the barrier");
    assert!(resume_cursor(&st) <= 10);
}

/// ★ A parked image reference holds the resume cursor below itself: a restart before its chunks
/// arrive replays it instead of skipping it.
#[test]
fn parked_reference_holds_the_resume_cursor() {
    let gk = [24u8; 32];
    let mut sender = test_state(gk, [1u8; 16]);
    let png = noisy_png(400, 300);
    let (ev, frames) = chunked_image(&mut sender, &png);
    let (mut st, clip, history) = reliable_recv(gk, 1);
    handle_server(&ev_frame(2, &ev), &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.last_cursor, 2);
    assert_eq!(resume_cursor(&st), 1, "the parked reference at 2 is not resolved yet");
    for f in &frames {
        accept_clip_chunk(&mut st, &clip, &history, &None, f);
    }
    assert_eq!(resume_cursor(&st), 2);
}

/// ★ One clip_fetch outstanding at a time (the relay used to drop the rest silently, and a burst
/// trips its rate cut); a busy relay does not cost an attempt.
#[test]
fn one_clip_fetch_at_a_time() {
    let gk = [25u8; 32];
    let mut sender = test_state(gk, [1u8; 16]);
    let mut st = test_state(gk, [2u8; 16]);
    let clip = crate::platform::mock::MockClipboard::new();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    handle_server(r#"{"type":"sync_begin","base_cursor":5,"features":["fetch","clip_chunk"]}"#, &mut st, &clip, &history, &None, &None, &None).unwrap();
    let (ev1, _) = chunked_image(&mut sender, &noisy_png(400, 300));
    let (ev2, _) = chunked_image(&mut sender, &noisy_png(410, 300));
    handle_server(&ev_frame(4, &ev1), &mut st, &clip, &history, &None, &None, &None).unwrap();
    handle_server(&ev_frame(5, &ev2), &mut st, &clip, &history, &None, &None, &None).unwrap();
    handle_server(r#"{"type":"sync_complete","cursor":5}"#, &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.rel.parked.len(), 2);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Message>(64);
    pump_reliable(&mut st, &tx);
    pump_reliable(&mut st, &tx);
    let sent: Vec<String> = sent_texts(&mut rx).into_iter().filter(|t| t.contains("clip_fetch")).collect();
    assert_eq!(sent.len(), 1, "only one clip_fetch may be outstanding: {sent:?}");
    let id = st.rel.clip_fetch_inflight.clone().unwrap().0;
    handle_server(&format!(r#"{{"type":"clip_busy","id":"{id}"}}"#), &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(st.rel.parked[&id].fetches, 0, "a busy relay is not a failed attempt");
}

// ---- user report 2026-11-27: images arrive a minute late (text is fine) ----

/// Everything the writer got, in order: Ok(text) or Err(binary length).
fn sent_in_order(rx: &mut tokio::sync::mpsc::Receiver<Message>) -> Vec<Result<String, usize>> {
    let mut v = Vec::new();
    while let Ok(m) = rx.try_recv() {
        match m {
            Message::Text(t) => v.push(Ok(t.to_string())),
            Message::Binary(b) => v.push(Err(b.len())),
            _ => {}
        }
    }
    v
}

fn park_chunked(gk: [u8; 32], w: u32) -> (State, crate::platform::mock::MockClipboard, Option<History>, String, Vec<Vec<u8>>) {
    let mut sender = test_state(gk, [1u8; 16]);
    let (ev, frames) = chunked_image(&mut sender, &noisy_png(w, 400));
    let (mut st, clip, history) = reliable_recv(gk, 1);
    handle_server(&ev_frame(2, &ev), &mut st, &clip, &history, &None, &None, &None).unwrap();
    let id = st.rel.parked.keys().next().cloned().expect("parked");
    (st, clip, history, id, frames)
}

fn clip_fetches(st: &mut State) -> usize {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Message>(64);
    pump_reliable(st, &tx);
    sent_texts(&mut rx).into_iter().filter(|t| t.contains("clip_fetch")).count()
}

/// ★ The reference event leaves only after every chunk of its image, on reconnect too. Sent
/// first, it started the receiver's wait while the chunks still sat in our upload queue; on a
/// slow uplink the receiver's clip_fetch then found nothing at the relay and dropped the image.
#[test]
fn image_reference_is_sent_after_its_chunks() {
    let gk = [27u8; 32];
    let (mut st, clip, history) = reliable_recv(gk, 1);
    st.rel.peers_reliable = true;
    clip.user_copy_image(noisy_png(600, 400));
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Message>(64);
    let frame = poll_clipboard(&mut st, &clip, &history, &None);
    assert!(!send_local_frame(&mut st, frame, &tx));
    assert_eq!(st.outbox.len(), 1, "the event is in the outbox (acked delivery)");
    assert!(sent_in_order(&mut rx).is_empty(), "nothing may leave before the chunks (no tick budget yet)");
    for e in st.outbox.iter_mut() {
        e.2 = false; // a reconnect makes every unacked event eligible again
    }
    assert!(!resend_outbox(&mut st, &tx));
    assert!(sent_in_order(&mut rx).is_empty(), "the resend tick must not jump the chunks either");
    for _ in 0..8 {
        assert!(!pump_reliable(&mut st, &tx));
    }
    let sent = sent_in_order(&mut rx);
    let chunks = sent.iter().filter(|m| m.is_err()).count();
    assert!(chunks >= 3, "fixture must chunk: {sent:?}");
    let events: Vec<usize> = sent.iter().enumerate().filter(|(_, m)| m.as_ref().is_ok_and(|t| t.contains("\"event\""))).map(|(i, _)| i).collect();
    assert_eq!(events, vec![chunks], "exactly one event, right after the last chunk: {sent:?}");
    assert!(!resend_outbox(&mut st, &tx));
    assert!(sent_in_order(&mut rx).is_empty(), "released once, not resent in the same session");
}

/// ★ A chunk lost on the lossy fanout is fetched within seconds of the stream going quiet, not 30s.
#[test]
fn lost_chunk_is_fetched_within_seconds() {
    let (mut st, clip, history, id, frames) = park_chunked([28u8; 32], 600);
    for f in &frames[..frames.len() - 1] {
        accept_clip_chunk(&mut st, &clip, &history, &None, f); // the last one was dropped
    }
    assert_eq!(clip_fetches(&mut st), 0, "the stream just made progress");
    st.rel.parked.get_mut(&id).unwrap().since = now_ms() - 6_000;
    assert_eq!(clip_fetches(&mut st), 1, "6s of silence after fast chunks = a lost chunk");
}

/// ★ Slow-but-progressing chunks are never fetched or given up on (deadline from the last progress,
/// scaled by the stream's own pace; a fixed short wait would be a hidden bandwidth threshold).
#[test]
fn slow_chunk_stream_is_not_fetched_or_dropped() {
    let (mut st, clip, history, id, frames) = park_chunked([29u8; 32], 600);
    assert!(frames.len() >= 3);
    accept_clip_chunk(&mut st, &clip, &history, &None, &frames[0]);
    st.rel.clip_in.get_mut(&id).unwrap().last_ms -= 8_000; // the link needs 8s per chunk
    st.rel.parked.get_mut(&id).unwrap().fetches = MAX_CLIP_FETCHES; // spurious fetches already spent
    accept_clip_chunk(&mut st, &clip, &history, &None, &frames[1]);
    assert_eq!(st.rel.parked[&id].fetches, 0, "progress restores the fetch budget");
    st.rel.parked.get_mut(&id).unwrap().since = now_ms() - 9_000;
    assert_eq!(clip_fetches(&mut st), 0, "9s since the last chunk is normal at 8s per chunk");
    assert!(st.rel.parked.contains_key(&id));
    st.rel.parked.get_mut(&id).unwrap().since = now_ms() - 25_000;
    assert_eq!(clip_fetches(&mut st), 1, "three gaps of silence = stalled");
}

/// ★ clip_gone right after the reference = an older sender's chunks are not at the relay YET
/// (it sends the reference first): keep waiting. Only an old reference is really gone.
#[test]
fn clip_gone_soon_after_the_reference_keeps_waiting() {
    let (mut st, clip, history, id, frames) = park_chunked([30u8; 32], 600);
    handle_server(&format!(r#"{{"type":"clip_gone","id":"{id}"}}"#), &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert!(st.rel.parked.contains_key(&id), "too early to give up");
    for f in &frames {
        accept_clip_chunk(&mut st, &clip, &history, &None, f);
    }
    assert!(clip.current_image().is_some(), "the late chunks still land the image");

    let (mut st, clip, history, id, _) = park_chunked([31u8; 32], 600);
    st.rel.parked.get_mut(&id).unwrap().parked_at = now_ms() - 31_000;
    handle_server(&format!(r#"{{"type":"clip_gone","id":"{id}"}}"#), &mut st, &clip, &history, &None, &None, &None).unwrap();
    assert!(!st.rel.parked.contains_key(&id), "an old reference whose chunks are gone is dropped");
}

/// ★ Clip + stash chunk pumps together stay under the relay's binary-frame rate cut, or a fast
/// uplink is disconnected mid-transfer.
#[test]
fn chunk_pumps_stay_under_the_relay_rate_cut() {
    let go = include_str!("../../../clipsync-relay/main.go");
    let num = |name: &str| -> u64 {
        let line = go.lines().find(|l| l.trim_start().starts_with(name) && l.contains('=')).unwrap_or_else(|| panic!("{name} not in main.go"));
        line.split('=').nth(1).unwrap().trim().split(|c: char| !c.is_ascii_digit()).next().unwrap().parse().unwrap()
    };
    let max_bin = num("maxBinPerWindow");
    let window_s = num("rateWindow");
    let per_window = (super::upload::UPLOAD_CHUNKS_PER_TICK + CLIP_CHUNKS_PER_TICK) as u64 * 4 * window_s;
    assert!(per_window < max_bin, "pumps send {per_window} binary frames per {window_s}s; the relay cuts at {max_bin}");
}

/// ★ A device seen on an old protocol is remembered across relay restarts (the relay's roster
/// forgets offline devices), so chunking stays off until it shows up on protocol 2.
#[test]
fn legacy_peer_is_remembered_across_relay_restart() {
    let (mut st, _clip, _h) = reliable_recv([26u8; 32], 1);
    let dir = std::env::temp_dir().join(format!("clipsync-legacy-{}", now_ms()));
    std::fs::create_dir_all(&dir).unwrap();
    st.rel.legacy_path = Some(dir.join("legacy_peers.json"));
    let big = CLIP_CHUNK_THRESHOLD + 1;
    let peer = |id: &str, proto: u8| DeviceInfo { device_id: id.into(), label: id.into(), online: true, last_seen: 1, proto };
    on_devices(&mut st, &[peer("new", 2), peer("old", 0)]);
    assert!(!want_clip_chunks(&st, big));
    on_devices(&mut st, &[peer("new", 2)]); // relay restarted: "old" is just absent
    assert!(!want_clip_chunks(&st, big), "an absent legacy device must still force inline images");
    assert!(load_legacy(&dir.join("legacy_peers.json")).contains("old"), "remembered on disk too");
    on_devices(&mut st, &[peer("new", 2), peer("old", 2)]); // it upgraded
    assert!(want_clip_chunks(&st, big));
    let _ = std::fs::remove_dir_all(&dir);
}

fn sink_into(log: Arc<Mutex<Vec<([u8; 32], u32)>>>, fail: bool) -> Option<KeySink> {
    Some(Arc::new(move |gk: &[u8; 32], e: u32| {
        if fail {
            return Err("keychain locked".to_string());
        }
        log.lock().unwrap().push((*gk, e));
        Ok(())
    }))
}

/// ★ Removing a device switches THIS device to a fresh key at epoch+1, persisted first; nothing
/// is sent, and every other device in the roster must pair again.
#[test]
fn remove_device_switches_to_a_fresh_key() {
    let gk = [28u8; 32];
    let mut st = test_state(gk, [2u8; 16]);
    st.outbox.push_back(("e".into(), "stale".into(), false));
    let me = st.device_hex.clone();
    let log = Arc::new(Mutex::new(Vec::new()));
    let roster = vec![me.clone(), "aa".into(), "bb".into(), "cc".into()];
    let others = remove_device(&mut st, &sink_into(log.clone(), false), "bb", &roster).unwrap();
    assert_eq!(others, vec!["aa".to_string(), "cc".to_string()]);
    assert_eq!(st.epoch, 2);
    let stored = log.lock().unwrap().clone();
    assert_eq!(stored.len(), 1);
    assert_ne!(stored[0].0, gk, "a fresh key, not the old one");
    assert_eq!(stored[0].1, 2);
    assert_eq!(st.keys.k_event_id, crate::crypto::derive_subkeys(&stored[0].0).k_event_id, "switched to the stored key");
    assert_eq!(st.rel.key_switched, Some((stored[0].0, 2)));
    assert!(st.outbox.is_empty(), "frames sealed under the old key are dropped");
    assert!(remove_device(&mut st, &None, &me, &roster).is_err(), "cannot remove this device");
}

/// ★ If the new key cannot be stored, nothing switches (a restart would come back on the old key).
#[test]
fn remove_device_without_a_stored_key_does_not_switch() {
    let gk = [29u8; 32];
    let mut st = test_state(gk, [2u8; 16]);
    let before = st.keys.k_event_id;
    let r = remove_device(&mut st, &sink_into(Arc::new(Mutex::new(Vec::new())), true), "bb", &[]);
    assert!(r.unwrap_err().contains("keychain locked"));
    assert_eq!(st.epoch, 1);
    assert_eq!(st.keys.k_event_id, before);
    assert!(st.rel.key_switched.is_none());
}

/// ★ An event of a NEWER epoch means another device replaced the key: raise needs_repair. An
/// older epoch (a device that has not paired again yet) does not.
#[test]
fn newer_epoch_event_raises_needs_repair() {
    let gk = [30u8; 32];
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, 0)));
    let (mut st, clip, history) = reliable_recv(gk, 30);
    st.epoch = 3;
    let mut old = test_state(gk, [1u8; 16]);
    old.epoch = 2;
    handle_server(&ev_frame(31, &clip_event(&mut old, "older")), &mut st, &clip, &history, &None, &flags, &None).unwrap();
    assert!(!flags.as_ref().unwrap().needs_repair.load(std::sync::atomic::Ordering::SeqCst));
    let mut newer = test_state(gk, [4u8; 16]);
    newer.epoch = 4;
    handle_server(&ev_frame(32, &clip_event(&mut newer, "newer")), &mut st, &clip, &history, &None, &flags, &None).unwrap();
    assert!(flags.as_ref().unwrap().needs_repair.load(std::sync::atomic::Ordering::SeqCst));
}


// ---- review 2026-11-02: flags-only snapshots (concealed / transient / Universal Clipboard) ----

/// ★ Content reported by flags only (no payload) is still content: at startup it is protected
/// from the first remote event, and startup never asks the backend for a UC payload.
#[test]
fn startup_protects_content_reported_by_flags_only() {
    use crate::platform::mock::MockClipboard;
    let gk = [22u8; 32];
    let cases: Vec<(&str, Box<dyn Fn(&MockClipboard)>)> = vec![
        ("concealed", Box::new(|c| c.user_copy("hunter2", true, false))),
        ("transient", Box::new(|c| c.user_copy("one-time code", false, true))),
        ("universal clipboard", Box::new(|c| c.universal_clipboard_copy("from my iPhone"))),
    ];
    for (name, copy) in cases {
        let clip = MockClipboard::new();
        copy(&clip);
        clip.set_read_remote(true); // a stale "on" from before must not leak into startup
        let StartupClip { protect, read_ok, .. } = initial_unsynced(&clip);
        assert!(protect && read_ok, "{name}: must be protected at startup");
        assert_eq!(clip.read_remote_log(), vec![false], "{name}: startup must not read a UC payload");
        let mut st = test_state(gk, [2u8; 16]);
        st.clipboard_local_unsynced = protect;
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut sender = test_state(gk, [1u8; 16]);
        let before = clip.change_count();
        apply_event(&mut st, &clip, &history, &None, clip_event(&mut sender, "remote hijack attempt")).unwrap();
        assert_eq!(clip.change_count(), before, "{name}: a remote event must not overwrite it");
    }
}

/// ★ The backend may read a Universal Clipboard payload only when forwarding is on AND sync is
/// running. Proven from what each snapshot was actually allowed, not from the engine's result.
#[test]
fn poll_allows_uc_reads_only_when_forwarding_and_running() {
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, 0)));
    let f = flags.as_ref().unwrap();
    let clip = crate::platform::mock::MockClipboard::new();
    let mut st = test_state([23u8; 32], [1u8; 16]);
    clip.universal_clipboard_copy("a");
    assert!(poll_clipboard(&mut st, &clip, &None, &flags).is_none());
    assert_eq!(clip.read_remote_log().last(), Some(&false), "forwarding off");
    f.filters.write().unwrap().forward_universal_clipboard = true;
    clip.universal_clipboard_copy("b");
    assert!(poll_clipboard(&mut st, &clip, &None, &flags).is_some());
    assert_eq!(clip.read_remote_log().last(), Some(&true), "forwarding on");
    f.paused.store(true, std::sync::atomic::Ordering::Relaxed);
    clip.universal_clipboard_copy("c");
    assert!(poll_clipboard(&mut st, &clip, &None, &flags).is_none());
    assert_eq!(clip.read_remote_log().last(), Some(&false), "paused: dropped anyway, so never read");
    // without flags (CLI) forwarding is off
    let mut st = test_state([23u8; 32], [1u8; 16]);
    clip.universal_clipboard_copy("d");
    assert!(poll_clipboard(&mut st, &clip, &None, &None).is_none());
    assert_eq!(clip.read_remote_log().last(), Some(&false));
}

/// ★ A UC item whose payload was withheld takes the filtered (= concealed) path even when the
/// filter settings cannot be read (poisoned lock) — never the "nothing syncable" path.
#[test]
fn withheld_uc_item_takes_the_concealed_path_on_a_poisoned_lock() {
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, 0)));
    let f2 = flags.clone().unwrap();
    let _ = std::thread::spawn(move || {
        let _g = f2.filters.write().unwrap();
        panic!("poison the filters lock");
    })
    .join();
    assert!(flags.as_ref().unwrap().filters.read().is_err(), "lock is poisoned");
    let clip = crate::platform::mock::MockClipboard::new();
    let mut st = test_state([24u8; 32], [1u8; 16]);
    clip.universal_clipboard_copy("from my iPhone");
    assert!(poll_clipboard(&mut st, &clip, &None, &flags).is_none());
    assert_eq!(st.last_change, clip.change_count(), "the change is consumed");
    assert!(st.clipboard_local_unsynced, "protected from a remote overwrite");
    assert_eq!(st.last_local_copy_at, 0, "not the nothing-syncable path");
    assert_eq!(clip.read_remote_log(), vec![false]);
}

/// The mock clears the UC / source flags on every write, like a real pasteboard write would.
#[test]
fn mock_writes_clear_remote_and_source() {
    use crate::platform::Clipboard;
    let clip = crate::platform::mock::MockClipboard::new();
    clip.universal_clipboard_copy("x");
    let n = clip.change_count();
    assert!(matches!(clip.write_text("y", [1u8; 16], n), crate::platform::WriteOutcome::Written(_)));
    let s = clip.snapshot();
    assert!(!s.remote && s.source_app.is_none() && s.text.as_deref() == Some("y"));
    clip.user_copy_from("z", "com.apple.Notes");
    clip.user_copy_image(vec![1, 2, 3]);
    assert!(clip.snapshot().source_app.is_none());
}

// ---- user decision 2026-11-02: seamless receive (time-bounded protection, reconnect lands newest) ----

fn snap_frame(cursor: u64, ev: &ClipEvent) -> String {
    format!(r#"{{"type":"event","cursor":{cursor},"event":{}}}"#, serde_json::to_string(ev).unwrap())
}

/// ★ Local content we saw but could not broadcast is protected for LOCAL_UNSYNCED_PROTECT_MS,
/// then remote clips land again (it used to be sticky: 44 min measured on the Mac Studio).
#[test]
fn local_content_protection_is_time_bounded() {
    use crate::platform::mock::MockClipboard;
    let gk = [30u8; 32];
    let clip = MockClipboard::new();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let mut st = test_state(gk, [2u8; 16]);
    let mut sender = test_state(gk, [1u8; 16]);
    clip.user_copy("hunter2", true, false); // a password: never broadcast
    assert!(poll_clipboard(&mut st, &clip, &history, &None).is_none());
    assert!(st.clipboard_local_unsynced && st.unsynced_seen_at > 0);
    apply_event(&mut st, &clip, &history, &None, clip_event(&mut sender, "early")).unwrap();
    assert_eq!(clip.current().as_deref(), Some("hunter2"), "within the window the password stays");
    st.unsynced_seen_at = now_ms() - LOCAL_UNSYNCED_PROTECT_MS - 1_000;
    apply_event(&mut st, &clip, &history, &None, clip_event(&mut sender, "later")).unwrap();
    assert_eq!(clip.current().as_deref(), Some("later"), "after the window the remote clip lands");
}

/// A copy made while sync was paused keeps the old sticky protection (I-12b): no clock runs.
#[test]
fn pause_era_copy_stays_protected() {
    use crate::platform::mock::MockClipboard;
    let gk = [31u8; 32];
    let clip = MockClipboard::new();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let mut st = test_state(gk, [2u8; 16]);
    st.unsynced_seen_at = now_ms() - 10 * LOCAL_UNSYNCED_PROTECT_MS; // a stale clock from before
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(true, true, 50, 0)));
    clip.user_copy("copied during pause", false, false);
    assert!(poll_clipboard(&mut st, &clip, &history, &flags).is_none());
    assert_eq!(st.unsynced_seen_at, 0, "no expiry clock for a pause-era copy");
    let mut sender = test_state(gk, [1u8; 16]);
    apply_event(&mut st, &clip, &history, &None, clip_event(&mut sender, "remote")).unwrap();
    assert_eq!(clip.current().as_deref(), Some("copied during pause"));
}

/// ★ The clipboard at startup is kept in history (once, order untouched if already there), so the
/// time-bounded startup protection cannot lose it. Secrets are not recorded.
#[test]
fn startup_clipboard_is_kept_in_history() {
    use crate::platform::mock::MockClipboard;
    let st = test_state([32u8; 32], [2u8; 16]);
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let clip = MockClipboard::new();
    clip.user_copy("there before startup", false, false);
    let s = initial_unsynced(&clip);
    record_startup_clip(&st, &s.snap, &history, &None);
    record_startup_clip(&st, &s.snap, &history, &None);
    let h = history.as_ref().unwrap().lock().unwrap().clone();
    assert_eq!(h.len(), 1, "recorded once");
    assert_eq!(h[0].text.as_deref(), Some("there before startup"));
    assert!(h[0].from_self);
    // a newer item on top stays on top: an already-known startup clip is not moved
    push_history(&history, HistoryItem { ts_ms: now_ms(), origin: "x".into(), from_self: false, text: Some("newer".into()), image: None, pinned: false, rtf: None, fp: Some(bundle_hash("newer")) }, 50, 0);
    record_startup_clip(&st, &s.snap, &history, &None);
    assert_eq!(history.as_ref().unwrap().lock().unwrap().last().unwrap().text.as_deref(), Some("newer"));
    // concealed content is never recorded
    let h2: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let c2 = MockClipboard::new();
    c2.user_copy("hunter2", true, false);
    record_startup_clip(&st, &initial_unsynced(&c2).snap, &h2, &None);
    assert!(h2.as_ref().unwrap().lock().unwrap().is_empty());
}

/// ★ Reconnect: the newest clip missed while offline lands on the clipboard when nothing local
/// happened meanwhile (it used to stay history-only: "click it in the panel").
#[test]
fn reconnect_lands_newest_missed_clip() {
    let gk = [33u8; 32];
    let mut sender = test_state(gk, [1u8; 16]);
    let clip = crate::platform::mock::MockClipboard::new();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let mut recv = test_state(gk, [2u8; 16]);
    let a = clip_event(&mut sender, "missed 1");
    let b = clip_event(&mut sender, "missed 2");
    handle_server(r#"{"type":"sync_begin","base_cursor":10}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
    handle_server(&snap_frame(9, &a), &mut recv, &clip, &history, &None, &None, &None).unwrap();
    handle_server(&snap_frame(10, &b), &mut recv, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(clip.current(), None, "nothing touches the clipboard inside the barrier");
    handle_server(r#"{"type":"sync_complete","cursor":10}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(clip.current().as_deref(), Some("missed 2"), "the newest missed clip lands");
    assert!(recv.barrier_newest.is_none());
}

/// …but never over something local: a copy made meanwhile, protected local content, or our own
/// newer broadcast (the clipboard-hijack rule, I-08).
#[test]
fn reconnect_never_lands_over_local_content() {
    let gk = [34u8; 32];
    let run = |setup: &dyn Fn(&mut State, &crate::platform::mock::MockClipboard)| {
        let mut sender = test_state(gk, [1u8; 16]);
        let clip = crate::platform::mock::MockClipboard::new();
        let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
        let mut recv = test_state(gk, [2u8; 16]);
        let missed = clip_event(&mut sender, "missed");
        std::thread::sleep(Duration::from_millis(3));
        setup(&mut recv, &clip);
        handle_server(r#"{"type":"sync_begin","base_cursor":10}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        handle_server(&snap_frame(10, &missed), &mut recv, &clip, &history, &None, &None, &None).unwrap();
        handle_server(r#"{"type":"sync_complete","cursor":10}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
        clip.current()
    };
    // the user copied while offline and the poll has not seen it yet
    assert_eq!(run(&|st, c| { st.last_change = c.change_count(); c.user_copy("offline copy", false, false); }).as_deref(), Some("offline copy"));
    // protected local content (a password copied a moment ago)
    assert_eq!(run(&|st, c| { c.user_copy("hunter2", true, false); let _ = poll_clipboard(st, c, &None, &None); }).as_deref(), Some("hunter2"));
    // our own broadcast is newer than the missed clip
    assert_eq!(run(&|st, c| { c.user_copy("mine, newer", false, false); assert!(poll_clipboard(st, c, &None, &None).is_some()); }).as_deref(), Some("mine, newer"));
}

/// The checks at SyncComplete itself (not only at receipt): local content that appears INSIDE the
/// barrier, and a newer live event flushed at the barrier, both beat the missed clip.
#[test]
fn reconnect_rechecks_at_sync_complete() {
    let gk = [35u8; 32];
    // a password copied (and polled) after the snapshot arrived, before SyncComplete
    let mut sender = test_state(gk, [1u8; 16]);
    let clip = crate::platform::mock::MockClipboard::new();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let mut recv = test_state(gk, [2u8; 16]);
    let missed = clip_event(&mut sender, "missed");
    handle_server(r#"{"type":"sync_begin","base_cursor":10}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
    handle_server(&snap_frame(10, &missed), &mut recv, &clip, &history, &None, &None, &None).unwrap();
    assert!(recv.barrier_newest.is_some());
    clip.user_copy("hunter2", true, false);
    let _ = poll_clipboard(&mut recv, &clip, &history, &None);
    handle_server(r#"{"type":"sync_complete","cursor":10}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(clip.current().as_deref(), Some("hunter2"), "protected local content wins");
    // a newer live event racing the barrier wins over the snapshot
    let clip = crate::platform::mock::MockClipboard::new();
    let mut recv = test_state(gk, [2u8; 16]);
    let old = clip_event(&mut sender, "old snapshot");
    let live = clip_event(&mut sender, "newer live");
    handle_server(r#"{"type":"sync_begin","base_cursor":10}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
    handle_server(&snap_frame(10, &old), &mut recv, &clip, &history, &None, &None, &None).unwrap();
    handle_server(&snap_frame(11, &live), &mut recv, &clip, &history, &None, &None, &None).unwrap();
    handle_server(r#"{"type":"sync_complete","cursor":11}"#, &mut recv, &clip, &history, &None, &None, &None).unwrap();
    assert_eq!(clip.current().as_deref(), Some("newer live"));
}

/// Secrets found by the filters are not written to history at startup either.
#[test]
fn startup_clipboard_skips_detected_secrets() {
    use crate::platform::mock::MockClipboard;
    let st = test_state([36u8; 32], [2u8; 16]);
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, 0)));
    *flags.as_ref().unwrap().filters.write().unwrap() = crate::filters::Filters::new(&[], &[], true, false).0;
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let clip = MockClipboard::new();
    clip.user_copy(&format!("{}{}", "-----BEGIN PRIVATE ", "KEY-----"), false, false);
    record_startup_clip(&st, &initial_unsynced(&clip).snap, &history, &flags);
    assert!(history.as_ref().unwrap().lock().unwrap().is_empty());
}

/// A new clipboard change is not read until it has stayed unchanged for the settle time; a
/// rewrite in between restarts the wait. While it waits, last_change does not move, so a remote
/// write (CAS on last_change) cannot replace the unread copy.
#[test]
fn new_change_is_read_only_after_it_settles() {
    let clip = crate::platform::mock::MockClipboard::new();
    let mut st = test_state([31u8; 32], [1u8; 16]);
    st.clip_settle = Duration::from_millis(40);
    let before = st.last_change;
    clip.user_copy("first", false, false);
    assert!(poll_clipboard(&mut st, &clip, &None, &None).is_none(), "read at first sight");
    std::thread::sleep(Duration::from_millis(50));
    clip.user_copy("rewritten", false, false);
    assert!(poll_clipboard(&mut st, &clip, &None, &None).is_none(), "a rewrite must restart the wait");
    assert_eq!(clip.read_remote_log().len(), 0, "no snapshot before the change settled");
    assert_eq!(st.last_change, before, "an unread change must keep the remote-write CAS failing");
    std::thread::sleep(Duration::from_millis(50));
    assert!(poll_clipboard(&mut st, &clip, &None, &None).is_some(), "settled change is broadcast");
    assert_eq!(clip.read_remote_log().len(), 1, "one read for two changes");
}

fn off_thread_mock(delay_ms: u64) -> (Arc<crate::platform::mock::MockClipboard>, Arc<dyn Clipboard>) {
    let m = Arc::new(crate::platform::mock::MockClipboard::new());
    m.set_off_thread(true, Duration::from_millis(delay_ms));
    let d: Arc<dyn Clipboard> = m.clone();
    (m, d)
}

fn recv_done(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ReadDone>) -> ReadDone {
    let t = std::time::Instant::now();
    loop {
        if let Ok(d) = rx.try_recv() {
            return d;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "reader thread never reported");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// ★ A slow read runs on its own thread: starting it costs the session nothing, the same change is
/// not read twice, and the result lands once through finish_read.
#[test]
fn off_thread_read_does_not_block_the_session() {
    let (mock, clip) = off_thread_mock(400);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut st = test_state([41u8; 32], [1u8; 16]);
    mock.user_copy("slow source app", false, false);
    let sample = poll_begin(&mut st, clip.as_ref(), &None).expect("a new change");
    let t = std::time::Instant::now();
    assert!(matches!(start_read(&mut st, &clip, sample, &tx), ReadStart::Started));
    assert!(t.elapsed() < Duration::from_millis(100), "start_read waited for the read");
    assert!(poll_begin(&mut st, clip.as_ref(), &None).is_none(), "the change in flight is not read again");
    assert_ne!(st.last_change, mock.change_count(), "unread change keeps the remote-write CAS failing");
    let frame = finish_read(&mut st, recv_done(&mut rx), &None, &None);
    assert!(frame.is_some(), "the read result is broadcast");
    assert_eq!(st.last_change, mock.change_count());
    assert_eq!((st.reads_in_flight, st.read_for), (0, None));
}

/// A newer change does not queue behind a stuck read, and only the newest read is broadcast.
#[test]
fn newer_change_overtakes_a_stuck_read() {
    let (mock, clip) = off_thread_mock(300);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut st = test_state([42u8; 32], [1u8; 16]);
    mock.user_copy("first", false, false);
    let s1 = poll_begin(&mut st, clip.as_ref(), &None).unwrap();
    assert!(matches!(start_read(&mut st, &clip, s1, &tx), ReadStart::Started));
    let t = std::time::Instant::now();
    while mock.read_remote_log().is_empty() {
        assert!(t.elapsed() < Duration::from_secs(5), "first read never started");
        std::thread::sleep(Duration::from_millis(1));
    }
    mock.user_copy("second", false, false); // the first read already holds the old board
    let s2 = poll_begin(&mut st, clip.as_ref(), &None).expect("a newer change is read at once");
    assert!(matches!(start_read(&mut st, &clip, s2, &tx), ReadStart::Started));
    let a = finish_read(&mut st, recv_done(&mut rx), &None, &None);
    let b = finish_read(&mut st, recv_done(&mut rx), &None, &None);
    assert_eq!(a.is_some() as u8 + b.is_some() as u8, 1, "exactly one broadcast for two changes");
    assert_eq!(st.last_change, mock.change_count());
    assert_eq!(st.reads_in_flight, 0);
}

/// Reader threads are capped: a source app that never answers cannot pile up threads.
#[test]
fn reader_threads_are_capped() {
    let (mock, clip) = off_thread_mock(300);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut st = test_state([43u8; 32], [1u8; 16]);
    for i in 0..MAX_READS_IN_FLIGHT {
        mock.user_copy(&format!("copy {i}"), false, false);
        let s = poll_begin(&mut st, clip.as_ref(), &None).unwrap();
        assert!(matches!(start_read(&mut st, &clip, s, &tx), ReadStart::Started));
    }
    mock.user_copy("one more", false, false);
    let s = poll_begin(&mut st, clip.as_ref(), &None).unwrap();
    assert!(matches!(start_read(&mut st, &clip, s, &tx), ReadStart::Busy), "cap not enforced");
    for _ in 0..MAX_READS_IN_FLIGHT {
        finish_read(&mut st, recv_done(&mut rx), &None, &None);
    }
    assert_eq!(st.reads_in_flight, 0);
    // The deferred change is never lost: either the newest read already saw it, or the next poll
    // reads it.
    if let Some(s) = poll_begin(&mut st, clip.as_ref(), &None) {
        assert!(matches!(start_read(&mut st, &clip, s, &tx), ReadStart::Started));
        assert!(finish_read(&mut st, recv_done(&mut rx), &None, &None).is_some(), "retried and broadcast");
    }
    assert_eq!(st.last_change, mock.change_count(), "the deferred change was consumed");
}

/// ★ While a local change is being read, a remote clip must not replace it: the write's CAS on
/// last_change fails without touching the clipboard, and the clip goes to history.
#[test]
fn remote_clip_during_a_read_never_overwrites_the_unread_copy() {
    let gk = [44u8; 32];
    let (mock, clip) = off_thread_mock(300);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let mut sender = test_state(gk, [2u8; 16]);
    let mut st = test_state(gk, [1u8; 16]);
    mock.user_copy("my fresh copy", false, false);
    let s = poll_begin(&mut st, clip.as_ref(), &None).unwrap();
    assert!(matches!(start_read(&mut st, &clip, s, &tx), ReadStart::Started));
    apply_event(&mut st, mock.as_ref(), &history, &None, clip_event(&mut sender, "remote clip")).unwrap();
    assert_eq!(mock.current().as_deref(), Some("my fresh copy"), "remote clip overwrote an unread local copy");
    assert!(history.as_ref().unwrap().lock().unwrap().iter().any(|h| h.text.as_deref() == Some("remote clip")), "kept in history");
    assert!(finish_read(&mut st, recv_done(&mut rx), &history, &None).is_some(), "the local copy is still broadcast");
}

/// ★ Content offered but not delivered is a failed read: the change stays unread (so a remote write
/// cannot land on it), is read again after a wait, and is broadcast once the app answers.
#[test]
fn undelivered_copy_is_read_again_not_lost() {
    let clip = crate::platform::mock::MockClipboard::new();
    let history: Option<History> = Some(Arc::new(Mutex::new(Vec::new())));
    let mut st = test_state([51u8; 32], [1u8; 16]);
    clip.user_copy("late", false, false);
    clip.set_unanswered(1);
    assert!(poll_clipboard(&mut st, &clip, &history, &None).is_none());
    assert_ne!(st.last_change, clip.change_count(), "an undelivered change must stay unread");
    assert!(poll_begin(&mut st, &clip, &None).is_none(), "not hammered: the next read waits");
    st.reread.as_mut().expect("a reread is due").at = std::time::Instant::now();
    assert!(poll_clipboard(&mut st, &clip, &history, &None).is_some(), "delivered late, still synced");
    assert_eq!(st.last_change, clip.change_count());
    assert!(st.reread.is_none());
}

/// A source app that never answers is given up after the last wait, and the UI is told.
#[test]
fn undelivered_copy_is_given_up_and_reported() {
    let clip = crate::platform::mock::MockClipboard::new();
    let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 200, 0)));
    let mut st = test_state([52u8; 32], [1u8; 16]);
    clip.user_copy("never", false, false);
    clip.set_unanswered(99);
    for _ in 0..REREAD_DELAYS.len() {
        assert!(poll_clipboard(&mut st, &clip, &None, &flags).is_none());
        assert_eq!(flags.as_ref().unwrap().unread_copy_at.load(std::sync::atomic::Ordering::Relaxed), 0);
        st.reread.as_mut().expect("another try").at = std::time::Instant::now();
    }
    assert!(poll_clipboard(&mut st, &clip, &None, &flags).is_none());
    assert!(st.reread.is_none(), "bounded");
    assert_eq!(st.last_change, clip.change_count(), "consumed after the last try");
    assert!(flags.as_ref().unwrap().unread_copy_at.load(std::sync::atomic::Ordering::Relaxed) > 0, "the UI must be told");
}

/// A new copy is not held back by the wait of an older, undelivered one.
#[test]
fn new_copy_skips_the_reread_wait() {
    let clip = crate::platform::mock::MockClipboard::new();
    let mut st = test_state([53u8; 32], [1u8; 16]);
    clip.user_copy("stuck", false, false);
    clip.set_unanswered(1);
    assert!(poll_clipboard(&mut st, &clip, &None, &None).is_none());
    clip.user_copy("fresh", false, false);
    assert!(poll_clipboard(&mut st, &clip, &None, &None).is_some());
}

/// ★ A bounce-back of a big image uploads nothing: no chunk set without an event.
#[test]
fn bounced_image_queues_no_chunks() {
    let (mut st, clip, history) = reliable_recv([54u8; 32], 1);
    st.rel.peers_reliable = true;
    let png = noisy_png(600, 400);
    clip.user_copy_image(png.clone());
    assert!(poll_clipboard(&mut st, &clip, &history, &None).is_some());
    let queued = st.rel.clip_out.len();
    assert!(queued >= 3, "fixture must chunk");
    clip.user_copy_image(png); // the same picture put back within the window
    assert!(poll_clipboard(&mut st, &clip, &history, &None).is_none());
    assert_eq!(st.rel.clip_out.len(), queued, "a suppressed image was queued for upload");
}

/// The first chunks leave right after the copy, and never more than one tick's budget.
#[test]
fn image_chunks_start_at_once_within_the_tick_budget() {
    let (mut st, clip, history) = reliable_recv([55u8; 32], 1);
    st.rel.peers_reliable = true;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Message>(64);
    assert!(!pump_reliable(&mut st, &tx)); // a tick, with nothing to send yet
    for i in 0..3 {
        clip.user_copy_image(noisy_png(600 + i, 400));
        let frame = poll_clipboard(&mut st, &clip, &history, &None);
        assert!(!send_local_frame(&mut st, frame, &tx));
    }
    let chunks = sent_in_order(&mut rx).iter().filter(|m| m.is_err()).count();
    assert_eq!(chunks, CLIP_CHUNKS_PER_TICK as usize, "three copies between ticks share one budget");
}
