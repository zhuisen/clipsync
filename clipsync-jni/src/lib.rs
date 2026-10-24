//! JNI bridge — the clipsync sync engine, loadable from Kotlin as `libclipsync_jni.so`.
//!
//! Direction of travel is deliberately **one-way: Kotlin calls Rust, never the reverse**.
//! The engine runs on its own tokio runtime thread and communicates with Android only through
//! [`AndroidClipboard`]'s mailbox (see that module): Kotlin pushes what it managed to read and
//! polls for what should be written. No Rust thread ever touches the JVM, so there is no
//! `AttachCurrentThread`, no global JavaVM handle, and no way to call in from a detached thread —
//! the class of crash that makes hand-written JNI bridges miserable simply cannot occur here.
//!
//! Everything crossing the boundary is a `String` (JSON where structured), because JNI signature
//! drift between Kotlin and Rust fails at runtime, not at compile time: fewer, simpler signatures
//! means fewer ways to be silently wrong.

use std::sync::{Arc, Mutex, OnceLock};

use clipsync_daemon::platform::android::AndroidClipboard;
use clipsync_daemon::platform::Clipboard;
use clipsync_daemon::crypto;
use clipsync_daemon::pairing_ws;
use clipsync_daemon::model;
use clipsync_daemon::sync;
use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;

/// Everything the running engine owns. One per process: an Android app syncs one account.
struct Engine {
    clipboard: Arc<AndroidClipboard>,
    devices: sync::Devices,
    history: sync::History,
    stash: sync::Stash,
    flags: Arc<sync::EngineFlags>,
    /// App-private cache dir: incoming images are spilled here because Android's clipboard takes
    /// a content:// URI, not bytes, and a multi-MB JNI byte array per clip is a bad trade.
    cache_dir: std::path::PathBuf,
    /// Where history.db lives. Written on stop and on demand — see `nativeSaveHistory`.
    history_path: std::path::PathBuf,
    /// Commands into the running engine (add / delete stash). Unbounded, so a send from the JVM
    /// thread never blocks it.
    cmd_tx: sync::CmdTx,
    /// Kept so the runtime (and the engine task with it) is dropped on stop.
    runtime: Option<tokio::runtime::Runtime>,
}

fn slot() -> &'static Mutex<Option<Engine>> {
    static SLOT: OnceLock<Mutex<Option<Engine>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn with_engine<T>(f: impl FnOnce(&Engine) -> T) -> Option<T> {
    let guard = slot().lock().unwrap_or_else(|p| p.into_inner());
    guard.as_ref().map(f)
}

fn jstr(env: &mut JNIEnv, s: &JString) -> Option<String> {
    if s.is_null() {
        return None;
    }
    env.get_string(s).ok().map(|v| v.into())
}

fn out(env: &JNIEnv, s: &str) -> jstring {
    env.new_string(s).map(|v| v.into_raw()).unwrap_or(std::ptr::null_mut())
}

fn hex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn to_hex(b: &[u8; 16]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(target_os = "android")]
fn init_logging() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        android_logger::init_once(
            android_logger::Config::default()
                .with_max_level(log::LevelFilter::Debug)
                .with_tag("clipsync"),
        );
    });
}

#[cfg(not(target_os = "android"))]
fn init_logging() {}

