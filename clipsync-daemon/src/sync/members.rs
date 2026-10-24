//! Engine glue for `membership`: one announce per session, control messages from the relay,
//! and device removal.
//!
//! ★ Persistence order for a rotation (review 2026-10-24): members.json FIRST (it keeps the
//! previous epoch's state), then the key store (KeySink: key + epoch), and only then switch.
//! If the key store fails, members.json is restored. A crash between the two writes is repaired
//! on the next start by `Membership::reconcile`, which compares the key we hold with the
//! commitment members.json recorded. Never the other way round: a key switch that is lost on
//! restart leaves this device on a key nobody else uses.
use super::*;
use crate::membership::{Ctl, CtlOutcome, DeviceKeys, Membership, KIND_ANNOUNCE};
use std::collections::HashMap;
use std::path::PathBuf;
use crate::model::now_ms;
use tracing::{info, warn};

/// Persists a new (group_key, epoch) for this device: the OS credential store + config.json on
/// the desktop, config.json for the CLI and Android.
pub type KeySink = Arc<dyn Fn(&[u8; 32], u32) -> Result<(), String> + Send + Sync>;

/// A re-wrap for the same member at most this often (its announce repeats on every connect).
const REWRAP_EVERY_MS: u64 = 60_000;
/// Rotations held until their signer's announce arrives.
const MAX_PENDING_REKEYS: usize = 8;
/// Control messages buffered while the join barrier replays them (then applied in order).
const MAX_CTL_BATCH: usize = 256;

pub(super) struct MemberState {
    pub(super) keys: DeviceKeys,
    pub(super) m: Membership,
    pub(super) path: PathBuf,
    pub(super) gk: [u8; 32],
    pub(super) sink: Option<KeySink>,
    pub(super) rewrapped: HashMap<String, u64>,
    pub(super) pending_rekeys: Vec<Ctl>,
    pub(super) batch: Vec<(u64, Ctl)>,
}

impl MemberState {
    pub(super) fn new(seed: &[u8; 32], path: PathBuf, gk: [u8; 32], sink: Option<KeySink>) -> Self {
        let (m, err) = crate::membership::load_checked(&path);
        if let Some(e) = err {
            warn!("{e}; device trust is re-learned from the relay");
        }
        Self { keys: DeviceKeys::from_seed(seed), m, path, gk, sink, rewrapped: HashMap::new(), pending_rekeys: Vec::new(), batch: Vec::new() }
    }

    /// Start-up check that members.json and the key we hold agree (see `Membership::reconcile`).
    /// Returns the epoch to use when it differs from the config's.
    pub(super) fn reconcile(&mut self, cfg_epoch: u32) -> Option<u32> {
        let before = self.m.clone();
        let fix = self.m.reconcile(&self.gk, cfg_epoch);
        if let Some(e) = fix {
            if let Some(s) = &self.sink {
                if let Err(err) = s(&self.gk, e) {
                    warn!("could not repair the stored epoch ({err})");
                }
            }
        }
        if self.m != before {
            if let Err(e) = self.m.save(&self.path) {
                warn!("members.json save failed: {e}");
            }
        }
        fix
    }
}

/// Our announce for this session, and our own latest rotation statement again (protocol-2
/// relays only: older ones drop unknown frames). Re-sending the statement each session means a
/// rotation the relay refused or lost still reaches everyone; receivers ignore a key they hold.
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
    let own = ms.m.stmt.clone().filter(|s| s.from == id && ms.m.epoch == epoch);
    st.rel.pending_ctl.push_back(ctl);
    if let Some(s) = own {
        st.rel.pending_ctl.push_back(s);
    }
}

/// A control message from the relay. Inside the join barrier they are buffered and applied at
/// its end, announces first and rotations by epoch — so a rotation that removes D is seen before
/// anything D signed later, whatever order the relay replays them in.
pub(super) fn on_ctl(st: &mut State, flags: &Option<Flags>, ctl: &Ctl, seq: u64) {
    if st.syncing || !st.rel.ctl_ready {
        if let Some(ms) = st.rel.member.as_mut() {
            if ms.batch.len() < MAX_CTL_BATCH {
                ms.batch.push((seq, ctl.clone()));
            }
        }
        return;
    }
    apply_ctl(st, flags, ctl);
    maybe_rerotate(st);
}

