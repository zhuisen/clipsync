use crate::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use clipsync_daemon::sync::StashStatus;
use clipsync_daemon::crypto;
use clipsync_daemon::platform::WriteOutcome;
use serde::Serialize;
use std::sync::atomic::Ordering;
use tauri::State;

#[derive(Serialize)]
pub(crate) struct ItemDto {
    /// UI identity: the item's CONTENT fingerprint (ts_ms is only millisecond-resolution
    /// and collides across devices — a collision used to copy/pin the WRONG item).
    pub(crate) key: String,
    pub(crate) kind: String,
    pub(crate) from_self: bool,
    pub(crate) device: String, // resolved originating-device name (label), not "本机/远端"
    pub(crate) ts: u64,
    pub(crate) title: String,
    pub(crate) image: Option<String>,
    pub(crate) pinned: bool,
}

/// Find a history item by UI key via the daemon's single identity resolver
/// (`clipsync_daemon::sync::clip_key_matches`): content fingerprint first (the modern
/// identity), with a ts_ms-string fallback for pre-fp legacy rows.
pub(crate) fn find_clip<'a>(history: &'a [clipsync_daemon::sync::HistoryItem], key: &str) -> Option<&'a clipsync_daemon::sync::HistoryItem> {
    history
        .iter()
        .find(|h| clipsync_daemon::sync::clip_key_matches(h, key))
}

#[derive(Serialize)]
pub(crate) struct StashDto {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) mime: String,
    pub(crate) size: usize,
    pub(crate) ts: u64,
    pub(crate) image: Option<String>,
    pub(crate) status: String, // "synced" | "uploading" | "failed"
    pub(crate) from_self: bool,
    pub(crate) device: String, // resolved originating-device name (which device uploaded it)
}

#[derive(Serialize)]
pub(crate) struct StateDto {
    pub(crate) configured: bool,
    pub(crate) device: String,
    pub(crate) history: Vec<ItemDto>,
    pub(crate) stash: Vec<StashDto>,
    /// 0=offline, 1=connecting, 2=online (engine connection state).
    pub(crate) sync_status: u32,
    /// Why the engine is NOT running despite a configured account (e.g. the device-identity
    /// couldn't be persisted). Surfaced in the UI so "engine off" is never mistaken for a
    /// network outage. None in the normal case.
    pub(crate) engine_error: Option<String>,
    /// When a local copy was given up because its source app never delivered it (ms; 0 = never).
    pub(crate) unread_copy_at: u64,
}

pub(crate) fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{};base64,{}", mime, STANDARD.encode(bytes))
}

/// Thumbnail for a list payload: cached ~96px data URL for `key`, generating on first use.
/// A PNG that fails the guard/decode yields NO image in the list payload (the card falls
/// back to its badge) — never a full-size fallback, or the pixel-bomb protection and the
/// whole point of the pipeline (no MBs through IPC) would both be defeated. Non-PNG
/// images (a JPEG stash) keep the full data URL for now (correctness over size).
pub(crate) fn thumb_for(cache: &std::sync::Mutex<std::collections::HashMap<String, String>>, key: &str, png: &[u8], mime: &str) -> Option<String> {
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

pub(crate) fn classify(text: &str) -> &'static str {
    let t = text.trim();
    if t.starts_with("http://") || t.starts_with("https://") {
        "url"
    } else {
        "txt"
    }
}

pub(crate) fn guess_mime(name: &str) -> String {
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
#[tauri::command]
pub(crate) async fn get_state(state: State<'_, AppState>) -> Result<StateDto, String> {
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
        unread_copy_at: state.flags.unread_copy_at.load(Ordering::Relaxed),
    })
}

/// Full-resolution image for one history item, ON DEMAND (never shipped in list payloads).
/// Keyed by the item's CONTENT fingerprint (same identity as the thumbnail cache; a bare
/// millisecond ts is not unique across devices). Reserved for a future "view full image"
/// affordance; thumbnails cover the list views.
#[tauri::command]
pub(crate) fn get_clip_image(state: State<AppState>, key: String) -> Option<String> {
    let history = state.history.lock().ok()?;
    history
        .iter()
        .find(|h| clipsync_daemon::sync::clip_key_matches(h, &key))
        .and_then(|h| h.image.as_ref().map(|img| data_url("image/png", img)))
}

/// Cheap revision string (no image encoding) so the UI only re-renders on change.
#[tauri::command]
pub(crate) fn get_revision(state: State<AppState>) -> String {
    let h = state
        .history
        .lock()
        .map(|v| (v.len(), v.last().map(|x| x.ts_ms).unwrap_or(0), v.iter().filter(|x| x.pinned).count()))
        .unwrap_or((0, 0, 0));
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
    // Rows show device names: a roster change must re-render them too (opening the panel no longer
    // forces a refresh).
    let names = {
        use std::hash::{Hash, Hasher};
        let mut x = std::collections::hash_map::DefaultHasher::new();
        if let Ok(v) = state.devices.lock() {
            v.iter().for_each(|d| (&d.device_id, &d.label).hash(&mut x));
        }
        x.finish()
    };
    format!(
        "{}-{}-{}-{}-{}-{}-{}-{:x}-{}",
        h.0, h.1, h.2, s.0, s.1, s.2,
        state.flags.conn_status.load(Ordering::SeqCst),
        names,
        state.flags.unread_copy_at.load(Ordering::Relaxed)
    )
}

