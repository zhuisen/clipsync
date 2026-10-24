//! Engine glue for `membership`: one announce per session, control messages from the relay,
//! and device removal. The rule that matters: a new group key is PERSISTED (via the key sink)
//! before the engine switches to it — a switch that is lost on restart would leave this device
//! on a key nobody else uses.
use super::*;
use crate::membership::{Ctl, CtlOutcome, DeviceKeys, Membership};
use std::collections::HashMap;
use std::path::PathBuf;
use crate::model::now_ms;
use tracing::{info, warn};

/// Persists a new (group_key, epoch) for this device: the OS credential store + config.json on
/// the desktop, config.json for the CLI and Android.
pub type KeySink = Arc<dyn Fn(&[u8; 32], u32) -> Result<(), String> + Send + Sync>;

/// A re-wrap for the same member at most this often (its announce repeats on every connect).
const REWRAP_EVERY_MS: u64 = 60_000;
/// Rekeys held until their signer's announce arrives (the relay replays announces first, but a
/// live rotation can still overtake one).
const MAX_PENDING_REKEYS: usize = 8;

pub(super) struct MemberState {
    pub(super) keys: DeviceKeys,
    pub(super) m: Membership,
    pub(super) path: PathBuf,
    pub(super) gk: [u8; 32],
    pub(super) sink: Option<KeySink>,
    pub(super) rewrapped: HashMap<String, u64>,
    pub(super) pending_rekeys: Vec<Ctl>,
}

impl MemberState {
    pub(super) fn new(seed: &[u8; 32], path: PathBuf, gk: [u8; 32], sink: Option<KeySink>) -> Self {
        Self { keys: DeviceKeys::from_seed(seed), m: Membership::load(&path), path, gk, sink, rewrapped: HashMap::new(), pending_rekeys: Vec::new() }
    }
}

/// Our announce for this session (protocol-2 relays only: older ones drop unknown frames).
pub(super) fn queue_announce(st: &mut State) {
    if !st.rel.relay_fetch {
        return;
    }
    let (id, epoch) = (st.device_hex.clone(), st.epoch);
    let Some(ms) = st.rel.member.as_mut() else { return };
    let gk = ms.gk;
    let ctl = ms.m.announce(&ms.keys, &id, epoch, &gk);
    if let Err(e) = ms.m.save(&ms.path) {
        warn!("members.json save failed: {e}");
    }
    st.rel.pending_ctl.push_back(ctl);
}

pub(super) fn on_ctl(st: &mut State, flags: &Option<Flags>, ctl: &Ctl) {
    let (id, epoch) = (st.device_hex.clone(), st.epoch);
    let Some(ms) = st.rel.member.as_mut() else { return };
    if ctl.kind == crate::membership::KIND_REKEY && ctl.from != id && !ms.m.trusted.contains_key(&ctl.from) {
        // Not dropped: retried once the signer's announce makes it known.
        ms.pending_rekeys.retain(|c| c.from != ctl.from);
        if ms.pending_rekeys.len() >= MAX_PENDING_REKEYS {
            ms.pending_rekeys.remove(0);
        }
        ms.pending_rekeys.push(ctl.clone());
        return;
    }
    let gk = ms.gk;
    let trusted_before = ms.m.trusted.len();
    let before = ms.m.clone();
    match ms.m.handle(ctl, &ms.keys, &id, epoch, &gk) {
        CtlOutcome::Nothing => {
            if ms.m != before {
                if let Err(e) = ms.m.save(&ms.path) {
                    warn!("members.json save failed: {e}");
                }
            }
            if ms.m.trusted.len() > trusted_before && !ms.pending_rekeys.is_empty() {
                let (ready, wait): (Vec<Ctl>, Vec<Ctl>) =
                    std::mem::take(&mut ms.pending_rekeys).into_iter().partition(|c| ms.m.trusted.contains_key(&c.from));
                ms.pending_rekeys = wait;
                for c in ready {
                    on_ctl(st, flags, &c);
                }
            }
        }
        CtlOutcome::Rekeyed { group_key, epoch: new_epoch } => {
            let persisted = ms.sink.as_ref().map_or(Ok(()), |s| s(&group_key, new_epoch)).and_then(|_| ms.m.save(&ms.path));
            match persisted {
                Ok(()) => {
                    info!(from = %ctl.from, epoch = new_epoch, "group key rotated by another device; switching");
                    switch_key(st, group_key, new_epoch);
                }
                Err(e) => {
                    if let Some(ms) = st.rel.member.as_mut() {
                        ms.m = before; // not persisted = not switched; the relay replays it next session
                    }
                    warn!("could not persist the rotated group key ({e}); staying on epoch {epoch}");
                }
            }
        }
        CtlOutcome::Removed { epoch: new_epoch } => {
            warn!(by = %ctl.from, epoch = new_epoch, "this device was removed from the group; it can no longer read new clips");
            if let Some(f) = flags {
                f.removed.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        CtlOutcome::Rewrap { to } => {
            let now = now_ms();
            if ms.rewrapped.get(&to).is_some_and(|t| now.saturating_sub(*t) < REWRAP_EVERY_MS) {
                return;
            }
            if let Some(c) = ms.m.rewrap(&to, &gk, epoch, &ms.keys, &id) {
                info!(to = %to, epoch, "re-wrapping the current group key for a device that missed the rotation");
                ms.rewrapped.insert(to, now);
                st.rel.pending_ctl.push_back(c);
            }
        }
    }
}

/// Remove a device from the group: rotate the key for everyone else. Returns the devices the
/// key could not be wrapped for (no v1.0 key seen yet) — they lose access too and must pair
/// again.
pub(super) fn remove_device(st: &mut State, target: &str, roster: &[String]) -> Result<Vec<String>, String> {
    if !st.rel.relay_fetch {
        return Err("relay 版本过旧或尚未连上，无法轮换密钥".into());
    }
    let (id, epoch) = (st.device_hex.clone(), st.epoch);
    let Some(ms) = st.rel.member.as_mut() else { return Err("本机没有设备密钥（钥匙串不可用）".into()) };
    let mut next = ms.m.clone();
    let (ctl, gk, new_epoch, mut unreachable) = next.remove(target, &ms.keys, &id, epoch)?;
    // Devices in the roster that never announced a key (pre-v1.0 builds) are not members of the
    // new epoch either: say so, rather than cutting them off silently.
    for d in roster {
        if d != target && d != &id && !next.trusted.contains_key(d) && !unreachable.contains(d) {
            unreachable.push(d.clone());
        }
    }
    if let Some(s) = &ms.sink {
        s(&gk, new_epoch)?;
    }
    next.save(&ms.path)?;
    ms.m = next;
    st.rel.pending_ctl.push_back(ctl);
    info!(removed = %target, epoch = new_epoch, unreachable = unreachable.len(), "device removed; group key rotated");
    switch_key(st, gk, new_epoch);
    Ok(unreachable)
}

fn switch_key(st: &mut State, gk: [u8; 32], epoch: u32) {
    st.keys = crate::crypto::derive_subkeys(&gk);
    st.epoch = epoch;
    if let Some(ms) = st.rel.member.as_mut() {
        ms.gk = gk;
    }
    // Frames sealed under the old key would only be rejected by the others now.
    st.outbox.clear();
    st.rel.clip_out.clear();
    st.rel.clip_out_bytes = 0;
    st.rel.key_switched = Some((gk, epoch));
    queue_announce(st); // tell the others we are on the new epoch
}
