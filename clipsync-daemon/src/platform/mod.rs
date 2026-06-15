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
    /// Write text + tag it with our write_token (app-private pasteboard format).
    fn write_text(&self, text: &str, write_token: [u8; 16]);
    /// Write a PNG image + tag with write_token. Default: no-op (backends that
    /// don't support image writes yet).
    fn write_image(&self, _png: &[u8], _write_token: [u8; 16]) {}
    /// Write text plus an optional RTF representation (preserves formatting) + tag
    /// with write_token. Default: write plain text only (backends without rich support).
    fn write_rich(&self, text: &str, _rtf: Option<&str>, write_token: [u8; 16]) {
        self.write_text(text, write_token);
    }
}
