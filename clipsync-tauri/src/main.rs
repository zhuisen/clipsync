#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! clipsync Tauri backend: runs the sync engine on a bg thread, exposes commands
//! to the Frost-styled web front-end, applies window vibrancy + a tray icon.

use base64::{engine::general_purpose::STANDARD, Engine};
use clipsync_daemon::platform::Clipboard;
use clipsync_daemon::sync::{self, CmdTx, Devices, EngineCmd, EngineFlags, Flags, History, Stash, StashStatus};
use clipsync_daemon::{config, crypto, model, pairing_ws};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, State, WindowEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

/// Default global hotkey. `CommandOrControl` maps to ⌘ on macOS and Ctrl on Windows,
/// so one accelerator covers both platforms.
const DEFAULT_HOTKEY: &str = "CommandOrControl+Shift+V";

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct AppState {
    history: History,
    stash: Stash,
    flags: Flags,
    cmd_tx: CmdTx,
    clipboard: Arc<dyn Clipboard>,
    cfg_path: PathBuf,
    device: String,
    configured: bool,
    popover_mode: Arc<AtomicBool>,
    pinned: Arc<AtomicBool>,
    devices: Devices,
    own_device: String,
    /// True while the left mouse button is held anywhere on the system (set by a macOS global
    /// monitor). The popover's blur auto-hide is suppressed while it's true, so a file drag from
    /// another app can reach the still-visible popover instead of it collapsing on focus loss.
    pointer_down: Arc<AtomicBool>,
    /// now_ms() of the last file dropped into the stash — the drag re-arm keeps the popover open
    /// (and focuses it) if a drop just landed, rather than hiding right after.
    last_drop_at: Arc<std::sync::atomic::AtomicU64>,
    /// Thumbnail data URLs for history/stash images, keyed by item key (ts_ms / stash id).
    /// The expensive decode+downscale+encode happens ONCE per image; the 300ms poll path
    /// then ships only cached ~10 KB thumbnails instead of re-encoding full screenshots
    /// (I-15/C1). Bounded by a simple reset (entries are tiny and cheap to rebuild).
    thumb_cache: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// Why the engine isn't running despite a configured account (e.g. the device identity
    /// couldn't be persisted). Surfaced via StateDto.engine_error; None in the normal case.
    engine_error: Option<String>,
}

/// Apply window chrome/size for the two floating modes.
fn apply_panel_mode(win: &tauri::WebviewWindow, popover: bool, saved: Option<(f64, f64)>) {
    use tauri::LogicalSize;
    if popover {
        // Do not toggle set_decorations dynamically on macOS as it can freeze the window.
        let _ = win.set_always_on_top(true);
        let _ = win.set_skip_taskbar(true);
        let _ = win.set_min_size(None::<LogicalSize<f64>>);
    } else {
        let _ = win.set_always_on_top(false);
        let _ = win.set_skip_taskbar(false);
        // the large-window mode uses the 2-pane Notes browser (198px sidebar + list),
        // so enforce a minimum that keeps both panes usable.
        let _ = win.set_min_size(Some(LogicalSize::new(640.0, 460.0)));
    }
    // The popover is a fixed menu-bar dropdown — always its own compact size, never the
    // (shared) saved size, which is the large window's. The large window honors a saved
    // user-resized size, falling back to the default (also when a stale narrow size from
    // an older single-column build would break the 2-pane browser).
    let (w, h) = if popover {
        (340.0, 440.0) // design 03: menu-bar popover width 340
    } else {
        match saved {
            Some((sw, sh)) if sw >= 720.0 => (sw, sh),
            _ => (900.0, 620.0),
        }
    };
    let _ = win.set_size(LogicalSize::new(w, h));
}

/// Show + focus the panel and tell the front-end to reset to the main clipboard view.
/// Used for every user-initiated REOPEN (hotkey, tray) so the transient config overlay
/// never persists as the landing view. NOT used by set_panel_mode's show (the config
/// panel is open there while the user switches modes — resetting would close it).
fn show_panel(w: &tauri::WebviewWindow) {
    let _ = w.show();
    let _ = w.set_focus();
    let _ = w.emit("reset-view", ());
}

/// Show/focus the panel when hidden or behind; hide it when it's already frontmost.
fn toggle_main_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let visible = w.is_visible().unwrap_or(false);
        let focused = w.is_focused().unwrap_or(false);
        if visible && focused {
            let _ = w.hide();
        } else {
            show_panel(&w);
        }
    }
}

/// (Re)register the global hotkey. Returns Err on parse failure or OS-level conflict
/// (another app already owns the combo); the caller logs rather than crashing.
/// `prev` = the currently-armed accelerator, if any: the NEW binding is registered FIRST
/// and the old one dropped only after success — the old flow (unregister_all up front)
/// left NO hotkey at all when the new registration conflicted.
fn apply_hotkey(app: &tauri::AppHandle, accel: &str, prev: Option<&str>) -> Result<(), String> {
    use tauri_plugin_global_shortcut::Shortcut;
    let shortcut: Shortcut = accel
        .parse()
        .map_err(|e| format!("无法解析快捷键 '{accel}': {e}"))?;
    let gs = app.global_shortcut();
    if prev.is_none() {
        // startup / rollback: clean slate. A FAILED unregister_all must surface — returning
        // Ok here cannot prove the previous bindings are actually gone.
        gs.unregister_all().map_err(|e| format!("清除旧快捷键失败: {e}"))?;
    }
    match gs.on_shortcut(shortcut, |app, _sc, event| {
        if event.state() == ShortcutState::Pressed {
            toggle_main_window(app);
        }
    }) {
        Ok(()) => {}
        Err(e) => {
            // Same accel as the armed one: a duplicate-registration error just means it is
            // ALREADY armed (the fix path for a genuinely conflicting combo is picking a
            // different one, which never hits this branch).
            if prev != Some(accel) {
                return Err(e.to_string());
            }
        }
    }
    if let Some(p) = prev {
        if p != accel {
            if let Ok(ps) = p.parse::<Shortcut>() {
                let _ = gs.unregister(ps); // old binding dropped only after the new one armed
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct ItemDto {
    /// UI identity: the item's CONTENT fingerprint (ts_ms is only millisecond-resolution
    /// and collides across devices — a collision used to copy/pin the WRONG item).
    key: String,
    kind: String,
    from_self: bool,
    device: String, // resolved originating-device name (label), not "本机/远端"
    ts: u64,
    title: String,
    image: Option<String>,
    pinned: bool,
}

/// Find a history item by UI key via the daemon's single identity resolver
/// (`clipsync_daemon::sync::clip_key_matches`): content fingerprint first (the modern
/// identity), with a ts_ms-string fallback for pre-fp legacy rows.
fn find_clip<'a>(history: &'a [clipsync_daemon::sync::HistoryItem], key: &str) -> Option<&'a clipsync_daemon::sync::HistoryItem> {
    history
        .iter()
        .find(|h| clipsync_daemon::sync::clip_key_matches(h, key))
}

#[derive(Serialize)]
struct StashDto {
    id: String,
    name: String,
    mime: String,
    size: usize,
    ts: u64,
    image: Option<String>,
    status: String, // "synced" | "uploading" | "failed"
    from_self: bool,
    device: String, // resolved originating-device name (which device uploaded it)
}

#[derive(Serialize)]
struct StateDto {
    configured: bool,
    device: String,
    history: Vec<ItemDto>,
    stash: Vec<StashDto>,
    /// 0=offline, 1=connecting, 2=online (engine connection state).
    sync_status: u32,
    /// Why the engine is NOT running despite a configured account (e.g. the device-identity
    /// couldn't be persisted). Surfaced in the UI so "engine off" is never mistaken for a
    /// network outage. None in the normal case.
    engine_error: Option<String>,
}

fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{};base64,{}", mime, STANDARD.encode(bytes))
}

/// Thumbnail for a list payload: cached ~96px data URL for `key`, generating on first use.
/// A PNG that fails the guard/decode yields NO image in the list payload (the card falls
/// back to its badge) — never a full-size fallback, or the pixel-bomb protection and the
/// whole point of the pipeline (no MBs through IPC) would both be defeated. Non-PNG
/// images (a JPEG stash) keep the full data URL for now (correctness over size).
fn thumb_for(cache: &std::sync::Mutex<std::collections::HashMap<String, String>>, key: &str, png: &[u8], mime: &str) -> Option<String> {
    if let Ok(m) = cache.lock() {
        if let Some(u) = m.get(key) {
            return Some(u.clone());
        }
    }
    let url = if mime == "image/png" {
        clipsync_daemon::model::thumbnail_data_url(png, 96)?
    } else {
        data_url(mime, png)
    };
    let mut m = cache.lock().ok()?;
    if m.len() >= 400 {
        m.clear(); // thumbnails are tiny and cheap to rebuild — the simplest bound
    }
    m.insert(key.to_string(), url.clone());
    Some(url)
}

fn classify(text: &str) -> &'static str {
    let t = text.trim();
    if t.starts_with("http://") || t.starts_with("https://") {
        "url"
    } else {
        "txt"
    }
}

fn guess_mime(name: &str) -> String {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn save_to_downloads(name: &str, bytes: &[u8]) -> Result<(String, bool), String> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map_err(|_| "no home".to_string())?;
    save_to_dir(&PathBuf::from(&home).join("Downloads"), name, bytes)
}

/// Write `bytes` to `target` ATOMICALLY: write a temp file in the same directory, then rename
/// it into place (rename is atomic on the same filesystem). A crash / disk-full / mid-write I/O
/// error leaves the temp file, never a half-written target, and never a torn overwrite of an
/// existing file (the reader either sees the whole old file or the whole new one).
fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = target.parent().ok_or("bad target path")?;
    let tmp = dir.join(format!(".clipsync-tmp-{}-{}", now_ms(), std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&tmp, target) {
        std::fs::remove_file(&tmp).ok();
        return Err(e.to_string());
    }
    Ok(())
}

/// Pick a non-colliding path in `dir`: `name`, then `name (2)`, `name (3)`, … with the counter
/// inserted BEFORE the extension ("report (2).pdf", not "report.pdf (2)"), matching how browsers
/// and the folder-extract path uniquify. Purely name-based (no write), so it's testable.
fn unique_target(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let mut n = 2;
    loop {
        let cand = dir.join(format!("{stem} ({n}){ext}"));
        if !cand.exists() {
            return cand;
        }
        n += 1;
        if n > 9999 {
            return dir.join(format!("{stem} ({}){ext}", now_ms())); // last-resort unique suffix
        }
    }
}

/// Core of `save_to_downloads`, parameterized on the destination dir for tests. Returns
/// `(path, already_present)`: `already_present == true` means a byte-identical file was already
/// there (a re-download of the SAME item) so nothing was written — the caller tells the user
/// "already in Downloads" instead of "saved", which is exactly the silent-no-op that made a
/// successful re-download look like a failure. Collision policy: a DIFFERENT same-named file is
/// saved as "<name> (2).ext", never overwritten. The write is atomic (temp + rename).
fn save_to_dir(dir: &Path, name: &str, bytes: &[u8]) -> Result<(String, bool), String> {
    // basename only — never let a remote name traverse out of Downloads. THEN neutralize ':':
    // a Windows drive-relative name like `C:evil.exe` has no slash, so basename keeps it whole,
    // but `Path::join` with a drive-prefixed component would escape into the CWD-relative drive
    // location. `:` is illegal in Windows filenames anyway, so `_` is lossless there.
    let base = name.rsplit(['/', '\\']).next().unwrap_or("file").replace(':', "_");
    let base = match base.trim() {
        "" | "." | ".." => "file",
        b => b,
    };
    std::fs::create_dir_all(dir).ok();
    let target = dir.join(base);
    let target = if target.exists() {
        // Size-gate the (possibly large) content read: a different size is already conclusive.
        let identical = std::fs::metadata(&target).map(|m| m.len()).ok() == Some(bytes.len() as u64)
            && std::fs::read(&target).map(|cur| cur == bytes).unwrap_or(false);
        if identical {
            return Ok((target.display().to_string(), true)); // same item already there — no write
        }
        unique_target(dir, base)
    } else {
        target
    };
    write_atomic(&target, bytes)?;
    Ok((target.display().to_string(), false))
}

