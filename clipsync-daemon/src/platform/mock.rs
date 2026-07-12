//! In-memory clipboard. Two daemons on one machine each own a MockClipboard so
//! they behave like independent devices. `user_copy` simulates a real user copy
//! (clears our marker); `write_text` (trait) simulates the daemon applying a
//! remote clip (sets our marker so the poll loop won't echo it back).

use super::{ClipSnapshot, Clipboard, WriteOutcome};
use std::sync::Mutex;

#[derive(Default)]
struct Inner {
    change: i64,
    text: Option<String>,
    image: Option<Vec<u8>>,
    concealed: bool,
    transient: bool,
    marker: Option<[u8; 16]>,
    read_fail: bool, // simulate a transient snapshot read failure (Windows OpenClipboard loss)
}

pub struct MockClipboard {
    inner: Mutex<Inner>,
}

impl MockClipboard {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Simulate a user copying something (external origin, no marker).
    pub fn user_copy(&self, text: &str, concealed: bool, transient: bool) {
        let mut g = self.inner.lock().unwrap();
        g.change += 1;
        g.text = Some(text.to_string());
        g.image = None;
        g.concealed = concealed;
        g.transient = transient;
        g.marker = None;
    }

    /// Simulate a user copying an image.
    pub fn user_copy_image(&self, png: Vec<u8>) {
        let mut g = self.inner.lock().unwrap();
        g.change += 1;
        g.text = None;
        g.image = Some(png);
        g.concealed = false;
        g.transient = false;
        g.marker = None;
    }

    pub fn current(&self) -> Option<String> {
        self.inner.lock().unwrap().text.clone()
    }

    pub fn current_image(&self) -> Option<Vec<u8>> {
        self.inner.lock().unwrap().image.clone()
    }

    /// Simulate a transient snapshot read failure (e.g. Windows OpenClipboard lock loss):
    /// the next snapshot() reports read_ok=false while change_count still reflects the change.
    pub fn set_read_fail(&self, fail: bool) {
        self.inner.lock().unwrap().read_fail = fail;
    }
}

impl Default for MockClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Clipboard for MockClipboard {
    fn change_count(&self) -> i64 {
        self.inner.lock().unwrap().change
    }

    fn snapshot(&self) -> ClipSnapshot {
        let g = self.inner.lock().unwrap();
        ClipSnapshot {
            read_ok: !g.read_fail,
            change_count: g.change,
            text: g.text.clone(),
            image: g.image.clone(),
            rtf: None,
            concealed: g.concealed,
            transient: g.transient,
            our_marker: g.marker,
        }
    }

    fn write_text(&self, text: &str, write_token: [u8; 16], expected_change: i64) -> WriteOutcome {
        let mut g = self.inner.lock().unwrap();
        if g.change != expected_change {
            return WriteOutcome::Abandoned; // CAS: the clipboard changed since the caller decided to write
        }
        g.change += 1;
        g.text = Some(text.to_string());
        g.image = None;
        g.concealed = false;
        g.transient = false;
        g.marker = Some(write_token);
        WriteOutcome::Written(g.change)
    }

    fn write_image(&self, png: &[u8], write_token: [u8; 16], expected_change: i64) -> WriteOutcome {
        let mut g = self.inner.lock().unwrap();
        if g.change != expected_change {
            return WriteOutcome::Abandoned;
        }
        g.change += 1;
        g.text = None;
        g.image = Some(png.to_vec());
        g.concealed = false;
        g.transient = false;
        g.marker = Some(write_token);
        WriteOutcome::Written(g.change)
    }
}
