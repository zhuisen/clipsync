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
    // Stable random device identity (32-hex of 16 random bytes), generated once on first
    // run and persisted. device_id = these 16 bytes — decoupled from the display label,
    // so two same-hostname devices no longer collide (blake3(label) made them ignore each
    // other) and renaming the device doesn't create a new identity.
    pub device_uuid: Option<String>,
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
/// cleaned up on failure. Serialized in-process (I-11): the tmp name is pid+counter-unique,
/// and the directory is fsync'd after the rename so the rename itself survives a power cut.
pub fn write_secure(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    write_secure_inner(path, data)
}

static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn write_secure_inner(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("f");
    // Unique per-writer temp name: two threads sharing one pid-prefixed temp would
    // truncate each other's file (I-11).
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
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
        std::fs::rename(&tmp, path)?;
        // fsync the DIRECTORY too, or a power cut can lose the rename itself (the data was
        // synced, the directory entry was not).
        #[cfg(unix)]
        {
            if let Ok(d) = std::fs::File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Shallow-merge `patch` object keys into the on-disk config and save. The whole
/// read-modify-write is serialized in-process (I-11): two concurrent patches used to lose
/// one update when both read the same base before either wrote.
pub fn merge_save(path: &Path, patch: &serde_json::Value) -> std::io::Result<()> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut base = load_value(path);
    if let (Some(b), Some(p)) = (base.as_object_mut(), patch.as_object()) {
        for (k, v) in p {
            b.insert(k.clone(), v.clone());
        }
    }
    write_secure_inner(path, serde_json::to_string_pretty(&base).unwrap().as_bytes())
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

/// The stable device identity as 16 bytes: loaded from config.device_uuid, or generated
/// once and persisted (first run / pre-UUID config). Paired devices must NOT inherit the
/// source's UUID — pairing writes only relay/account/token/group_key/epoch, so the new
/// device lands here with None and gets its own.
/// Safety properties:
/// - Returns Err when a NEW identity had to be generated but could NOT be persisted
///   (read-only config dir / disk full): an ephemeral UUID would change identity again on
///   the next launch — that must surface, not be swallowed.
/// - Cross-process safe: first-ever generation is serialized through a KERNEL-HELD
///   advisory lock (flock(2) on Unix, LockFileEx on Windows) — contenders block in the
///   kernel, and the lock is released automatically if the holder dies for any reason,
///   so there is no stale-lock class at all.
/// - Never clobbers an UNPARSABLE or non-object config: it's moved aside first (contents
///   stay recoverable) instead of being silently overwritten or left unfixable.
pub fn ensure_device_uuid(path: &Path) -> std::io::Result<[u8; 16]> {
    if let Some(u) = load(path).device_uuid.as_deref().and_then(|u| crate::model::from_hex16(u).ok()) {
        return Ok(u);
    }
    // Guard: the config exists but doesn't parse — or parses to a NON-OBJECT ([1,2,3],
    // null, a bare string): neither is a usable config, and merge_save can't (or would)
    // write over them. Quarantine, don't clobber; the operator recovers from the backup.
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            let unusable = match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(v) => !v.is_object(),
                Err(_) => true,
            };
            if unusable {
                let aside = quarantined_name(path);
                std::fs::rename(path, &aside)?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    // Serialize first-ever generation through a KERNEL-HELD advisory lock on a sentinel
    // file: contenders block inside the kernel, and the lock is released automatically
    // when the holder exits FOR ANY REASON (crash included). There is no stale-lock
    // class at all — no birth timestamps, no staleness guessing, no stealing, no TOCTOU
    // between check and delete.
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?; // real errors (read-only fs etc.) propagate
    }
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path.with_extension("uuid.lock"))?;
    flock_exclusive(&lock_file)?;
    // Under the lock: adopt-or-generate, then the authoritative read-back.
    let result = (|| -> std::io::Result<[u8; 16]> {
        // Adopt the winner, never mint a divergent identity. This is the single
        // convergence point for every caller.
        if let Some(u) = load(path).device_uuid.as_deref().and_then(|u| crate::model::from_hex16(u).ok()) {
            return Ok(u);
        }
        let id = crate::crypto::random_bytes::<16>();
        // Conditional insert: only write device_uuid if it's STILL absent at write time —
        // a racing winner is adopted (re-read), never overwritten with ours.
        let mut base = load_value(path);
        if let Some(obj) = base.as_object_mut() {
            let absent = obj
                .get("device_uuid")
                .and_then(|v| v.as_str())
                .and_then(|s| crate::model::from_hex16(s).ok())
                .is_none();
            if absent {
                obj.insert("device_uuid".into(), serde_json::json!(crate::model::to_hex(&id)));
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                write_secure(path, serde_json::to_string_pretty(&base).unwrap_or_default().as_bytes())?;
            }
        }
        // Settle briefly, then the AUTHORITATIVE read-back: any racing write that lands in
        // this window is what every caller converges on (one persisted identity for all).
        std::thread::sleep(std::time::Duration::from_millis(100));
        load(path)
            .device_uuid
            .as_deref()
            .and_then(|u| crate::model::from_hex16(u).ok())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "设备身份写入后无法读回（配置目录异常）"))
    })();
    drop(lock_file); // closes the handle; the kernel releases the advisory lock here
    result
}

