//! Where the group credentials live.
//!
//! config.json used to hold the relay token and the group_key in plain text, protected only by
//! 0600. On macOS and Windows they now move to the OS credential store (Keychain / Credential
//! Manager); config.json keeps only `secret_ref`, a random handle naming the keychain entries.
//! A copied config.json therefore carries no key: on another machine it finds nothing under
//! that handle and the device must pair again — which is the point.
//!
//! The mock CLI and Android use [`ConfigFileStore`]: the values sit in a `secrets` map inside
//! config.json (on Android that file sits in the app-private directory).
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub trait SecretStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>, String>;
    fn set(&self, key: &str, value: &str) -> Result<(), String>;
    fn delete(&self, key: &str) -> Result<(), String>;
}

pub const KEYCHAIN_SERVICE: &str = "com.clipsync.app";

/// The OS credential store (macOS Keychain / Windows Credential Manager).
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub struct KeyringStore;

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl SecretStore for KeyringStore {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        let e = keyring::Entry::new(KEYCHAIN_SERVICE, key).map_err(|e| e.to_string())?;
        match e.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }
    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        keyring::Entry::new(KEYCHAIN_SERVICE, key)
            .and_then(|e| e.set_password(value))
            .map_err(|e| e.to_string())
    }
    fn delete(&self, key: &str) -> Result<(), String> {
        match keyring::Entry::new(KEYCHAIN_SERVICE, key).and_then(|e| e.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Values in a `secrets` object inside config.json (mock CLI, Android, tests).
pub struct ConfigFileStore {
    pub path: PathBuf,
}

impl ConfigFileStore {
    fn map(&self) -> BTreeMap<String, String> {
        crate::config::load_value(&self.path)
            .get("secrets")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }
    fn write(&self, m: BTreeMap<String, String>) -> Result<(), String> {
        crate::config::merge_save(&self.path, &serde_json::json!({ "secrets": m })).map_err(|e| e.to_string())
    }
}

impl SecretStore for ConfigFileStore {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        Ok(self.map().get(key).cloned())
    }
    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        let mut m = self.map();
        m.insert(key.to_string(), value.to_string());
        self.write(m)
    }
    fn delete(&self, key: &str) -> Result<(), String> {
        let mut m = self.map();
        m.remove(key);
        self.write(m)
    }
}

/// In-memory store for tests, with a switch that makes every call fail.
#[derive(Default)]
pub struct MemStore {
    pub map: std::sync::Mutex<BTreeMap<String, String>>,
    pub fail: std::sync::atomic::AtomicBool,
}

impl SecretStore for MemStore {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("store unavailable".into());
        }
        Ok(self.map.lock().unwrap().get(key).cloned())
    }
    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("store unavailable".into());
        }
        self.map.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<(), String> {
        self.map.lock().unwrap().remove(key);
        Ok(())
    }
}

fn token_key(r: &str) -> String {
    format!("{r}:token")
}
fn gk_key(r: &str) -> String {
    format!("{r}:group_key")
}

/// The store the desktop app uses.
pub fn platform_store(cfg_path: &Path) -> Box<dyn SecretStore> {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let _ = cfg_path;
        Box::new(KeyringStore)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Box::new(ConfigFileStore { path: cfg_path.to_path_buf() })
    }
}

/// config.json with token / group_key filled in from the store when the file holds a
/// `secret_ref` instead of the values. A file that still holds them (not yet migrated, or a
/// store that failed) is returned as is.
pub fn load_config(path: &Path, store: &dyn SecretStore) -> crate::config::FileConfig {
    let (f, err) = load_config_checked(path, store);
    if let Some(e) = err {
        tracing::warn!("{e}");
    }
    f
}

