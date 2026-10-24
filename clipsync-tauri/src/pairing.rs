use crate::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use clipsync_daemon::{config, pairing_ws};
use serde_json::{json, Value};
use tauri::{Emitter, Manager, State};

/// Build a copy-paste pairing code carrying everything a new device needs to join:
/// relay + account + token + group_key + epoch, base64(JSON) with a versioned prefix.
/// NOTE: this contains the E2EE secret — it's a transfer mechanism, not a public id.
#[tauri::command]
pub(crate) fn generate_pair_code(state: State<AppState>) -> Result<String, String> {
    let f = clipsync_daemon::secrets::load_config(&state.cfg_path, state.store.as_ref());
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
pub(crate) fn copy_secret_text(text: String) -> Result<(), String> {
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
pub(crate) fn import_pair_code(state: State<AppState>, code: String, device: Option<String>) -> Result<(), String> {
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
    let mut patch = json!({
        "relay": relay, "account": account, "token": token,
        "group_key": group_key, "epoch": epoch, "device": dev,
    });
    with_repair_identity(&state.cfg_path, &mut patch);
    config::merge_save(&state.cfg_path, &patch).map_err(|e| e.to_string())
}

// Well-known relay rendezvous endpoint for the short-code pairing handshake. Goes through the
// same Caddy vhost the sync WS uses (wss, TLS) — the raw :9099 port is not exposed externally.
// This is only the relay ADDRESS (public), NOT a secret: the pre-auth /pair mailbox needs no
// token, and the real relay token is transferred inside the encrypted handshake.
// ★ Unconditional, not a fallback — see PAIR_URL in clipsync-jni. A relay migration MUST move
// this too, or pairing keeps dialling a host that is about to be decommissioned.
pub(crate) const DEFAULT_PAIR_URL: &str = "wss://clip.doushutangmu.com/pair";

/// HOST: an already-configured device shows a one-time short code and, when a guest enters it,
/// transfers its config (relay/account/token/group_key) over an X25519-handshake-encrypted
/// channel. Returns immediately; progress is delivered via events: `pair-code` (the code to
/// display) then `pair-result` ({ok:true} linked / {ok:false,error}).
#[tauri::command]
pub(crate) fn pair_host_start(app: tauri::AppHandle, state: State<AppState>) -> Result<(), String> {
    let f = clipsync_daemon::secrets::load_config(&state.cfg_path, state.store.as_ref());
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
pub(crate) async fn pair_guest_join(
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
    let mut patch = json!({
        "relay": bundle.relay, "account": bundle.account, "token": bundle.token,
        "group_key": bundle.group_key, "epoch": bundle.epoch, "device": dev, "sync_enabled": true,
    });
    with_repair_identity(&cfg_path, &mut patch);
    config::merge_save(&cfg_path, &patch).map_err(|e| e.to_string())
}

/// A device that was removed from the group joins again under a new identity.
fn with_repair_identity(cfg_path: &std::path::Path, patch: &mut Value) {
    if let Some(Value::Object(extra)) = clipsync_daemon::membership::identity_patch_for_repair(cfg_path) {
        if let Value::Object(p) = patch {
            p.extend(extra);
        }
    }
}

/// Relaunch the app so a freshly-imported config takes effect (the engine reads
/// config only at startup).
#[tauri::command]
pub(crate) fn restart_app(app: tauri::AppHandle) {
    app.restart();
}