/// `config.json.corrupt-<millis>` (NOT config.corrupt-<millis> — keep the .json visible).
fn quarantined_name(path: &Path) -> std::path::PathBuf {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "config.json".into());
    path.with_file_name(format!("{name}.corrupt-{millis}"))
}

// ---------- cross-process advisory lock (kernel-released on holder death) ----------
// First-ever UUID generation is serialized through a KERNEL-HELD advisory lock on a
// sentinel file: contenders block inside the kernel, and the lock is released
// automatically when the holder exits FOR ANY REASON (crash included). There is no
// stale-lock class at all — no birth timestamps, no staleness guessing, no stealing,
// no TOCTOU between check and delete.
#[cfg(unix)]
fn flock_exclusive(file: &std::fs::File) -> std::io::Result<()> {
    // flock(2) via the C runtime (linked by default on every Unix; no extra crate).
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    use std::os::unix::io::AsRawFd;
    const LOCK_EX: i32 = 2;
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX) };
    if rc != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn flock_exclusive(file: &std::fs::File) -> std::io::Result<()> {
    // LockFileEx with LOCKFILE_EXCLUSIVE_LOCK and WITHOUT LOCKFILE_FAIL_IMMEDIATELY:
    // an EXCLUSIVE lock that WAITS on contention. (Microsoft: exclusive is NOT the
    // default — flags=0 is a SHARED lock; and only LockFileEx without
    // LOCKFILE_FAIL_IMMEDIATELY blocks. Plain LockFile never waits at all.)
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK};
    use windows::Win32::System::IO::OVERLAPPED;
    let handle = HANDLE(file.as_raw_handle() as _);
    let mut ov = OVERLAPPED::default();
    unsafe { LockFileEx(handle, LOCKFILE_EXCLUSIVE_LOCK, 0, u32::MAX, u32::MAX, &mut ov) }
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
}