/// Start the engine. `config_json` mirrors the desktop `config.json`; `files_dir` is the app's
/// private directory, where the anti-replay watermark is persisted (Android has no `~/.config`).
/// Returns false if a config field is missing or an engine is already running.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeStart(
    mut env: JNIEnv,
    _class: JClass,
    config_json: JString,
    files_dir: JString,
) -> jboolean {
    init_logging();
    let (Some(cfg_txt), Some(dir)) = (jstr(&mut env, &config_json), jstr(&mut env, &files_dir))
    else {
        return JNI_FALSE;
    };

    let mut guard = slot().lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_some() {
        return JNI_FALSE; // already running; stop first
    }

    let v: serde_json::Value = match serde_json::from_str(&cfg_txt) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("bad config json: {e}");
            return JNI_FALSE;
        }
    };
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|x| x.to_string());
    let (Some(account), Some(relay), Some(token), Some(group_key), Some(device), Some(uuid)) = (
        s("account"), s("relay"), s("token"), s("group_key"), s("device"), s("device_uuid"),
    ) else {
        tracing::error!("config is missing a required field");
        return JNI_FALSE;
    };

    // group_key / device_uuid are fixed-size byte arrays, not strings — decode with the
    // engine's own helpers so the JNI layer can never disagree with the desktop parser.
    let gk: [u8; 32] = match model::from_hex(&group_key).ok().and_then(|v| v.try_into().ok()) {
        Some(k) => k,
        None => {
            tracing::error!("group_key must be 64 hex chars");
            return JNI_FALSE;
        }
    };
    let dev_uuid: [u8; 16] = match model::from_hex16(&uuid) {
        Ok(u) => u,
        Err(e) => {
            tracing::error!("device_uuid must be 32 hex chars: {e}");
            return JNI_FALSE;
        }
    };

    let eng = sync::EngineConfig {
        account,
        device_label: device,
        relay_url: relay,
        token,
        group_key: gk,
        epoch: v.get("epoch").and_then(|x| x.as_u64()).unwrap_or(1) as u32,
        device_uuid: dev_uuid,
        prev_device_ids: Vec::new(), // allowBackup=false: an Android config is never carried across devices
        watermark_path: std::path::PathBuf::from(&dir).join("watermark.json"),
        device_seed: None,
        key_sink: None,
    };
    // Device key + key rotation. The seed and the config live in the app-private files dir
    // (OS sandbox + file-based encryption, allowBackup=false): the same file Kotlin's ConfigStore
    // reads, so a rotated key written here is what the next start uses.
    let mut eng = eng;
    let seed_store = clipsync_daemon::secrets::ConfigFileStore { path: std::path::PathBuf::from(&dir).join("device.json") };
    eng.device_seed = clipsync_daemon::secrets::device_seed(&seed_store, &uuid)
        .map_err(|e| tracing::warn!("no device key ({e}); membership disabled"))
        .ok();
    let cfg_file = std::path::PathBuf::from(&dir).join("config.json");
    eng.key_sink = Some(Arc::new(move |gk: &[u8; 32], epoch: u32| {
        clipsync_daemon::config::merge_save(&cfg_file, &serde_json::json!({ "group_key": model::to_hex(gk), "epoch": epoch }))
            .map_err(|e| e.to_string())
    }));

    let clipboard = Arc::new(AndroidClipboard::new());
    let devices: sync::Devices = Arc::new(std::sync::Mutex::new(Vec::new()));
    // ★ Loaded from disk, not started empty. Android stops the engine far more often than the
    // desktop does — with 后台运行 off it stops every time the user leaves the app — and an
    // in-memory-only history meant the list was wiped on every one of those. It also broke the
    // widget: its cache persists, so a tap referred to a fingerprint the fresh engine had never
    // seen ("engine has no entry for that clip").
    let history_path = std::path::PathBuf::from(&dir).join("history.db");
    let history: sync::History =
        Arc::new(std::sync::Mutex::new(clipsync_daemon::history_db::load(&history_path)));
    // Wire the stash: it was passed as None, which silently disabled the whole shared-files
    // feature on Android — items arrived at the relay and were dropped on the floor here.
    let stash: sync::Stash = Arc::new(std::sync::Mutex::new(Vec::new()));
    let flags = Arc::new(sync::EngineFlags::new(
        false,
        v.get("image_sync").and_then(|x| x.as_bool()).unwrap_or(false),
        v.get("retention").and_then(|x| x.as_u64()).unwrap_or(200) as usize,
        // Android keeps its 7-day toggle; the engine takes days.
        if v.get("autoclean_7d").and_then(|x| x.as_bool()).unwrap_or(false) { 7 } else { 0 },
    ));

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("tokio runtime: {e}");
            return JNI_FALSE;
        }
    };

    let cb: Arc<dyn Clipboard> = clipboard.clone();
    let (h, d, f, stx) = (history.clone(), devices.clone(), flags.clone(), stash.clone());
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    runtime.spawn(async move {
        if let Err(e) = sync::run(eng, cb, Some(h), Some(stx), Some(cmd_rx), Some(f), Some(d)).await {
            tracing::error!("engine exited: {e}");
        }
    });

    *guard = Some(Engine {
        clipboard, devices, history, stash, flags, cmd_tx,
        cache_dir: std::path::PathBuf::from(&dir).join("clipcache"),
        history_path,
        runtime: Some(runtime),
    });
    JNI_TRUE
}

