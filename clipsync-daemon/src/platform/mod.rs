//! Clipboard adapter: one trait, a real macOS backend (NSPasteboard, validated
//! by spike-0) and an in-memory mock backend used for tests and for running two
//! "devices" on one machine (one system clipboard can't represent two devices).

pub mod mock;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

/// Snapshot of the OS clipboard at one instant.
pub struct ClipSnapshot {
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
}

pub trait Clipboard: Send + Sync {
    fn change_count(&self) -> i64;
    fn snapshot(&self) -> ClipSnapshot;
    /// Write text + tag it with our write_token (app-private pasteboard format), but ONLY
    /// if the clipboard's change counter still equals `expected_change` (checked while
    /// holding the clipboard lock). If it differs, the user copied something between our
    /// decision to write and now — ABANDON (return false) rather than destroying their
    /// fresh copy. Returns true iff the write happened.
    fn write_text(&self, text: &str, write_token: [u8; 16], expected_change: i64) -> bool;
    /// Write a PNG image + tag with write_token (same CAS semantics). Default: no-op.
    fn write_image(&self, _png: &[u8], _write_token: [u8; 16], _expected_change: i64) -> bool {
        false
    }
    /// Write text plus an optional RTF representation (preserves formatting) + tag with
    /// write_token (same CAS semantics). Default: plain text only.
    fn write_rich(&self, text: &str, _rtf: Option<&str>, write_token: [u8; 16], expected_change: i64) -> bool {
        self.write_text(text, write_token, expected_change)
    }
}
