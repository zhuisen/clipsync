//! Engine glue for `membership`: one announce per session, control messages from the relay,
//! and device removal.
//!
//! ★ A removal is a two-step commit (review 2026-10-24): prepare the rotation, send it, and adopt
//! it only when the relay answers `ctl_result{ok}` — the relay accepts one rotation per epoch, so
//! two devices removing at once cannot split the group. Adopting = members.json first (it keeps
//! the previous epoch's state), then the key store (KeySink), then switch. If the key store
//! fails, members.json is restored; a crash in between is repaired on start by
//! `Membership::reconcile`, and failing that by the relay replaying the statement (the author is
//! in its own statement). Received rotations persist in the same order.
use super::*;
use crate::membership::{Ctl, CtlOutcome, DeviceKeys, Membership, Prepared, KIND_ANNOUNCE, KIND_REKEY};
use std::path::PathBuf;
use tracing::{info, warn};

/// Persists a new (group_key, epoch) for this device: the OS credential store + config.json on
/// the desktop, config.json for the CLI and Android.
pub type KeySink = Arc<dyn Fn(&[u8; 32], u32) -> Result<(), String> + Send + Sync>;

/// Rotations held until their signer's announce arrives.
const MAX_PENDING_REKEYS: usize = 8;
/// Control messages buffered while the join barrier replays them (the relay stores at most
/// maxCtlEntriesPerAccount announces plus one rotation).
const MAX_CTL_BATCH: usize = 512;
/// A sent rotation the relay has not answered after this long is reported as unconfirmed.
const ROTATION_ACK_TIMEOUT_MS: u64 = 20_000;

pub type RemoveReply = tokio::sync::oneshot::Sender<Result<Vec<String>, String>>;

pub(super) struct PendingRotation {
    prep: Prepared,
    reply: Option<RemoveReply>,
    sent_ms: u64,
}

pub(super) struct MemberState {
    pub(super) keys: DeviceKeys,
    pub(super) m: Membership,
    pub(super) path: PathBuf,
    pub(super) gk: [u8; 32],
    pub(super) sink: Option<KeySink>,
    pub(super) pending_rekeys: Vec<Ctl>,
    pub(super) batch: Vec<(u64, Ctl)>,
    pub(super) pending: Option<PendingRotation>,
}

