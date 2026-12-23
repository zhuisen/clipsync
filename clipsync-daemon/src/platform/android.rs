//! Android clipboard backend.
//!
//! Android is the one platform where the engine cannot read the clipboard whenever it likes:
//! since API 29 a background app gets `null` from `getPrimaryClip()` unless it holds focus or is
//! the active IME. So this backend does NOT touch the OS clipboard itself — it is a mailbox that
//! the Kotlin layer drives:
//!
//! * Kotlin reads the clipboard when it legitimately can (activity in foreground, quick-settings
//!   tile, share sheet, notification action) and calls [`AndroidClipboard::push_observed`].
//! * When the engine wants to write, it queues the content and Kotlin polls
//!   [`AndroidClipboard::take_pending_write`], performs the real `setPrimaryClip`, then calls
//!   [`AndroidClipboard::confirm_write`].
//!
//! Everything therefore crosses JNI as **Kotlin -> Rust calls only**. No Rust thread ever calls
//! back into the JVM, so there is no `AttachCurrentThread` handling and no risk of calling from a
//! detached thread; the engine keeps running unchanged while the app is backgrounded.
//!
//! `read_ok` carries the honest "I could not read this time" signal the engine already
//! understands (it exists for Windows `OpenClipboard` lock races): backgrounded, the snapshot is
//! `read_ok: false`, so the engine neither advances `last_change` nor marks the clip unsynced and
//! simply retries once a gesture makes a read possible.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

use super::{ClipSnapshot, Clipboard, WriteOutcome};

/// One item the engine wants placed on the Android clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWrite {
    pub text: String,
    /// PNG bytes when the engine wants an IMAGE on the clipboard. Android cannot accept raw
    /// image bytes in a clip — it needs a content:// URI — so the JNI layer spills these to a
    /// file and Kotlin publishes it through a FileProvider.
    pub image: Option<Vec<u8>>,
    /// App-private marker travelling with the write so the echo we later observe is recognised
    /// as our own (the loop guard's fast path; content fingerprints still back it up if Android
    /// drops the extras).
    pub marker: [u8; 16],
    /// Set `ClipDescription.EXTRA_IS_SENSITIVE` — used for the offline pair code, which carries
    /// the E2EE group_key and must never reach clipboard history or another device.
    pub sensitive: bool,
}

#[derive(Default)]
struct State {
    observed: Option<String>,
    /// PNG of the image currently on the clipboard, when it holds one.
    observed_image: Option<Vec<u8>>,
    read_ok: bool,
    observed_marker: Option<[u8; 16]>,
    pending: Option<PendingWrite>,
    /// Whether a successful read has happened yet — the engine's startup protection stays on
    /// until Android lets us look at the clipboard at least once.
    primed: bool,
}

pub struct AndroidClipboard {
    state: Mutex<State>,
    /// Android exposes no clipboard sequence number, so change detection is fed by a counter we
    /// bump ourselves: once per observation of genuinely new content, once per confirmed write.
    change: AtomicI64,
}

