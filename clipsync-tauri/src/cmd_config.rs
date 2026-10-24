use crate::*;
use clipsync_daemon::config;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use tauri::{Emitter, Manager, State};
use tauri_plugin_global_shortcut::GlobalShortcutExt;

#[tauri::command]
pub(crate) fn get_config(state: State<AppState>) -> Value {
    let f = clipsync_daemon::secrets::load_config(&state.cfg_path, state.store.as_ref());
    let has_token = f.token.as_deref().map(|t| !t.is_empty() && !t.starts_with('<')).unwrap_or(false);
    let has_gk = f.group_key.as_deref().map(|t| !t.is_empty() && !t.starts_with('<')).unwrap_or(false);
    // ★ Whether this session has received the relay's roster. When it has not (startup, or any
    // time our own link dropped), `online` is reported false for everyone — never claim a device
    // is online on stale data — and the UI renders the rows as UNKNOWN, not offline: our outage
    // says nothing about the other devices. `last_online` keeps the last-known state so the list
    // does not reshuffle or empty out on every reconnect (docs/review_sync_health_20260923.md,
    // problem 5: the panel read "已同步" with every device, this one included, offline).
    let retention_days = config::retention_days(&f);
    let (_, bad_patterns) = clipsync_daemon::filters::Filters::from_config(&f);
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
                        // < 2 = a pre-v1.0 build: it cannot receive a rotated key.
                        "proto": d.proto,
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
        "retention_days": retention_days,
        "launch_at_login": f.launch_at_login.unwrap_or(false),
        "theme": f.theme.unwrap_or_else(|| "dark".into()),
        "hotkey": f.hotkey.unwrap_or_else(|| DEFAULT_HOTKEY.into()),
        "panel_mode": f.panel_mode.unwrap_or_else(|| config::default_panel_mode().into()),
        "auto_update_check": f.auto_update_check.unwrap_or(false),
        "hidden_devices": f.hidden_devices.clone().unwrap_or_default(),
        "cfg_path": state.cfg_path.display().to_string(),
        "secrets_in_keychain": f.secret_ref.is_some() && state.secret_warning.is_none(),
        "secret_warning": state.secret_warning.clone(),
        // Another device rotated the group key without this one.
        "removed": state.flags.removed.load(Ordering::SeqCst),
        "ignore_apps": f.ignore_apps.clone().unwrap_or_default(),
        "ignore_regex": f.ignore_regex.clone().unwrap_or_default(),
        "bad_patterns": bad_patterns,
        "detect_secrets": f.detect_secrets.unwrap_or(true),
        "forward_universal_clipboard": f.forward_universal_clipboard.unwrap_or(false),
        "auto_paste": f.auto_paste.unwrap_or(false),
    })
}
#[tauri::command]
pub(crate) fn set_config(app: tauri::AppHandle, state: State<AppState>, patch: Value) -> Result<(), String> {
    // An invalid ignore pattern is refused here, not saved and silently skipped later.
    if let Some(list) = patch.get("ignore_regex").and_then(|v| v.as_array()) {
        let pats: Vec<String> = list.iter().filter_map(|v| v.as_str().map(String::from)).collect();
        let (_, bad) = clipsync_daemon::filters::Filters::new(&[], &pats, true, false);
        if !bad.is_empty() {
            return Err(format!("无效的忽略规则：{}", bad.join("、")));
        }
    }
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
    if patch.get("auto_paste").and_then(|v| v.as_bool()) == Some(true) {
        paste::can_paste(true); // macOS: ask for Accessibility now, not on the first paste
    }
    if let Some(v) = patch.get("retention_days").and_then(|v| v.as_u64()) {
        state.flags.retention_days.store(v.min(3650) as u32, Ordering::Relaxed);
    }
    if ["ignore_apps", "ignore_regex", "detect_secrets", "forward_universal_clipboard"].iter().any(|k| patch.get(*k).is_some()) {
        let (f, _) = clipsync_daemon::filters::Filters::from_config(&config::load(&state.cfg_path));
        if let Ok(mut w) = state.flags.filters.write() {
            *w = f;
        }
    }
    // config now lives in a separate settings window — tell the main window to re-apply
    // theme / panel_mode (and refresh) live.
    let _ = app.emit_to("main", "config-changed", ());
    Ok(())
}

#[tauri::command]
pub(crate) fn set_always_on_top(app: tauri::AppHandle, on: bool) {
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
pub(crate) fn set_panel_mode(app: tauri::AppHandle, mode: String) {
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
pub(crate) async fn open_settings(app: tauri::AppHandle) {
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
pub(crate) fn set_hotkey(app: tauri::AppHandle, accel: String) -> Result<(), String> {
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
pub(crate) fn suspend_hotkey(app: tauri::AppHandle) {
    let _ = app.global_shortcut().unregister_all();
}

// ---- device pairing (copy-paste short code) ----

/// Remove a device from the group for real: the engine rotates the group key and hands the new
/// one to every other member. Returns the labels of devices that could NOT get the new key (no
/// v1.0 key seen yet) — they lose access too and must pair again.
#[tauri::command]
pub(crate) async fn remove_device(state: State<'_, AppState>, device_id: String) -> Result<Vec<String>, String> {
    let (reply, rx) = tokio::sync::oneshot::channel();
    state
        .cmd_tx
        .send(clipsync_daemon::sync::EngineCmd::RemoveDevice { device_id, reply })
        .map_err(|_| "同步引擎未运行".to_string())?;
    let cut = rx.await.map_err(|_| "同步引擎没有响应".to_string())??;
    let labels = state.devices.lock().map(|v| {
        cut.iter()
            .map(|id| v.iter().find(|d| &d.device_id == id).map(|d| d.label.clone()).unwrap_or_else(|| id[..8.min(id.len())].to_string()))
            .collect()
    });
    Ok(labels.unwrap_or(cut))
}
