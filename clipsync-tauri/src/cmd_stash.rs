use crate::*;
use clipsync_daemon::sync::{self, EngineCmd};
use serde::Serialize;
use std::path::Path;
use std::sync::atomic::Ordering;
use tauri::State;

#[tauri::command]
pub(crate) async fn add_stash(state: State<'_, AppState>) -> Result<AddStashResult, String> {
    if !state.configured {
        return Err(NOT_CONFIGURED_MSG.into());
    }
    let files = rfd::AsyncFileDialog::new().pick_files().await;
    // Cancelled: nothing picked, nothing to report (the UI stays quiet).
    let Some(files) = files else { return Ok(AddStashResult::default()) };
    let mut r = AddStashResult::default();
    for f in files {
        let name = f.file_name();
        // Check the size on disk first: reading a multi-GB file into memory just to reject it
        // would stall (or exhaust) the app.
        let too_big = |len: u64| len > sync::MAX_STASH_BYTES as u64;
        if std::fs::metadata(f.path()).is_ok_and(|m| too_big(m.len())) {
            r.too_big += 1;
            continue;
        }
        let bytes = f.read().await;
        if too_big(bytes.len() as u64) {
            r.too_big += 1;
            continue;
        }
        let mime = guess_mime(&name);
        state
            .cmd_tx
            .send(EngineCmd::AddStash { name, mime, bytes })
            .map_err(|_| NOT_CONFIGURED_MSG.to_string())?; // engine not running (also covers a present-but-malformed group_key that the `configured` flag misses)
        r.added += 1;
    }
    Ok(r)
}

/// What a file pick did: `added` went to the stash, `too_big` were over the size limit. Both 0 =
/// the user cancelled. Separate counts so the UI never blames the size limit for a cancel.
#[derive(serde::Serialize, Default)]
pub(crate) struct AddStashResult {
    pub(crate) added: usize,
    pub(crate) too_big: usize,
}

/// Turn a dropped/picked path into a stash payload (name, mime, bytes): a FOLDER is zipped into
/// one item marked FOLDER_ZIP_MIME (receiver auto-extracts); a plain file keeps its bytes +
/// guessed mime. Blocking (fs + deflate) — callers run it via spawn_blocking so the UI can't
/// freeze on a large item. `is_dir()` follows a symlinked top-level path (intended); inner
/// symlinks are skipped by the zip.
pub(crate) fn read_or_zip_path(path: &str) -> Result<(String, String, Vec<u8>), String> {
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
pub(crate) async fn add_stash_path(state: State<'_, AppState>, path: String) -> Result<(), String> {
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
pub(crate) async fn add_stash_folder(state: State<'_, AppState>) -> Result<usize, String> {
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
/// What a successful download did, so the UI can distinguish "saved a new file" from "the same
/// file was already there" (a re-download no-op) — the latter is what made a working download
/// look broken. `path` is the file (or extracted folder) the user should look at.
#[derive(Serialize)]
pub(crate) struct DownloadResult {
    pub(crate) path: String,
    pub(crate) already_present: bool,
}

#[tauri::command]
pub(crate) async fn download_stash(state: State<'_, AppState>, id: String) -> Result<DownloadResult, String> {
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
pub(crate) fn delete_stash(state: State<AppState>, id: String) -> Result<(), String> {
    if !state.configured {
        return Err(NOT_CONFIGURED_MSG.into());
    }
    state
        .cmd_tx
        .send(EngineCmd::DelStash { id })
        .map_err(|_| "同步引擎未运行，删除未生效（请重试或重启应用）".to_string())
}