/// Stop the engine and free the runtime. Safe to call when nothing is running.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeStop(
    _env: JNIEnv,
    _class: JClass,
) {
    let mut guard = slot().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(mut e) = guard.take() {
        // Persist BEFORE tearing down: on Android this path runs every time the user leaves the
        // app with background sync off, so it is the normal way the engine ends, not an edge case.
        if let Ok(h) = e.history.lock() {
            let _ = clipsync_daemon::history_db::save(&e.history_path, &h);
        }
        if let Some(rt) = e.runtime.take() {
            // Don't block the calling (often main) thread on in-flight tasks.
            rt.shutdown_background();
        }
    }
}

/// Flush history to disk without stopping the engine.
///
/// Called on a slow cadence and when the app goes to background: `nativeStop` covers the orderly
/// exit, but Android kills backgrounded processes without warning and everything since the last
/// write would be lost.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeSaveHistory(
    _env: JNIEnv,
    _class: JClass,
) {
    with_engine(|e| {
        if let Ok(h) = e.history.lock() {
            let _ = clipsync_daemon::history_db::save(&e.history_path, &h);
        }
    });
}

/// Kotlin reports a clipboard read. `text` may be null; `read_ok=false` means "could not read"
/// (backgrounded), which is NOT the same as "clipboard is empty" — see AndroidClipboard.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativePushClipboard(
    mut env: JNIEnv,
    _class: JClass,
    text: JString,
    marker_hex: JString,
    read_ok: jboolean,
) {
    let t = jstr(&mut env, &text);
    let m = jstr(&mut env, &marker_hex).as_deref().and_then(hex16);
    with_engine(|e| e.clipboard.push_observed(t, m, read_ok == JNI_TRUE));
}

/// Poll for content the engine wants on the clipboard. Returns JSON
/// `{"text":..,"marker":"<32 hex>","sensitive":bool}` or null when there is nothing to write.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeTakePendingWrite(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    let pending = with_engine(|e| e.clipboard.take_pending_write()).flatten();
    let Some(w) = pending else { return std::ptr::null_mut() };
    if let Some(png) = w.image {
        // Spill to a file Kotlin can hand to a FileProvider. Named by marker so the same clip
        // reuses one file instead of growing the cache on every re-apply.
        let dir = with_engine(|e| e.cache_dir.clone()).unwrap_or_else(std::env::temp_dir);
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("clip_{}.png", to_hex(&w.marker)));
        if let Err(e) = std::fs::write(&path, &png) {
            tracing::error!("spilling clipboard image failed: {e}");
            return std::ptr::null_mut();
        }
        return out(
            &env,
            &serde_json::json!({
                "kind": "image",
                "path": path.to_string_lossy(),
                "marker": to_hex(&w.marker),
                "sensitive": false,
            })
            .to_string(),
        );
    }
    out(
        &env,
        &serde_json::json!({
            "kind": "text",
            "text": w.text,
            "marker": to_hex(&w.marker),
            "sensitive": w.sensitive,
        })
        .to_string(),
    )
}

/// Kotlin confirms `setPrimaryClip` succeeded, so the engine's change counter matches reality
/// and the echo it is about to observe is recognised as our own write.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeConfirmWrite(
    mut env: JNIEnv,
    _class: JClass,
    text: JString,
    marker_hex: JString,
) {
    let Some(t) = jstr(&mut env, &text) else { return };
    let m = jstr(&mut env, &marker_hex).as_deref().and_then(hex16).unwrap_or([0u8; 16]);
    with_engine(|e| e.clipboard.confirm_write(&t, m));
}

