//! Clipboard adapter: one trait, a real macOS backend (NSPasteboard, validated
//! by spike-0) and an in-memory mock backend used for tests and for running two
//! "devices" on one machine (one system clipboard can't represent two devices).

pub mod mock;
pub mod ocr;
pub mod paste;
// Portable (not cfg-gated) so the byte-level DIB layout is unit-testable everywhere.
pub mod dib;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;
// Not cfg-gated to the target: the Android backend is a pure in-memory mailbox driven by the
// Kotlin layer (no OS calls), so it compiles — and unit-tests — on the dev machine too.
pub mod android;

/// Snapshot of the OS clipboard at one instant.
pub struct ClipSnapshot {
    /// Whether we actually READ the clipboard. false = we couldn't even open it (e.g. Windows
    /// `OpenClipboard` lost the lock race with another clipboard manager) — the content fields
    /// are meaningless and the engine must NOT advance `last_change` or mark the clip unsynced,
    /// or it would never retry AND would block remote clips (history-only) until the next change.
    /// macOS/mock always read successfully, so they set true.
    pub read_ok: bool,
    /// NSPasteboard.changeCount / Windows GetClipboardSequenceNumber.
    pub change_count: i64,
    pub text: Option<String>,
    /// PNG bytes if the clipboard holds an image.
    pub image: Option<Vec<u8>>,
    /// RTF representation of rich text, if present (preserves formatting).
    pub rtf: Option<String>,
    /// org.nspasteboard.ConcealedType (password managers).
    pub concealed: bool,
    /// org.nspasteboard.TransientType (momentary content).
    pub transient: bool,
    /// Our app-private write-token marker if this content was written by us.
    pub our_marker: Option<[u8; 16]>,
    /// macOS `com.apple.is-remote-clipboard`: the item came from another Apple device via
    /// Universal Clipboard (Handoff), not from a copy on this machine.
    pub remote: bool,
    /// The app the copy came from, when the platform can tell: macOS bundle id of the frontmost
    /// app at the moment we saw the change; Windows executable name of the clipboard owner.
    pub source_app: Option<String>,
    /// The board offers text or an image, but asking for it returned nothing: the source app never
    /// delivered (pasteboard provider timeout, 10 s on macOS). This is a failed read, not empty
    /// content — the engine retries it (see poll_finish).
    pub unanswered: bool,
}

/// Result of a clipboard write attempt. Three states, deliberately distinct: the engine
/// treats "someone else changed the clipboard" (Abandoned) very differently from "the write
/// did not happen" (Failed) — conflating them (as a bare `bool`/`Option` did) either reopens
/// the cross-instance loop or wrongly suppresses a later re-apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    /// The write succeeded. Carries the clipboard sequence number / changeCount observed
    /// immediately AFTER the write, so the engine records `last_change` without a racy
    /// re-read (the gap between CloseClipboard and a separate read is a TOCTOU window
    /// where a fresh user copy's bump could be silently absorbed and then never detected).
    Written(i64),
    /// CAS abandon: the clipboard's counter changed between our decision to write and the
    /// write itself (the user copied, or a second instance sharing this OS clipboard wrote
    /// first). We did NOT clobber it. The clipboard now holds *something* — the engine
    /// re-derives exactly what on the next poll, so a bounce-back is still recognised.
    Abandoned,
    /// The write itself failed (couldn't open the clipboard, or SetClipboardData failed).
    /// Nothing was placed and the live clipboard is unchanged / unknown — the engine must
    /// NOT record this content as current, or a later re-apply would be wrongly skipped.
    Failed,
}

/// What the engine will use from one snapshot. A backend may skip what is not wanted, because
/// asking for a format makes the source app produce it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadScope {
    /// May read the content of an Apple Universal Clipboard item.
    pub remote: bool,
    /// Off = flags and change count only (sync paused).
    pub payload: bool,
    /// Off = no image (image sync off).
    pub image: bool,
}