// Minimal XML escaping for the LaunchAgent plist (macOS paths may legally contain & < > ").
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(target_os = "macos")]
fn set_login_item(enable: bool) -> std::io::Result<()> {
    let home = std::env::var("HOME").unwrap_or_default();
    let dir = format!("{home}/Library/LaunchAgents");
    let plist = format!("{dir}/com.clipsync.app.plist");
    if enable {
        let exe = std::env::current_exe()?.display().to_string();
        std::fs::create_dir_all(&dir).ok();
        let content = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.clipsync.app</string>
  <key>ProgramArguments</key><array><string>{}</string></array>
  <key>RunAtLoad</key><true/>
</dict></plist>"#,
            xml_escape(&exe) // a raw exe path with & or < would make the plist unparseable
        );
        std::fs::write(&plist, content)?;
        // Propagate launchctl's status: a written-but-unloadable plist must NOT report
        // success (the toggle would lie "on" while launchd never starts the app — the exact
        // bug the Windows branch fixed by checking reg.exe's exit code).
        let loaded = std::process::Command::new("launchctl")
            .args(["load", &plist])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !loaded {
            // Roll back the plist — and say so HONESTLY if the removal also fails (a
            // leftover plist would still start the app at login while we claim otherwise).
            return Err(match std::fs::remove_file(&plist) {
                Ok(()) => std::io::Error::new(std::io::ErrorKind::Other, "launchctl load 失败（已回滚 plist）"),
                Err(r) => std::io::Error::new(std::io::ErrorKind::Other, format!("launchctl load 失败，plist 回滚删除也失败: {r}（残留 {plist}，请手动删除）")),
            });
        }
    } else {
        // Verify the END STATE, not the command's exit code: launchctl unload exits non-zero
        // when the agent was never loaded (upgrade from an old build), which is fine — what
        // matters is that no loadable plist remains. A leftover plist means the app STILL
        // starts at login while the toggle says off — that's the error worth reporting.
        let _ = std::process::Command::new("launchctl").args(["unload", &plist]).status();
        if let Err(e) = std::fs::remove_file(&plist) {
            if std::path::Path::new(&plist).exists() {
                return Err(std::io::Error::new(std::io::ErrorKind::Other, format!("无法移除开机启动项（{e}），它仍然会生效，请手动删除 {plist}")));
            }
        }
    }
    Ok(())
}

// Windows: register under HKCU\...\Run (per-user, no admin) via the built-in reg.exe —
// same "shell out to the OS tool" shape as the macOS launchctl path. Previously this was a
// silent no-op that still returned Ok, so the settings toggle showed "on" while doing nothing.
#[cfg(target_os = "windows")]
fn set_login_item(enable: bool) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const NAME: &str = "Clipsync";
    // We are windows_subsystem="windows"; without this reg.exe would flash a console window.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if enable {
        // QUOTE the path: an unquoted Run value with a space (e.g. C:\Users\John Doe\...)
        // is split by CreateProcess at the space (CWE-428). The literal quotes go into the
        // registry value; Rust's Command escapes the arg correctly for reg.exe.
        let exe = format!("\"{}\"", std::env::current_exe()?.display());
        let ok = std::process::Command::new("reg")
            .args(["add", KEY, "/v", NAME, "/t", "REG_SZ", "/d", &exe, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            // Report failure so the toggle doesn't lie (the whole point of replacing the no-op).
            return Err(std::io::Error::new(std::io::ErrorKind::Other, "reg add (Run key) failed"));
        }
    } else {
        // Delete, then ALWAYS query (先删后查): the value must be GONE for the disable to
        // count as done. reg query exits 1 when the value is absent (= success); a spawn
        // failure means we cannot verify — that is reported, not assumed-away.
        let _ = std::process::Command::new("reg")
            .args(["delete", KEY, "/v", NAME, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        match std::process::Command::new("reg")
            .args(["query", KEY, "/v", NAME])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
        {
            Ok(s) if s.success() => {
                return Err(std::io::Error::new(std::io::ErrorKind::Other, "reg delete (Run key) failed — value still present"));
            }
            Ok(_) => {} // exit 1 = value absent, disabled for real
            Err(e) => {
                return Err(std::io::Error::new(std::io::ErrorKind::Other, format!("无法验证开机启动项已移除（reg query 无法执行: {e}）")));
            }
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn set_login_item(_enable: bool) -> std::io::Result<()> {
    Ok(())
}

// Keep the menu-bar popover open while the user drags a file in from another app. A file drag
// requires clicking the source app, which blurs clipsync and would auto-hide the popover before
// the drag arrives. We watch the LEFT MOUSE BUTTON globally (mouse events only → no Accessibility
// / Input-Monitoring TCC permission) and suppress the blur-hide while it's held; on release we
// re-arm: keep the panel up (+focus) if a file just dropped, else hide if still unfocused.
#[cfg(target_os = "macos")]
fn install_drag_monitor(
    app: tauri::AppHandle,
    pointer_down: Arc<AtomicBool>,
    popover: Arc<AtomicBool>,
    pinned: Arc<AtomicBool>,
    last_drop_at: Arc<std::sync::atomic::AtomicU64>,
) {
    use objc2_app_kit::{NSEvent, NSEventMask, NSEventType};
    use std::ptr::NonNull;
    let handler = block2::RcBlock::new(move |event: NonNull<NSEvent>| {
        let ty = unsafe { event.as_ref() }.r#type();
        if ty == NSEventType::LeftMouseDown {
            pointer_down.store(true, Ordering::Relaxed);
        } else if ty == NSEventType::LeftMouseUp {
            pointer_down.store(false, Ordering::Relaxed);
            if !popover.load(Ordering::Relaxed) || pinned.load(Ordering::Relaxed) {
                return;
            }
            // Re-arm after a short delay so a drop landing on us settles first (add_stash_path
            // stamps last_drop_at). Just dropped → keep the panel up + focus it; otherwise if the
            // drag/click went elsewhere (still unfocused), collapse as usual.
            let (app2, pop2, pin2, drop2, pd2) = (
                app.clone(),
                popover.clone(),
                pinned.clone(),
                last_drop_at.clone(),
                pointer_down.clone(),
            );
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if !pop2.load(Ordering::Relaxed) || pin2.load(Ordering::Relaxed) {
                    return;
                }
                let Some(w) = app2.get_webview_window("main") else {
                    return;
                };
                if now_ms().saturating_sub(drop2.load(Ordering::Relaxed)) < 800 {
                    let _ = w.show();
                    let _ = w.set_focus();
                } else if !pd2.load(Ordering::Relaxed) && !w.is_focused().unwrap_or(false) {
                    // Re-check pointer_down: a NEW drag may have started during the 200ms wait
                    // ("click to activate Finder, then grab a file") — don't hide the drop target.
                    let _ = w.hide();
                }
            });
        }
    });
    let mask = NSEventMask::LeftMouseDown | NSEventMask::LeftMouseUp;
    // The returned monitor object must stay alive for the monitor to keep firing; it lives for
    // the whole app, so leak it.
    let monitor = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &handler);
    std::mem::forget(monitor);
}

// ---------- commands ----------

#[tauri::command]
async fn get_state(state: State<'_, AppState>) -> Result<StateDto, String> {
    // Thumbnail pipeline: list payloads carry cached ~96px thumbnails, never full images,
    // and nothing is full-cloned per refresh — history/stash are read UNDER the lock into
    // DTOs directly, so a 200-item history of MB-scale screenshots no longer re-encodes
    // + ships hundreds of MB through IPC on every poll (I-15/C1). Async command, so the
    // (cache-miss) decode work stays off the UI thread.
    let devices = state.devices.lock().map(|v| v.clone()).unwrap_or_default();
    let own_device = state.own_device.clone();
    let own_name = if state.device.is_empty() { "本机".to_string() } else { state.device.clone() };
    let name_of = |origin: &str| -> String {
        if origin == own_device {
            own_name.clone()
        } else {
            devices
                .iter()
                .find(|d| d.device_id == origin)
                .map(|d| if d.label.is_empty() { "设备".to_string() } else { d.label.clone() })
                .unwrap_or_else(|| "其它设备".to_string())
        }
    };
    let items = {
        let history = state.history.lock().map_err(|_| "history lock")?;
        history
            .iter()
            .map(|h| {
                if let Some(img) = &h.image {
                    // UI + thumbnail-cache identity = content fingerprint (unique across
                    // devices); pre-fp legacy items fall back to their ts_ms string.
                    let key = h.fp.clone().unwrap_or_else(|| h.ts_ms.to_string());
                    ItemDto {
                        key: key.clone(),
                        kind: "img".into(),
                        from_self: h.from_self,
                        device: name_of(&h.origin),
                        ts: h.ts_ms,
                        title: format!("图片 · {} KB", img.len() / 1024),
                        image: thumb_for(&state.thumb_cache, &key, img, "image/png"),
                        pinned: h.pinned,
                    }
                } else {
                    let t = h.text.clone().unwrap_or_default();
                    ItemDto {
                        key: h.fp.clone().unwrap_or_else(|| h.ts_ms.to_string()),
                        kind: classify(&t).into(),
                        from_self: h.from_self,
                        device: name_of(&h.origin),
                        ts: h.ts_ms,
                        title: t,
                        image: None,
                        pinned: h.pinned,
                    }
                }
            })
            .collect::<Vec<_>>()
    };
    let stash_items = {
        let stash = state.stash.lock().map_err(|_| "stash lock")?;
        stash
            .iter()
            .map(|s| StashDto {
                id: s.id.clone(),
                name: s.name.clone(),
                mime: s.mime.clone(),
                size: s.bytes.len(),
                ts: s.ts_ms,
                image: if s.mime.starts_with("image/") {
                    thumb_for(&state.thumb_cache, &s.id, &s.bytes, &s.mime)
                } else {
                    None
                },
                status: match s.status {
                    StashStatus::Synced => "synced",
                    StashStatus::Uploading => "uploading",
                    StashStatus::Failed => "failed",
                }
                .to_string(),
                from_self: s.origin == own_device,
                device: name_of(&s.origin),
            })
            .collect::<Vec<_>>()
    };
    Ok(StateDto {
        configured: state.configured,
        device: state.device.clone(),
        history: items,
        stash: stash_items,
        sync_status: if state.configured {
            state.flags.conn_status.load(Ordering::SeqCst)
        } else {
            0
        },
        engine_error: state.engine_error.clone(),
    })
}

/// Full-resolution image for one history item, ON DEMAND (never shipped in list payloads).
/// Keyed by the item's CONTENT fingerprint (same identity as the thumbnail cache; a bare
/// millisecond ts is not unique across devices). Reserved for a future "view full image"
/// affordance; thumbnails cover the list views.
#[tauri::command]
fn get_clip_image(state: State<AppState>, key: String) -> Option<String> {
    let history = state.history.lock().ok()?;
    history
        .iter()
        .find(|h| clipsync_daemon::sync::clip_key_matches(h, &key))
        .and_then(|h| h.image.as_ref().map(|img| data_url("image/png", img)))
}

/// Cheap revision string (no image encoding) so the UI only re-renders on change.
#[tauri::command]
fn get_revision(state: State<AppState>) -> String {
    let h = state
        .history
        .lock()
        .map(|v| (v.len(), v.last().map(|x| x.ts_ms).unwrap_or(0)))
        .unwrap_or((0, 0));
    // include a count of not-yet-synced stash items so an in-place status flip
    // (uploading -> synced/failed) bumps the revision and the UI re-renders.
    let s = state
        .stash
        .lock()
        .map(|v| {
            let pending = v.iter().filter(|e| e.status != StashStatus::Synced).count();
            (v.len(), v.last().map(|x| x.ts_ms).unwrap_or(0), pending)
        })
        .unwrap_or((0, 0, 0));
    format!("{}-{}-{}-{}-{}-{}", h.0, h.1, s.0, s.1, s.2, state.flags.conn_status.load(Ordering::SeqCst))
}

#[tauri::command]
fn copy_item(state: State<AppState>, key: String) {
    let item = state
        .history
        .lock()
        .ok()
        .and_then(|v| find_clip(&v, &key).cloned());
    if let Some(item) = item {
        let token = crypto::random_bytes::<16>();
        // user explicitly picked this item -> write unconditionally (pass the current
        // change_count so the write-side CAS always passes).
        let exp = state.clipboard.change_count();
        if let Some(t) = &item.text {
            state.clipboard.write_rich(t, item.rtf.as_deref(), token, exp);
        } else if let Some(img) = &item.image {
            state.clipboard.write_image(img, token, exp);
        }
    }
}

/// Copy a history item as PLAIN text only (strip any RTF/formatting).
#[tauri::command]
fn copy_item_plain(state: State<AppState>, key: String) {
    let item = state
        .history
        .lock()
        .ok()
        .and_then(|v| find_clip(&v, &key).cloned());
    if let Some(item) = item {
        let token = crypto::random_bytes::<16>();
        let exp = state.clipboard.change_count();
        if let Some(t) = &item.text {
            state.clipboard.write_text(t, token, exp);
        } else if let Some(img) = &item.image {
            state.clipboard.write_image(img, token, exp);
        }
    }
}

#[tauri::command]
fn clear_history(state: State<AppState>) {
    if let Ok(mut v) = state.history.lock() {
        v.clear();
    }
}

/// Toggle the pinned flag on a history item (keyed by its UI key — the single identity
/// resolver in the daemon). Pinned items stay on top and survive the retention cap +
/// autoclean.
#[tauri::command]
fn toggle_pin(state: State<AppState>, key: String) {
    if let Ok(mut v) = state.history.lock() {
        if let Some(h) = v.iter_mut().find(|h| clipsync_daemon::sync::clip_key_matches(h, &key)) {
            h.pinned = !h.pinned;
        }
    }
}

/// Shown when a stash action is invoked before the device is configured — the engine isn't
/// running yet, so a raw `cmd_tx.send` would surface an opaque "sending on a closed channel".
const NOT_CONFIGURED_MSG: &str = "尚未配置设备，请先在配置面板填写或用配对码链接后再使用收纳箱";

/// Marker MIME for a stash item that is a zipped FOLDER (vs a user-uploaded plain .zip). It
/// rides in the existing per-item mime field (already carried through the chunk protocol to the
/// receiver), so folder support needs NO protocol change: the receiver auto-extracts only items
/// carrying this marker; a normal .zip the user added stays a plain download.
const FOLDER_ZIP_MIME: &str = "application/x-clipsync-folder+zip";
/// Hard ceiling on the total UNCOMPRESSED bytes of a folder we'll zip — bounds memory/time
/// before compression runs (the compressed result is separately capped at MAX_STASH_BYTES).
const MAX_FOLDER_UNCOMPRESSED: u64 = 500 * 1024 * 1024;

/// Zip a directory tree into an in-memory archive (deflate). Entries are stored under the
/// directory's own name (`<folder>/<relative path>`) so it extracts to one named folder.
/// Only REGULAR files are archived: symlinks are skipped (no loops / no escaping the tree) and
/// FIFOs/sockets/device files are skipped (reading a FIFO would block forever). Empty
/// subdirectories are preserved via explicit directory entries. The uncompressed total is
/// bounded (MAX_FOLDER_UNCOMPRESSED). Limitation: a non-UTF-8 entry name (possible on Linux;
/// effectively never on the macOS/Windows targets) is lossily encoded via to_string_lossy.
fn zip_dir_to_bytes(root: &Path) -> Result<Vec<u8>, String> {
    let top = root
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("文件夹名无效")?
        .to_string();
    let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::<u8>::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut total: u64 = 0;
    let mut file_count = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for ent in std::fs::read_dir(&dir).map_err(|e| format!("读取目录失败: {e}"))? {
            let path = ent.map_err(|e| e.to_string())?.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if meta.file_type().is_symlink() {
                continue; // skip symlinks: no cyclic loops, no escaping the tree
            }
            let rel = path.strip_prefix(root).map_err(|e| e.to_string())?;
            let name = format!("{top}/{}", rel.to_string_lossy().replace('\\', "/"));
            if meta.is_dir() {
                // Explicit directory entry so EMPTY subdirs survive on the receiver (non-empty
                // ones are implied by their files, but this keeps folder-in == folder-out).
                zw.add_directory(name, opts).map_err(|e| e.to_string())?;
                stack.push(path);
                continue;
            }
            if !meta.is_file() {
                continue; // skip FIFOs / sockets / device files — reading one blocks forever
            }
            total = total.saturating_add(meta.len());
            if total > MAX_FOLDER_UNCOMPRESSED {
                return Err(format!(
                    "文件夹过大（未压缩 > {}MB）",
                    MAX_FOLDER_UNCOMPRESSED / (1024 * 1024)
                ));
            }
            zw.start_file(name, opts).map_err(|e| e.to_string())?;
            let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
            use std::io::Write;
            zw.write_all(&bytes).map_err(|e| e.to_string())?;
            file_count += 1;
        }
    }
    if file_count == 0 {
        return Err("文件夹是空的（或只含空子目录）".into());
    }
    Ok(zw.finish().map_err(|e| e.to_string())?.into_inner())
}