impl Default for AndroidClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl AndroidClipboard {
    pub fn new() -> Self {
        Self { state: Mutex::new(State::default()), change: AtomicI64::new(0) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A poisoned lock must never take the sync engine down with it.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Kotlin reports an IMAGE read from the clipboard (PNG bytes).
    pub fn push_observed_image(&self, png: Vec<u8>, marker: Option<[u8; 16]>) {
        let mut st = self.lock();
        st.read_ok = true;
        st.primed = true;
        let changed = st.observed_image.as_deref() != Some(png.as_slice());
        st.observed_image = Some(png);
        st.observed = None; // a clipboard holds one thing; an image replaces any text
        st.observed_marker = marker;
        drop(st);
        if changed {
            self.change.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Kotlin reports what it read. `text == None` with `read_ok == false` is the normal
    /// background case ("could not read"), which must NOT be confused with "clipboard is empty".
    pub fn push_observed(&self, text: Option<String>, marker: Option<[u8; 16]>, read_ok: bool) {
        let mut st = self.lock();
        st.read_ok = read_ok;
        if !read_ok {
            return; // keep the last known content; the engine will retry
        }
        st.primed = true;
        st.observed_image = None; // text replaces any image, same one-slot rule
        let changed = st.observed.as_deref() != text.as_deref();
        st.observed = text;
        st.observed_marker = marker;
        // Every observed change bumps, INCLUDING the first. It is tempting to treat the content
        // present at startup as a mere baseline, but that bump is exactly what lifts the engine's
        // startup protection: the engine begins with clipboard_local_unsynced=true because an
        // unread clipboard is "unknown, therefore protected", and only a successful broadcast of
        // local content clears it. Suppress this bump and the phone protects a clipboard nobody
        // ever looked at — while that flag is set, every inbound clip is filed history-only and
        // desktop -> phone silently does nothing.
        if changed {
            self.change.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Kotlin polls this and performs the real `setPrimaryClip`. At most one item.
    pub fn take_pending_write(&self) -> Option<PendingWrite> {
        self.lock().pending.take()
    }

    /// Kotlin confirms the write landed, so the counter and last-known content match reality.
    pub fn confirm_write(&self, text: &str, marker: [u8; 16]) {
        let mut st = self.lock();
        st.observed = Some(text.to_string());
        st.observed_marker = Some(marker);
        st.read_ok = true;
        drop(st);
        self.change.fetch_add(1, Ordering::SeqCst);
    }

    fn queue(&self, text: &str, marker: [u8; 16], sensitive: bool) {
        // A clipboard holds one thing: a newer write replaces an unconsumed older one.
        self.lock().pending =
            Some(PendingWrite { text: text.to_string(), image: None, marker, sensitive });
    }
}

impl Clipboard for AndroidClipboard {
    fn change_count(&self) -> i64 {
        self.change.load(Ordering::SeqCst)
    }

    fn snapshot(&self) -> ClipSnapshot {
        let st = self.lock();
        ClipSnapshot {
            unanswered: false,
            read_ok: st.read_ok,
            change_count: self.change.load(Ordering::SeqCst),
            text: st.observed.clone(),
            image: st.observed_image.clone(),
            rtf: None,
            // EXTRA_IS_SENSITIVE is inspected on the Kotlin side, which then simply does not
            // report the clip at all — anything reaching here is already non-sensitive.
            concealed: false,
            transient: false,
            our_marker: st.observed_marker,
            remote: false,
            source_app: None,
        }
    }

    fn write_text(&self, text: &str, write_token: [u8; 16], expected_change: i64) -> WriteOutcome {
        // Same CAS contract as the desktop backends: if the clipboard moved since the engine
        // decided to write, the user (or a gesture-triggered read) got there first — abandon
        // rather than clobber their fresh copy.
        let now = self.change.load(Ordering::SeqCst);
        if now != expected_change {
            return WriteOutcome::Abandoned;
        }
        self.queue(text, write_token, false);
        // Queued, NOT yet on the OS clipboard, so report the CURRENT counter: the engine records
        // `last_change` from this, and claiming a bump that has not happened would make the real
        // observation that follows look like somebody else's copy.
        WriteOutcome::Written(now)
    }

    fn write_image(&self, png: &[u8], write_token: [u8; 16], expected_change: i64) -> WriteOutcome {
        // Same CAS contract as text: never clobber a copy that landed while we were deciding.
        let now = self.change.load(Ordering::SeqCst);
        if now != expected_change {
            return WriteOutcome::Abandoned;
        }
        self.lock().pending = Some(PendingWrite {
            text: String::new(),
            image: Some(png.to_vec()),
            marker: write_token,
            sensitive: false,
        });
        WriteOutcome::Written(now)
    }

    fn write_concealed_text(&self, text: &str) -> WriteOutcome {
        // User-initiated "copy the pair code" — no CAS (clobbering is the intent), and flagged
        // sensitive so Kotlin sets EXTRA_IS_SENSITIVE and it never syncs or enters history.
        self.queue(text, [0u8; 16], true);
        WriteOutcome::Written(self.change.load(Ordering::SeqCst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_read_failure_does_not_erase_known_content() {
        let c = AndroidClipboard::new();
        c.push_observed(Some("hello".into()), None, true);
        let before = c.change_count();

        c.push_observed(None, None, false); // app went to the background

        let snap = c.snapshot();
        assert!(!snap.read_ok, "must tell the engine the read failed");
        assert_eq!(snap.text.as_deref(), Some("hello"), "last known content must survive");
        assert_eq!(c.change_count(), before, "a failed read is not a clipboard change");
    }

    /// Regression for the bug that made desktop -> phone stop working entirely. The engine starts
    /// with clipboard_local_unsynced=true (an unread clipboard is "unknown, therefore protected")
    /// and only clears it by broadcasting local content, so the FIRST successful read must count
    /// as a change — otherwise nothing is ever broadcast and every inbound clip stays history-only.
    #[test]
    fn first_read_counts_as_a_change_so_startup_protection_can_lift() {
        let c = AndroidClipboard::new();
        let before = c.change_count();
        c.push_observed(Some("was already on the clipboard".into()), None, true);
        assert!(c.change_count() > before, "the first read must be observable to the engine");
        assert!(c.snapshot().read_ok, "and it must report the clipboard as readable");
    }

    #[test]
    fn repeated_identical_observation_is_not_a_change() {
        let c = AndroidClipboard::new();
        c.push_observed(Some("same".into()), None, true);
        let after_first = c.change_count();
        c.push_observed(Some("same".into()), None, true);
        assert_eq!(c.change_count(), after_first);
    }

    #[test]
    fn write_queues_for_kotlin_and_is_taken_once() {
        let c = AndroidClipboard::new();
        assert!(c.take_pending_write().is_none());

        let m = [7u8; 16];
        assert!(matches!(c.write_text("to-phone", m, c.change_count()), WriteOutcome::Written(_)));

        let got = c.take_pending_write().expect("Kotlin must see the queued write");
        assert_eq!(got.text, "to-phone");
        assert_eq!(got.marker, m);
        assert!(!got.sensitive);
        assert!(c.take_pending_write().is_none(), "must not be delivered twice");
    }

    #[test]
    fn newer_write_replaces_an_unconsumed_one() {
        let c = AndroidClipboard::new();
        c.write_text("old", [1u8; 16], c.change_count());
        c.write_text("new", [2u8; 16], c.change_count());
        assert_eq!(c.take_pending_write().unwrap().text, "new");
        assert!(c.take_pending_write().is_none());
    }

    /// CAS: a copy that landed between the engine's decision and the write must not be clobbered.
    #[test]
    fn write_is_abandoned_when_the_clipboard_moved_first() {
        let c = AndroidClipboard::new();
        let expected = c.change_count();
        c.push_observed(Some("user copied this".into()), None, true); // counter moves

        assert_eq!(c.write_text("remote clip", [9u8; 16], expected), WriteOutcome::Abandoned);
        assert!(c.take_pending_write().is_none(), "nothing may be queued after an abandon");
    }

    /// The counter must only move when the clipboard really changed — the engine reads a bump as
    /// "someone copied", so a premature one looks like a foreign copy and suppresses the remote
    /// clip currently being applied.
    #[test]
    fn queued_write_does_not_bump_until_confirmed() {
        let c = AndroidClipboard::new();
        let before = c.change_count();
        c.write_text("x", [3u8; 16], before);
        assert_eq!(c.change_count(), before, "queuing is not a clipboard change");

        c.confirm_write("x", [3u8; 16]);
        assert!(c.change_count() > before, "confirmation is");
        assert_eq!(c.snapshot().our_marker, Some([3u8; 16]), "echo must be recognisable as ours");
    }

    #[test]
    fn image_write_queues_png_and_respects_cas() {
        let c = AndroidClipboard::new();
        let m = [5u8; 16];
        assert!(matches!(c.write_image(b"\x89PNGfake", m, c.change_count()), WriteOutcome::Written(_)));
        let w = c.take_pending_write().expect("image must be queued for Kotlin");
        assert_eq!(w.image.as_deref(), Some(&b"\x89PNGfake"[..]));
        assert_eq!(w.marker, m);

        // A copy that lands first must not be clobbered.
        c.push_observed(Some("user copied".into()), None, true);
        assert_eq!(c.write_image(b"x", m, 0), WriteOutcome::Abandoned);
    }

    /// A clipboard holds ONE thing: observing an image must clear remembered text and vice
    /// versa, or the engine would see both and could broadcast the stale one.
    #[test]
    fn image_and_text_observations_replace_each_other() {
        let c = AndroidClipboard::new();
        c.push_observed(Some("hello".into()), None, true);
        c.push_observed_image(b"\x89PNGa".to_vec(), None);
        let snap = c.snapshot();
        assert!(snap.text.is_none(), "image must clear remembered text");
        assert_eq!(snap.image.as_deref(), Some(&b"\x89PNGa"[..]));

        c.push_observed(Some("world".into()), None, true);
        let snap2 = c.snapshot();
        assert_eq!(snap2.text.as_deref(), Some("world"));
        assert!(snap2.image.is_none(), "text must clear remembered image");
    }

    /// The pair code carries the group_key: it must be flagged sensitive so Kotlin can set
    /// EXTRA_IS_SENSITIVE, and it must not be gated by CAS (it is a user-initiated copy).
    #[test]
    fn concealed_write_is_flagged_and_not_cas_gated() {
        let c = AndroidClipboard::new();
        c.push_observed(Some("something else".into()), None, true); // counter is now stale
        assert!(matches!(c.write_concealed_text("clipsync1:secret"), WriteOutcome::Written(_)));
        let got = c.take_pending_write().expect("must queue despite the stale counter");
        assert!(got.sensitive, "pair code must be marked sensitive");
        assert_eq!(got.text, "clipsync1:secret");
    }
}
