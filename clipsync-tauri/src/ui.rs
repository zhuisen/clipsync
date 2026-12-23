#[cfg_attr(not(target_os = "macos"), allow(unused_imports))]
use crate::*;
#[cfg_attr(not(target_os = "macos"), allow(unused_imports))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg_attr(not(target_os = "macos"), allow(unused_imports))]
use std::sync::Arc;
use tauri::{Emitter, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

/// Apply window chrome/size for the two floating modes.
pub(crate) fn apply_panel_mode(win: &tauri::WebviewWindow, popover: bool, saved: Option<(f64, f64)>) {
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

/// Render this window at the display's own rate (macOS; WebView2 already does). Logged, because a
/// WebKit update can drop the private switch and the only symptom would be 60 fps again.
pub(crate) fn lift_fps_cap(win: &tauri::WebviewWindow) {
    #[cfg(target_os = "macos")]
    {
        let label = win.label().to_string();
        let _ = win.with_webview(move |wv| {
            let ok = unsafe { clipsync_daemon::platform::macos::lift_webview_fps_cap(wv.inner()) };
            tracing::info!(window = %label, lifted = ok, "webview 60 fps cap");
        });
    }
    #[cfg(not(target_os = "macos"))]
    let _ = win;
}

/// Tell the panel to refresh as soon as something it lists changes. Hidden = no event: the panel
/// checks the revision when it is shown.
pub(crate) fn push_state_changes(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            clipsync_daemon::sync::ui_changed().notified().await;
            if let Some(w) = app.get_webview_window("main") {
                if w.is_visible().unwrap_or(false) {
                    let _ = w.emit("state-changed", ());
                }
            }
            // One event per burst (a stash upload flips many rows); a change meanwhile is kept.
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    });
}

/// Show + focus the panel and tell the front-end to reset to the main clipboard view.
/// Used for every user-initiated REOPEN (hotkey, tray) so the transient config overlay
/// never persists as the landing view. NOT used by set_panel_mode's show (the config
/// panel is open there while the user switches modes — resetting would close it).
pub(crate) fn show_panel(w: &tauri::WebviewWindow) {
    paste::remember_target(); // before we take focus: the app auto-paste goes back to
    let _ = w.show();
    let _ = w.set_focus();
    let _ = w.emit("reset-view", ());
}

/// Show/focus the panel when hidden or behind; hide it when it's already frontmost.
pub(crate) fn toggle_main_window(app: &tauri::AppHandle) {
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
pub(crate) fn apply_hotkey(app: &tauri::AppHandle, accel: &str, prev: Option<&str>) -> Result<(), String> {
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

// Minimal XML escaping for the LaunchAgent plist (macOS paths may legally contain & < > ").
pub(crate) fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(target_os = "macos")]
pub(crate) fn set_login_item(enable: bool) -> std::io::Result<()> {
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
pub(crate) fn set_login_item(enable: bool) -> std::io::Result<()> {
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
pub(crate) fn set_login_item(_enable: bool) -> std::io::Result<()> {
    Ok(())
}

// Keep the menu-bar popover open while the user drags a file in from another app. A file drag
// requires clicking the source app, which blurs clipsync and would auto-hide the popover before
// the drag arrives. We watch the LEFT MOUSE BUTTON globally (mouse events only → no Accessibility
// / Input-Monitoring TCC permission) and suppress the blur-hide while it's held; on release we
// re-arm: keep the panel up (+focus) if a file just dropped, else hide if still unfocused.
#[cfg(target_os = "macos")]
pub(crate) fn install_drag_monitor(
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