/// Extract a folder-zip into `~/Downloads/<folder>/` (uniquified on collision), with zip-slip
/// protection: `enclosed_name()` returns None for any entry that escapes the root (`..`,
/// absolute, or a Windows drive prefix), so a hostile archive can't write outside the dir.
/// Returns the extraction directory. Only ever called on our own FOLDER_ZIP_MIME items.
fn extract_folder_zip(name: &str, bytes: &[u8]) -> Result<String, String> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map_err(|_| "no home".to_string())?;
    extract_folder_zip_into(&PathBuf::from(&home).join("Downloads"), name, bytes)
}

/// Core of `extract_folder_zip`, parameterized on the destination parent so it's testable
/// without touching process env or the real ~/Downloads.
fn extract_folder_zip_into(downloads: &Path, name: &str, bytes: &[u8]) -> Result<String, String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("folder").replace(':', "_");
    let base = base.strip_suffix(".zip").unwrap_or(&base);
    let base = match base.trim() {
        "" | "." | ".." => "folder",
        b => b,
    };
    std::fs::create_dir_all(downloads).map_err(|e| e.to_string())?;
    // Extract into a hidden TEMP dir first, then atomically rename into place: a mid-extraction
    // failure (disk full, illegal name on the target OS, zip-bomb abort) never leaves a
    // half-written folder, and a retry doesn't accumulate "(2)"/"(3)" partial copies.
    let mut tmp = downloads.join(format!(".clipsync-extract-{base}-{}", now_ms()));
    let mut t = 0u32;
    while tmp.exists() {
        t += 1;
        tmp = downloads.join(format!(".clipsync-extract-{base}-{}-{t}", now_ms()));
        if t > 999 {
            return Err("临时解压目录冲突".into());
        }
    }
    if let Err(e) = extract_all_into(&tmp, bytes) {
        std::fs::remove_dir_all(&tmp).ok();
        return Err(e);
    }
    // Uniquify the FINAL name right before the rename (minimize the collision window):
    // <base>, <base> (2), <base> (3), … — never clobber an existing folder.
    let mut dest = downloads.join(base);
    let mut n = 2;
    while dest.exists() {
        dest = downloads.join(format!("{base} ({n})"));
        n += 1;
        if n > 999 {
            std::fs::remove_dir_all(&tmp).ok();
            return Err("目标位置已有过多同名副本".into());
        }
    }
    if let Err(e) = std::fs::rename(&tmp, &dest) {
        std::fs::remove_dir_all(&tmp).ok();
        return Err(e.to_string());
    }
    Ok(dest.display().to_string())
}

/// Extract every SAFE entry of a folder-zip into `dest`, with zip-slip protection and a total
/// uncompressed-byte cap. The cap limits the ACTUAL decompressed stream (via Read::take), so a
/// lying zip header can't overrun it — defense-in-depth against a zip bomb from a peer whose
/// key was compromised (peers are otherwise E2EE-trusted).
fn extract_all_into(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Read;
    std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let mut written: u64 = 0;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|e| e.to_string())?;
        // zip-slip guard: None = the entry escapes the root, skip it.
        let Some(rel) = f.enclosed_name() else { continue };
        // strip the archive's top-level "<folder>/" so we don't double-nest under dest.
        let rel: PathBuf = rel.components().skip(1).collect();
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out = dest.join(&rel);
        if f.is_dir() {
            std::fs::create_dir_all(&out).ok();
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let allow = MAX_FOLDER_UNCOMPRESSED.saturating_sub(written);
        let mut w = std::fs::File::create(&out).map_err(|e| e.to_string())?;
        // read at most `allow + 1` real bytes: exceeding `allow` means we've blown the cap.
        let n = std::io::copy(&mut f.by_ref().take(allow + 1), &mut w).map_err(|e| e.to_string())?;
        written = written.saturating_add(n);
        if written > MAX_FOLDER_UNCOMPRESSED {
            return Err(format!(
                "解压内容过大（> {}MB），已中止",
                MAX_FOLDER_UNCOMPRESSED / (1024 * 1024)
            ));
        }
    }
    Ok(())
}

#[tauri::command]
async fn add_stash(state: State<'_, AppState>) -> Result<usize, String> {
    if !state.configured {
        return Err(NOT_CONFIGURED_MSG.into());
    }
    let files = rfd::AsyncFileDialog::new().pick_files().await;
    let Some(files) = files else { return Ok(0) };
    let mut n = 0usize;
    for f in files {
        let name = f.file_name();
        let bytes = f.read().await;
        if bytes.len() > sync::MAX_STASH_BYTES {
            continue;
        }
        let mime = guess_mime(&name);
        state
            .cmd_tx
            .send(EngineCmd::AddStash { name, mime, bytes })
            .map_err(|_| NOT_CONFIGURED_MSG.to_string())?; // engine not running (also covers a present-but-malformed group_key that the `configured` flag misses)
        n += 1;
    }
    Ok(n)
}

/// Turn a dropped/picked path into a stash payload (name, mime, bytes): a FOLDER is zipped into
/// one item marked FOLDER_ZIP_MIME (receiver auto-extracts); a plain file keeps its bytes +
/// guessed mime. Blocking (fs + deflate) — callers run it via spawn_blocking so the UI can't
/// freeze on a large item. `is_dir()` follows a symlinked top-level path (intended); inner
/// symlinks are skipped by the zip.
fn read_or_zip_path(path: &str) -> Result<(String, String, Vec<u8>), String> {
    let p = Path::new(path);
    if p.is_dir() {
        let folder = p.file_name().and_then(|n| n.to_str()).unwrap_or("folder");
        Ok((format!("{folder}.zip"), FOLDER_ZIP_MIME.to_string(), zip_dir_to_bytes(p)?))
    } else {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
        let mime = guess_mime(&name);
        Ok((name, mime, bytes))
    }
}

#[tauri::command]
async fn add_stash_path(state: State<'_, AppState>, path: String) -> Result<(), String> {
    // Stamp the drop time FIRST — before the (possibly slow) read/zip — so the drag re-arm sees
    // "a drop landed" even when the work runs past its 200ms wait. Intent is the drop happening.
    state.last_drop_at.store(now_ms(), Ordering::Relaxed);
    if !state.configured {
        return Err(NOT_CONFIGURED_MSG.into());
    }
    // Read/zip OFF the executor: Tauri runs sync commands on the main thread, so zipping a large
    // dropped folder inline would freeze the popover UI (the picker path offloads the same way).
    let (name, mime, bytes) = tokio::task::spawn_blocking(move || read_or_zip_path(&path))
        .await
        .map_err(|e| e.to_string())??;
    if bytes.len() > sync::MAX_STASH_BYTES {
        return Err(format!("过大(>{}MB)", sync::MAX_STASH_BYTES / (1024 * 1024)));
    }
    state
        .cmd_tx
        .send(EngineCmd::AddStash { name, mime, bytes })
        .map_err(|_| NOT_CONFIGURED_MSG.to_string()) // engine not running (also covers a present-but-malformed group_key)
}