pub trait Clipboard: Send + Sync {
    fn change_count(&self) -> i64;
    /// Fires when the OS reports a clipboard change (Windows WM_CLIPBOARDUPDATE). None = the
    /// platform has no change event and the engine's 250ms poll is the only trigger.
    fn change_notifier(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        None
    }
    fn snapshot(&self) -> ClipSnapshot;
    /// Whether the next `snapshot()` may read the content of an Apple Universal Clipboard item
    /// (Filters::forward_universal_clipboard). Off = report it as `remote` with no payload.
    fn set_read_remote(&self, _on: bool) {}
    /// What the engine will use from the next `snapshot()`: `payload` off = flags and change
    /// count only (sync paused), `image` off = no image (image sync off). A backend may skip
    /// what is not wanted, because asking for a format makes the source app produce it.
    fn set_read_scope(&self, _payload: bool, _image: bool) {}
    /// One snapshot under an explicit scope. ★ The engine reads only through this, so concurrent
    /// off-thread reads never share the scope through the setters above. A backend whose state is
    /// not shared across threads may keep this default.
    fn snapshot_scoped(&self, scope: ReadScope) -> ClipSnapshot {
        self.set_read_remote(scope.remote);
        self.set_read_scope(scope.payload, scope.image);
        self.snapshot()
    }
    /// True = the engine reads this clipboard on a separate thread, so a slow read (a source app
    /// that renders late or never answers) cannot stall the sync session. The backend must allow
    /// several snapshots at once.
    fn read_off_thread(&self) -> bool {
        false
    }
    /// How often the engine checks change_count(). Only clipboard detection uses it.
    fn poll_interval(&self) -> std::time::Duration {
        std::time::Duration::from_millis(250)
    }
    /// Write text + tag it with our write_token (app-private pasteboard format), but ONLY
    /// if the clipboard's change counter still equals `expected_change` (checked while
    /// holding the clipboard lock). If it differs, the user copied something between our
    /// decision to write and now — ABANDON (return `None`) rather than destroying their
    /// fresh copy.
    ///
    /// See [`WriteOutcome`] for the three-state result.
    fn write_text(&self, text: &str, write_token: [u8; 16], expected_change: i64) -> WriteOutcome;
    /// Write a PNG image + tag with write_token (same CAS semantics). Default: no-op.
    fn write_image(&self, _png: &[u8], _write_token: [u8; 16], _expected_change: i64) -> WriteOutcome {
        WriteOutcome::Failed
    }
    /// Write text plus an optional RTF representation (preserves formatting) + tag with
    /// write_token (same CAS semantics). Default: plain text only.
    fn write_rich(&self, text: &str, _rtf: Option<&str>, write_token: [u8; 16], expected_change: i64) -> WriteOutcome {
        self.write_text(text, write_token, expected_change)
    }
    /// Write text tagged as PRIVATE/momentary, using the password-manager exclusion
    /// signals: macOS org.nspasteboard.ConcealedType+TransientType; Windows
    /// ExcludeClipboardContentFromMonitorProcessing + CanIncludeInClipboardHistory=0 +
    /// CanUploadToCloudClipboard=0. Our own engine's snapshot marks such content
    /// concealed/transient and SKIPS it — so a secret the app itself places on the
    /// clipboard (the offline pair code, which carries the E2EE group_key) never enters
    /// history or gets synced to other devices, and third-party clipboard managers that
    /// honor the same signals ignore it too. No CAS: this is a user-initiated "copy"
    /// button, clobbering the clipboard is the intent.
    ///
    /// ALL real backends MUST override this — the default is a DEGRADED fallback (plain
    /// write with NO privacy guarantee: the content will be seen by the engine as an
    /// ordinary clip unless the loop guard happens to catch it), kept only so the trait
    /// stays object-safe for test doubles that don't exercise the private path.
    fn write_concealed_text(&self, text: &str) -> WriteOutcome {
        let cc = self.change_count();
        self.write_text(text, [0u8; 16], cc)
    }
}
