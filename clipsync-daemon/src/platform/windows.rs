//! Real Windows clipboard via Win32 (windows crate). Changes are reported by
//! AddClipboardFormatListener (WM_CLIPBOARDUPDATE on a message-only window, see
//! `change_notifier`); GetClipboardSequenceNumber stays the cheap "did it change" check
//! the engine's 250ms tick also uses, as a backstop. Writes tag content with an app-private registered
//! clipboard format carrying our 16B write-token (loop guard), and reads the
//! ExcludeClipboardContentFromMonitorProcessing hint as a best-effort sensitive
//! skip. `::windows::` paths are used so the `windows` crate is unambiguous
//! relative to this module's name.

use super::dib;
use super::{ClipSnapshot, Clipboard, WriteOutcome};
use std::sync::OnceLock;
use std::time::Duration;
use ::windows::core::PCWSTR;
use ::windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use ::windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use ::windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};

const CF_UNICODETEXT: u32 = 13;
const CF_DIB: u32 = 8;
const CF_DIBV5: u32 = 17;
const MARKER_FMT_NAME: &str = "clipsync.write-token";
const EXCLUDE_FMT_NAME: &str = "ExcludeClipboardContentFromMonitorProcessing";
/// DWORD opt-outs: an app SETS these to 0 to keep content out of Windows Clipboard
/// History / Cloud Clipboard (the mechanism Firefox/KeePass/1Password use). Excluded
/// only when present AND equal to 0 — mere absence must NOT mark content sensitive.
const CAN_INCLUDE_FMT_NAME: &str = "CanIncludeInClipboardHistory";
const CAN_UPLOAD_FMT_NAME: &str = "CanUploadToCloudClipboard";
/// Registered "PNG" clipboard format. Snip & Sketch (Win+Shift+S), the Snipping
/// Tool and browsers all publish image data under this name, so reading/writing it
/// is the lossless fast path; CF_DIB is the universal fallback.
const PNG_FMT_NAME: &str = "PNG";
const RTF_FMT_NAME: &str = "Rich Text Format";
const MAX_CHARS: usize = 256 * 1024; // bound the NUL scan

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn register_format(name: &str) -> u32 {
    let w = wide(name);
    unsafe { RegisterClipboardFormatW(PCWSTR(w.as_ptr())) }
}

fn marker_fmt() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| register_format(MARKER_FMT_NAME))
}

fn exclude_fmt() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| register_format(EXCLUDE_FMT_NAME))
}

fn png_fmt() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| register_format(PNG_FMT_NAME))
}

fn rtf_fmt() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| register_format(RTF_FMT_NAME))
}

fn can_include_fmt() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| register_format(CAN_INCLUDE_FMT_NAME))
}

fn can_upload_fmt() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| register_format(CAN_UPLOAD_FMT_NAME))
}

/// Read one clipboard format into a Vec. MUST be called with the clipboard already
/// open. Returns None if the format is absent / empty / unlockable.
unsafe fn read_global(fmt: u32) -> Option<Vec<u8>> {
    if IsClipboardFormatAvailable(fmt).is_err() {
        return None;
    }
    let h = GetClipboardData(fmt).ok()?;
    let hg = HGLOBAL(h.0);
    let size = GlobalSize(hg);
    if size == 0 {
        return None;
    }
    let ptr = GlobalLock(hg) as *const u8;
    if ptr.is_null() {
        return None;
    }
    let mut buf = vec![0u8; size];
    std::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), size);
    let _ = GlobalUnlock(hg);
    Some(buf)
}

/// Read a clipboard format holding a single DWORD (u32). None if absent/too-small.
/// MUST be called with the clipboard already open.
unsafe fn read_dword(fmt: u32) -> Option<u32> {
    if IsClipboardFormatAvailable(fmt).is_err() {
        return None;
    }
    let h = GetClipboardData(fmt).ok()?;
    let hg = HGLOBAL(h.0);
    if GlobalSize(hg) < 4 {
        return None;
    }
    let ptr = GlobalLock(hg) as *const u8;
    if ptr.is_null() {
        return None;
    }
    let mut b = [0u8; 4];
    std::ptr::copy_nonoverlapping(ptr, b.as_mut_ptr(), 4);
    let _ = GlobalUnlock(hg);
    Some(u32::from_ne_bytes(b))
}