/// A snapshot for the UI / the foreground-service notification: connection state, peer devices,
/// and the newest history entry. JSON so the shape can grow without touching JNI signatures.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeStatus(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    let json = with_engine(|e| {
        let conn = e.flags.conn_status.load(std::sync::atomic::Ordering::SeqCst);
        // Stale roster (no relay roster yet this session) never reports a device online — the
        // engine now keeps the last-known list across a disconnect instead of rewriting it to
        // offline, so the Android UI keeps its old semantics by masking here.
        let fresh = e.flags.roster_fresh.load(std::sync::atomic::Ordering::SeqCst);
        let devices: Vec<serde_json::Value> = e
            .devices
            .lock()
            .map(|d| {
                d.iter()
                    // id is required, not decorative: the UI hides stale offline entries by it,
                    // and without it every row shares the same empty key — hiding one would hide
                    // them all.
                    .map(|x| serde_json::json!({
                        "id": x.device_id, "label": x.label, "online": x.online && fresh,
                    }))
                    .collect()
            })
            .unwrap_or_default();
        let latest = e
            .history
            .lock()
            .ok()
            .and_then(|h| h.first().map(|i| i.text.clone()));
        serde_json::json!({
            "running": true,
            "conn": conn,          // 0 offline / 1 connecting (until the join replay is done) / 2 synced
            "roster_fresh": fresh,
            "devices": devices,
            "latest": latest,
        })
        .to_string()
    })
    .unwrap_or_else(|| serde_json::json!({"running": false}).to_string());
    out(&env, &json)
}


/// Decode an offline pair code (`clipsync1:` + base64 JSON) into a ready-to-use config, minting a
/// fresh persistent `device_uuid` for this phone. Returns null if the code is malformed.
///
/// Implemented HERE rather than in Kotlin on purpose: this blob carries the E2EE `group_key`, and
/// a third hand-written copy of its format (desktop has one in clipsync-tauri) is a drift risk on
/// exactly the value that must never be parsed loosely. Kotlin just shows whatever error it gets.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeImportPairCode(
    mut env: JNIEnv,
    _class: JClass,
    code: JString,
    device_label: JString,
) -> jstring {
    let Some(code) = jstr(&mut env, &code) else { return std::ptr::null_mut() };
    let label = jstr(&mut env, &device_label).filter(|s| !s.trim().is_empty());

    let Some(b64) = code.trim().strip_prefix("clipsync1:") else {
        tracing::error!("pair code is missing the clipsync1: prefix");
        return std::ptr::null_mut();
    };
    let Ok(bytes) = base64_decode(b64.trim()) else {
        tracing::error!("pair code is not valid base64");
        return std::ptr::null_mut();
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        tracing::error!("pair code payload is not json");
        return std::ptr::null_mut();
    };
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|s| s.to_string());
    let (Some(relay), Some(token), Some(group_key)) = (get("relay"), get("token"), get("group_key"))
    else {
        tracing::error!("pair code is missing relay/token/group_key");
        return std::ptr::null_mut();
    };
    // Same validation as the desktop importer: a bad group_key must fail loudly here, not later
    // as an undecryptable clip that looks like a sync bug.
    if group_key.len() != 64 || !group_key.bytes().all(|b| b.is_ascii_hexdigit()) {
        tracing::error!("group_key must be 64 hex chars");
        return std::ptr::null_mut();
    }

    let cfg = serde_json::json!({
        "relay": relay,
        "account": get("account").unwrap_or_else(|| "me".into()),
        "token": token,
        "group_key": group_key,
        "epoch": v.get("epoch").and_then(|x| x.as_u64()).unwrap_or(1),
        "device": label.unwrap_or_else(|| "Android".into()),
        "device_uuid": to_hex(&crypto::random_bytes::<16>()),
        // Images on by default: a phone that silently ignores every image because of a hidden
        // default reads as broken. The 设置 toggle is there for anyone who wants text only.
        "image_sync": true,
        "retention": 200,
    });
    out(&env, &cfg.to_string())
}

/// Minimal standard-alphabet base64 decoder — avoids pulling another dependency into the bridge
/// just to read one short config blob.
fn base64_decode(s: &str) -> Result<Vec<u8>, ()> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut idx = [255u8; 256];
    for (i, c) in T.iter().enumerate() {
        idx[*c as usize] = i as u8;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        if c == b'=' || c == b'\n' || c == b'\r' {
            continue;
        }
        let d = idx[c as usize];
        if d == 255 {
            return Err(());
        }
        acc = (acc << 6) | d as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}