/// Pick a FOLDER via the native dialog, zip it, and add it as one stash item (auto-extracted
/// on download). The file-picker button (`add_stash`) can't select directories on all
/// platforms, so folder-add is its own command + button.
#[tauri::command]
async fn add_stash_folder(state: State<'_, AppState>) -> Result<usize, String> {
    if !state.configured {
        return Err(NOT_CONFIGURED_MSG.into());
    }
    let Some(dir) = rfd::AsyncFileDialog::new().pick_folder().await else {
        return Ok(0);
    };
    let path = dir.path().to_path_buf();
    let folder = path.file_name().and_then(|n| n.to_str()).unwrap_or("folder").to_string();
    // Zip off the async executor — a large folder walk + compress must not block the UI loop.
    let bytes = tokio::task::spawn_blocking(move || zip_dir_to_bytes(&path))
        .await
        .map_err(|e| e.to_string())??;
    if bytes.len() > sync::MAX_STASH_BYTES {
        return Err(format!("文件夹压缩后过大(>{}MB)", sync::MAX_STASH_BYTES / (1024 * 1024)));
    }
    state
        .cmd_tx
        .send(EngineCmd::AddStash { name: format!("{folder}.zip"), mime: FOLDER_ZIP_MIME.to_string(), bytes })
        .map_err(|_| NOT_CONFIGURED_MSG.to_string())?;
    Ok(1)
}

fn downloads_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(|h| PathBuf::from(h).join("Downloads"))
}

/// Launch a fire-and-forget OS command and make sure the kernel entry actually goes away.
///
/// ★ **`Child` has no reaping `Drop`.** std says so outright: dropping a `Child` neither waits
/// nor kills, so a bare `.spawn()` leaves a zombie in the process table for as long as *this*
/// process lives. In a CLI that is invisible — the shell exits seconds later and init reaps the
/// lot. Clipsync is a menu-bar app that runs for weeks, which turns the same line into a slow
/// leak: measured 2026-09-17, a 10-day-old instance held **10 zombies**, one per "reveal in
/// Finder". Anything long-lived must reap what it spawns.
///
/// The reaper thread lives exactly as long as the child — for `open`/`explorer`, milliseconds.
/// Waiting inline is not an option: both callers are `async` Tauri commands, so blocking here
/// blocks a tokio worker on however long Finder feels like taking.
///
/// Returns the child's pid. That return value exists for the test — without it there is no way
/// to ask the OS whether the leak is actually gone, and a mock would pass either way.
fn spawn_and_reap(cmd: &mut std::process::Command) -> Option<u32> {
    match cmd.spawn() {
        Ok(mut child) => {
            let pid = child.id();
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Some(pid)
        }
        Err(e) => {
            // Best-effort by contract, but not silent: a file manager that never opens is exactly
            // the "success was invisible" symptom this function exists to cure.
            tracing::warn!(error = %e, "could not open the file manager to reveal the download");
            None
        }
    }
}

/// Reveal a just-saved file/folder in the OS file manager (Finder / Explorer), selecting it.
/// This makes a successful download UNMISTAKABLE — the root cause of the "download succeeded
/// but looked like it failed" reports was that success was invisible (a byte-identical re-
/// download writes nothing, and a 2s toast was the only signal). Best-effort: any failure here
/// never affects the download result.
fn reveal_in_file_manager(path: &str) {
    #[cfg(target_os = "macos")]
    {
        spawn_and_reap(std::process::Command::new("open").arg("-R").arg(path));
    }
    #[cfg(target_os = "windows")]
    {
        spawn_and_reap(std::process::Command::new("explorer").arg(format!("/select,{path}")));
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = path;
    }
}

/// What a successful download did, so the UI can distinguish "saved a new file" from "the same
/// file was already there" (a re-download no-op) — the latter is what made a working download
/// look broken. `path` is the file (or extracted folder) the user should look at.
#[derive(Serialize)]
struct DownloadResult {
    path: String,
    already_present: bool,
}

#[tauri::command]
async fn download_stash(state: State<'_, AppState>, id: String) -> Result<DownloadResult, String> {
    let entry = state
        .stash
        .lock()
        .ok()
        .and_then(|v| v.iter().find(|s| s.id == id).cloned())
        .ok_or("not found")?;
    let is_folder = entry.mime == FOLDER_ZIP_MIME;
    let name = entry.name;
    let bytes = entry.bytes;

    // 1) Convenient path: auto-save into ~/Downloads (a folder auto-extracts). Off the UI thread.
    //    Normalize both arms to (path, already_present); a folder extract is always a fresh write.
    let auto: Result<(String, bool), String> = {
        let (n, b, folder) = (name.clone(), bytes.clone(), is_folder);
        tokio::task::spawn_blocking(move || {
            if folder {
                extract_folder_zip(&n, &b).map(|p| (p, false))
            } else {
                save_to_downloads(&n, &b)
            }
        })
        .await
        .map_err(|e| e.to_string())?
    };
    if let Ok((path, already_present)) = auto {
        reveal_in_file_manager(&path); // show it in Finder/Explorer — success must be visible
        return Ok(DownloadResult { path, already_present });
    }

    // 2) Auto path failed (rare — e.g. ~/Downloads genuinely not writable). Fall back to a native
    //    Save panel: macOS/Windows grant access to whatever location the USER picks via the panel
    //    (powerbox), with no folder-permission prompt and no dependence on the code signature.
    let path = if is_folder {
        let mut dlg = rfd::AsyncFileDialog::new().set_title("选择解压到的位置");
        if let Some(d) = downloads_dir() {
            dlg = dlg.set_directory(d);
        }
        let Some(dir) = dlg.pick_folder().await else {
            return Err("已取消".into());
        };
        let dir = dir.path().to_path_buf();
        tokio::task::spawn_blocking(move || extract_folder_zip_into(&dir, &name, &bytes))
            .await
            .map_err(|e| e.to_string())??
    } else {
        let mut dlg = rfd::AsyncFileDialog::new().set_file_name(&name);
        if let Some(d) = downloads_dir() {
            dlg = dlg.set_directory(d);
        }
        let Some(f) = dlg.save_file().await else {
            return Err("已取消".into());
        };
        let path = f.path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            write_atomic(&path, &bytes).map(|_| path.display().to_string())
        })
        .await
        .map_err(|e| e.to_string())??
    };
    reveal_in_file_manager(&path);
    Ok(DownloadResult { path, already_present: false })
}

/// Delete a stash item: a thin passthrough to the engine, which owns the local removal +
/// relay frame + retry tombstone. NO optimistic local delete here — if the engine refuses
/// (backlog full) the item stays visible for a retry instead of vanishing from the UI
/// while the relay still holds it. Engine-offline (unconfigured / engine died) is an
/// honest error, not a silent no-op.
#[tauri::command]
fn delete_stash(state: State<AppState>, id: String) -> Result<(), String> {
    if !state.configured {
        return Err(NOT_CONFIGURED_MSG.into());
    }
    state
        .cmd_tx
        .send(EngineCmd::DelStash { id })
        .map_err(|_| "同步引擎未运行，删除未生效（请重试或重启应用）".to_string())
}

#[tauri::command]
fn get_config(state: State<AppState>) -> Value {
    let f = config::load(&state.cfg_path);
    let has_token = f.token.as_deref().map(|t| !t.is_empty() && !t.starts_with('<')).unwrap_or(false);
    let has_gk = f.group_key.as_deref().map(|t| !t.is_empty() && !t.starts_with('<')).unwrap_or(false);
    // ★ Whether this session has received the relay's roster. When it has not (startup, or any
    // time our own link dropped), `online` is reported false for everyone — never claim a device
    // is online on stale data — and the UI renders the rows as UNKNOWN, not offline: our outage
    // says nothing about the other devices. `last_online` keeps the last-known state so the list
    // does not reshuffle or empty out on every reconnect (docs/review_sync_health_20260923.md,
    // problem 5: the panel read "已同步" with every device, this one included, offline).
    let roster_fresh = state.flags.roster_fresh.load(Ordering::SeqCst);
    let devices: Vec<Value> = state
        .devices
        .lock()
        .map(|v| {
            let mut list: Vec<Value> = v
                .iter()
                .map(|d| {
                    json!({
                        "label": if d.label.is_empty() { "设备".to_string() } else { d.label.clone() },
                        "online": d.online && roster_fresh,
                        "last_online": d.online,
                        "last_seen": d.last_seen,
                        "is_self": d.device_id == state.own_device,
                        "device_id": d.device_id.clone(),
                    })
                })
                .collect();
            // self first, then online, then most-recent
            list.sort_by(|a, b| {
                let key = |x: &Value| {
                    (
                        !x["is_self"].as_bool().unwrap_or(false),
                        !x["last_online"].as_bool().unwrap_or(false),
                        -x["last_seen"].as_i64().unwrap_or(0),
                    )
                };
                key(a).cmp(&key(b))
            });
            list
        })
        .unwrap_or_default();
    json!({
        "devices": devices,
        "roster_fresh": roster_fresh,
        "relay": f.relay,
        "account": f.account,
        "device": f.device.unwrap_or_else(|| state.device.clone()),
        "has_token": has_token,
        "has_group_key": has_gk,
        "sync_enabled": f.sync_enabled.unwrap_or(true),
        "image_sync": f.image_sync.unwrap_or(true),
        "retention": f.retention.unwrap_or(200),
        "autoclean_7d": f.autoclean_7d.unwrap_or(false),
        "launch_at_login": f.launch_at_login.unwrap_or(false),
        "theme": f.theme.unwrap_or_else(|| "dark".into()),
        "hotkey": f.hotkey.unwrap_or_else(|| DEFAULT_HOTKEY.into()),
        "panel_mode": f.panel_mode.unwrap_or_else(|| config::default_panel_mode().into()),
        "auto_update_check": f.auto_update_check.unwrap_or(false),
        "hidden_devices": f.hidden_devices.clone().unwrap_or_default(),
        "cfg_path": state.cfg_path.display().to_string(),
    })
}

const REPO: &str = "zhuisen/clipsync";
const HOMEPAGE: &str = "https://github.com/zhuisen/clipsync";

#[tauri::command]
fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Percent-decode a single path segment (only well-formed %XX pairs; anything else is
/// left as-is). Used to catch ENCODED dot segments, not to fully normalize the path.
fn pct_decode_segment(seg: &str) -> String {
    let b = seg.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = ((b[i + 1] as char).to_digit(16), (b[i + 2] as char).to_digit(16)) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Exact predicate behind `open_url`, kept pure for tests: https only, the bare host
/// `github.com` (no userinfo/port tricks), and the path EXACTLY the repo or a sub-page
/// of it — `clipsync.evil` / `clipsync-malicious` share the bare prefix but are NOT
/// the repo, same as `github.com.evil` is not the host.
fn allowed_repo_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    // The path begins ONLY at the '/' that terminates the authority — a '/' inside the
    // query or fragment does not start one: `github.com?next=/zhuisen/clipsync` has
    // browser pathname `/` (the GitHub root), not a repo page (codex S12 r3).
    let Some(i) = rest.find(['/', '?', '#']) else {
        return false; // no path at all
    };
    if rest.as_bytes()[i] != b'/' {
        return false; // authority runs straight into '?'/'#' — there is no path component
    }
    if !rest[..i].eq_ignore_ascii_case("github.com") {
        return false; // host must be exactly github.com (rejects userinfo/port/look-alikes)
    }
    let path = &rest[i + 1..];
    // Dot-segment guard (codex S12 r2): the browser NORMALIZES `.`/`..` out of the path
    // before navigating — literal or percent-encoded, separated by '/' or '\', with
    // tab/newline stripped — so `clipsync/../evil` matches the prefix above yet lands
    // OUTSIDE the repo. Reject any segment that decodes to a dot segment.
    let path_only = path.split(['?', '#']).next().unwrap_or("");
    let has_dot_segment = path_only.split(['/', '\\']).any(|seg| {
        let clean: String = seg.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
        let d = pct_decode_segment(&clean);
        d == "." || d == ".."
    });
    if has_dot_segment {
        return false;
    }
    path == "zhuisen/clipsync"
        || path.starts_with("zhuisen/clipsync/")
        || path.starts_with("zhuisen/clipsync?")
        || path.starts_with("zhuisen/clipsync#")
}

/// Open a GitHub URL in the system browser. Restricted to our own repo to avoid
/// turning this into an arbitrary URL launcher.
#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    if !allowed_repo_url(&url) {
        return Err("只允许打开本项目的 GitHub 链接".into());
    }
    open::that(url).map_err(|e| e.to_string())
}

#[derive(serde::Serialize)]
struct UpdateInfo {
    current: String,
    latest: String,
    newer: bool,
    url: String,
}