/// Write one clipboard format from a byte slice. MUST be called with the clipboard
/// already open + emptied. Returns whether `SetClipboardData` actually succeeded —
/// the old version discarded every error and unconditionally reported success, so a
/// silently-failed write (e.g. NULL clipboard owner after `OpenClipboard(NULL)`) was
/// indistinguishable from a real one and the marker could go unwritten. On failure
/// `SetClipboardData` does NOT take ownership of the HGLOBAL, so we free it here to
/// avoid leaking a handle on every failed write.
unsafe fn set_global(fmt: u32, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, bytes.len()) else {
        return false;
    };
    let ptr = GlobalLock(hg) as *mut u8;
    if ptr.is_null() {
        let _ = GlobalFree(hg);
        return false;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
    let _ = GlobalUnlock(hg);
    if SetClipboardData(fmt, HANDLE(hg.0)).is_ok() {
        true // ownership transferred to the system
    } else {
        let _ = GlobalFree(hg); // ownership NOT transferred on failure
        false
    }
}

/// Write UTF-16 text as CF_UNICODETEXT. Returns whether `SetClipboardData` succeeded;
/// frees the HGLOBAL on failure (ownership only transfers on success).
unsafe fn set_text_utf16(text: &str) -> bool {
    let w = wide(text);
    let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2) else {
        return false;
    };
    let ptr = GlobalLock(hg) as *mut u16;
    if ptr.is_null() {
        let _ = GlobalFree(hg);
        return false;
    }
    std::ptr::copy_nonoverlapping(w.as_ptr(), ptr, w.len());
    let _ = GlobalUnlock(hg);
    if SetClipboardData(CF_UNICODETEXT, HANDLE(hg.0)).is_ok() {
        true
    } else {
        let _ = GlobalFree(hg);
        false
    }
}

pub struct WindowsClipboard;

impl WindowsClipboard {
    pub fn new() -> Self {
        WindowsClipboard
    }
}

impl Default for WindowsClipboard {
    fn default() -> Self {
        Self::new()
    }
}

/// Executable name (lower case) of the process that owns the clipboard, i.e. the app that
/// copied. GetClipboardOwner needs no OpenClipboard.
unsafe fn owner_exe() -> Option<String> {
    use ::windows::core::PWSTR;
    use ::windows::Win32::Foundation::CloseHandle;
    use ::windows::Win32::System::DataExchange::GetClipboardOwner;
    use ::windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
    use ::windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    let hwnd = GetClipboardOwner().ok()?;
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 {
        return None;
    }
    let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
    let _ = CloseHandle(h);
    r.ok()?;
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    path.rsplit(['\\', '/']).next().map(|s| s.to_ascii_lowercase())
}

/// WM_CLIPBOARDUPDATE listener: one message-only window on its own thread, started once per
/// process. Microsoft's guidance is to use this instead of polling the sequence number.
mod listener {
    use std::sync::{Arc, OnceLock};
    use tokio::sync::Notify;
    use ::windows::core::PCWSTR;
    use ::windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use ::windows::Win32::System::DataExchange::AddClipboardFormatListener;
    use ::windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use ::windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW, HWND_MESSAGE, MSG, WINDOW_EX_STYLE,
        WINDOW_STYLE, WM_CLIPBOARDUPDATE, WNDCLASSW,
    };

    static NOTIFY: OnceLock<Option<Arc<Notify>>> = OnceLock::new();

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_CLIPBOARDUPDATE {
            if let Some(Some(n)) = NOTIFY.get() {
                n.notify_one();
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, w, l)
    }

    pub(super) fn start() -> Option<Arc<Notify>> {
        NOTIFY
            .get_or_init(|| {
                let n = Arc::new(Notify::new());
                let (tx, rx) = std::sync::mpsc::channel::<bool>();
                let spawned = std::thread::Builder::new().name("clipboard-listener".into()).spawn(move || unsafe {
                    let class: Vec<u16> = "ClipsyncClipboardListener\0".encode_utf16().collect();
                    let hinst = GetModuleHandleW(None).ok().map(Into::into).unwrap_or_default();
                    let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst, lpszClassName: PCWSTR(class.as_ptr()), ..Default::default() };
                    RegisterClassW(&wc);
                    let hwnd = CreateWindowExW(
                        WINDOW_EX_STYLE(0), PCWSTR(class.as_ptr()), PCWSTR(class.as_ptr()), WINDOW_STYLE(0),
                        0, 0, 0, 0, HWND_MESSAGE, None, hinst, None,
                    );
                    let ok = match hwnd {
                        Ok(h) => AddClipboardFormatListener(h).is_ok(),
                        Err(_) => false,
                    };
                    let _ = tx.send(ok);
                    if !ok {
                        return;
                    }
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        DispatchMessageW(&msg);
                    }
                });
                match spawned.ok().and_then(|_| rx.recv_timeout(std::time::Duration::from_secs(2)).ok()) {
                    Some(true) => Some(n),
                    _ => {
                        tracing::warn!("clipboard listener unavailable; falling back to polling");
                        None
                    }
                }
            })
            .clone()
    }
}