/// Relay rendezvous endpoint for SPAKE2 pairing. Must stay identical to DEFAULT_PAIR_URL in
/// clipsync-tauri — a guest that dials a different rendezvous simply never meets its host.
///
/// ★ Unconditional, not a fallback: this is where pairing happens regardless of what is in
/// config.json. So it survives a relay migration only if it is updated with one — the 2026-08-05
/// move left it pointing at the old host, and pairing would have died the moment that host was
/// switched off, long after everything else looked migrated.
const PAIR_URL: &str = "wss://clip.doushutangmu.com/pair";

/// Join a sync group with the SHORT code the desktop shows (e.g. `PX9M6-6SYCH9`, 2 min TTL).
///
/// This is the primary pairing path, not the `clipsync1:` blob: the short code carries no key
/// material — the group_key arrives through a SPAKE2 handshake, so a hostile relay gets one
/// online guess per attempt instead of something it can brute-force offline. It is also the only
/// one a human will actually type on a phone.
///
/// Blocking by design: the caller is a button press, and pairing is meaningless to continue past.
/// Returns the ready-to-store config JSON, or null with the reason in logcat.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativePairJoin(
    mut env: JNIEnv,
    _class: JClass,
    code: JString,
    device_label: JString,
) -> jstring {
    init_logging();
    let Some(code) = jstr(&mut env, &code) else { return std::ptr::null_mut() };
    let label = jstr(&mut env, &device_label).filter(|s| !s.trim().is_empty());

    // The handshake dials wss:// before any engine exists, so rustls needs its provider now —
    // sync::run installs it too, but that runs only after pairing has already succeeded.
    clipsync_daemon::install_crypto_provider();

    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("pair runtime: {e}");
            return std::ptr::null_mut();
        }
    };
    let bundle = match rt.block_on(pairing_ws::guest_link(PAIR_URL, code.trim())) {
        Ok(b) => b,
        Err(e) => {
            tracing::error!("pairing failed: {e}");
            return std::ptr::null_mut();
        }
    };
    // Same guard the desktop applies to what it receives: a malformed key must fail loudly here,
    // not later as clips that silently never decrypt.
    if bundle.group_key.len() != 64 || !bundle.group_key.bytes().all(|b| b.is_ascii_hexdigit()) {
        tracing::error!("paired peer sent an invalid group_key");
        return std::ptr::null_mut();
    }

    let cfg = serde_json::json!({
        "relay": bundle.relay,
        "account": bundle.account,
        "token": bundle.token,
        "group_key": bundle.group_key,
        "epoch": bundle.epoch,
        "device": label.unwrap_or_else(|| "Android".into()),
        "device_uuid": to_hex(&crypto::random_bytes::<16>()),
        // Images on by default: a phone that silently ignores every image because of a hidden
        // default reads as broken. The 设置 toggle is there for anyone who wants text only.
        "image_sync": true,
        "retention": 200,
    });
    out(&env, &cfg.to_string())
}


/// Recent clipboard history for the app's list: newest first, text entries only, capped.
/// `[{"text":..,"from_self":bool,"ts":ms}]` — images and files are desktop-only for now, so a
/// text-only view is the honest thing to show rather than empty rows.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeHistory(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    let json = with_engine(|e| {
        // Resolve origin -> device label here rather than in Kotlin: the roster is already in
        // hand, and "来自其他设备" tells the user nothing when they have four machines.
        let names: std::collections::HashMap<String, String> = e
            .devices
            .lock()
            .map(|d| d.iter().map(|x| (x.device_id.clone(), x.label.clone())).collect())
            .unwrap_or_default();
        let dir = e.cache_dir.join("hist");
        let _ = std::fs::create_dir_all(&dir);
        let items: Vec<serde_json::Value> = e
            .history
            .lock()
            .map(|h| {
                h.iter()
                    .filter_map(|i| {
                        // Empty when the sender left before we joined; the UI falls back rather
                        // than inventing a name.
                        let from = names.get(&i.origin).cloned().unwrap_or_default();
                        let common = |kind: &str| {
                            serde_json::json!({
                                "kind": kind,
                                "from_self": i.from_self,
                                "ts": i.ts_ms,
                                "pinned": i.pinned,
                                "fp": i.fp,
                                "from": from,
                            })
                        };
                        if let Some(t) = i.text.as_ref() {
                            let mut v = common("text");
                            v["text"] = serde_json::json!(t);
                            return Some(v);
                        }
                        // Image entries were dropped here, so copied images vanished from the
                        // phone's history even though the engine had them. Spill each one once,
                        // keyed by fingerprint, so the list can show a thumbnail without paying
                        // a re-write on every refresh.
                        if let Some(png) = i.image.as_ref() {
                            let key = i.fp.clone().unwrap_or_else(|| format!("{}", i.ts_ms));
                            let path = dir.join(format!("h_{key}.png"));
                            if !path.exists() {
                                if let Err(err) = std::fs::write(&path, png) {
                                    tracing::error!("history image spill failed: {err}");
                                    return None;
                                }
                            }
                            let mut v = common("image");
                            v["path"] = serde_json::json!(path.to_string_lossy());
                            v["size"] = serde_json::json!(png.len());
                            return Some(v);
                        }
                        None
                    })
                    .take(50)
                    .collect()
            })
            .unwrap_or_default();
        serde_json::Value::Array(items).to_string()
    })
    .unwrap_or_else(|| "[]".to_string());
    out(&env, &json)
}


