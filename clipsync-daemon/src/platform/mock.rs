//! In-memory clipboard. Two daemons on one machine each own a MockClipboard so
//! they behave like independent devices. `user_copy` simulates a real user copy
//! (clears our marker); `write_text` (trait) simulates the daemon applying a
//! remote clip (sets our marker so the poll loop won't echo it back).

use super::{ClipSnapshot, Clipboard, ReadScope, WriteOutcome};
use std::sync::Mutex;

#[derive(Default)]
struct Inner {
    change: i64,
    text: Option<String>,
    image: Option<Vec<u8>>,
    concealed: bool,
    transient: bool,
    marker: Option<[u8; 16]>,
    remote: bool,
    /// Last value the engine passed to set_read_remote (mirrors the macOS backend: a remote
    /// item's payload is withheld while it is false).
    read_remote: bool,
    /// read_remote at every snapshot(), in call order (tests prove what the engine allowed).
    read_remote_log: Vec<bool>,
    source_app: Option<String>,
    read_fail: bool, // simulate a transient snapshot read failure (Windows OpenClipboard loss)
    /// The next N scoped reads find the content offered but never delivered.
    unanswered: u32,
    rtf_log: Vec<Option<String>>, // every rtf the engine tried to push via write_rich
    /// Read off the session thread, like the macOS backend (env CLIPSYNC_MOCK_OFF_THREAD=1).
    off_thread: bool,
    /// Each snapshot first sleeps this long: a slow source app (env CLIPSYNC_MOCK_READ_DELAY_MS).
    read_delay: std::time::Duration,
    /// change_count cadence (env CLIPSYNC_MOCK_POLL_MS); None = the engine default.
    poll_interval: Option<std::time::Duration>,
}

fn env_ms(name: &str) -> Option<std::time::Duration> {
    std::env::var(name).ok()?.parse::<u64>().ok().map(std::time::Duration::from_millis)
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

    /// The CLI's mock (`--clipboard mock`): test knobs from the environment, for E2E scripts.
    pub fn from_env() -> Self {
        let m = Self::new();
        {
            let mut g = m.inner.lock().unwrap();
            g.off_thread = std::env::var("CLIPSYNC_MOCK_OFF_THREAD").is_ok_and(|v| v == "1");
            g.read_delay = env_ms("CLIPSYNC_MOCK_READ_DELAY_MS").unwrap_or_default();
            g.poll_interval = env_ms("CLIPSYNC_MOCK_POLL_MS");
        }
        m
    }

    /// Read off the session thread (as macOS does), each read taking `delay`.
    pub fn set_off_thread(&self, on: bool, delay: std::time::Duration) {
        let mut g = self.inner.lock().unwrap();
        g.off_thread = on;
        g.read_delay = delay;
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
        g.remote = false;
        g.source_app = None;
    }

    /// Simulate a copy made in a given app (filters by source app).
    pub fn user_copy_from(&self, text: &str, app: &str) {
        self.user_copy(text, false, false);
        self.inner.lock().unwrap().source_app = Some(app.to_string());
    }

    /// Simulate an item arriving through Apple's Universal Clipboard.
    pub fn universal_clipboard_copy(&self, text: &str) {
        self.user_copy(text, false, false);
        self.inner.lock().unwrap().remote = true;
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
        g.remote = false;
        g.source_app = None;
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

    /// Simulate a source app that offers its content but does not deliver it for the next `n` reads.
    pub fn set_unanswered(&self, n: u32) {
        self.inner.lock().unwrap().unanswered = n;
    }

    /// Every RTF payload the engine attempted to push to the OS clipboard, in call order
    /// (engine tests assert the MAX_RTF_BYTES filter guards this path, not just history).
    pub fn rtf_log(&self) -> Vec<Option<String>> {
        self.inner.lock().unwrap().rtf_log.clone()
    }

    /// The read_remote value in force at each snapshot() so far, in call order.
    pub fn read_remote_log(&self) -> Vec<bool> {
        self.inner.lock().unwrap().read_remote_log.clone()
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
        let mut g = self.inner.lock().unwrap();
        let allowed = g.read_remote;
        g.read_remote_log.push(allowed);
        // Same rule as MacosClipboard::read_board: flags only, no payload.
        let withheld = g.concealed || g.transient || (g.remote && !g.read_remote);
        ClipSnapshot {
            read_ok: !g.read_fail,
            change_count: g.change,
            text: if withheld || g.unanswered > 0 { None } else { g.text.clone() },
            image: if withheld || g.unanswered > 0 { None } else { g.image.clone() },
            rtf: None,
            concealed: g.concealed,
            transient: g.transient,
            our_marker: g.marker,
            remote: g.remote,
            source_app: g.source_app.clone(),
            unanswered: g.unanswered > 0,
        }
    }

    /// The delay comes AFTER the capture: a slow read hands back the board as it was when the read
    /// began, by which time the user may have copied again.
    fn snapshot_scoped(&self, scope: ReadScope) -> ClipSnapshot {
        let delay = {
            let mut g = self.inner.lock().unwrap();
            g.read_remote = scope.remote;
            g.read_delay
        };
        let snap = self.snapshot();
        {
            let mut g = self.inner.lock().unwrap();
            g.unanswered = g.unanswered.saturating_sub(1);
        }
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        snap
    }

    fn read_off_thread(&self) -> bool {
        self.inner.lock().unwrap().off_thread
    }

    fn poll_interval(&self) -> std::time::Duration {
        self.inner.lock().unwrap().poll_interval.unwrap_or(std::time::Duration::from_millis(250))
    }

    fn set_read_remote(&self, on: bool) {
        self.inner.lock().unwrap().read_remote = on;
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
        g.remote = false;
        g.source_app = None;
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
        g.remote = false;
        g.source_app = None;
        WriteOutcome::Written(g.change)
    }

    // Record the RTF the engine tried to push (the trait default would silently drop it),
    // then behave exactly like the default: a plain text write with the same CAS.
    fn write_rich(&self, text: &str, rtf: Option<&str>, write_token: [u8; 16], expected_change: i64) -> WriteOutcome {
        self.inner.lock().unwrap().rtf_log.push(rtf.map(|s| s.to_string()));
        self.write_text(text, write_token, expected_change)
    }

    // Faithful private-write simulation: content lands marked concealed+transient, exactly
    // like the real macOS/Windows backends — so the engine's snapshot skips it (no history,
    // no broadcast). Without this override the default fallback would do a PLAIN write and
    // the "secret" would sync on non-macOS/Windows test harnesses.
    fn write_concealed_text(&self, text: &str) -> WriteOutcome {
        let mut g = self.inner.lock().unwrap();
        g.change += 1;
        g.text = Some(text.to_string());
        g.image = None;
        g.concealed = true;
        g.transient = true;
        g.remote = false;
        g.source_app = None;
        g.marker = None; // no write-token: the concealed flag alone takes it out of the sync path
        WriteOutcome::Written(g.change)
    }
}
