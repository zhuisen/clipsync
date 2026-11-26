//! Device removal = a fresh group key on THIS device, nothing distributed.
//!
//! ★ Decided 2026-10-24 after four review rounds of automatic key distribution (client-ordered,
//! then relay-ordered rotations) each found a way for a removed device to keep or regain the key:
//! a key only ever moves between devices through short-code pairing (SPAKE2). Removing a device
//! switches this device to a random key at epoch+1; every device that should stay pairs again.
//! The removed device keeps the old key and the token: it can still connect and see ciphertext
//! lengths, but reads nothing sent under the new key. A device that receives an event of a newer
//! epoch than its own raises `needs_repair` (shown in the UI).
//!
//! Persistence order: the key store (KeySink: keychain + config epoch) first, then switch. If
//! the store fails nothing switches.
use super::*;
use tracing::{info, warn};

/// Persists a new (group_key, epoch) for this device: the OS credential store + config.json on
/// the desktop, config.json for the CLI and Android.
pub type KeySink = Arc<dyn Fn(&[u8; 32], u32) -> Result<(), String> + Send + Sync>;

/// Ok = the other devices in the roster (they must pair again to keep syncing).
pub type RemoveReply = tokio::sync::oneshot::Sender<Result<Vec<String>, String>>;

pub(super) fn remove_device(st: &mut State, sink: &Option<KeySink>, target: &str, roster: &[String]) -> Result<Vec<String>, String> {
    if target == st.device_hex {
        return Err("不能移除本机".into());
    }
    let gk = crate::crypto::random_bytes::<32>();
    let epoch = st.epoch.checked_add(1).ok_or("epoch 已到上限")?;
    if let Some(s) = sink {
        s(&gk, epoch).map_err(|e| format!("新密钥保存失败，未切换：{e}"))?;
    }
    switch_key(st, gk, epoch);
    info!(removed = %target, epoch, "group key replaced; the other devices must pair again");
    Ok(roster.iter().filter(|d| *d != target && **d != st.device_hex).cloned().collect())
}

fn switch_key(st: &mut State, gk: [u8; 32], epoch: u32) {
    st.keys = crate::crypto::derive_subkeys(&gk);
    st.epoch = epoch;
    // Frames sealed under the old key would only be rejected by the others now.
    st.outbox.clear();
    st.rel.clip_out.clear();
    st.rel.clip_out_bytes = 0;
    st.rel.held.clear();
    st.rel.key_switched = Some((gk, epoch));
}

/// An event of a newer epoch means another device replaced the group key without us.
pub(super) fn note_epoch(flags: &Option<Flags>, theirs: u32, ours: u32) {
    if theirs > ours {
        if let Some(f) = flags {
            if !f.needs_repair.swap(true, std::sync::atomic::Ordering::SeqCst) {
                warn!(theirs, ours, "another device replaced the group key; this device must pair again");
            }
        }
    }
}