/// Write a template config (with a freshly generated group_key) the user can edit.
pub fn write_template(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let gk = crate::model::to_hex(&crate::crypto::random_bytes::<32>());
    let tmpl = FileConfig {
        relay: Some("wss://clip.doushutangmu.com/ws".to_string()),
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
        device_uuid: Some(crate::model::to_hex(&crate::crypto::random_bytes::<16>())),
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

    // I-11: concurrent merge_save patches must BOTH land (the old unlocked read-modify-write
    // lost one update when two writers read the same base). Serialized now.
    #[test]
    fn merge_save_concurrent_patches_both_land() {
        let p = std::env::temp_dir().join(format!("clipsync_merge_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let mut handles = Vec::new();
        for i in 0..8 {
            let p2 = p.clone();
            handles.push(std::thread::spawn(move || {
                merge_save(&p2, &serde_json::json!({ format!("k{i}"): i })).unwrap()
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let v = load_value(&p);
        for i in 0..8 {
            assert_eq!(v[format!("k{i}")], serde_json::json!(i), "patch k{i} must survive the concurrent merge");
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn ensure_device_uuid_generates_once_and_persists() {
        let p = std::env::temp_dir().join(format!("clipsync_uuid_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let a = ensure_device_uuid(&p).unwrap();
        let b = ensure_device_uuid(&p).unwrap();
        assert_eq!(a, b, "the UUID is generated once and then stable");
        // a DIFFERENT config path gets a DIFFERENT identity (no cross-device inheritance)
        let p2 = std::env::temp_dir().join(format!("clipsync_uuid2_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p2);
        let c = ensure_device_uuid(&p2).unwrap();
        assert_ne!(a, c, "two devices must not share an identity");
        // corrupt value -> regenerated AND persisted (a second load returns the same new id)
        std::fs::write(&p2, b"{\"device_uuid\":\"not-hex\"}").unwrap();
        let d = ensure_device_uuid(&p2).unwrap();
        assert_ne!(d, [0u8; 16]);
        let d2 = ensure_device_uuid(&p2).unwrap();
        assert_eq!(d, d2, "a regenerated UUID must persist, not churn every launch");
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&p2);
    }

    // An UNPARSABLE existing config must never be silently clobbered with just a
    // device_uuid (relay/token/group_key would be destroyed): it is quarantined aside and
    // a fresh identity is generated; the original content stays recoverable. (Scoped to a
    // private temp dir — never sweep the shared system temp.)
    #[test]
    fn ensure_device_uuid_never_clobbers_corrupt_config() {
        let dir = std::env::temp_dir().join(format!("clipsync_uuid3_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        let original = b"{\"relay\":\"ws://x\",\"token\":\"KEEP ME\", broken json";
        std::fs::write(&p, original).unwrap();
        let id = ensure_device_uuid(&p).unwrap();
        assert_ne!(id, [0u8; 16]);
        // the original file content survived somewhere in THIS dir (quarantined, not overwritten)
        let preserved = std::fs::read_dir(&dir).unwrap().any(|e| {
            let e = e.unwrap();
            e.file_name().to_string_lossy().contains("corrupt-")
                && std::fs::read(e.path()).unwrap() == original
        });
        assert!(preserved, "the corrupt config must be quarantined, never clobbered");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A VALID-JSON but non-object config ([1,2,3], null, a bare string) is equally
    // unusable: it must be quarantined too — never "parsed ok but unwritable forever"
    // (which used to return a fresh, never-persisted UUID on every launch).
    #[test]
    fn ensure_device_uuid_quarantines_non_object_config() {
        for (name, body) in [("array", "[1,2,3]"), ("null", "null"), ("string", "\"hello\"")] {
            let dir = std::env::temp_dir().join(format!("clipsync_uuid4_{}_{}", name, std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("config.json");
            std::fs::write(&p, body).unwrap();
            let id = ensure_device_uuid(&p).unwrap();
            assert_ne!(id, [0u8; 16]);
            // quarantined aside; the freshly-written config.json holds the persisted uuid
            assert!(!p.exists() || std::fs::read_to_string(&p).unwrap().contains("device_uuid"));
            assert!(std::fs::read_dir(&dir).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains("corrupt-")), "{name}: non-object config must be quarantined");
            // and it STICKS: a second call returns the same identity
            assert_eq!(ensure_device_uuid(&p).unwrap(), id, "{name}: identity must persist after quarantine");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // The kernel-held advisory lock makes first-ever generation race-free BY CONSTRUCTION:
    // contenders block in the kernel; a dying holder's lock is released by the kernel.
    // (a) an on-disk UUID adopts instantly; (b) two threads racing the same config must
    // converge on ONE persisted identity — never two.
    #[test]
    fn ensure_device_uuid_lock_paths() {
        let dir = std::env::temp_dir().join(format!("clipsync_uuid5_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");

        // (a) uuid on disk -> adopted instantly
        std::fs::write(&p, b"{\"device_uuid\":\"00112233445566778899aabbccddeeff\"}").unwrap();
        let t0 = std::time::Instant::now();
        let adopted = ensure_device_uuid(&p).unwrap();
        assert_eq!(adopted, crate::model::from_hex16("00112233445566778899aabbccddeeff").unwrap());
        assert!(t0.elapsed() < std::time::Duration::from_millis(900), "an on-disk UUID must not wait on anything");

        // (b) REAL concurrency with a start barrier: N threads are released at the same
        // instant so they genuinely collide inside the lock (no "first thread finished
        // before the rest started" blind spot). Every successful return must be the SAME
        // value, and it must be the persisted one.
        let _ = std::fs::remove_file(&p);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let p2 = p.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait(); // release all racers at once → real contention in flock
                ensure_device_uuid(&p2).unwrap()
            }));
        }
        let results: Vec<[u8; 16]> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let first = results[0];
        assert_ne!(first, [0u8; 16]);
        assert!(
            results.iter().all(|r| *r == first),
            "every concurrent caller must converge on ONE identity, got {results:?}"
        );
        let persisted = load(&p).device_uuid.unwrap();
        assert_eq!(crate::model::from_hex16(&persisted).unwrap(), first, "the converged identity is the persisted one");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
