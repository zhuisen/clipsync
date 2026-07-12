//! Real Windows clipboard via Win32 (windows crate). P0 uses a polling model
//! (GetClipboardSequenceNumber), symmetric with the macOS changeCount backend;
//! the event-driven AddClipboardFormatListener path is a later refinement
//! (see spike-0/README.md). Writes tag content with an app-private registered
//! clipboard format carrying our 16B write-token (loop guard), and reads the
//! ExcludeClipboardContentFromMonitorProcessing hint as a best-effort sensitive
//! skip. `::windows::` paths are used so the `windows` crate is unambiguous
//! relative to this module's name.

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
const BI_BITFIELDS: u32 = 3;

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

/// Offset of the pixel array inside a packed DIB (CF_DIB/CF_DIBV5): header bytes +
/// any BI_BITFIELDS masks (only present for the bare 40-byte header; V4/V5 carry
/// masks inside the header) + palette (<=8bpp). Used to synthesize a BITMAPFILEHEADER.
fn dib_pixel_offset(dib: &[u8]) -> Option<usize> {
    if dib.len() < 40 {
        return None;
    }
    let bi_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?) as usize;
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().ok()?) as usize;
    let palette = if bit_count <= 8 {
        let n = if clr_used != 0 { clr_used } else { 1usize << bit_count };
        n * 4
    } else {
        0
    };
    let masks = if compression == BI_BITFIELDS && bi_size == 40 { 12 } else { 0 };
    Some(bi_size + masks + palette)
}

/// Wrap a packed DIB into a BMP file (prepend a BITMAPFILEHEADER) and re-encode as
/// PNG so it flows through the same path as macOS public.png images.
fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let pix_off = dib_pixel_offset(dib)?;
    let file_size = 14 + dib.len();
    let mut bmp = Vec::with_capacity(file_size);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&(file_size as u32).to_le_bytes());
    bmp.extend_from_slice(&0u16.to_le_bytes()); // bfReserved1
    bmp.extend_from_slice(&0u16.to_le_bytes()); // bfReserved2
    bmp.extend_from_slice(&((14 + pix_off) as u32).to_le_bytes()); // bfOffBits
    bmp.extend_from_slice(dib);
    let img = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp).ok()?;
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

/// Decode PNG and build a 32bpp bottom-up BGRA CF_DIB so any Windows app (Paint,
/// Word, ...) can paste a received image.
fn png_to_dib(png: &[u8]) -> Option<Vec<u8>> {
    if !crate::model::png_within_limits(png) {
        return None; // reject decompression bombs before the full decode + DIB allocation
    }
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    if w == 0 || h == 0 || w > i32::MAX as u32 || h > i32::MAX as u32 {
        return None;
    }
    let row_bytes = w as usize * 4;
    let mut out = Vec::with_capacity(40 + row_bytes * h as usize);
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize (BITMAPINFOHEADER)
    out.extend_from_slice(&(w as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&(h as i32).to_le_bytes()); // biHeight (+ = bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&((row_bytes * h as usize) as u32).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&2835i32.to_le_bytes()); // biXPelsPerMeter (~72dpi)
    out.extend_from_slice(&2835i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
    for y in (0..h).rev() {
        for x in 0..w {
            let p = rgba.get_pixel(x, y).0; // [R, G, B, A]
            out.push(p[2]);
            out.push(p[1]);
            out.push(p[0]);
            out.push(p[3]);
        }
    }
    Some(out)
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

    fn snapshot(&self) -> ClipSnapshot {
        unsafe {
            let cc = GetClipboardSequenceNumber() as i64;
            if !open_with_backoff() {
                // Couldn't open the clipboard (lock contention) — a TRANSIENT read failure, not
                // "read ok but empty". read_ok=false tells poll to retry rather than swallow it.
                return ClipSnapshot {
                    read_ok: false,
                    change_count: cc,
                    text: None,
                    image: None,
                    rtf: None,
                    concealed: false,
                    transient: false,
                    our_marker: None,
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
                if let Some(dib) = read_global(CF_DIBV5).or_else(|| read_global(CF_DIB)) {
                    image = dib_to_png(&dib);
                }
            }

            // rtf (rich text — preserves formatting)
            let rtf = read_global(rtf_fmt()).map(|b| String::from_utf8_lossy(&b).into_owned());

            let _ = CloseClipboard();
            ClipSnapshot {
                read_ok: true,
                change_count: cc,
                text,
                image,
                rtf,
                concealed,
                transient: false,
                our_marker,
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
        // Build the CF_DIB before touching the clipboard (decode can fail) so we never
        // clear the clipboard for nothing.
        let Some(dib) = png_to_dib(png) else {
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
            // CF_DIB for universal paste; the registered "PNG" format for apps that
            // prefer lossless; plus our write-token marker (loop guard).
            let ok_dib = set_global(CF_DIB, &dib);
            let ok_png = set_global(png_fmt(), png);
            let _ = set_global(marker_fmt(), &write_token);
            let seq = GetClipboardSequenceNumber() as i64; // read while still holding the lock
            let _ = CloseClipboard();
            // Written if either pasteable image format landed.
            if ok_dib || ok_png { WriteOutcome::Written(seq) } else { WriteOutcome::Failed }
        }
    }
}