/// Write a history item to the clipboard. `plain` strips RTF. None = no such item / no content.
/// The user explicitly picked it, so the write is unconditional: the current change_count is
/// passed, and the CAS fails only if something else changed the clipboard in between.
fn write_item(state: &AppState, key: &str, plain: bool) -> Option<WriteOutcome> {
    let item = state.history.lock().ok().and_then(|v| find_clip(&v, key).cloned())?;
    let token = crypto::random_bytes::<16>();
    let exp = state.clipboard.change_count();
    match (&item.text, &item.image) {
        (Some(t), _) if plain => Some(state.clipboard.write_text(t, token, exp)),
        (Some(t), _) => Some(state.clipboard.write_rich(t, item.rtf.as_deref(), token, exp)),
        (None, Some(img)) => Some(state.clipboard.write_image(img, token, exp)),
        (None, None) => None,
    }
}

/// ⌘V / Ctrl+V only when our write is on the clipboard. Otherwise the keystroke pastes whatever
/// is there instead (possibly an old Universal Clipboard promise -> the "Connecting…" window).
fn paste_after(outcome: Option<WriteOutcome>) -> Result<(), String> {
    match outcome {
        Some(WriteOutcome::Written(_)) => Ok(()),
        Some(WriteOutcome::Abandoned) => Err("剪贴板刚被其他应用改动，未自动粘贴。请再点一次。".into()),
        Some(WriteOutcome::Failed) => Err("写入剪贴板失败，未自动粘贴。请再点一次。".into()),
        None => Err("这条记录没有可粘贴的内容。".into()),
    }
}

#[tauri::command]
pub(crate) fn copy_item(state: State<AppState>, key: String) {
    let _ = write_item(&state, &key, false);
}

/// Copy a history item as PLAIN text only (strip any RTF/formatting).
#[tauri::command]
pub(crate) fn copy_item_plain(state: State<AppState>, key: String) {
    let _ = write_item(&state, &key, true);
}

/// Auto-paste (opt-in): copy the item, hide the panel, give focus back to the app the user was
/// in and send ⌘V / Ctrl+V. Without permission (macOS Accessibility) the item is still copied,
/// the system prompt is shown once and the error says what to do.
#[tauri::command]
pub(crate) async fn paste_item(app: tauri::AppHandle, state: State<'_, AppState>, key: String, plain: bool) -> Result<(), String> {
    let outcome = write_item(&state, &key, plain);
    if let Err(e) = paste_after(outcome) {
        tracing::warn!(?outcome, "auto-paste skipped: the clipboard write did not land");
        return Err(e);
    }
    if !paste::can_paste(false) {
        paste::can_paste(true);
        return Err("已复制。自动粘贴需要「辅助功能」权限：请在系统设置中允许 Clipsync。".into());
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
    let r = tauri::async_runtime::spawn_blocking(paste::paste_into_target).await.map_err(|e| e.to_string())?;
    if let Err(e) = &r {
        tracing::warn!("auto-paste failed: {e}");
    }
    r
}

#[tauri::command]
pub(crate) fn clear_history(state: State<AppState>) {
    if let Ok(mut v) = state.history.lock() {
        v.clear();
    }
}

/// Toggle the pinned flag on a history item (keyed by its UI key — the single identity
/// resolver in the daemon). Pinned items stay on top and survive the retention cap +
/// autoclean.
#[tauri::command]
pub(crate) fn toggle_pin(state: State<AppState>, key: String) {
    if let Ok(mut v) = state.history.lock() {
        if let Some(h) = v.iter_mut().find(|h| clipsync_daemon::sync::clip_key_matches(h, &key)) {
            h.pinned = !h.pinned;
        }
    }
}

/// Full-text search over history text and OCR text (history.db). Returns the matching item keys,
/// newest first. Flushes the in-memory history first (a delta write, normally a no-op) so a clip
/// copied a moment ago is already searchable.
#[tauri::command]
pub(crate) async fn search_history(state: State<'_, AppState>, q: String) -> Result<Vec<String>, String> {
    let db = state.cfg_path.with_file_name("history.db");
    let snap = state.history.lock().map(|v| v.clone()).unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        clipsync_daemon::history_db::save(&db, &snap)?;
        clipsync_daemon::history_db::search(&db, &q)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The keystroke goes out only after a write that landed: anything else would paste stale content.
    #[test]
    fn auto_paste_needs_a_landed_write() {
        assert!(paste_after(Some(WriteOutcome::Written(7))).is_ok());
        assert!(paste_after(Some(WriteOutcome::Abandoned)).is_err());
        assert!(paste_after(Some(WriteOutcome::Failed)).is_err());
        assert!(paste_after(None).is_err());
    }

    /// paste_item must decide on the outcome before it hides the window or sends a key.
    #[test]
    fn paste_item_checks_the_outcome_before_the_keystroke() {
        let src = include_str!("cmd_clip.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        let f = &prod[prod.find("pub(crate) async fn paste_item(").expect("paste_item moved")..];
        let f = &f[..f.find("\n}\n").expect("paste_item end")];
        let check = f.find("paste_after(outcome)").expect("outcome check missing");
        let key = f.find("paste::paste_into_target").expect("keystroke moved");
        let hide = f.find("w.hide()").expect("hide moved");
        assert!(check < hide && check < key);
        let block = &f[check..check + f[check..].find("\n    }").expect("end of the outcome check")];
        assert!(block.contains("return Err(e)"), "a failed write must return right there, before the keystroke");
    }
}