/// The clipboard is a global lock; OpenClipboard often fails while another app
/// holds it. Retry with bounded backoff (spec v1.1 §6 / review item).
unsafe fn open_with_backoff() -> bool {
    for i in 0..6u64 {
        if OpenClipboard(None).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10 * (i + 1)));
    }
    false
}

impl Clipboard for WindowsClipboard {
    fn change_count(&self) -> i64 {
        unsafe { GetClipboardSequenceNumber() as i64 }
    }

    fn change_notifier(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        listener::start()
    }

    fn snapshot(&self) -> ClipSnapshot {
        unsafe {
            let cc = GetClipboardSequenceNumber() as i64;
            let source_app = owner_exe();
            if !open_with_backoff() {
                // Couldn't open the clipboard (lock contention) — a TRANSIENT read failure, not
                // "read ok but empty". read_ok=false tells poll to retry rather than swallow it.
                return ClipSnapshot {
                    unanswered: false,
                    read_ok: false,
                    change_count: cc,
                    text: None,
                    image: None,
                    rtf: None,
                    concealed: false,
                    transient: false,
                    our_marker: None,
                    remote: false,
                    source_app: None,
                };
            }

            let mut text = None;
            if IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() {
                if let Ok(h) = GetClipboardData(CF_UNICODETEXT) {
                    let hg = HGLOBAL(h.0);
                    let ptr = GlobalLock(hg) as *const u16;
                    if !ptr.is_null() {
                        // Bound the NUL scan by the actual allocation (GlobalSize/2 u16 units),
                        // not just MAX_CHARS: a malformed HGLOBAL with no NUL terminator inside
                        // its size would otherwise be read past its end (out-of-bounds read).
                        let cap = MAX_CHARS.min(GlobalSize(hg) / 2);
                        let mut len = 0usize;
                        while len < cap && *ptr.add(len) != 0 {
                            len += 1;
                        }
                        let slice = std::slice::from_raw_parts(ptr, len);
                        text = Some(String::from_utf16_lossy(slice));
                        let _ = GlobalUnlock(hg);
                    }
                }
            }

            // sensitive-content exclusion: presence-based Exclude…MonitorProcessing, OR
            // the DWORD opt-outs CanIncludeInClipboardHistory / CanUploadToCloudClipboard == 0.
            let concealed = IsClipboardFormatAvailable(exclude_fmt()).is_ok()
                || read_dword(can_include_fmt()) == Some(0)
                || read_dword(can_upload_fmt()) == Some(0);

            let mut our_marker = None;
            if IsClipboardFormatAvailable(marker_fmt()).is_ok() {
                if let Ok(h) = GetClipboardData(marker_fmt()) {
                    let hg = HGLOBAL(h.0);
                    let size = GlobalSize(hg);
                    let ptr = GlobalLock(hg) as *const u8;
                    if !ptr.is_null() {
                        if size >= 16 {
                            let mut buf = [0u8; 16];
                            std::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), 16);
                            our_marker = Some(buf);
                        }
                        let _ = GlobalUnlock(hg); // always unlock a successful lock (was skipped for size<16)
                    }
                }
            }

            // image: prefer the lossless registered "PNG" format (screenshot tools +
            // browsers set it), else convert CF_DIBV5/CF_DIB so classic PrintScreen and
            // Win32 apps still sync. A copied image often also carries a tiny text rep;
            // poll_clipboard gives the image precedence.
            let mut image = read_global(png_fmt()).filter(|b| b.len() > 8);
            if image.is_none() {
                if let Some(raw) = read_global(CF_DIBV5).or_else(|| read_global(CF_DIB)) {
                    image = dib::dib_to_png(&raw);
                }
            }

            // rtf (rich text — preserves formatting)
            let rtf = read_global(rtf_fmt()).map(|b| String::from_utf8_lossy(&b).into_owned());

