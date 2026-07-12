//! File config so the app runs without CLI args (double-click / launchd / tray).
//! `~/.config/clipsync/config.json` (override with --config). CLI args win over file.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Deserialize, Serialize, Default, Clone, Debug)]
pub struct FileConfig {
    pub relay: Option<String>,
    pub account: Option<String>,
    pub device: Option<String>,
    pub token: Option<String>,
    pub group_key: Option<String>,
    pub clipboard: Option<String>,
    pub control: Option<String>,
    pub epoch: Option<u32>,
    // UI / config-panel preferences
    pub sync_enabled: Option<bool>,
    pub image_sync: Option<bool>,
    pub retention: Option<usize>,
    pub autoclean_7d: Option<bool>,
    pub launch_at_login: Option<bool>,
    pub theme: Option<String>,
    pub hotkey: Option<String>,
    pub panel_mode: Option<String>, // "window" | "popover"
    // persisted window frame size (logical px), set when the user resizes the window
    pub win_w: Option<f64>,
    pub win_h: Option<f64>,
    // About / update-check preference (the check itself uses the local `gh` login).
    pub auto_update_check: Option<bool>,
    // device_ids the user removed from the device list (local-only; a removed device
    // that comes back online is auto-restored).
    pub hidden_devices: Option<Vec<String>>,
}

/// Load the raw config as a JSON object (for shallow-merge updates).
pub fn load_value(path: &Path) -> serde_json::Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

/// Restrict a just-written file to owner-only (0600) on Unix. config.json holds the
/// group_key + relay token and history.json holds the plaintext clipboard history — an
/// E2EE pipeline that then leaves a world-readable copy at each end doesn't close its
/// threat model. On Windows the file lives under the user's private profile
/// (%USERPROFILE%\.config\clipsync, or %LOCALAPPDATA%\Programs\Clipsync when portable)
/// where NTFS ACLs already restrict it, so this is a Unix-only hardening.
pub fn restrict_perms(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Atomically write `data` to `path`, owner-only (0600) FROM CREATION on Unix. A plain
/// `fs::write` then chmod leaves a window where the new file is 0644 (umask) with the
/// group_key / clipboard history world-readable, and a `?` early-exit or a swallowed chmod
/// error can leave a loose file. This creates a same-dir temp with mode 0600, writes, then
/// renames over `path` (atomic, no torn file on crash); errors propagate and the temp is
/// cleaned up on failure.
pub fn write_secure(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("f");
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Shallow-merge `patch` object keys into the on-disk config and save.
pub fn merge_save(path: &Path, patch: &serde_json::Value) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut base = load_value(path);
    if let (Some(b), Some(p)) = (base.as_object_mut(), patch.as_object()) {
        for (k, v) in p {
            b.insert(k.clone(), v.clone());
        }
    }
    write_secure(path, serde_json::to_string_pretty(&base).unwrap().as_bytes())
}

pub fn default_path() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".config/clipsync/config.json")
}

pub fn load(path: &Path) -> FileConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Write a template config (with a freshly generated group_key) the user can edit.
pub fn write_template(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let gk = crate::model::to_hex(&crate::crypto::random_bytes::<32>());
    let tmpl = FileConfig {
        relay: Some("ws://203.0.113.20:9099/ws".to_string()),
        account: Some("me".to_string()),
        device: Some(hostname()),
        token: Some("<your-relay-token>".to_string()),
        group_key: Some(gk),
        clipboard: Some(default_backend().to_string()),
        control: None,
        epoch: Some(1),
        sync_enabled: Some(true),
        image_sync: Some(true),
        retention: Some(200),
        autoclean_7d: Some(false),
        launch_at_login: Some(false),
        theme: Some("dark".to_string()),
        hotkey: Some("CommandOrControl+Shift+V".to_string()),
        panel_mode: Some(default_panel_mode().to_string()),
        win_w: None,
        win_h: None,
        auto_update_check: Some(false),
        hidden_devices: None,
    };
    write_secure(path, serde_json::to_string_pretty(&tmpl).unwrap().as_bytes())
}

/// Default floating mode. macOS menu-bar utilities feel native as a tray popover;
/// Windows keeps the windowed default until tray-relative popover positioning is
/// verified there (a bottom-right tray popover can land off-screen).
pub fn default_panel_mode() -> &'static str {
    if cfg!(target_os = "macos") {
        "popover"
    } else {
        "window"
    }
}

pub fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "device".to_string())
}

pub fn default_backend() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "mock"
    }
}

#[cfg(all(test, unix))]
mod perm_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn restrict_perms_sets_owner_only() {
        let p = std::env::temp_dir().join(format!("clipsync_perm_{}.json", std::process::id()));
        std::fs::write(&p, b"{}").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap(); // loosen first
        restrict_perms(&p);
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_file(&p);
        assert_eq!(mode, 0o600, "config/history must be owner-only after restrict_perms");
    }

    #[test]
    fn write_secure_creates_owner_only_atomically() {
        let p = std::env::temp_dir().join(format!("clipsync_ws_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        write_secure(&p, b"{\"k\":1}").unwrap(); // brand-new file — never 0644, even briefly
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        let content = std::fs::read(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(mode, 0o600, "write_secure must create the file 0600 from the start");
        assert_eq!(content, b"{\"k\":1}", "content round-trips through the atomic rename");
    }
}
