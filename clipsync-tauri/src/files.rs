use crate::*;
use std::path::{Path, PathBuf};


pub(crate) fn save_to_downloads(name: &str, bytes: &[u8]) -> Result<(String, bool), String> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map_err(|_| "no home".to_string())?;
    save_to_dir(&PathBuf::from(&home).join("Downloads"), name, bytes)
}

/// Write `bytes` to `target` ATOMICALLY: write a temp file in the same directory, then rename
/// it into place (rename is atomic on the same filesystem). A crash / disk-full / mid-write I/O
/// error leaves the temp file, never a half-written target, and never a torn overwrite of an
/// existing file (the reader either sees the whole old file or the whole new one).
pub(crate) fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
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
pub(crate) fn unique_target(dir: &Path, name: &str) -> PathBuf {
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
pub(crate) fn save_to_dir(dir: &Path, name: &str, bytes: &[u8]) -> Result<(String, bool), String> {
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

/// Shown when a stash action is invoked before the device is configured — the engine isn't
/// running yet, so a raw `cmd_tx.send` would surface an opaque "sending on a closed channel".
pub(crate) const NOT_CONFIGURED_MSG: &str = "尚未配置设备，请先在配置面板填写或用配对码链接后再使用收纳箱";

/// Marker MIME for a stash item that is a zipped FOLDER (vs a user-uploaded plain .zip). It
/// rides in the existing per-item mime field (already carried through the chunk protocol to the
/// receiver), so folder support needs NO protocol change: the receiver auto-extracts only items
/// carrying this marker; a normal .zip the user added stays a plain download.
pub(crate) const FOLDER_ZIP_MIME: &str = "application/x-clipsync-folder+zip";
/// Hard ceiling on the total UNCOMPRESSED bytes of a folder we'll zip — bounds memory/time
/// before compression runs (the compressed result is separately capped at MAX_STASH_BYTES).
pub(crate) const MAX_FOLDER_UNCOMPRESSED: u64 = 500 * 1024 * 1024;

/// Zip a directory tree into an in-memory archive (deflate). Entries are stored under the
/// directory's own name (`<folder>/<relative path>`) so it extracts to one named folder.
/// Only REGULAR files are archived: symlinks are skipped (no loops / no escaping the tree) and
/// FIFOs/sockets/device files are skipped (reading a FIFO would block forever). Empty
/// subdirectories are preserved via explicit directory entries. The uncompressed total is
/// bounded (MAX_FOLDER_UNCOMPRESSED). Limitation: a non-UTF-8 entry name (possible on Linux;
/// effectively never on the macOS/Windows targets) is lossily encoded via to_string_lossy.
pub(crate) fn zip_dir_to_bytes(root: &Path) -> Result<Vec<u8>, String> {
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
pub(crate) fn extract_folder_zip(name: &str, bytes: &[u8]) -> Result<String, String> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map_err(|_| "no home".to_string())?;
    extract_folder_zip_into(&PathBuf::from(&home).join("Downloads"), name, bytes)
}

/// Core of `extract_folder_zip`, parameterized on the destination parent so it's testable
/// without touching process env or the real ~/Downloads.
pub(crate) fn extract_folder_zip_into(downloads: &Path, name: &str, bytes: &[u8]) -> Result<String, String> {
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
pub(crate) fn extract_all_into(dest: &Path, bytes: &[u8]) -> Result<(), String> {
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


pub(crate) fn downloads_dir() -> Option<PathBuf> {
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
pub(crate) fn spawn_and_reap(cmd: &mut std::process::Command) -> Option<u32> {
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
pub(crate) fn reveal_in_file_manager(path: &str) {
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