/// A concurrent rotation that lost the tie-break may have removed someone the winning key was
/// still wrapped for. The author of the current key rotates again so that removal holds.
fn maybe_rerotate(st: &mut State) {
    let id = st.device_hex.clone();
    let target = match st.rel.member.as_ref() {
        Some(ms) if ms.m.rekey_signer.as_deref() == Some(id.as_str()) && ms.m.removed_at.is_none() => ms.m.tombstoned_member(),
        _ => None,
    };
    if let Some(t) = target {
        match remove_device(st, &t, &[]) {
            Ok(_) => info!(device = %t, "re-rotated: a concurrent rotation had removed a device our key still covered"),
            Err(e) => warn!(device = %t, "re-rotation failed: {e}"),
        }
    }
}

/// The barrier is over: apply what it replayed, in order.
pub(super) fn flush_ctl_batch(st: &mut State, flags: &Option<Flags>) {
    st.rel.ctl_ready = true;
    let Some(ms) = st.rel.member.as_mut() else { return };
    let mut batch = std::mem::take(&mut ms.batch);
    batch.sort_by_key(|(seq, c)| (c.kind != KIND_ANNOUNCE, *seq, crate::membership::ctl_epoch(c)));
    for (_, c) in batch {
        apply_ctl(st, flags, &c);
    }
    maybe_rerotate(st);
}

fn apply_ctl(st: &mut State, flags: &Option<Flags>, ctl: &Ctl) {
    let (id, epoch) = (st.device_hex.clone(), st.epoch);
    let Some(ms) = st.rel.member.as_mut() else { return };
    let gk = ms.gk;
    let trusted_before = ms.m.trusted.len();
    let before = ms.m.clone();
    match ms.m.handle(ctl, &ms.keys, &id, epoch, &gk) {
        CtlOutcome::UnknownSigner => {
            // Not dropped: retried once the signer's announce makes it known.
            ms.pending_rekeys.retain(|c| !(c.from == ctl.from && c.kind == ctl.kind));
            if ms.pending_rekeys.len() >= MAX_PENDING_REKEYS {
                ms.pending_rekeys.remove(0);
            }
            ms.pending_rekeys.push(ctl.clone());
        }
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
                    apply_ctl(st, flags, &c);
                }
            }
        }
        CtlOutcome::Rekeyed { group_key, epoch: new_epoch } => {
            // members.json first (it keeps the previous epoch for a roll-back), then the key.
            let persisted = ms.m.save(&ms.path).and_then(|_| ms.sink.as_ref().map_or(Ok(()), |s| s(&group_key, new_epoch)));
            match persisted {
                Ok(()) => {
                    info!(from = %ctl.from, epoch = new_epoch, "group key rotated by another device; switching");
                    if let Some(f) = flags {
                        f.removed.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                    switch_key(st, group_key, new_epoch);
                }
                Err(e) => {
                    ms.m = before; // not persisted = not switched; the relay replays it next session
                    if let Err(e2) = ms.m.save(&ms.path) {
                        warn!("members.json restore failed: {e2}");
                    }
                    warn!("could not persist the rotated group key ({e}); staying on epoch {epoch}");
                }
            }
        }
        CtlOutcome::Removed { epoch: new_epoch } => {
            if let Err(e) = ms.m.save(&ms.path) {
                warn!("members.json save failed: {e}");
            }
            if before.removed_at.is_none() {
                warn!(by = %ctl.from, epoch = new_epoch, "this device was removed from the group; it can no longer read new clips");
            }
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
    let before = ms.m.clone();
    let mut next = ms.m.clone();
    let (ctl, gk, new_epoch, mut unreachable) = next.remove(target, &ms.keys, &id, epoch)?;
    // Devices in the roster that never announced a key (pre-v1.0 builds) are not members of the
    // new epoch either: say so, rather than cutting them off silently.
    for d in roster {
        if d != target && d != &id && !next.trusted.contains_key(d) && !unreachable.contains(d) {
            unreachable.push(d.clone());
        }
    }
    next.save(&ms.path)?;
    if let Some(s) = &ms.sink {
        if let Err(e) = s(&gk, new_epoch) {
            if let Err(e2) = before.save(&ms.path) {
                warn!("members.json restore failed: {e2}");
            }
            return Err(e);
        }
    }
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
    queue_announce(st); // tell the others we are on the new epoch (and re-send our statement)
}