/// Numeric-component version compare: returns true if `a` is newer than `b`.
/// Tolerates a leading "v" and non-numeric suffixes (e.g. "0.1.2-beta").
fn version_gt(a: &str, b: &str) -> bool {
    fn parts(v: &str) -> Vec<u64> {
        v.trim_start_matches('v')
            .split('.')
            .map(|s| {
                s.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u64>()
                    .unwrap_or(0)
            })
            .collect()
    }
    let (pa, pb) = (parts(a), parts(b));
    for i in 0..pa.len().max(pb.len()) {
        let (x, y) = (pa.get(i).copied().unwrap_or(0), pb.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

/// Candidate `gh` executable paths. A bundled app launched from Finder/Explorer has
/// a minimal PATH, so we probe the common install locations, not just bare "gh".
fn gh_paths() -> Vec<&'static str> {
    #[cfg(target_os = "macos")]
    { vec!["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh", "gh"] }
    #[cfg(target_os = "windows")]
    { vec!["gh", "gh.exe", "C:\\Program Files\\GitHub CLI\\gh.exe"] }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    { vec!["gh", "/usr/bin/gh", "/usr/local/bin/gh"] }
}

/// Ask the locally-authenticated `gh` CLI for the repo's latest release. Uses the
/// user's existing GitHub login — no separate token. Returns (tag, release_url).
fn gh_latest_release() -> Result<(String, String), String> {
    let (mut found_gh, mut auth_err) = (false, false);
    for gh in gh_paths() {
        let out = match std::process::Command::new(gh)
            .args(["release", "view", "--repo", REPO, "--json", "tagName,url"])
            .output()
        {
            Ok(o) => o,
            Err(_) => continue, // no gh at this path — try the next candidate
        };
        found_gh = true;
        if out.status.success() {
            let v: serde_json::Value =
                serde_json::from_slice(&out.stdout).map_err(|e| format!("解析失败：{e}"))?;
            let tag = v["tagName"].as_str().unwrap_or("").to_string();
            let url = v["url"].as_str().unwrap_or(HOMEPAGE).to_string();
            if tag.is_empty() {
                return Err("仓库还没有 release".into());
            }
            return Ok((tag, url));
        }
        let err = String::from_utf8_lossy(&out.stderr).to_lowercase();
        if err.contains("auth") || err.contains("logged in") || err.contains("gh auth login") {
            auth_err = true;
        }
    }
    Err(if auth_err {
        "gh 未登录：在终端运行 `gh auth login` 后再试".into()
    } else if found_gh {
        "gh 无法获取 release（检查仓库名/权限）".into()
    } else {
        "未找到 gh CLI。点「项目主页」在浏览器查看 releases。".into()
    })
}

/// Check the latest release of the repo via the user's `gh` login (no token).
/// Returns current/latest versions + whether an update exists.
#[tauri::command]
async fn check_update() -> Result<UpdateInfo, String> {
    let (tag, url) = tokio::task::spawn_blocking(gh_latest_release)
        .await
        .map_err(|e| e.to_string())??;
    let current = env!("CARGO_PKG_VERSION").to_string();
    let latest = tag.trim_start_matches('v').to_string();
    let newer = version_gt(&latest, &current);
    Ok(UpdateInfo { current, latest, newer, url })
}

#[tauri::command]
fn set_config(app: tauri::AppHandle, state: State<AppState>, patch: Value) -> Result<(), String> {
    // Apply the login-item change BEFORE persisting: if the OS registration fails, surface the
    // error and don't save launch_at_login=true — otherwise the toggle would show "on" while
    // doing nothing, exactly the bug the old silent no-op had.
    if let Some(v) = patch.get("launch_at_login").and_then(|v| v.as_bool()) {
        set_login_item(v).map_err(|e| format!("设置开机启动失败: {e}"))?;
        // Persist; if THAT fails, roll the OS registration back so system state and the
        // config file don't diverge (the toggle would otherwise lie the other way around).
        if let Err(e) = config::merge_save(&state.cfg_path, &patch) {
            // Roll the OS registration back — and say so HONESTLY if the rollback also
            // fails (config and system state then diverge; the user must check manually).
            return Err(match set_login_item(!v) {
                Ok(()) => format!("保存配置失败（已回滚开机启动设置）: {e}"),
                Err(r) => format!("保存配置失败: {e}；开机启动回滚也失败: {r}（系统状态可能与配置不一致，请手动检查）"),
            });
        }
    } else {
        config::merge_save(&state.cfg_path, &patch).map_err(|e| e.to_string())?;
    }
    if let Some(v) = patch.get("sync_enabled").and_then(|v| v.as_bool()) {
        state.flags.paused.store(!v, Ordering::Relaxed);
    }
    if let Some(v) = patch.get("image_sync").and_then(|v| v.as_bool()) {
        state.flags.image_sync.store(v, Ordering::Relaxed);
    }
    if let Some(v) = patch.get("retention").and_then(|v| v.as_u64()) {
        state.flags.history_cap.store((v as usize).max(1), Ordering::Relaxed);
    }
    if let Some(v) = patch.get("autoclean_7d").and_then(|v| v.as_bool()) {
        state.flags.autoclean_7d.store(v, Ordering::Relaxed);
    }
    // config now lives in a separate settings window — tell the main window to re-apply
    // theme / panel_mode (and refresh) live.
    let _ = app.emit_to("main", "config-changed", ());
    Ok(())
}

#[tauri::command]
fn set_always_on_top(app: tauri::AppHandle, on: bool) {
    let st = app.state::<AppState>();
    // Remember the pin so the popover's lose-focus auto-hide can be suppressed while
    // pinned — otherwise "置顶" has no effect in popover mode (the panel hides the
    // moment focus leaves, so it never actually stays on top).
    st.pinned.store(on, Ordering::Relaxed);
    if let Some(win) = app.get_webview_window("main") {
        // In popover mode the panel always floats above other windows; pinning there
        // means "keep it open", so always_on_top stays true regardless of `on`.
        let popover = st.popover_mode.load(Ordering::Relaxed);
        let _ = win.set_always_on_top(on || popover);
    }
}

#[tauri::command]
fn set_panel_mode(app: tauri::AppHandle, mode: String) {
    let popover = mode == "popover";
    let st = app.state::<AppState>();
    
    // Store mode BEFORE apply_panel_mode to avoid Focused(false) hiding the window synchronously during resize
    st.popover_mode.store(popover, Ordering::Relaxed);
    
    if let Some(win) = app.get_webview_window("main") {
        let f = config::load(&st.cfg_path);
        // hide → resize → reposition → show, so the panel appears already at the right
        // place/size (no flash). popover re-anchors under the menu-bar tray icon; the
        // large window re-centers on screen (instead of being left at the tray position).
        let _ = win.hide();
        apply_panel_mode(&win, popover, f.win_w.zip(f.win_h));
        if popover {
            use tauri_plugin_positioner::{Position, WindowExt};
            let _ = win.move_window(Position::TrayBottomCenter);
        } else {
            let _ = win.center();
        }
        let _ = win.show();
        let _ = win.set_focus();
    }
    let _ = config::merge_save(
        &st.cfg_path,
        &json!({ "panel_mode": if popover { "popover" } else { "window" } }),
    );
    // main window's body.popover class + layout follow from this — re-apply on its side
    let _ = app.emit_to("main", "config-changed", ());
}

/// Open (or focus) the standalone settings window — a normal decorated window, like a
/// macOS preferences panel, instead of an in-place overlay over the clipboard list.
/// It loads the same index.html; app.js renders config-only when its window label is
/// "settings".
// MUST be async: building a WebviewWindow inside a sync command deadlocks the main
// thread on Windows (WebView2's controller init needs the message pump, which the
// blocked command has stalled) -> blank window + frozen app. (Windows uses the in-place
// overlay anyway; this keeps open_settings correct + safe on every platform.)
#[tauri::command]
async fn open_settings(app: tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    // Platform split:
    //  - macOS: a native-decorated window in an accessory (LSUIElement) app swallows ⌘W
    //    (no menu owner), so go decorationless + transparent with a custom title bar +
    //    ✕ (see index.html .settings-bar) so keyboard/close reach the webview.
    //  - Windows: no such ⌘W issue, and a decorationless+transparent window renders BLANK
    //    (white) there — so keep the native title bar (opaque, decorated) like other apps.
    // `mut` is only used on macOS (the cfg block below); allow it to stay unused elsewhere.
    #[allow(unused_mut)]
    let mut b = tauri::WebviewWindowBuilder::new(&app, "settings", tauri::WebviewUrl::App("index.html".into()))
        .title("Clipsync 设置")
        .inner_size(780.0, 640.0) // design 02: settings window 780×640
        .min_inner_size(560.0, 480.0)
        .resizable(true)
        .center();
    #[cfg(target_os = "macos")]
    {
        b = b.decorations(false).transparent(true);
    }
    let _ = b.build();
}

/// Register a new global hotkey from the config UI and persist it. The PREVIOUS binding
/// stays armed until the new one registers successfully (no hotkey-less gap on conflict);
/// if persisting fails after that, the new binding is rolled back to keep OS state and
/// config in step.
#[tauri::command]
fn set_hotkey(app: tauri::AppHandle, accel: String) -> Result<(), String> {
    let st = app.state::<AppState>();
    let prev = config::load(&st.cfg_path).hotkey;
    apply_hotkey(&app, &accel, prev.as_deref())?;
    if let Err(e) = config::merge_save(&st.cfg_path, &json!({ "hotkey": accel })) {
        // roll the just-armed binding back to the previous one — and say so HONESTLY if
        // the rollback also fails (config and OS then diverge; the user must re-set it).
        let fallback = prev.as_deref().unwrap_or("CommandOrControl+Shift+V").to_string();
        return Err(match apply_hotkey(&app, &fallback, None) {
            Ok(()) => format!("保存快捷键失败（已恢复原绑定）: {e}"),
            Err(r) => format!("保存快捷键失败: {e}；恢复原绑定也失败: {r}（当前可能无快捷键，请重新设置）"),
        });
    }
    Ok(())
}

/// Temporarily clear the global hotkey so the webview can receive raw keystrokes
/// while the user is recording a new combo (otherwise the OS swallows the currently
/// registered accelerator before it reaches the page). The UI calls set_hotkey to
/// commit, or re-applies the current hotkey to cancel.
#[tauri::command]
fn suspend_hotkey(app: tauri::AppHandle) {
    let _ = app.global_shortcut().unregister_all();
}

// ---- device pairing (copy-paste short code) ----

/// Build a copy-paste pairing code carrying everything a new device needs to join:
/// relay + account + token + group_key + epoch, base64(JSON) with a versioned prefix.
/// NOTE: this contains the E2EE secret — it's a transfer mechanism, not a public id.
#[tauri::command]
fn generate_pair_code(state: State<AppState>) -> Result<String, String> {
    let f = config::load(&state.cfg_path);
    let token = f
        .token
        .filter(|t| !t.is_empty() && !t.starts_with('<'))
        .ok_or("本机尚未配置 token")?;
    let group_key = f
        .group_key
        .filter(|t| !t.is_empty() && !t.starts_with('<'))
        .ok_or("本机尚未配置 group_key")?;
    let relay = f.relay.ok_or("缺少 relay")?;
    let account = f.account.unwrap_or_else(|| "me".into());
    let epoch = f.epoch.unwrap_or(1);
    let payload = json!({
        "relay": relay, "account": account, "token": token,
        "group_key": group_key, "epoch": epoch,
    });
    let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    Ok(format!("clipsync1:{}", STANDARD.encode(bytes)))
}

/// Copy a secret (the offline pair code — it carries the E2EE group_key) to the clipboard
/// WITHOUT letting it re-enter our own sync pipeline: the platform write tags it with the
/// password-manager exclusion signals (macOS Concealed+Transient UTIs; Windows
/// ExcludeClipboardContentFromMonitorProcessing + history/cloud opt-outs), so the engine's
/// snapshot marks it concealed and skips it — no history entry, no broadcast to other
/// devices, and third-party clipboard managers honoring the same signals ignore it too.
/// Previously the UI asked the user to ⌘C the code, which the engine then synced and
/// persisted (plaintext) into every device's history.json.
#[tauri::command]
fn copy_secret_text(text: String) -> Result<(), String> {
    use clipsync_daemon::platform::WriteOutcome;
    if text.len() > 64 * 1024 {
        return Err("内容超过 64 KiB 上限，请改用文件传输".into());
    }
    match backend().write_concealed_text(&text) {
        WriteOutcome::Written(_) => Ok(()),
        WriteOutcome::Abandoned => Err("剪贴板正被其他应用占用，请稍后重试".into()),
        WriteOutcome::Failed => Err("无法以私密模式写入剪贴板（隐私标记写入失败），请重试；配对码请勿用普通复制，以免进入同步和历史".into()),
    }
}

/// Import a pairing code: decode, validate, write the secrets into config.json. The
/// device name is auto-set DIFFERENT from the source (the device_id is a persisted random
/// UUID from config.device_uuid; the name is only a display label, but distinct labels
/// still help the roster read better). Caller restarts to apply.
#[tauri::command]
fn import_pair_code(state: State<AppState>, code: String, device: Option<String>) -> Result<(), String> {
    let b64 = code
        .trim()
        .strip_prefix("clipsync1:")
        .ok_or("无效配对码（缺少 clipsync1: 前缀）")?;
    let bytes = STANDARD.decode(b64.trim()).map_err(|_| "配对码解码失败".to_string())?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| "配对码格式错误".to_string())?;
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|s| s.to_string());
    let relay = get("relay").ok_or("配对码缺少 relay")?;
    let account = get("account").unwrap_or_else(|| "me".into());
    let token = get("token").ok_or("配对码缺少 token")?;
    let group_key = get("group_key").ok_or("配对码缺少 group_key")?;
    if group_key.len() != 64 || !group_key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("group_key 非法（应为 64 位十六进制）".into());
    }
    let epoch = v.get("epoch").and_then(|x| x.as_u64()).unwrap_or(1);
    let dev = device
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(config::hostname);
    let patch = json!({
        "relay": relay, "account": account, "token": token,
        "group_key": group_key, "epoch": epoch, "device": dev,
    });
    config::merge_save(&state.cfg_path, &patch).map_err(|e| e.to_string())
}