            let _ = CloseClipboard();
            ClipSnapshot {
                unanswered: false,
                read_ok: true,
                change_count: cc,
                text,
                image,
                rtf,
                concealed,
                transient: false,
                our_marker,
                remote: false,
                source_app,
            }
        }
    }

    fn write_rich(&self, text: &str, rtf: Option<&str>, write_token: [u8; 16], expected_change: i64) -> WriteOutcome {
        let Some(rtf) = rtf else {
            return self.write_text(text, write_token, expected_change);
        };
        unsafe {
            if !open_with_backoff() {
                return WriteOutcome::Failed;
            }
            // CAS: the user may have copied something during the backoff — abandon rather
            // than EmptyClipboard over their fresh copy (the clip is already in history).
            if GetClipboardSequenceNumber() as i64 != expected_change {
                let _ = CloseClipboard();
                return WriteOutcome::Abandoned;
            }
            let _ = EmptyClipboard();
            let ok_text = set_text_utf16(text);
            // "Rich Text Format" is raw RTF bytes (ASCII)
            let _ = set_global(rtf_fmt(), rtf.as_bytes());
            let _ = set_global(marker_fmt(), &write_token);
            // Read our own post-write sequence WHILE still holding the clipboard lock, before
            // CloseClipboard — otherwise a user copy in the Close→read gap gets absorbed into
            // last_change and that copy is never re-detected. Written only if the primary landed.
            let seq = GetClipboardSequenceNumber() as i64;
            let _ = CloseClipboard();
            if ok_text { WriteOutcome::Written(seq) } else { WriteOutcome::Failed }
        }
    }

    fn write_text(&self, text: &str, write_token: [u8; 16], expected_change: i64) -> WriteOutcome {
        unsafe {
            if !open_with_backoff() {
                return WriteOutcome::Failed;
            }
            if GetClipboardSequenceNumber() as i64 != expected_change {
                let _ = CloseClipboard();
                return WriteOutcome::Abandoned;
            }
            let _ = EmptyClipboard();
            let ok_text = set_text_utf16(text);
            // app-private write-token marker (loop-guard fast path; non-fatal if it fails)
            let _ = set_global(marker_fmt(), &write_token);
            let seq = GetClipboardSequenceNumber() as i64; // read while still holding the lock
            let _ = CloseClipboard();
            if ok_text { WriteOutcome::Written(seq) } else { WriteOutcome::Failed }
        }
    }

    fn write_image(&self, png: &[u8], write_token: [u8; 16], expected_change: i64) -> WriteOutcome {
        // Build both DIBs before touching the clipboard (decode can fail) so we never
        // clear the clipboard for nothing. CF_DIBV5 defines the alpha channel so
        // alpha-aware apps render transparency; the opaque CF_DIB is a visible fallback
        // for apps that read CF_DIB and honor its "undefined" 4th byte (which used to
        // make transparent images paste as blank).
        let Some((dibv5, dib)) = dib::png_to_clipboard_dibs(png) else {
            return WriteOutcome::Failed;
        };
        unsafe {
            if !open_with_backoff() {
                return WriteOutcome::Failed;
            }
            if GetClipboardSequenceNumber() as i64 != expected_change {
                let _ = CloseClipboard();
                return WriteOutcome::Abandoned;
            }
            let _ = EmptyClipboard();
            // CF_DIBV5 (alpha-defined) first, then an opaque CF_DIB fallback, plus the
            // registered "PNG" format for apps that prefer lossless; plus our write-token
            // marker (loop guard).
            let ok_v5 = set_global(CF_DIBV5, &dibv5);
            let ok_dib = set_global(CF_DIB, &dib);
            let ok_png = set_global(png_fmt(), png);
            let _ = set_global(marker_fmt(), &write_token);
            let seq = GetClipboardSequenceNumber() as i64; // read while still holding the lock
            let _ = CloseClipboard();
            // Written if any pasteable image format landed.
            if ok_v5 || ok_dib || ok_png { WriteOutcome::Written(seq) } else { WriteOutcome::Failed }
        }
    }

    // Password-manager-style private write (offline pair code): ExcludeClipboardContentFrom-
    // MonitorProcessing plus the DWORD=0 history/cloud opt-outs — the exact signals our own
    // snapshot's sensitive-content detection honors, so the secret never enters history or
    // sync (and Windows Clipboard History / Cloud Clipboard ignore it too). FAIL-CLOSED:
    // every marker must actually land — otherwise the UI would claim "private copy" while
    // the content sits on the clipboard unprotected.
    fn write_concealed_text(&self, text: &str) -> WriteOutcome {
        unsafe {
            if !open_with_backoff() {
                return WriteOutcome::Failed;
            }
            if EmptyClipboard().is_err() {
                let _ = CloseClipboard();
                return WriteOutcome::Failed;
            }
            let ok_text = set_text_utf16(text);
            let ok_excl = set_global(exclude_fmt(), &[1u8]); // presence = excluded from monitor processing
            let zero = 0u32.to_le_bytes();
            let ok_inc = set_global(can_include_fmt(), &zero);
            let ok_upd = set_global(can_upload_fmt(), &zero);
            let seq = GetClipboardSequenceNumber() as i64; // read while still holding the lock
            let _ = CloseClipboard();
            if ok_text && ok_excl && ok_inc && ok_upd { WriteOutcome::Written(seq) } else { WriteOutcome::Failed }
        }
    }
}
