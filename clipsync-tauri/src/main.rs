#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! clipsync Tauri backend: runs the sync engine on a bg thread, exposes commands
//! to the Frost-styled web front-end, applies window vibrancy + a tray icon.

mod ui;
mod cmd_clip;
mod files;
mod cmd_stash;
mod cmd_config;
mod update;
mod pairing;
use ui::*;
use cmd_clip::*;
use files::*;
use cmd_stash::*;
use cmd_config::*;
use update::*;
use pairing::*;

use clipsync_daemon::platform::{paste, Clipboard};
use clipsync_daemon::sync::{self, CmdTx, Devices, EngineFlags, Flags, History, Stash};
use clipsync_daemon::{config, secrets, model};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, WindowEvent};

/// Default global hotkey. `CommandOrControl` maps to ⌘ on macOS and Ctrl on Windows,
/// so one accelerator covers both platforms.
pub(crate) const DEFAULT_HOTKEY: &str = "CommandOrControl+Shift+V";

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) struct AppState {
    pub(crate) history: History,
    pub(crate) stash: Stash,
    pub(crate) flags: Flags,
    pub(crate) cmd_tx: CmdTx,
    pub(crate) clipboard: Arc<dyn Clipboard>,
    pub(crate) cfg_path: PathBuf,
    pub(crate) device: String,
    pub(crate) configured: bool,
    pub(crate) popover_mode: Arc<AtomicBool>,
    pub(crate) pinned: Arc<AtomicBool>,
    pub(crate) devices: Devices,
    pub(crate) own_device: String,
    /// True while the left mouse button is held anywhere on the system (set by a macOS global
    /// monitor). The popover's blur auto-hide is suppressed while it's true, so a file drag from
    /// another app can reach the still-visible popover instead of it collapsing on focus loss.
    pub(crate) pointer_down: Arc<AtomicBool>,
    /// now_ms() of the last file dropped into the stash — the drag re-arm keeps the popover open
    /// (and focuses it) if a drop just landed, rather than hiding right after.
    pub(crate) last_drop_at: Arc<std::sync::atomic::AtomicU64>,
    /// Thumbnail data URLs for history/stash images, keyed by item key (ts_ms / stash id).
    /// The expensive decode+downscale+encode happens ONCE per image; the 300ms poll path
    /// then ships only cached ~10 KB thumbnails instead of re-encoding full screenshots
    /// (I-15/C1). Bounded by a simple reset (entries are tiny and cheap to rebuild).
    pub(crate) thumb_cache: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// Why the engine isn't running despite a configured account (e.g. the device identity
    /// couldn't be persisted). Surfaced via StateDto.engine_error; None in the normal case.
    pub(crate) engine_error: Option<String>,
    /// OS credential store holding token / group_key / the device key (secrets.rs).
    pub(crate) store: Arc<dyn secrets::SecretStore>,
    /// Why token + group_key are still in config.json (the credential store failed), for the UI.
    pub(crate) secret_warning: Option<String>,
}


pub(crate) fn backend() -> Arc<dyn Clipboard> {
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
pub(crate) fn init_logging(dir: &std::path::Path) -> Option<tracing_appender::non_blocking::WorkerGuard> {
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

pub(crate) fn main() {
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

    // Move token + group_key out of config.json into the OS credential store. On failure they
    // stay in the file (sync keeps working) and the settings panel says why.
    let store: Arc<dyn secrets::SecretStore> = Arc::from(secrets::platform_store(&cfg_path));
    let secret_warning = match secrets::migrate_to_store(&cfg_path, store.as_ref()) {
        Ok(m) => {
            if m == secrets::Migration::Moved {
                tracing::info!("token + group_key moved to the OS credential store");
            }
            None
        }
        Err(e) => {
            tracing::warn!("credential store migration failed: {e}");
            Some(format!("密钥仍保存在 config.json：系统钥匙串不可用（{e}）"))
        }
    };
    let (file, read_err) = secrets::load_config_checked(&cfg_path, store.as_ref());
    if let Some(e) = &read_err {
        tracing::warn!("{e}");
    }
    let secret_warning = secret_warning.or(read_err);
    // SQLite since v1.0; the first load imports history.json and renames it to .bak.
    let history_path = cfg_path.with_file_name("history.db");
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
        *v = clipsync_daemon::history_db::load(&history_path);
    }
    let stash: Stash = Arc::new(Mutex::new(Vec::new()));
    let flags: Flags = Arc::new(EngineFlags::new(
        !file.sync_enabled.unwrap_or(true),
        file.image_sync.unwrap_or(true),
        file.retention.unwrap_or(200),
        config::retention_days(&file),
    ));
    if let Ok(mut w) = flags.filters.write() {
        *w = clipsync_daemon::filters::Filters::from_config(&file).0;
    }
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
            // The device key lives in the OS credential store, keyed by device_uuid. Without it
            // the device still syncs but cannot take part in membership / key rotation.
            device_seed: secrets::device_seed(store.as_ref(), &model::to_hex(&device_uuid?))
                .map_err(|e| tracing::warn!("no device key ({e}); membership disabled"))
                .ok(),
            key_sink: Some({
                let (store, path) = (store.clone(), cfg_path.clone());
                Arc::new(move |gk: &[u8; 32], epoch: u32| {
                    secrets::set_group_key(&path, store.as_ref(), &model::to_hex(gk))?;
                    config::merge_save(&path, &serde_json::json!({ "epoch": epoch })).map_err(|e| e.to_string())
                })
            }),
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
    let flags_saver = flags.clone();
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
        store: store.clone(),
        secret_warning,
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
            let mut ticks: u32 = 0;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(4));
                if ex.load(Ordering::SeqCst) {
                    break;
                }
                // Time-based retention also needs to run when nothing new arrives (~hourly).
                ticks = ticks.wrapping_add(1);
                if ticks % 900 == 1 {
                    let days = flags_saver.retention_days.load(Ordering::Relaxed);
                    if let Ok(mut v) = h.lock() {
                        sync::drop_expired(&mut v, days, model::now_ms());
                    }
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
                if let Err(e) = clipsync_daemon::history_db::save(&path, &snap) {
                    tracing::warn!("history save failed: {e}");
                    last_sig = (usize::MAX, 0, 0); // retry next tick
                }
            }
        });
    }

    // OCR worker: one image at a time, newest first, so screenshots become searchable by the
    // words in them. Runs on-device only; the recognised text is never logged.
    {
        let path = history_path.clone();
        let ex = exiting.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(20)); // let startup settle
            while !ex.load(Ordering::SeqCst) {
                let Some((key, png)) = clipsync_daemon::history_db::next_ocr(&path) else {
                    std::thread::sleep(std::time::Duration::from_secs(30));
                    continue;
                };
                let text = clipsync_daemon::platform::ocr::recognize(&png);
                if let Err(e) = clipsync_daemon::history_db::set_ocr(&path, &key, text.as_deref(), clipsync_daemon::history_db::OCR_DONE) {
                    tracing::warn!("ocr result not saved: {e}");
                    std::thread::sleep(std::time::Duration::from_secs(30));
                }
                std::thread::sleep(std::time::Duration::from_secs(2)); // stay a background task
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
            paste_item,
            clear_history,
            toggle_pin,
            add_stash,
            add_stash_path,
            add_stash_folder,
            download_stash,
            delete_stash,
            remove_device,
            search_history,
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
            download_update,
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
                let _ = clipsync_daemon::history_db::save(&history_path, &v);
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