/// Put a history entry back on the clipboard (the "tap a row to reuse it" action).
/// Matched by content fingerprint rather than index: the list is re-sorted and trimmed
/// underneath the UI, and an index would silently act on the wrong row.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeCopyItem(
    mut env: JNIEnv,
    _class: JClass,
    fp: JString,
) -> jboolean {
    let Some(fp) = jstr(&mut env, &fp) else { return JNI_FALSE };
    let found = with_engine(|e| {
        let text = e
            .history
            .lock()
            .ok()
            .and_then(|h| h.iter().find(|i| i.fp.as_deref() == Some(fp.as_str())).and_then(|i| i.text.clone()));
        if let Some(t) = text {
            // Route through the clipboard mailbox so the write goes out the same path as a
            // remote clip: Kotlin performs it, and the loop guard recognises the echo.
            let cc = e.clipboard.change_count();
            return !matches!(
                e.clipboard.write_text(&t, crypto::random_bytes::<16>(), cc),
                clipsync_daemon::platform::WriteOutcome::Failed
            );
        }
        // Same for an image entry — reusing a copied image is the whole point of keeping it.
        let png = e
            .history
            .lock()
            .ok()
            .and_then(|h| h.iter().find(|i| i.fp.as_deref() == Some(fp.as_str())).and_then(|i| i.image.clone()));
        match png {
            Some(b) => {
                let cc = e.clipboard.change_count();
                !matches!(
                    e.clipboard.write_image(&b, crypto::random_bytes::<16>(), cc),
                    clipsync_daemon::platform::WriteOutcome::Failed
                )
            }
            None => false,
        }
    })
    .unwrap_or(false);
    if found { JNI_TRUE } else { JNI_FALSE }
}

/// Pin / unpin a history entry. Pinned items survive the retention cap and autoclean.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeTogglePin(
    mut env: JNIEnv,
    _class: JClass,
    fp: JString,
) {
    let Some(fp) = jstr(&mut env, &fp) else { return };
    with_engine(|e| {
        if let Ok(mut h) = e.history.lock() {
            if let Some(i) = h.iter_mut().find(|i| i.fp.as_deref() == Some(fp.as_str())) {
                i.pinned = !i.pinned;
            }
        }
    });
}

/// Drop every history entry, pinned included — the desktop's 清空历史.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeClearHistory(
    _env: JNIEnv,
    _class: JClass,
) {
    with_engine(|e| {
        if let Ok(mut h) = e.history.lock() {
            h.clear();
        }
    });
}