// Well-known relay rendezvous endpoint for the short-code pairing handshake. Goes through the
// same Caddy vhost the sync WS uses (wss, TLS) — the raw :9099 port is not exposed externally.
// This is only the relay ADDRESS (public), NOT a secret: the pre-auth /pair mailbox needs no
// token, and the real relay token is transferred inside the encrypted handshake.
// ★ Unconditional, not a fallback — see PAIR_URL in clipsync-jni. A relay migration MUST move
// this too, or pairing keeps dialling a host that is about to be decommissioned.
const DEFAULT_PAIR_URL: &str = "wss://clip.doushutangmu.com/pair";

/// HOST: an already-configured device shows a one-time short code and, when a guest enters it,
/// transfers its config (relay/account/token/group_key) over an X25519-handshake-encrypted
/// channel. Returns immediately; progress is delivered via events: `pair-code` (the code to
/// display) then `pair-result` ({ok:true} linked / {ok:false,error}).
#[tauri::command]
fn pair_host_start(app: tauri::AppHandle, state: State<AppState>) -> Result<(), String> {
    let f = config::load(&state.cfg_path);
    let token = f
        .token
        .filter(|t| !t.is_empty() && !t.starts_with('<'))
        .ok_or("本机尚未配置 token")?;
    let group_key = f
        .group_key
        .filter(|g| !g.is_empty() && !g.starts_with('<'))
        .ok_or("本机尚未配置 group_key")?;
    let relay = f.relay.ok_or("缺少 relay")?;
    let bundle = clipsync_daemon::pairing::PairBundle {
        relay,
        account: f.account.unwrap_or_else(|| "me".into()),
        token,
        group_key,
        epoch: f.epoch.unwrap_or(1),
    };
    let app_code = app.clone();
    let app_done = app.clone();
    tauri::async_runtime::spawn(async move {
        let res = pairing_ws::host_link(DEFAULT_PAIR_URL, bundle, move |code| {
            let _ = app_code.emit("pair-code", code);
        })
        .await;
        match res {
            Ok(()) => {
                let _ = app_done.emit("pair-result", json!({ "ok": true }));
            }
            Err(e) => {
                let _ = app_done.emit("pair-result", json!({ "ok": false, "error": e }));
            }
        }
    });
    Ok(())
}

/// GUEST: a fresh device enters the short code, runs the handshake through the relay, decrypts
/// the transferred config, and writes it. The caller restarts to apply it.
#[tauri::command]
async fn pair_guest_join(
    app: tauri::AppHandle,
    code: String,
    device: Option<String>,
) -> Result<(), String> {
    // Grab the config path in a scope so the State guard is dropped before the await.
    let cfg_path = { app.state::<AppState>().cfg_path.clone() };
    let bundle = pairing_ws::guest_link(DEFAULT_PAIR_URL, &code).await?;
    if bundle.group_key.len() != 64 || !bundle.group_key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("收到的 group_key 非法".into());
    }
    let dev = device
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(config::hostname);
    let patch = json!({
        "relay": bundle.relay, "account": bundle.account, "token": bundle.token,
        "group_key": bundle.group_key, "epoch": bundle.epoch, "device": dev, "sync_enabled": true,
    });
    config::merge_save(&cfg_path, &patch).map_err(|e| e.to_string())
}

/// Relaunch the app so a freshly-imported config takes effect (the engine reads
/// config only at startup).
#[tauri::command]
fn restart_app(app: tauri::AppHandle) {
    app.restart();
}

fn backend() -> Arc<dyn Clipboard> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(clipsync_daemon::platform::macos::MacosClipboard::new())
    }
    #[cfg(target_os = "windows")]
    {
        Arc::new(clipsync_daemon::platform::windows::WindowsClipboard::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Arc::new(clipsync_daemon::platform::mock::MockClipboard::new())
    }
}

/// Send the engine's `tracing` output to a rotating file next to config.json.
///
/// ★ This did not exist. `tracing` without a subscriber is a NO-OP, so the desktop app — the
/// build every user actually runs — emitted nothing, ever. When a Mac silently stopped
/// broadcasting clipboard events for seven minutes on 2026-08-14 there was no client-side
/// evidence to read, and there never could have been; the whole diagnosis had to be inferred
/// from the relay. A guard rail that produces no output is not a guard rail.
///
/// File, not stderr: a GUI launched from Finder has nowhere for stderr to go.
/// `RUST_LOG` still overrides for a deeper session.
fn init_logging(dir: &std::path::Path) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let log_dir = dir.join("logs");
    if std::fs::create_dir_all(&log_dir).is_err() {
        return None;
    }
    let appender = tracing_appender::rolling::daily(&log_dir, "clipsync.log");
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .with_ansi(false)
        .try_init();
    Some(guard)
}

