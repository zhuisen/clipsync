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
    std::fs::write(path, serde_json::to_string_pretty(&base).unwrap())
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
    std::fs::write(path, serde_json::to_string_pretty(&tmpl).unwrap())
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