/// Shared-files inbox: `[{"id","name","mime","size","origin","ts","status"}]`.
/// Bytes are deliberately NOT included — a listing must stay cheap, and on a phone the
/// contents can be large.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeStashList(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    let json = with_engine(|e| {
        let items: Vec<serde_json::Value> = e
            .stash
            .lock()
            .map(|v| {
                v.iter()
                    .map(|i| {
                        serde_json::json!({
                            "id": i.id,
                            "name": i.name,
                            "mime": i.mime,
                            "size": i.bytes.len(),
                            "origin": i.origin,
                            "ts": i.ts_ms,
                            "status": format!("{:?}", i.status),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        serde_json::Value::Array(items).to_string()
    })
    .unwrap_or_else(|| "[]".to_string());
    out(&env, &json)
}

/// Write one stash item to `dest_path`, which MUST be inside the app's own storage.
///
/// Rust deliberately does not write to the public Downloads folder: since Android 11 an app
/// cannot create files there by path, and `std::fs::write` to such a path can report success
/// while nothing usable appears — which is exactly what happened ("已保存" with no file). Kotlin
/// takes this temp file and publishes it through MediaStore, which is the supported route.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeStashSave(
    mut env: JNIEnv,
    _class: JClass,
    id: JString,
    dest_path: JString,
) -> jboolean {
    let (Some(id), Some(dest)) = (jstr(&mut env, &id), jstr(&mut env, &dest_path)) else {
        return JNI_FALSE;
    };
    let bytes = with_engine(|e| {
        e.stash.lock().ok().and_then(|v| v.iter().find(|i| i.id == id).map(|i| i.bytes.clone()))
    })
    .flatten();
    match bytes {
        Some(b) => match std::fs::write(&dest, &b) {
            Ok(()) => JNI_TRUE,
            Err(err) => {
                tracing::error!("stash save failed: {err}");
                JNI_FALSE
            }
        },
        None => JNI_FALSE,
    }
}

/// Put a file into the stash, so it reaches every other device.
///
/// Takes a PATH and reads it HERE, in Rust: routing the bytes through a Java array would put a
/// whole file on the JVM heap (which is capped far below the device's memory) purely to hand it
/// straight back to native code. The engine enforces its own size limit and reports an oversize
/// item rather than accepting it.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeStashAdd(
    mut env: JNIEnv,
    _class: JClass,
    path: JString,
    name: JString,
    mime: JString,
) -> jboolean {
    let (Some(path), Some(name)) = (jstr(&mut env, &path), jstr(&mut env, &name)) else {
        return JNI_FALSE;
    };
    let mime = jstr(&mut env, &mime).unwrap_or_else(|| "application/octet-stream".into());
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(err) => {
            tracing::error!("stash add: cannot read {path}: {err}");
            return JNI_FALSE;
        }
    };
    let sent = with_engine(|e| e.cmd_tx.send(sync::EngineCmd::AddStash { name, mime, bytes }).is_ok());
    match sent {
        Some(true) => JNI_TRUE,
        _ => JNI_FALSE,
    }
}

/// Drop a stash item locally. Same semantics as the desktop's delete: local only, no relay-side
/// tombstone, so an item still held by the relay can come back on the next replay.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeStashDelete(
    mut env: JNIEnv,
    _class: JClass,
    id: JString,
) -> jboolean {
    let Some(id) = jstr(&mut env, &id) else { return JNI_FALSE };
    let sent = with_engine(|e| e.cmd_tx.send(sync::EngineCmd::DelStash { id }).is_ok());
    match sent {
        Some(true) => JNI_TRUE,
        _ => JNI_FALSE,
    }
}

/// Runtime settings the desktop exposes under 同步 / 存储.
/// Get: `{"paused":bool,"image_sync":bool,"retention":n,"autoclean_7d":bool,"version":".."}`.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeGetFlags(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    use std::sync::atomic::Ordering::SeqCst;
    let json = with_engine(|e| {
        serde_json::json!({
            "paused": e.flags.paused.load(SeqCst),
            "image_sync": e.flags.image_sync.load(SeqCst),
            "retention": e.flags.history_cap.load(SeqCst),
            "autoclean_7d": e.flags.retention_days.load(SeqCst) > 0,
            "version": env!("CARGO_PKG_VERSION"),
        })
        .to_string()
    })
    .unwrap_or_else(|| serde_json::json!({"version": env!("CARGO_PKG_VERSION")}).to_string());
    out(&env, &json)
}