fn main() {
    // portable mode: prefer a config.json next to the executable (Windows zip),
    // otherwise fall back to ~/.config/clipsync/config.json
    let cfg_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("config.json")))
        .filter(|p| p.exists())
        .unwrap_or_else(config::default_path);
    // Held for the whole process: dropping the guard stops the background writer and the last
    // lines — the ones written while something is going wrong — are exactly the ones lost.
    let _log_guard = cfg_path.parent().and_then(init_logging);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "clipsync starting");

    let file = config::load(&cfg_path);
    let history_path = cfg_path.with_file_name("history.json");
    // Harden existing files at startup, not only on write: a config.json created before this
    // version stays 0644 (group_key + token world-readable) until the user next changes a
    // setting. Do it every launch so existing installs are closed without a config edit.
    config::restrict_perms(&cfg_path);
    config::restrict_perms(&history_path);
    let configured =
        file.relay.is_some() && file.account.is_some() && file.group_key.is_some();
    if !configured && !cfg_path.exists() {
        let _ = config::write_template(&cfg_path);
    }
    let device = file.device.clone().unwrap_or_else(config::hostname);

    let history: History = Arc::new(Mutex::new(Vec::new()));
    // restore persisted history (incl. pins) so a restart doesn't lose it
    if let Ok(mut v) = history.lock() {
        *v = sync::load_history(&history_path);
    }
    let stash: Stash = Arc::new(Mutex::new(Vec::new()));
    let flags: Flags = Arc::new(EngineFlags::new(
        !file.sync_enabled.unwrap_or(true),
        file.image_sync.unwrap_or(true),
        file.retention.unwrap_or(200),
        file.autoclean_7d.unwrap_or(false),
    ));
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let devices: Devices = Arc::new(Mutex::new(Vec::new()));
    // The device identity used by BOTH the UI (own_device for self-detection) and the
    // engine — it must be the SAME persisted UUID, or our own clips/stash get treated as
    // a foreign device's and the roster can't mark "this device" (the S8 split-identity bug).
    // A persistence failure is NOT swallowed into "configured but offline": it surfaces
    // via StateDto.engine_error so the UI shows exactly what's wrong.
    let mut engine_error: Option<String> = None;
    let device_uuid = match config::ensure_device_uuid(&cfg_path) {
        Ok(u) => Some(u),
        Err(e) => {
            engine_error = Some(format!("设备身份无法持久化（{e}），同步引擎未启动——请检查配置目录权限/磁盘空间后重启"));
            eprintln!("clipsync: {}", engine_error.as_deref().unwrap_or_default());
            None
        }
    };
    let own_device = device_uuid.map(|u| model::to_hex(&u)).unwrap_or_default();

    // Build the engine starter now, but DEFER the actual spawn into setup() below so it runs
    // AFTER the single-instance plugin. A second instance is exited by that plugin before setup
    // runs, so it never starts a second engine on the shared OS clipboard — previously the spawn
    // happened here, before the Builder/plugin, briefly running a 2nd engine (the cross-instance
    // loop's root). Deferring is at-worst-neutral for the primary instance.
    let engine_starter: Option<Box<dyn FnOnce() + Send>> = (|| {
        if !configured {
            return None;
        }
        let account = file.account.clone()?;
        let relay = file.relay.clone()?;
        let gk_hex = file.group_key.clone()?;
        let gk_v = model::from_hex(&gk_hex).ok()?;
        let group_key = <[u8; 32]>::try_from(gk_v).ok()?;
        let eng = sync::EngineConfig {
            account,
            device_label: device.clone(),
            relay_url: relay,
            token: file.token.clone().unwrap_or_else(|| "testtoken".into()),
            group_key,
            epoch: file.epoch.unwrap_or(1),
            device_uuid: device_uuid?, // 持久化失败时引擎不启动（已在上方记录原因）
            prev_device_ids: config::load(&cfg_path).prev_device_uuids.unwrap_or_default(),
            watermark_path: cfg_path
                .parent()
                .map(|p| p.join("watermark.json"))
                .unwrap_or_else(|| PathBuf::from("watermark.json")),
        };
        let (h, s, fl, dv) = (history.clone(), stash.clone(), flags.clone(), devices.clone());
        let cb = backend();
        Some(Box::new(move || {
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("rt");
                rt.block_on(async move {
                    if let Err(e) =
                        sync::run(eng, cb, Some(h), Some(s), Some(cmd_rx), Some(fl), Some(dv)).await
                    {
                        eprintln!("clipsync engine stopped: {e}");
                    }
                });
            });
        }) as Box<dyn FnOnce() + Send>)
    })();

    let popover_init = file.panel_mode.as_deref().unwrap_or(config::default_panel_mode()) == "popover";
    let popover_mode = Arc::new(AtomicBool::new(popover_init));
    let pinned = Arc::new(AtomicBool::new(false));
    let pointer_down = Arc::new(AtomicBool::new(false));
    let last_drop_at = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let initial_hotkey = file.hotkey.clone().unwrap_or_else(|| DEFAULT_HOTKEY.to_string());
    let saved_size = file.win_w.zip(file.win_h);
    let cfg_path_save = cfg_path.clone();
    let cfg_path_exit = cfg_path.clone();

    let history_save = history.clone();
    let history_exit = history.clone();
    let state = AppState {
        history,
        stash,
        flags,
        cmd_tx,
        clipboard: backend(),
        cfg_path,
        device,
        configured,
        popover_mode: popover_mode.clone(),
        pinned: pinned.clone(),
        devices,
        own_device,
        pointer_down: pointer_down.clone(),
        last_drop_at: last_drop_at.clone(),
        thumb_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
        engine_error,
    };

    let exiting = Arc::new(AtomicBool::new(false));
    let exiting_setup = exiting.clone();
    let popover_setup = popover_mode.clone();
    let pinned_setup = pinned.clone();
    let pointer_down_setup = pointer_down.clone();
    #[cfg(target_os = "macos")]
    let last_drop_setup = last_drop_at.clone();

    // periodic background saver: persist history (incl. pins) every few seconds so a
    // restart/crash doesn't lose it. A cheap signature check skips no-op writes.
    {
        let h = history_save;
        let path = history_path.clone();
        let ex = exiting.clone();
        std::thread::spawn(move || {
            let mut last_sig = (usize::MAX, 0u64, 0usize);
            loop {
                std::thread::sleep(std::time::Duration::from_secs(4));
                if ex.load(Ordering::SeqCst) {
                    break;
                }
                // Cheap path when idle: compute the signature under a brief lock and
                // ONLY clone the (possibly image-heavy) history when it actually changed.
                let snap = match h.lock() {
                    Ok(v) => {
                        let sig = sync::history_sig(&v);
                        if sig == last_sig {
                            continue;
                        }
                        last_sig = sig;
                        v.clone()
                    }
                    Err(_) => continue,
                };
                sync::save_history(&path, &snap);
            }
        });
    }

    let app = tauri::Builder::default()
        // MUST be the first plugin registered. A second launch (e.g. a Windows update that
        // left the old build running, or double-launching the exe) would otherwise start a
        // second sync engine on the same OS clipboard — the two engines don't share a
        // loop-guard and re-broadcast each other's writes forever. Instead, focus the
        // existing instance and let the new process exit. Keyed on the app identifier
        // (per-user), not the device label, so a config rename can't bypass it.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                show_panel(&w);
            }
        }))
        .manage(state)
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_positioner::init())
        .invoke_handler(tauri::generate_handler![
            get_state,
            copy_item,
            copy_item_plain,
            clear_history,
            toggle_pin,
            add_stash,
            add_stash_path,
            add_stash_folder,
            download_stash,
            delete_stash,
            get_config,
            set_config,
            set_always_on_top,
            get_revision,
            set_panel_mode,
            open_settings,
            set_hotkey,
            suspend_hotkey,
            generate_pair_code,
            copy_secret_text,
            get_clip_image,
            import_pair_code,
            pair_host_start,
            pair_guest_join,
            restart_app,
            app_version,
            open_url,
            check_update,
        ])
        .setup(move |app| {
            // Start the sync engine now — after the single-instance plugin has run, so a second
            // instance (which the plugin exits before reaching setup) never starts an engine.
            if let Some(start) = engine_starter {
                start();
            }
            // macOS: global mouse monitor so a file drag from another app can reach the popover
            // instead of it auto-hiding on blur (see install_drag_monitor).
            #[cfg(target_os = "macos")]
            install_drag_monitor(
                app.handle().clone(),
                pointer_down_setup.clone(),
                popover_setup.clone(),
                pinned_setup.clone(),
                last_drop_setup.clone(),
            );
            let win = app.get_webview_window("main").expect("main window");

            #[cfg(target_os = "macos")]
            {
                use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial, NSVisualEffectState};
                let _ = apply_vibrancy(
                    &win,
                    NSVisualEffectMaterial::HudWindow,
                    Some(NSVisualEffectState::Active),
                    Some(16.0),
                );
            }
            #[cfg(target_os = "windows")]
            {
                // No acrylic on Windows. window-vibrancy's acrylic has a documented
                // resize-lag bug — the blur recomputes every frame while the window
                // edge is dragged — and, on a transparent window, leaves a dark edge.
                // Instead the frontend paints an OPAQUE background on Windows
                // (html.win in style.css), so the (still transparent) window renders
                // fully solid: no black border, and resize is smooth.
                let _ = &win;
            }

            // Run as a menu-bar/tray background agent on macOS: no Dock icon, don't
            // steal focus from the frontmost app (HIG: a resident menu-bar utility).
            #[cfg(target_os = "macos")]
            let _ = app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            // apply the saved floating mode (window vs menu-bar popover) + saved size
            apply_panel_mode(&win, popover_setup.load(Ordering::Relaxed), saved_size);
            let pm_tray = popover_setup.clone();

            // global hotkey to summon/dismiss the panel (configurable in the UI). A
            // conflict (another app owns the combo) just logs — the app still runs.
            if let Err(e) = apply_hotkey(&app.handle(), &initial_hotkey, None) {
                eprintln!("clipsync: global hotkey '{initial_hotkey}' not registered: {e}");
            }

            // tray icon
            let show = MenuItem::with_id(app, "show", "显示窗口", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出 Clipsync", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            // tray icon: monochrome TEMPLATE on macOS (auto-adapts to light/dark menu
            // bar + selected state), colored app icon on Windows (a black template would
            // be invisible on the taskbar). Left-click toggles the panel; right-click menu.
            // ★ macOS: the menu is NOT attached to the status item. tray-icon attaches it via
            // `NSStatusItem.menu` and relies on an overlay view intercepting mouseDown to decide
            // left (panel) vs right (menu). macOS 27 pops an attached menu itself, before that
            // overlay sees the click — so every left click opened this menu and the panel never
            // appeared (reproduced 2026-09-23 on Darwin 27.0; `show_menu_on_left_click(false)`
            // had no effect, and tray-icon 0.24.2 is unchanged here). Right-click below attaches
            // the menu for the duration of one pop-up and detaches it again.
            #[cfg(target_os = "macos")]
            let tray_builder = TrayIconBuilder::with_id("tray").show_menu_on_left_click(false);
            #[cfg(not(target_os = "macos"))]
            let tray_builder = TrayIconBuilder::with_id("tray")
                .menu(&menu)
                .show_menu_on_left_click(false);
            #[cfg(target_os = "macos")]
            let tray_menu = menu.clone();
            #[cfg(target_os = "macos")]
            let tray_builder = tray_builder
                .icon(tauri::include_image!("icons/tray-template.png"))
                .icon_as_template(true);
            #[cfg(not(target_os = "macos"))]
            let tray_builder = tray_builder.icon(app.default_window_icon().unwrap().clone());
            let _tray = tray_builder
                .on_menu_event(|app, ev| match ev.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            show_panel(&w);
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(move |tray, ev| {
                    // cache the tray icon location for the Positioner plugin
                    tauri_plugin_positioner::on_tray_event(tray.app_handle(), &ev);
                    #[cfg(target_os = "macos")]
                    if let TrayIconEvent::Click {
                        button: MouseButton::Right,
                        button_state: MouseButtonState::Up,
                        ..
                    } = ev
                    {
                        // performClick with a menu attached runs the menu's tracking loop and
                        // returns once it closes, so detaching right after is safe.
                        let _ = tray.set_menu(Some(tray_menu.clone()));
                        let _ = tray.with_inner_tray_icon(|t| t.show_menu());
                        let _ = tray.set_menu(None::<Menu<tauri::Wry>>);
                        return;
                    }
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = ev
                    {
                        if let Some(w) = tray.app_handle().get_webview_window("main") {
                            if pm_tray.load(Ordering::Relaxed) {
                                // menu-bar popover: toggle, anchored under the tray icon
                                // via the Positioner plugin (handles screen edges/scaling)
                                if w.is_visible().unwrap_or(false) {
                                    let _ = w.hide();
                                } else {
                                    use tauri_plugin_positioner::{Position, WindowExt};
                                    let _ = w.move_window(Position::TrayBottomCenter);
                                    show_panel(&w);
                                }
                            } else {
                                show_panel(&w);
                            }
                        }
                    }
                })
                .build(app)?;

            // macOS app menu — NOT shown for an accessory (LSUIElement) app, but its
            // ⌘-key equivalents are active in our windows. Without it, ⌘W is a native
            // window command with no bound menu item, so it just beeps instead of closing
            // (this is why ⌘W didn't close the settings window). Also gives the text
            // fields standard ⌘C/⌘V/⌘X/⌘A and ⌘M minimize.
            #[cfg(target_os = "macos")]
            {
                use tauri::menu::{PredefinedMenuItem, Submenu};
                let h = app.handle();
                let app_menu = Submenu::with_items(h, "Clipsync", true, &[&PredefinedMenuItem::quit(h, None)?])?;
                let edit = Submenu::with_items(h, "编辑", true, &[
                    &PredefinedMenuItem::cut(h, None)?,
                    &PredefinedMenuItem::copy(h, None)?,
                    &PredefinedMenuItem::paste(h, None)?,
                    &PredefinedMenuItem::select_all(h, None)?,
                ])?;
                let window_menu = Submenu::with_items(h, "窗口", true, &[
                    &PredefinedMenuItem::minimize(h, None)?,
                    &PredefinedMenuItem::close_window(h, None)?,
                ])?;
                let menu = Menu::with_items(h, &[&app_menu, &edit, &window_menu])?;
                let _ = app.set_menu(menu);
            }

            // close button hides to tray instead of quitting (but allow real quit);
            // in popover mode, losing focus also hides the panel.
            let win2 = win.clone();
            let ex = exiting_setup.clone();
            let pm_blur = popover_setup.clone();
            let pinned_blur = pinned_setup.clone();
            let pointer_down_blur = pointer_down_setup.clone();
            win.on_window_event(move |ev| match ev {
                WindowEvent::CloseRequested { api, .. } => {
                    if !ex.load(Ordering::SeqCst) {
                        api.prevent_close();
                        let _ = win2.hide();
                    }
                }
                WindowEvent::Focused(false) => {
                    // persist the (possibly user-resized) size — but ONLY in large-window
                    // mode. The popover is a fixed dropdown; saving its 330×440 would
                    // pollute win_w/win_h and make the large window reopen tiny.
                    if !pm_blur.load(Ordering::Relaxed) {
                        if let Ok(sz) = win2.inner_size() {
                            let scale = win2.scale_factor().unwrap_or(1.0);
                            let w = (sz.width as f64 / scale).round();
                            let h = (sz.height as f64 / scale).round();
                            if w > 0.0 && h > 0.0 {
                                let f = config::load(&cfg_path_save);
                                if f.win_w != Some(w) || f.win_h != Some(h) {
                                    let _ = config::merge_save(&cfg_path_save, &json!({ "win_w": w, "win_h": h }));
                                }
                            }
                        }
                    }
                    // popover auto-collapses on blur — UNLESS pinned (置顶), OR the mouse button
                    // is currently held (the user is grabbing/dragging a file from another app;
                    // hiding now would kill the drop target before the drag reaches it). When the
                    // button is released, the global monitor re-arms the hide (see setup()).
                    if pm_blur.load(Ordering::Relaxed)
                        && !pinned_blur.load(Ordering::Relaxed)
                        && !pointer_down_blur.load(Ordering::Relaxed)
                    {
                        let _ = win2.hide();
                    }
                }
                WindowEvent::Focused(true) => {
                    // Self-heal: if a mouse-up was ever swallowed (e.g. by a drag session) and left
                    // pointer_down stuck true, clear it whenever the panel regains focus so the
                    // blur auto-hide can never get permanently disabled.
                    pointer_down_blur.store(false, Ordering::Relaxed);
                }
                _ => {}
            });

            // unread badge (macOS menu bar): while the panel is hidden, swap the
            // template icon to a red-dot version when new clips arrive; restore the
            // plain template once the panel is shown again. Red dot is a separate
            // (non-template) image so the color survives, per the runbook.
            #[cfg(target_os = "macos")]
            {
                let h_app = app.handle().clone();
                let hist = app.state::<AppState>().history.clone();
                std::thread::spawn(move || {
                    // only REMOTE clips (from another device) raise the badge — track the
                    // newest remote item's ts; the user's own local copies don't count.
                    let mut last_seen = hist
                        .lock()
                        .map(|v| v.iter().filter(|h| !h.from_self).map(|h| h.ts_ms).max().unwrap_or(0))
                        .unwrap_or(0);
                    let mut unread = false;
                    loop {
                        std::thread::sleep(std::time::Duration::from_millis(700));
                        // "seen" == the panel is focused (foreground); a hidden OR
                        // background-but-visible window both count as not-seen so new
                        // clips raise the badge in window mode too.
                        let focused = h_app
                            .get_webview_window("main")
                            .and_then(|w| w.is_focused().ok())
                            .unwrap_or(false);
                        let newest = hist
                            .lock()
                            .map(|v| v.iter().filter(|h| !h.from_self).map(|h| h.ts_ms).max().unwrap_or(0))
                            .unwrap_or(last_seen);
                        if focused {
                            last_seen = newest;
                            if unread {
                                unread = false;
                                if let Some(tray) = h_app.tray_by_id("tray") {
                                    let _ = tray.set_icon(Some(tauri::include_image!("icons/tray-template.png")));
                                    let _ = tray.set_icon_as_template(true);
                                }
                            }
                        } else if newest > last_seen && !unread {
                            unread = true;
                            if let Some(tray) = h_app.tray_by_id("tray") {
                                let _ = tray.set_icon(Some(tauri::include_image!("icons/tray-unread.png")));
                                let _ = tray.set_icon_as_template(false);
                            }
                        }
                    }
                });
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building clipsync");

    app.run(move |app_h, event| {
        // Save on BOTH events: tray "quit" calls app.exit() which emits Exit (not
        // ExitRequested); window-close emits ExitRequested. Cover both so a clean quit
        // always flushes the latest history (the 4s periodic saver only covers crashes).
        if matches!(event, tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit) {
            exiting.store(true, Ordering::SeqCst);
            if let Ok(v) = history_exit.lock() {
                sync::save_history(&history_path, &v);
            }
            // persist the final window size on quit — only in large-window mode, so the
            // popover's fixed size never overwrites the remembered large-window size.
            if let Some(w) = app_h.get_webview_window("main") {
                let popover = app_h.state::<AppState>().popover_mode.load(Ordering::Relaxed);
                if !popover {
                    if let Ok(sz) = w.inner_size() {
                        let scale = w.scale_factor().unwrap_or(1.0);
                        let ww = (sz.width as f64 / scale).round();
                        let hh = (sz.height as f64 / scale).round();
                        if ww > 0.0 && hh > 0.0 {
                            let _ = config::merge_save(&cfg_path_exit, &json!({ "win_w": ww, "win_h": hh }));
                        }
                    }
                }
            }
        }
    });
}

/// The zombie-leak guard. Separate module because it only means anything on a Unix process table.
#[cfg(all(test, unix))]
mod reaper_tests {
    use super::spawn_and_reap;

    /// Asserts against the **real OS process table**, which is the only place the bug was ever
    /// visible: a leaked child is `Z` in `ps` while every in-process assertion still passes.
    /// Revert `spawn_and_reap` to a bare `.spawn()` and this goes red on the timeout.
    #[test]
    fn fire_and_forget_children_do_not_linger_as_zombies() {
        let pid = spawn_and_reap(std::process::Command::new("/bin/sh").arg("-c").arg("exit 0"))
            .expect("/bin/sh must be spawnable");

        // A reaped child leaves the table entirely; an unreaped one sits at `Z` forever (for this
        // process's lifetime), so "still listed after 5s" is the failure, not slowness.
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .expect("ps must run");
            if String::from_utf8_lossy(&out.stdout).trim().is_empty() {
                return;
            }
        }
        panic!("pid {pid} never left the process table — the child was not reaped");
    }
}

#[cfg(test)]
mod tests {
    use super::allowed_repo_url;
    use super::{extract_folder_zip_into, save_to_dir, zip_dir_to_bytes, FOLDER_ZIP_MIME};
    use std::path::PathBuf;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "clipsync_ft_{tag}_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|x| x.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn folder_zip_roundtrip_preserves_tree_and_bytes() {
        let root = tmp_dir("rt");
        let src = root.join("myfolder");
        std::fs::create_dir_all(src.join("sub/deep")).unwrap();
        std::fs::write(src.join("a.txt"), b"hello world").unwrap();
        std::fs::write(src.join("sub/b.bin"), [0u8, 1, 2, 3, 255]).unwrap();
        std::fs::write(src.join("sub/deep/c.md"), b"# nested").unwrap();

        let bytes = zip_dir_to_bytes(&src).unwrap();
        assert!(!bytes.is_empty());

        let downloads = root.join("Downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let dest = extract_folder_zip_into(&downloads, "myfolder.zip", &bytes).unwrap();
        let dest = PathBuf::from(dest);
        assert_eq!(dest, downloads.join("myfolder"), "extracts into a single named folder");
        assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"hello world");
        assert_eq!(std::fs::read(dest.join("sub/b.bin")).unwrap(), [0u8, 1, 2, 3, 255]);
        assert_eq!(std::fs::read(dest.join("sub/deep/c.md")).unwrap(), b"# nested");
        assert_eq!(FOLDER_ZIP_MIME, "application/x-clipsync-folder+zip"); // marker is stable
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn extract_uniquifies_on_collision_never_clobbers() {
        let root = tmp_dir("col");
        let src = root.join("dup");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("f.txt"), b"v2").unwrap();
        let bytes = zip_dir_to_bytes(&src).unwrap();

        let downloads = root.join("Downloads");
        // a pre-existing folder with the same name + a sentinel file that must survive
        std::fs::create_dir_all(downloads.join("dup")).unwrap();
        std::fs::write(downloads.join("dup/keep.txt"), b"original").unwrap();

        let dest = extract_folder_zip_into(&downloads, "dup.zip", &bytes).unwrap();
        assert_eq!(PathBuf::from(&dest), downloads.join("dup (2)"), "collides -> suffixed copy");
        assert_eq!(std::fs::read(downloads.join("dup/keep.txt")).unwrap(), b"original", "original untouched");
        assert_eq!(std::fs::read(PathBuf::from(&dest).join("f.txt")).unwrap(), b"v2");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn zip_slip_entry_cannot_escape_extraction_root() {
        // Hand-craft an archive whose entry name tries to traverse up out of the folder.
        // enclosed_name() must reject it, so nothing is written outside `dest`.
        use std::io::Write;
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::<u8>::new()));
        let opts = zip::write::SimpleFileOptions::default();
        zw.start_file("evil/../../escape.txt", opts).unwrap(); // ".." traversal
        zw.write_all(b"pwned").unwrap();
        zw.start_file("evil/ok.txt", opts).unwrap(); // a legit sibling that SHOULD extract
        zw.write_all(b"fine").unwrap();
        let bytes = zw.finish().unwrap().into_inner();

        let root = tmp_dir("slip");
        let downloads = root.join("Downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let dest = PathBuf::from(extract_folder_zip_into(&downloads, "evil.zip", &bytes).unwrap());
        assert!(!downloads.join("escape.txt").exists(), "traversal entry must NOT escape");
        assert!(!root.join("escape.txt").exists());
        assert!(!dest.join("escape.txt").exists(), "the ../.. entry is rejected, not written");
        // "evil/../../escape.txt" escapes the root, so enclosed_name() returns None and the
        // entry is skipped entirely. The legit sibling "evil/ok.txt" extracts normally.
        assert_eq!(std::fs::read(dest.join("ok.txt")).unwrap(), b"fine");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn empty_subdir_survives_roundtrip() {
        let root = tmp_dir("empty");
        let src = root.join("f");
        std::fs::create_dir_all(src.join("emptydir")).unwrap(); // deliberately empty
        std::fs::create_dir_all(src.join("full")).unwrap();
        std::fs::write(src.join("full/x.txt"), b"x").unwrap();
        let bytes = zip_dir_to_bytes(&src).unwrap();
        let downloads = root.join("Downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let dest = PathBuf::from(extract_folder_zip_into(&downloads, "f.zip", &bytes).unwrap());
        assert!(dest.join("emptydir").is_dir(), "empty subdir preserved (explicit dir entry)");
        assert!(dest.join("full/x.txt").exists());
        // atomic extract leaves no leftover temp dir in Downloads
        let leftover: Vec<_> = std::fs::read_dir(&downloads).unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".clipsync-extract"))
            .collect();
        assert!(leftover.is_empty(), "temp extract dir renamed away, none left behind");
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- download collision handling (same-name file no longer fails) ----------

    #[test]
    fn save_no_collision_keeps_original_name() {
        let dir = tmp_dir("save_nc");
        let (p, already) = save_to_dir(&dir, "report.pdf", b"pdf-bytes").unwrap();
        assert_eq!(PathBuf::from(&p), dir.join("report.pdf"));
        assert!(!already, "a fresh save is not 'already present'");
        assert_eq!(std::fs::read(dir.join("report.pdf")).unwrap(), b"pdf-bytes");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_collision_different_content_uniquifies_before_ext() {
        // THE fix: a DIFFERENT same-named file (esp. one locked/open on Windows) must not fail
        // the download — save "report (2).pdf" instead, and never clobber the existing file.
        let dir = tmp_dir("save_col");
        std::fs::write(dir.join("report.pdf"), b"ORIGINAL").unwrap();
        let (p, already) = save_to_dir(&dir, "report.pdf", b"NEW-DOWNLOAD").unwrap();
        assert_eq!(PathBuf::from(&p), dir.join("report (2).pdf"), "counter goes before the extension");
        assert!(!already);
        assert_eq!(std::fs::read(dir.join("report.pdf")).unwrap(), b"ORIGINAL", "existing file untouched");
        assert_eq!(std::fs::read(dir.join("report (2).pdf")).unwrap(), b"NEW-DOWNLOAD");
        let (p3, _) = save_to_dir(&dir, "report.pdf", b"THIRD").unwrap();
        assert_eq!(PathBuf::from(&p3), dir.join("report (3).pdf"), "again-different bumps to (3)");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_collision_identical_content_is_noop() {
        let dir = tmp_dir("save_id");
        std::fs::write(dir.join("a.txt"), b"same").unwrap();
        let (p, already) = save_to_dir(&dir, "a.txt", b"same").unwrap();
        assert_eq!(PathBuf::from(&p), dir.join("a.txt"), "re-download of identical content keeps the name");
        assert!(already, "identical re-download reports already_present so the UI can say so");
        assert!(!dir.join("a (2).txt").exists(), "no pile-up copy for an identical re-download");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_extensionless_name_uniquifies() {
        let dir = tmp_dir("save_noext");
        std::fs::write(dir.join("README"), b"x").unwrap();
        let (p, _) = save_to_dir(&dir, "README", b"y").unwrap();
        assert_eq!(PathBuf::from(&p), dir.join("README (2)"), "no extension -> counter appended");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn open_url_accepts_only_the_project_repo() {
        // allowed: the repo root and its sub-pages (releases, anchors, query strings)
        for u in [
            "https://github.com/zhuisen/clipsync",
            "https://github.com/zhuisen/clipsync/",
            "https://github.com/zhuisen/clipsync/releases",
            "https://github.com/zhuisen/clipsync/releases/tag/v0.4.0",
            "https://github.com/zhuisen/clipsync?tab=readme-ov-file",
            "https://github.com/zhuisen/clipsync#readme",
            "https://GITHUB.com/zhuisen/clipsync", // host compare is case-insensitive
        ] {
            assert!(allowed_repo_url(u), "must allow: {u}");
        }
        // rejected: look-alikes, smuggling, other schemes, other hosts
        for u in [
            "https://github.com/zhuisen/clipsync.evil", // suffix look-alike REPO
            "https://github.com/zhuisen/clipsync-malicious", // prefix look-alike REPO
            "https://github.com/zhuisen/clipsync2",
            "https://github.com/zhuisen/clipsync/../evil", // dot segment escapes the repo
            "https://github.com/zhuisen/clipsync/./../evil",
            "https://github.com/zhuisen/clipsync/..",
            "https://github.com/zhuisen/clipsync/%2e%2e/evil", // percent-encoded dot segment
            "https://github.com/zhuisen/clipsync/%2E%2E/evil", // uppercase hex
            "https://github.com/zhuisen/clipsync\\..\\evil", // '\' is a separator for special URLs
            "https://github.com?next=/zhuisen/clipsync", // query cannot fabricate a repo path
            "https://github.com#/zhuisen/clipsync",    // ... and neither can the fragment
            "https://github.com/zhuisen",             // owner page, not the repo
            "https://github.com.evil.example/zhuisen/clipsync", // suffix look-alike HOST
            "https://user@github.com/zhuisen/clipsync", // userinfo smuggling
            "https://github.com:443/zhuisen/clipsync", // explicit port (not the bare host)
            "http://github.com/zhuisen/clipsync",     // no plain http
            "https://example.com/zhuisen/clipsync",
            "ftp://github.com/zhuisen/clipsync",
            "https://github.com",
            "",
        ] {
            assert!(!allowed_repo_url(u), "must reject: {u}");
        }
    }
}