/// `load_config`, plus why a value could not be read. ★ A locked keychain or a denied prompt is
/// NOT "no value": collapsing the two would show a paired device as unpaired and invite a
/// needless re-pair. Only a missing entry reads as absent.
pub fn load_config_checked(path: &Path, store: &dyn SecretStore) -> (crate::config::FileConfig, Option<String>) {
    let mut f = crate::config::load(path);
    let mut err = None;
    if let Some(r) = f.secret_ref.clone() {
        for (field, key) in [("token", token_key(&r)), ("group_key", gk_key(&r))] {
            let slot = if field == "token" { &mut f.token } else { &mut f.group_key };
            if slot.is_some() {
                continue;
            }
            match store.get(&key) {
                Ok(v) => *slot = v,
                Err(e) => err = Some(format!("系统钥匙串读取失败（{field}）：{e}")),
            }
        }
    }
    (f, err)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Migration {
    /// Nothing in the file to move.
    NotNeeded,
    /// Moved and verified; config.json no longer holds them.
    Moved,
}

/// Move token + group_key out of config.json into the store. ★ Order matters, because a lost
/// group_key means re-pairing every device: write to the store, READ BACK and compare, and only
/// then remove the values from the file. Any failure leaves the file untouched (and returns the
/// reason, for the UI). No plaintext backup is made — that would recreate the file we are
/// trying to retire.
pub fn migrate_to_store(path: &Path, store: &dyn SecretStore) -> Result<Migration, String> {
    let f = crate::config::load(path);
    let (token, gk) = (f.token.clone(), f.group_key.clone());
    if token.is_none() && gk.is_none() {
        return Ok(Migration::NotNeeded);
    }
    let r = match f.secret_ref.clone() {
        Some(r) => r,
        None => {
            // Persist the handle BEFORE writing to the store: a failed attempt then retries under
            // the same names instead of leaving orphaned copies under a new random one each launch.
            let r = crate::model::to_hex(&crate::crypto::random_bytes::<16>());
            crate::config::merge_save(path, &serde_json::json!({ "secret_ref": r })).map_err(|e| e.to_string())?;
            r
        }
    };
    let pairs: Vec<(String, String)> = [(token_key(&r), token), (gk_key(&r), gk)]
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k, v)))
        .collect();
    for (k, v) in &pairs {
        store.set(k, v)?;
    }
    for (k, v) in &pairs {
        if store.get(k)?.as_deref() != Some(v.as_str()) {
            return Err(format!("钥匙串读回校验失败（{k}）"));
        }
    }
    let mut patch = serde_json::json!({ "secret_ref": r });
    for (field, present) in [("token", f.token.is_some()), ("group_key", f.group_key.is_some())] {
        if present {
            patch[field] = serde_json::Value::Null;
        }
    }
    crate::config::merge_save(path, &patch).map_err(|e| e.to_string())?;
    Ok(Migration::Moved)
}