/// Apply settings. Only the keys present are changed, so the UI can send one toggle at a time.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativeSetFlags(
    mut env: JNIEnv,
    _class: JClass,
    patch_json: JString,
) {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(txt) = jstr(&mut env, &patch_json) else { return };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else { return };
    with_engine(|e| {
        if let Some(b) = v.get("paused").and_then(|x| x.as_bool()) {
            e.flags.paused.store(b, SeqCst);
        }
        if let Some(b) = v.get("image_sync").and_then(|x| x.as_bool()) {
            e.flags.image_sync.store(b, SeqCst);
        }
        if let Some(b) = v.get("autoclean_7d").and_then(|x| x.as_bool()) {
            e.flags.retention_days.store(if b { 7 } else { 0 }, SeqCst);
        }
        if let Some(n) = v.get("retention").and_then(|x| x.as_u64()) {
            e.flags.history_cap.store(n as usize, SeqCst);
        }
    });
}


// ---- host-side pairing: the phone can invite another device, like the desktop can ----

/// Shared state for an in-flight host pairing. Kotlin polls it, because host_link runs until a
/// guest actually joins (or the code expires) and a blocking JNI call would freeze the UI.
struct HostPair {
    code: Option<String>,
    /// idle | waiting | paired | failed
    state: &'static str,
    error: Option<String>,
}

fn host_slot() -> &'static Mutex<HostPair> {
    static S: OnceLock<Mutex<HostPair>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HostPair { code: None, state: "idle", error: None }))
}

/// Begin hosting a pairing. Returns immediately; poll [nativePairHostState] for the short code
/// and the outcome. `config_json` is this device's config — the bundle handed to the guest.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativePairHostStart(
    mut env: JNIEnv,
    _class: JClass,
    config_json: JString,
) -> jboolean {
    init_logging();
    let Some(txt) = jstr(&mut env, &config_json) else { return JNI_FALSE };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else { return JNI_FALSE };
    let g = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|s| s.to_string());
    let (Some(relay), Some(token), Some(group_key)) = (g("relay"), g("token"), g("group_key"))
    else {
        return JNI_FALSE;
    };
    let bundle = clipsync_daemon::pairing::PairBundle {
        relay,
        account: g("account").unwrap_or_else(|| "me".into()),
        token,
        group_key,
        epoch: v.get("epoch").and_then(|x| x.as_u64()).unwrap_or(1) as u32,
    };

    {
        let mut st = host_slot().lock().unwrap_or_else(|p| p.into_inner());
        if st.state == "waiting" {
            return JNI_FALSE; // already hosting
        }
        *st = HostPair { code: None, state: "waiting", error: None };
    }

    std::thread::spawn(move || {
        clipsync_daemon::install_crypto_provider();
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let mut st = host_slot().lock().unwrap_or_else(|p| p.into_inner());
                st.state = "failed";
                st.error = Some(e.to_string());
                return;
            }
        };
        let res = rt.block_on(pairing_ws::host_link(PAIR_URL, bundle, |code| {
            let mut st = host_slot().lock().unwrap_or_else(|p| p.into_inner());
            st.code = Some(code);
        }));
        let mut st = host_slot().lock().unwrap_or_else(|p| p.into_inner());
        match res {
            Ok(()) => st.state = "paired",
            Err(e) => {
                tracing::error!("host pairing failed: {e}");
                st.state = "failed";
                st.error = Some(e);
            }
        }
    });
    JNI_TRUE
}

/// `{"state":"idle|waiting|paired|failed","code":"AB123-CD456"|null,"error":..}`
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativePairHostState(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    let st = host_slot().lock().unwrap_or_else(|p| p.into_inner());
    out(
        &env,
        &serde_json::json!({ "state": st.state, "code": st.code, "error": st.error }).to_string(),
    )
}


/// Kotlin reports an IMAGE it read from the clipboard, handed over as a file path.
///
/// A path rather than a byte array: a phone screenshot is several megabytes, and copying that
/// through JNI on every observation would be paid on every poll, not just when it changed.
#[no_mangle]
pub extern "system" fn Java_com_clipsync_android_NativeBridge_nativePushClipboardImage(
    mut env: JNIEnv,
    _class: JClass,
    png_path: JString,
    marker_hex: JString,
) {
    let Some(path) = jstr(&mut env, &png_path) else { return };
    let m = jstr(&mut env, &marker_hex).as_deref().and_then(hex16);
    match std::fs::read(&path) {
        Ok(bytes) => {
            with_engine(|e| e.clipboard.push_observed_image(bytes, m));
        }
        Err(e) => tracing::error!("reading clipboard image failed: {e}"),
    }
}