impl MemberState {
    pub(super) fn new(seed: &[u8; 32], my_id: &str, path: PathBuf, gk: [u8; 32], sink: Option<KeySink>) -> Self {
        let (mut m, err) = crate::membership::load_checked(&path);
        if let Some(e) = err {
            warn!("{e}; device trust is re-learned from the relay");
        }
        if m.me.as_deref().is_some_and(|me| me != my_id) {
            // This device paired again under a new identity: the old state (perhaps a removal)
            // belongs to the old id.
            let _ = std::fs::rename(&path, path.with_extension(format!("json.old-id-{}", crate::model::now_ms())));
            m = Membership::default();
        }
        Self { keys: DeviceKeys::from_seed(seed), m, path, gk, sink, pending_rekeys: Vec::new(), batch: Vec::new(), pending: None }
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

/// Our announce for this session, and a re-post of the current rotation statement (protocol-2
/// relays only: older ones drop unknown frames). The re-post is how a restarted relay gets its
/// ordering state back; an unchanged statement is a no-op there.
pub(super) fn queue_announce(st: &mut State) {
    if !st.rel.relay_fetch {
        return;
    }
    let (id, epoch) = (st.device_hex.clone(), st.epoch);
    let Some(ms) = st.rel.member.as_mut() else { return };
    if ms.m.removed_at.is_some() {
        return; // removed: the relay refuses us anyway
    }
    let gk = ms.gk;
    let ctl = ms.m.announce(&ms.keys, &id, epoch, &gk);
    if let Err(e) = ms.m.save(&ms.path) {
        warn!("members.json save failed: {e}");
    }
    let stmt = ms.m.stmt.clone().filter(|_| ms.m.epoch == epoch);
    let author_ann = stmt.as_ref().filter(|s| s.from != id).and_then(|s| ms.m.announces.get(&s.from).cloned());
    st.rel.pending_ctl.push_back((false, ctl));
    if let Some(a) = author_ann {
        st.rel.pending_ctl.push_back((true, a));
    }
    if let Some(s) = stmt {
        st.rel.pending_ctl.push_back((true, s));
    }
}

/// A control message from the relay. Until this session's barrier is done they are buffered and
/// then applied announces first, rotations by epoch.
pub(super) fn on_ctl(st: &mut State, flags: &Option<Flags>, ctl: &Ctl, seq: u64) {
    if st.syncing || !st.rel.ctl_ready {
        if let Some(ms) = st.rel.member.as_mut() {
            if ms.batch.len() < MAX_CTL_BATCH {
                ms.batch.push((seq, ctl.clone()));
            } else {
                warn!(kind = %ctl.kind, from = %ctl.from, "control batch full; message dropped");
            }
        }
        return;
    }
    apply_ctl(st, flags, ctl);
}

/// The barrier is over: apply what it replayed, in order.
pub(super) fn flush_ctl_batch(st: &mut State, flags: &Option<Flags>) {
    st.rel.ctl_ready = true;
    let Some(ms) = st.rel.member.as_mut() else { return };
    let mut batch = std::mem::take(&mut ms.batch);
    batch.sort_by_key(|(seq, c)| (c.kind != KIND_ANNOUNCE, crate::membership::ctl_epoch(c), *seq));
    for (_, c) in batch {
        apply_ctl(st, flags, &c);
    }
}

fn apply_ctl(st: &mut State, flags: &Option<Flags>, ctl: &Ctl) {
    let (id, epoch) = (st.device_hex.clone(), st.epoch);
    let Some(ms) = st.rel.member.as_mut() else { return };
    let gk = ms.gk;
    let trusted_before = ms.m.trusted.len();
    let before = ms.m.clone();
    match ms.m.handle(ctl, &ms.keys, &id, epoch, &gk) {
        CtlOutcome::UnknownSigner => {
            ms.pending_rekeys.retain(|c| c.from != ctl.from);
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
            if commit_rotation(st, before, group_key, new_epoch).is_ok() {
                info!(from = %ctl.from, epoch = new_epoch, "group key rotated; switched");
                if let Some(f) = flags {
                    f.removed.store(false, std::sync::atomic::Ordering::SeqCst);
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
    }
}

/// Persist an adopted rotation (members.json, then the key store) and switch to it. On failure
/// members.json goes back to `before` and nothing switches.
fn commit_rotation(st: &mut State, before: Membership, gk: [u8; 32], epoch: u32) -> Result<(), String> {
    let Some(ms) = st.rel.member.as_mut() else { return Err("no membership".into()) };
    let persisted = ms.m.save(&ms.path).and_then(|_| ms.sink.as_ref().map_or(Ok(()), |s| s(&gk, epoch)));
    if let Err(e) = persisted {
        ms.m = before;
        if let Err(e2) = ms.m.save(&ms.path) {
            warn!("members.json restore failed: {e2}");
        }
        warn!("could not persist the rotated group key ({e}); not switched");
        return Err(e);
    }
    switch_key(st, gk, epoch);
    Ok(())
}

/// Remove a device: prepare a rotation and send it. `reply` is answered when the relay accepts
/// (Ok: the devices the key could not reach) or refuses it, or after a timeout.
pub(super) fn remove_device(st: &mut State, target: &str, roster: &[String], reply: RemoveReply) {
    let r = (|| {
        if !st.rel.relay_fetch {
            return Err("relay 版本过旧或尚未连上，无法轮换密钥".to_string());
        }
        let (id, epoch) = (st.device_hex.clone(), st.epoch);
        let Some(ms) = st.rel.member.as_mut() else { return Err("本机没有设备密钥（钥匙串不可用）".to_string()) };
        if ms.pending.is_some() {
            return Err("上一次移除还在等中转服务器确认".to_string());
        }
        let mut prep = ms.m.prepare_removal(target, &ms.keys, &id, epoch)?;
        // Devices in the roster that never announced a key (pre-v1.0 builds) are not members of
        // the new epoch either: say so, rather than cutting them off silently.
        for d in roster {
            if d != target && d != &id && !prep.next.trusted.contains_key(d) && !prep.unreachable.contains(d) {
                prep.unreachable.push(d.clone());
            }
        }
        Ok(prep)
    })();
    match r {
        Err(e) => {
            let _ = reply.send(Err(e));
        }
        Ok(prep) => {
            let ctl = prep.ctl.clone();
            if let Some(ms) = st.rel.member.as_mut() {
                ms.pending = Some(PendingRotation { prep, reply: Some(reply), sent_ms: crate::model::now_ms() });
            }
            st.rel.pending_ctl.push_back((false, ctl));
        }
    }
}

/// The relay's verdict on our rotation.
pub(super) fn on_ctl_result(st: &mut State, flags: &Option<Flags>, kind: &str, ok: bool, epoch: u32, reason: &str) {
    if kind != KIND_REKEY {
        if !ok {
            warn!(kind, reason, "relay refused a control message");
        }
        return;
    }
    let Some(ms) = st.rel.member.as_mut() else { return };
    let Some(p) = ms.pending.take_if(|p| p.prep.epoch == epoch) else {
        if !ok {
            warn!(epoch, reason, "relay refused a rotation statement");
        }
        return;
    };
    let mut reply = p.reply;
    if !ok {
        warn!(epoch, reason, "relay refused our rotation; nothing changed");
        if let Some(r) = reply.take() {
            let _ = r.send(Err(format!("中转服务器拒绝了这次更换密钥（{reason}）。另一台设备可能刚刚更换过，请稍后重试。")));
        }
        return;
    }
    let before = std::mem::replace(&mut ms.m, p.prep.next);
    let (gk, unreachable) = (p.prep.gk, p.prep.unreachable);
    let res = commit_rotation(st, before, gk, epoch);
    if res.is_ok() {
        info!(epoch, unreachable = unreachable.len(), "device removed; group key rotated");
        if let Some(f) = flags {
            f.removed.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    if let Some(r) = reply.take() {
        let _ = r.send(res.map(|_| unreachable));
    }
}

/// Tick: a rotation the relay never answered is reported. If the relay did accept it, our own
/// statement comes back in the next session's replay and is applied then.
pub(super) fn check_pending_rotation(st: &mut State, now: u64) {
    let Some(ms) = st.rel.member.as_mut() else { return };
    if ms.pending.as_ref().is_some_and(|p| now.saturating_sub(p.sent_ms) >= ROTATION_ACK_TIMEOUT_MS) {
        let p = ms.pending.take().expect("checked");
        if let Some(r) = p.reply {
            let _ = r.send(Err("中转服务器没有确认这次更换密钥。如果它其实已生效，本机重连后会自动切换；否则请重试。".into()));
        }
    }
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