/// Store a new group_key for this config (key rotation). Same discipline: written and read
/// back before the caller switches over to it.
pub fn set_group_key(path: &Path, store: &dyn SecretStore, gk_hex: &str) -> Result<(), String> {
    let f = crate::config::load(path);
    match f.secret_ref {
        Some(r) => {
            store.set(&gk_key(&r), gk_hex)?;
            if store.get(&gk_key(&r))?.as_deref() != Some(gk_hex) {
                return Err("钥匙串读回校验失败（group_key）".into());
            }
            // A plaintext copy still in the file (a re-pair whose migration has not run yet)
            // would win over the store on the next load: keep it equal.
            if f.group_key.is_some() {
                crate::config::merge_save(path, &serde_json::json!({ "group_key": gk_hex })).map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        None => crate::config::merge_save(path, &serde_json::json!({ "group_key": gk_hex })).map_err(|e| e.to_string()),
    }
}

/// Store a replaced (group_key, epoch) pair (device removal). The key goes to the store first,
/// then the epoch to config.json; if the epoch write fails the old key is put back, so a restart
/// never pairs the new key with the old epoch.
pub fn set_group_key_epoch(path: &Path, store: &dyn SecretStore, gk_hex: &str, epoch: u32) -> Result<(), String> {
    let old = load_config(path, store).group_key;
    set_group_key(path, store, gk_hex)?;
    if let Err(e) = crate::config::merge_save(path, &serde_json::json!({ "epoch": epoch })) {
        if let Some(old) = old {
            if let Err(e2) = set_group_key(path, store, &old) {
                return Err(format!("{e}; restoring the old key also failed: {e2}"));
            }
        }
        return Err(e.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_cfg(body: serde_json::Value) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clipsync-secrets-{}", crate::model::to_hex(&crate::crypto::random_bytes::<8>())));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        std::fs::write(&p, serde_json::to_vec(&body).unwrap()).unwrap();
        p
    }

    #[test]
    fn migration_moves_secrets_and_strips_the_file() {
        let p = tmp_cfg(serde_json::json!({"relay":"wss://r","account":"me","token":"tok","group_key":"ab".repeat(32)}));
        let store = MemStore::default();
        assert_eq!(migrate_to_store(&p, &store).unwrap(), Migration::Moved);
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(!raw.contains("\"tok\"") && !raw.contains(&"ab".repeat(32)), "secrets must leave config.json: {raw}");
        let f = load_config(&p, &store);
        assert_eq!(f.token.as_deref(), Some("tok"));
        assert_eq!(f.group_key, Some("ab".repeat(32)));
        assert_eq!(f.relay.as_deref(), Some("wss://r"), "the rest of the file is untouched");
        assert_eq!(migrate_to_store(&p, &store).unwrap(), Migration::NotNeeded, "idempotent");
    }

    /// ★ A lost group_key means re-pairing every device: when the store fails, the file must keep
    /// the secrets.
    #[test]
    fn keychain_migration_requires_readback() {
        let p = tmp_cfg(serde_json::json!({"token":"tok","group_key":"cd".repeat(32)}));
        let store = MemStore::default();
        store.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(migrate_to_store(&p, &store).is_err());
        let f = crate::config::load(&p);
        assert_eq!(f.token.as_deref(), Some("tok"));
        assert_eq!(f.group_key, Some("cd".repeat(32)));

        // a store that accepts writes but returns something else must also stop the strip
        struct Liar;
        impl SecretStore for Liar {
            fn get(&self, _: &str) -> Result<Option<String>, String> { Ok(Some("other".into())) }
            fn set(&self, _: &str, _: &str) -> Result<(), String> { Ok(()) }
            fn delete(&self, _: &str) -> Result<(), String> { Ok(()) }
        }
        assert!(migrate_to_store(&p, &Liar).is_err());
        assert_eq!(crate::config::load(&p).group_key, Some("cd".repeat(32)));
    }

    /// ★ A config.json copied to another machine carries no key.
    #[test]
    fn copied_config_without_the_keychain_has_no_secrets() {
        let p = tmp_cfg(serde_json::json!({"token":"tok","group_key":"ef".repeat(32)}));
        assert_eq!(migrate_to_store(&p, &MemStore::default()).unwrap(), Migration::Moved);
        let other_machine = MemStore::default();
        let f = load_config(&p, &other_machine);
        assert!(f.token.is_none() && f.group_key.is_none());
    }

    #[test]
    fn config_file_store_roundtrip() {
        let p = tmp_cfg(serde_json::json!({"relay":"x"}));
        let s = ConfigFileStore { path: p.clone() };
        s.set("k", "v").unwrap();
        assert_eq!(s.get("k").unwrap().as_deref(), Some("v"));
        assert_eq!(crate::config::load(&p).relay.as_deref(), Some("x"));
        s.delete("k").unwrap();
        assert_eq!(s.get("k").unwrap(), None);
    }

    /// Real Keychain / Credential Manager round trip. Ignored by default: it touches the user's
    /// keychain (and an unsigned test binary may trigger an access prompt).
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    #[ignore]
    fn os_keychain_roundtrip() {
        let k = format!("test:{}", crate::model::to_hex(&crate::crypto::random_bytes::<8>()));
        KeyringStore.set(&k, "value").unwrap();
        assert_eq!(KeyringStore.get(&k).unwrap().as_deref(), Some("value"));
        KeyringStore.delete(&k).unwrap();
        assert_eq!(KeyringStore.get(&k).unwrap(), None);
    }

    /// ★ A keychain that cannot be read (locked, prompt denied) is not "no value": the caller
    /// gets the reason, so a paired device is not shown as unpaired.
    #[test]
    fn keychain_read_error_is_not_absence() {
        let p = tmp_cfg(serde_json::json!({"relay":"wss://r","account":"me","token":"tok","group_key":"cd".repeat(32)}));
        let store = MemStore::default();
        migrate_to_store(&p, &store).unwrap();
        store.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        let (f, err) = load_config_checked(&p, &store);
        assert!(f.group_key.is_none());
        assert!(err.is_some(), "the read failure must be reported");
        store.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(load_config_checked(&p, &store).1.is_none());
    }

    /// A rotation must not be undone on the next load by a plaintext copy left in the file (a
    /// re-pair whose migration has not run yet).
    #[test]
    fn rotation_updates_a_leftover_plaintext_key() {
        let p = tmp_cfg(serde_json::json!({"relay":"wss://r","account":"me","token":"tok","group_key":"ab".repeat(32)}));
        let store = MemStore::default();
        migrate_to_store(&p, &store).unwrap();
        crate::config::merge_save(&p, &serde_json::json!({"group_key": "ee".repeat(32)})).unwrap(); // re-pair wrote plaintext
        set_group_key(&p, &store, &"ff".repeat(32)).unwrap();
        assert_eq!(load_config(&p, &store).group_key, Some("ff".repeat(32)));
    }

    /// A failed migration retries under the SAME handle — no orphaned keychain copies per launch.
    #[test]
    fn failed_migration_keeps_one_handle() {
        let p = tmp_cfg(serde_json::json!({"relay":"wss://r","account":"me","token":"tok","group_key":"ab".repeat(32)}));
        let store = MemStore::default();
        store.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(migrate_to_store(&p, &store).is_err());
        let r1 = crate::config::load(&p).secret_ref;
        assert!(migrate_to_store(&p, &store).is_err());
        assert!(r1.is_some());
        assert_eq!(crate::config::load(&p).secret_ref, r1);
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(raw.contains(&"ab".repeat(32)), "the key stays in the file until the store has it");
    }

    /// ★ A replaced key whose epoch could not be written is taken back: the store must not hold
    /// the new key next to the old epoch after a restart.
    #[cfg(unix)]
    #[test]
    fn key_and_epoch_are_stored_together_or_not_at_all() {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp_cfg(serde_json::json!({"relay":"wss://r","account":"me","token":"tok","group_key":"ab".repeat(32),"epoch":1}));
        let store = MemStore::default();
        migrate_to_store(&p, &store).unwrap();
        let dir = p.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let r = set_group_key_epoch(&p, &store, &"cd".repeat(32), 2);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(r.is_err());
        assert_eq!(load_config(&p, &store).group_key, Some("ab".repeat(32)), "old key restored");
        set_group_key_epoch(&p, &store, &"cd".repeat(32), 2).unwrap();
        let f = load_config(&p, &store);
        assert_eq!((f.group_key, f.epoch), (Some("cd".repeat(32)), Some(2)));
    }
}
