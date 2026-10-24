//! Device keys, group membership and key rotation (v1.0).
//!
//! Before v1.0 every device held the same group_key and nothing else, so "removing" a device
//! could only hide it locally: the removed machine kept the key and could read everything.
//! Now each device has its own key pair, derived from a seed in the OS credential store:
//!   * Ed25519 signs this device's control messages (announce / rekey);
//!   * X25519 receives the next group_key when the group rotates.
//!
//! Removing device D = a member generates a new group_key and signs a ROTATION STATEMENT for
//! epoch+1: the member list, the cumulative set of removed devices (tombstones), a commitment to
//! the new key, and the key wrapped to every remaining member — the author included, so a crash
//! before it saved the key is repaired by the relay replaying its own statement.
//!
//! ★ The relay ORDERS rotations, as the delivery service does in MLS (RFC 9420): per account it
//! accepts exactly one statement per epoch, only from a current, non-removed member, and it
//! refuses anything a removed device sends. The author switches to the new key only after the
//! relay accepted it. Without an ordering point a device that missed a rotation cannot tell the
//! real statement from one a removed device forged with the old key (three review rounds on
//! client-side tie-breaks, 2026-10-24, each found a way around them). The relay still never
//! sees a key: it orders, it cannot read.
//!
//! What a device accepts (defence in depth against a misbehaving relay):
//!   * a statement for a NEWER epoch (by at most MAX_EPOCH_JUMP), signed by a device it trusts
//!     that is a member of its current epoch and not removed, whose key unwraps for it and
//!     matches the commitment. Same-epoch conflicts are ignored (the relay prevents them).
//!   * tombstones only from such a verified statement; nothing a removed device signs, ever.
//!   * announces only to LEARN keys (TOFU, first sight, with a MAC under the current key). An
//!     announce never grants membership and never lifts a tombstone: a device becomes a member by
//!     being listed in a statement, or — before the next rotation — by proving it holds the
//!     current key (`proved`), which only pairing can give it.
//!
//! Limits, stated plainly (also in the UI and docs): a removed device can still reach the relay
//! with the global token and see metadata and ciphertext lengths; it cannot read anything new.
//! The relay keeps its ordering state in memory: right after a relay restart, until a member
//! reconnects and re-posts the current statement, a removed device that posts first could feed
//! a forged rotation to a device that missed the real one.
use crate::crypto;
use crate::model::{from_hex, from_hex16, to_hex};
use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use x25519_dalek::{PublicKey, StaticSecret};

pub const KIND_ANNOUNCE: &str = "announce";
pub const KIND_REKEY: &str = "rekey";
/// The furthest ahead of our epoch a rotation may be.
pub const MAX_EPOCH_JUMP: u32 = 64;

pub struct DeviceKeys {
    ed: SigningKey,
    x: StaticSecret,
    pub ed_pub: [u8; 32],
    pub x_pub: [u8; 32],
}

impl DeviceKeys {
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let hk = Hkdf::<Sha256>::new(None, seed);
        let (mut e, mut x) = ([0u8; 32], [0u8; 32]);
        hk.expand(b"clipsync/device/ed25519/v1", &mut e).expect("hkdf");
        hk.expand(b"clipsync/device/x25519/v1", &mut x).expect("hkdf");
        let ed = SigningKey::from_bytes(&e);
        let x = StaticSecret::from(x);
        let ed_pub = ed.verifying_key().to_bytes();
        let x_pub = PublicKey::from(&x).to_bytes();
        Self { ed, x, ed_pub, x_pub }
    }
}

/// One control message as it travels through the relay (signed, not encrypted).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Ctl {
    pub kind: String,
    pub from: String,
    pub body: String,
    pub sig: String,
    /// HMAC under the current group key (announce only): proves the announcer holds it.
    #[serde(default)]
    pub mac: String,
}

#[derive(Serialize, Deserialize)]
struct Announce {
    device_id: String,
    epoch: u32,
    ed_pub: String,
    x_pub: String,
    ts: u64,
}

#[derive(Serialize, Deserialize, Clone)]
struct Envelope {
    to: String,
    eph: String,
    nonce: String,
    ct: String,
}

/// A rotation statement, signed by its author. The relay reads epoch_new / members / removed.
#[derive(Serialize, Deserialize)]
struct Rekey {
    epoch_new: u32,
    members: Vec<String>,
    /// Every device removed so far (cumulative).
    #[serde(default)]
    removed: Vec<String>,
    /// key_commit(new key, epoch_new).
    #[serde(default)]
    commit: String,
    envelopes: Vec<Envelope>,
    ts: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub ed_pub: String,
    pub x_pub: String,
}

/// What a received control message means for this device.
#[derive(Debug, PartialEq, Eq)]
pub enum CtlOutcome {
    Nothing,
    /// A valid rotation that includes us: switch to this key and epoch.
    Rekeyed { group_key: [u8; 32], epoch: u32 },
    /// A valid rotation that leaves us out: this device has been removed.
    Removed { epoch: u32 },
    /// Signed by a device we do not know yet: hold it until its announce arrives.
    UnknownSigner,
}

/// The state of the previous epoch, kept so a rotation that was persisted here but never
/// reached the key store (a crash between the two writes) can be rolled back on start.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct EpochState {
    pub epoch: u32,
    pub members: Option<Vec<String>>,
    pub rekey_signer: Option<String>,
    pub commit: Option<String>,
    pub stmt: Option<Ctl>,
    #[serde(default)]
    pub removed: BTreeSet<String>,
}

/// Persisted next to config.json (members.json).
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct Membership {
    /// device_id -> keys, bound on first sight and never rebound.
    pub trusted: BTreeMap<String, Peer>,
    /// The member list of the current epoch; None until the first rotation (everyone trusted is
    /// a member).
    pub members: Option<Vec<String>>,
    /// The epoch this state belongs to.
    pub epoch: u32,
    /// Author of the statement that set `epoch`.
    pub rekey_signer: Option<String>,
    /// Devices last seen on a pre-v1.0 protocol (see sync::reliable::on_devices).
    #[serde(default)]
    pub legacy: BTreeSet<String>,
    /// Removed devices (cumulative): nothing they sign is accepted.
    #[serde(default)]
    pub removed: BTreeSet<String>,
    /// key_commit(current key, epoch) once a rotation set it.
    #[serde(default)]
    pub commit: Option<String>,
    /// The statement for the current epoch (re-posted each session, see sync/members.rs).
    #[serde(default)]
    pub stmt: Option<Ctl>,
    /// This device was removed at this epoch (it must pair again).
    #[serde(default)]
    pub removed_at: Option<u32>,
    #[serde(default)]
    pub prev: Option<Box<EpochState>>,
    /// Devices that proved they hold the key of an epoch (an announce MAC'd with it) — newly
    /// paired devices. They are included when this device authors the next rotation.
    #[serde(default)]
    pub proved: BTreeMap<String, u32>,
    /// The latest verified announce of each trusted device, as signed: re-posted together with
    /// the current rotation so a restarted relay can check the author's signature.
    #[serde(default)]
    pub announces: BTreeMap<String, Ctl>,
    /// The device this state belongs to: a device that changed identity (paired again) starts
    /// from a fresh state instead of inheriting a removal.
    #[serde(default)]
    pub me: Option<String>,
}

fn sig_input(kind: &str, from: &str, body: &str) -> Vec<u8> {
    let mut m = b"clipsync/ctl/v1\0".to_vec();
    for part in [kind, from, body] {
        m.extend_from_slice(part.as_bytes());
        m.push(0);
    }
    m
}

fn ctl_mac(gk: &[u8; 32], from: &str, body: &str) -> String {
    let hk = Hkdf::<Sha256>::new(None, gk);
    let mut k = [0u8; 32];
    hk.expand(b"clipsync/ctl-mac/v1", &mut k).expect("hkdf");
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&k).expect("hmac");
    mac.update(&sig_input(KIND_ANNOUNCE, from, body));
    to_hex(&mac.finalize().into_bytes())
}

/// A public commitment to (key, epoch): lets a member check the key it unwrapped is the one the
/// author meant, without revealing it.
pub fn key_commit(gk: &[u8; 32], epoch: u32) -> String {
    let mut h = blake3::Hasher::new_derive_key("clipsync/key-commit/v1");
    h.update(&epoch.to_be_bytes());
    h.update(gk);
    to_hex(h.finalize().as_bytes())
}

fn sign(keys: &DeviceKeys, kind: &str, from: &str, body: String) -> Ctl {
    let sig = keys.ed.sign(&sig_input(kind, from, &body));
    Ctl { kind: kind.into(), from: from.into(), body, sig: to_hex(&sig.to_bytes()), mac: String::new() }
}

fn verify(ed_pub_hex: &str, ctl: &Ctl) -> bool {
    let (Ok(pk), Ok(sig)) = (from_hex(ed_pub_hex), from_hex(&ctl.sig)) else { return false };
    let (Ok(pk), Ok(sig)) = (<[u8; 32]>::try_from(pk), <[u8; 64]>::try_from(sig)) else { return false };
    let Ok(vk) = VerifyingKey::from_bytes(&pk) else { return false };
    vk.verify(&sig_input(&ctl.kind, &ctl.from, &ctl.body), &ed25519_dalek::Signature::from_bytes(&sig)).is_ok()
}

fn envelope_key(shared: &[u8; 32], epoch: u32, to: &[u8; 16], eph_pub: &[u8; 32]) -> [u8; 32] {
    let mut info = b"clipsync/rekey/v1".to_vec();
    info.extend_from_slice(&epoch.to_be_bytes());
    info.extend_from_slice(to);
    info.extend_from_slice(eph_pub);
    let hk = Hkdf::<Sha256>::new(None, shared);
    let mut k = [0u8; 32];
    hk.expand(&info, &mut k).expect("hkdf");
    k
}

fn wrap(gk: &[u8; 32], epoch: u32, to_hex16: &str, x_pub_hex: &str) -> Option<Envelope> {
    let to = from_hex16(to_hex16).ok()?;
    let rp: [u8; 32] = from_hex(x_pub_hex).ok()?.try_into().ok()?;
    let eph = StaticSecret::from(crypto::random_bytes::<32>());
    let eph_pub = PublicKey::from(&eph).to_bytes();
    let shared = eph.diffie_hellman(&PublicKey::from(rp));
    if !shared.was_contributory() {
        return None;
    }
    let key = envelope_key(shared.as_bytes(), epoch, &to, &eph_pub);
    let nonce = crypto::random_bytes::<24>();
    let mut aad = to.to_vec();
    aad.extend_from_slice(&epoch.to_be_bytes());
    let ct = crypto::encrypt(&key, &nonce, &aad, gk).ok()?;
    Some(Envelope { to: to_hex16.into(), eph: to_hex(&eph_pub), nonce: to_hex(&nonce), ct: to_hex(&ct) })
}

fn unwrap(env: &Envelope, epoch: u32, my_id: &str, keys: &DeviceKeys) -> Option<[u8; 32]> {
    let to = from_hex16(my_id).ok()?;
    let eph_pub: [u8; 32] = from_hex(&env.eph).ok()?.try_into().ok()?;
    let shared = keys.x.diffie_hellman(&PublicKey::from(eph_pub));
    if !shared.was_contributory() {
        return None;
    }
    let key = envelope_key(shared.as_bytes(), epoch, &to, &eph_pub);
    let nonce: [u8; 24] = from_hex(&env.nonce).ok()?.try_into().ok()?;
    let mut aad = to.to_vec();
    aad.extend_from_slice(&epoch.to_be_bytes());
    crypto::decrypt(&key, &nonce, &aad, &from_hex(&env.ct).ok()?).ok()?.try_into().ok()
}

/// The epoch a control message is about (0 for announces): a replayed batch is applied
/// announces first, then rotations by epoch.
pub fn ctl_epoch(ctl: &Ctl) -> u32 {
    if ctl.kind != KIND_REKEY {
        return 0;
    }
    serde_json::from_str::<Rekey>(&ctl.body).map(|r| r.epoch_new).unwrap_or(u32::MAX)
}

/// Load members.json. Missing = a fresh state; unreadable = the file is kept aside (never
/// silently discarded) and a fresh state starts, with an error the caller logs.
pub fn load_checked(path: &Path) -> (Membership, Option<String>) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Membership::default(), None),
        Err(e) => return (Membership::default(), Some(format!("members.json unreadable: {e}"))),
    };
    match serde_json::from_slice(&bytes) {
        Ok(m) => (m, None),
        Err(e) => {
            let aside = path.with_extension(format!("json.corrupt-{}", crate::model::now_ms()));
            let _ = std::fs::rename(path, &aside);
            (Membership::default(), Some(format!("members.json corrupt ({e}); kept as {}", aside.display())))
        }
    }
}

/// A rotation this device authored, waiting for the relay to accept it.
pub struct Prepared {
    pub ctl: Ctl,
    pub gk: [u8; 32],
    pub epoch: u32,
    /// Members the key could not be wrapped for (no v1.0 key known).
    pub unreachable: Vec<String>,
    /// This membership state once the relay accepted it.
    pub next: Membership,
}

impl Membership {
    pub fn load(path: &Path) -> Self {
        load_checked(path).0
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let json = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        crate::config::write_secure(path, &json).map_err(|e| e.to_string())
    }

    /// Who the next rotation this device authors includes: the current members, plus devices
    /// that proved they hold the current key (paired since), minus the removed.
    pub fn current_members(&self, my_id: &str, my_epoch: u32) -> Vec<String> {
        let mut m = self.members.clone().unwrap_or_else(|| self.trusted.keys().cloned().collect());
        m.extend(self.proved.iter().filter(|(_, e)| **e == my_epoch).map(|(id, _)| id.clone()));
        m.retain(|x| !self.removed.contains(x) && self.trusted.contains_key(x));
        m.push(my_id.to_string());
        m.sort();
        m.dedup();
        m
    }

    /// May `id` author a rotation of the current epoch? Listed by the last statement (or, before
    /// any, trusted) — never just for having announced.
    fn is_member(&self, id: &str) -> bool {
        if self.removed.contains(id) {
            return false;
        }
        match &self.members {
            Some(m) => m.iter().any(|x| x == id),
            None => self.trusted.contains_key(id),
        }
    }

    fn snapshot(&self, my_epoch: u32) -> EpochState {
        EpochState {
            epoch: my_epoch,
            members: self.members.clone(),
            rekey_signer: self.rekey_signer.clone(),
            commit: self.commit.clone(),
            stmt: self.stmt.clone(),
            removed: self.removed.clone(),
        }
    }

    /// On start: make members.json agree with the key we actually hold. Returns the epoch to
    /// write back to the config when only the config's epoch was lost; rolls back to the previous
    /// epoch when the rotation was persisted here but its key never reached the key store. A
    /// mismatch neither explains is left to the relay: our own and our peers' statements replay
    /// on connect and are applied again (the author is in its own statement).
    pub fn reconcile(&mut self, gk: &[u8; 32], cfg_epoch: u32) -> Option<u32> {
        let Some(c) = self.commit.clone() else { return None };
        if key_commit(gk, cfg_epoch) == c {
            return None;
        }
        if key_commit(gk, self.epoch) == c {
            return Some(self.epoch);
        }
        let prev_matches = self.prev.as_ref().is_some_and(|p| p.commit.as_deref().is_none_or(|pc| key_commit(gk, p.epoch) == pc));
        if prev_matches {
            let p = self.prev.take().expect("checked");
            tracing::warn!(epoch = self.epoch, back_to = p.epoch, "rotation was not fully persisted; rolled back");
            self.epoch = p.epoch;
            self.members = p.members;
            self.rekey_signer = p.rekey_signer;
            self.commit = p.commit;
            self.stmt = p.stmt;
            self.removed = p.removed;
            return (p.epoch != cfg_epoch).then_some(p.epoch);
        }
        tracing::warn!("members.json does not match the group key; waiting for the relay to replay the current rotation");
        self.epoch = cfg_epoch;
        self.commit = None;
        self.stmt = None;
        None
    }

    /// Our own announce for this session.
    pub fn announce(&mut self, keys: &DeviceKeys, my_id: &str, epoch: u32, gk: &[u8; 32]) -> Ctl {
        self.me = Some(my_id.to_string());
        self.trusted.insert(my_id.into(), Peer { ed_pub: to_hex(&keys.ed_pub), x_pub: to_hex(&keys.x_pub) });
        let body = serde_json::to_string(&Announce {
            device_id: my_id.into(),
            epoch,
            ed_pub: to_hex(&keys.ed_pub),
            x_pub: to_hex(&keys.x_pub),
            ts: crate::model::now_ms(),
        })
        .expect("serialize");
        let mut c = sign(keys, KIND_ANNOUNCE, my_id, body);
        c.mac = ctl_mac(gk, my_id, &c.body);
        c
    }

    /// Process one control message. Returns what it means for this device; the caller persists
    /// `self` (and, for Rekeyed, the new key — see sync/members.rs for the order).
    pub fn handle(&mut self, ctl: &Ctl, keys: &DeviceKeys, my_id: &str, my_epoch: u32, gk: &[u8; 32]) -> CtlOutcome {
        match ctl.kind.as_str() {
            KIND_ANNOUNCE if ctl.from != my_id => self.handle_announce(ctl, my_epoch, gk),
            // Our own statement too: replayed after a crash that lost the key we authored.
            KIND_REKEY => self.handle_stmt(ctl, keys, my_id, my_epoch),
            _ => CtlOutcome::Nothing,
        }
    }

    fn handle_announce(&mut self, ctl: &Ctl, my_epoch: u32, gk: &[u8; 32]) -> CtlOutcome {
        if self.removed.contains(&ctl.from) {
            return CtlOutcome::Nothing;
        }
        let Ok(a) = serde_json::from_str::<Announce>(&ctl.body) else { return CtlOutcome::Nothing };
        if a.device_id != ctl.from || !verify(&a.ed_pub, ctl) {
            return CtlOutcome::Nothing;
        }
        let holds_current = a.epoch == my_epoch
            && subtle::ConstantTimeEq::ct_eq(ctl.mac.as_bytes(), ctl_mac(gk, &ctl.from, &ctl.body).as_bytes()).into();
        let peer = Peer { ed_pub: a.ed_pub.clone(), x_pub: a.x_pub.clone() };
        match self.trusted.get(&ctl.from) {
            Some(p) if *p != peer => {
                tracing::warn!(device = %ctl.from, "announce with different keys for a known device — ignored (keys are never rebound)");
                return CtlOutcome::Nothing;
            }
            Some(_) => {}
            None if holds_current => {
                self.trusted.insert(ctl.from.clone(), peer);
            }
            None => return CtlOutcome::Nothing,
        }
        if holds_current {
            self.proved.insert(ctl.from.clone(), my_epoch);
        }
        self.announces.insert(ctl.from.clone(), ctl.clone());
        CtlOutcome::Nothing
    }

    fn handle_stmt(&mut self, stmt: &Ctl, keys: &DeviceKeys, my_id: &str, my_epoch: u32) -> CtlOutcome {
        let author = stmt.from.clone();
        let Some(a) = self.trusted.get(&author) else { return CtlOutcome::UnknownSigner };
        if !verify(&a.ed_pub.clone(), stmt) || self.removed.contains(&author) {
            return CtlOutcome::Nothing;
        }
        let Ok(r) = serde_json::from_str::<Rekey>(&stmt.body) else { return CtlOutcome::Nothing };
        if r.commit.is_empty() || r.epoch_new <= my_epoch || r.epoch_new > my_epoch.saturating_add(MAX_EPOCH_JUMP) {
            return CtlOutcome::Nothing; // not newer (the relay orders rotations; a same-epoch rival is ignored)
        }
        if author != my_id && !self.is_member(&author) {
            return CtlOutcome::Nothing;
        }
        if !r.members.iter().any(|m| m == my_id) || r.removed.iter().any(|m| m == my_id) {
            self.removed_at = Some(r.epoch_new);
            return CtlOutcome::Removed { epoch: r.epoch_new };
        }
        let new_gk = r
            .envelopes
            .iter()
            .filter(|e| e.to == my_id)
            .find_map(|e| unwrap(e, r.epoch_new, my_id, keys).filter(|k| key_commit(k, r.epoch_new) == r.commit));
        let Some(new_gk) = new_gk else {
            tracing::warn!(author = %author, epoch = r.epoch_new, "rotation lists us but no envelope opens to its committed key — ignored");
            return CtlOutcome::Nothing;
        };
        // Verified: only now does anything in it change our state.
        self.prev = Some(Box::new(self.snapshot(my_epoch)));
        self.removed.extend(r.removed.iter().filter(|x| *x != my_id).cloned());
        self.members = Some(r.members.into_iter().filter(|m| !self.removed.contains(m)).collect());
        self.epoch = r.epoch_new;
        self.rekey_signer = Some(author);
        self.commit = Some(r.commit);
        self.stmt = Some(stmt.clone());
        self.removed_at = None;
        CtlOutcome::Rekeyed { group_key: new_gk, epoch: r.epoch_new }
    }

    /// Prepare the removal of `target`: a new key for every other member (and ourselves). Nothing
    /// changes until the relay accepts it — then the caller adopts `next`, persists, switches. A
    /// target that never announced (a lost pre-v1.0 device) is removed all the same: it still
    /// holds the key.
    pub fn prepare_removal(&self, target: &str, keys: &DeviceKeys, my_id: &str, my_epoch: u32) -> Result<Prepared, String> {
        if target == my_id {
            return Err("不能移除本机".into());
        }
        if self.removed_at.is_some() {
            return Err("本机已被移出同步组，需要重新配对".into());
        }
        if !self.is_member(my_id) && self.members.is_some() {
            return Err("本机是在上次更换密钥之后才加入的，请在另一台设备上操作".into());
        }
        let epoch = my_epoch.checked_add(1).ok_or("epoch overflow")?;
        let gk = crypto::random_bytes::<32>();
        let mut removed = self.removed.clone();
        removed.insert(target.to_string());
        let remaining: Vec<String> = self.current_members(my_id, my_epoch).into_iter().filter(|m| m != target).collect();
        let mut envelopes = Vec::new();
        let mut unreachable = Vec::new();
        for m in &remaining {
            match self.trusted.get(m).and_then(|p| wrap(&gk, epoch, m, &p.x_pub)) {
                Some(e) => envelopes.push(e),
                None => unreachable.push(m.clone()),
            }
        }
        if unreachable.iter().any(|m| m == my_id) {
            return Err("无法为本机封装新密钥".into());
        }
        let commit = key_commit(&gk, epoch);
        let body = serde_json::to_string(&Rekey {
            epoch_new: epoch,
            members: remaining.clone(),
            removed: removed.iter().cloned().collect(),
            commit: commit.clone(),
            envelopes,
            ts: crate::model::now_ms(),
        })
        .map_err(|e| e.to_string())?;
        let ctl = sign(keys, KIND_REKEY, my_id, body);
        let mut next = self.clone();
        next.prev = Some(Box::new(self.snapshot(my_epoch)));
        next.removed = removed;
        next.members = Some(remaining);
        next.epoch = epoch;
        next.rekey_signer = Some(my_id.into());
        next.commit = Some(commit);
        next.stmt = Some(ctl.clone());
        Ok(Prepared { ctl, gk, epoch, unreachable, next })
    }
}

/// Pairing again after this device was removed: its old id stays removed everywhere (a tombstone
/// is permanent), so it joins under a NEW identity. Returns the config patch for that (a new
/// device_uuid, the old one remembered in prev_device_uuids) and sets members.json aside, or
/// None when the device was not removed.
pub fn identity_patch_for_repair(cfg_path: &Path) -> Option<serde_json::Value> {
    let members = cfg_path.with_file_name("members.json");
    if Membership::load(&members).removed_at.is_none() {
        return None;
    }
    let cfg = crate::config::load(cfg_path);
    let mut prev = cfg.prev_device_uuids.clone().unwrap_or_default();
    if let Some(old) = cfg.device_uuid.clone() {
        prev.retain(|p| *p != old);
        prev.insert(0, old);
    }
    prev.truncate(crate::config::MAX_PREV_DEVICE_UUIDS);
    let _ = std::fs::rename(&members, members.with_extension(format!("json.removed-{}", crate::model::now_ms())));
    Some(serde_json::json!({
        "device_uuid": to_hex(&crypto::random_bytes::<16>()),
        "prev_device_uuids": prev,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dev {
        id: String,
        keys: DeviceKeys,
        m: Membership,
        gk: [u8; 32],
        epoch: u32,
    }

    impl Dev {
        /// Author a removal and adopt it (as if the relay accepted it).
        fn remove(&mut self, target: &str) -> (Ctl, [u8; 32]) {
            let p = self.m.prepare_removal(target, &self.keys, &self.id.clone(), self.epoch).unwrap();
            self.m = p.next;
            self.gk = p.gk;
            self.epoch = p.epoch;
            (p.ctl, p.gk)
        }
        fn ann(&mut self) -> Ctl {
            let id = self.id.clone();
            self.m.announce(&self.keys, &id, self.epoch, &self.gk)
        }
    }

    fn dev(n: u8, gk: [u8; 32]) -> Dev {
        Dev { id: to_hex(&[n; 16]), keys: DeviceKeys::from_seed(&[n; 32]), m: Membership::default(), gk, epoch: 1 }
    }

    /// Everyone announces to everyone (what happens on connect).
    fn meet(devs: &mut [Dev]) {
        let anns: Vec<Ctl> = devs.iter_mut().map(|d| d.ann()).collect();
        for d in devs.iter_mut() {
            for a in &anns {
                deliver(d, a);
            }
        }
    }

    fn deliver(d: &mut Dev, ctl: &Ctl) -> CtlOutcome {
        let out = d.m.handle(ctl, &d.keys, &d.id.clone(), d.epoch, &d.gk.clone());
        if let CtlOutcome::Rekeyed { group_key, epoch } = out {
            d.gk = group_key;
            d.epoch = epoch;
        }
        out
    }

    /// ★ The point of v1.0 removal: the remaining devices get the new key, the removed one can't.
    #[test]
    fn rekey_envelope_unreadable_by_removed() {
        let gk = [1u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let c_id = d[2].id.clone();
        let (ctl, new_gk) = d[0].remove(&c_id);
        assert_eq!(deliver(&mut d[1], &ctl), CtlOutcome::Rekeyed { group_key: new_gk, epoch: 2 });
        assert_eq!(deliver(&mut d[2], &ctl), CtlOutcome::Removed { epoch: 2 });
        assert_eq!(d[2].gk, gk, "the removed device still has only the old key");
        assert_eq!(d[2].m.removed_at, Some(2));
        let r: Rekey = serde_json::from_str(&ctl.body).unwrap();
        for e in &r.envelopes {
            assert!(unwrap(e, 2, &c_id, &d[2].keys).is_none());
        }
    }

    /// ★ The author is in its own statement: a crash that lost the key it authored is repaired
    /// when the relay replays the statement.
    #[test]
    fn author_recovers_its_own_rotation_from_replay() {
        let gk = [2u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk)];
        meet(&mut d);
        let b_id = d[1].id.clone();
        let p = d[0].m.prepare_removal(&b_id, &d[0].keys, &d[0].id.clone(), 1).unwrap();
        // crashed before adopting `next`: still on epoch 1
        assert_eq!(deliver(&mut d[0], &p.ctl), CtlOutcome::Rekeyed { group_key: p.gk, epoch: 2 });
    }

    /// Only a trusted member's signature moves anyone to a new key; a tampered body fails.
    #[test]
    fn forged_rekey_by_nonmember_rejected() {
        let gk = [3u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk)];
        meet(&mut d);
        let mut outsider = dev(9, [9u8; 32]);
        let (a_id, b_id) = (d[0].id.clone(), d[1].id.clone());
        outsider.m.trusted.insert(b_id.clone(), d[0].m.trusted[&b_id].clone());
        outsider.m.trusted.insert(a_id.clone(), d[0].m.trusted[&a_id].clone());
        outsider.ann(); // trusts itself
        let (forged, _) = outsider.remove(&a_id);
        assert_eq!(deliver(&mut d[1], &forged), CtlOutcome::UnknownSigner);
        assert_eq!(d[1].epoch, 1);
        let mut t = Dev { id: a_id.clone(), keys: DeviceKeys::from_seed(&[1; 32]), m: d[0].m.clone(), gk, epoch: 1 };
        let (mut ctl, _) = t.remove(&b_id);
        ctl.body = ctl.body.replace("\"epoch_new\":2", "\"epoch_new\":3");
        assert_eq!(deliver(&mut d[1], &ctl), CtlOutcome::Nothing);
        // an announce without a valid current-key MAC is not trusted
        let mut stranger = dev(8, [8u8; 32]);
        let ann = stranger.ann();
        deliver(&mut d[1], &ann);
        assert!(!d[1].m.trusted.contains_key(&stranger.id));
    }

    /// Keys bound on first sight are never replaced — not even with the current key.
    #[test]
    fn known_device_keys_are_never_rebound() {
        let gk = [4u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk)];
        meet(&mut d);
        let before = d[0].m.trusted.get(&d[1].id).cloned();
        let impostor = DeviceKeys::from_seed(&[77u8; 32]);
        let ann = Membership::default().announce(&impostor, &d[1].id.clone(), 1, &gk);
        deliver(&mut d[0], &ann);
        assert_eq!(d[0].m.trusted.get(&d[1].id).cloned(), before);
    }

    /// ★ Round C critical: a removed device announcing with the receiver's current key (a device
    /// that is behind) neither lifts its tombstone nor becomes a member.
    #[test]
    fn announce_never_lifts_a_tombstone() {
        let gk = [5u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let c_id = d[2].id.clone();
        let (s, k) = deliver_removal(&mut d, 0, &c_id);
        let _ = (s, k);
        // C somehow holds the current key (worst case) and announces
        d[2].gk = d[0].gk;
        d[2].epoch = d[0].epoch;
        let ann = d[2].ann();
        deliver(&mut d[1], &ann);
        assert!(d[1].m.removed.contains(&c_id));
        assert!(!d[1].m.current_members(&d[1].id.clone(), d[1].epoch).contains(&c_id));
    }

    fn deliver_removal(d: &mut [Dev], author: usize, target: &str) -> (Ctl, [u8; 32]) {
        let (s, k) = d[author].remove(target);
        for (i, dv) in d.iter_mut().enumerate() {
            if i != author {
                deliver(dv, &s);
            }
        }
        (s, k)
    }

    /// ★ Round C critical: after a rotation, an identity minted with the OLD key (by a removed
    /// device) is not even trusted, so it can never author. (Before any rotation the current key
    /// is all a device can prove; telling such an identity from a newly paired device is the
    /// relay's job — it accepts rotations only from listed members.)
    #[test]
    fn identity_minted_with_an_old_key_cannot_author() {
        let gk = [6u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let c_id = d[2].id.clone();
        deliver_removal(&mut d, 0, &c_id);
        let mut e = dev(7, gk); // made by C, which holds only gk (epoch 1)
        let ann = e.ann();
        deliver(&mut d[1], &ann);
        assert!(!d[1].m.trusted.contains_key(&e.id), "an old-key announce teaches nothing");
        let a_id = d[0].id.clone();
        e.m.trusted = d[1].m.trusted.clone();
        e.ann();
        e.epoch = 2;
        let p = e.m.prepare_removal(&a_id, &e.keys, &e.id.clone(), 2);
        if let Ok(p) = p {
            assert_eq!(deliver(&mut d[1], &p.ctl), CtlOutcome::UnknownSigner);
            assert_eq!(d[1].epoch, 2);
        }
    }

    /// ★ A device that is behind takes a statement from a removed device only if the relay
    /// failed to order rotations: even then, once it has the real rotation, the removed device's
    /// later statements are refused and do not tombstone real members.
    #[test]
    fn removed_devices_statements_are_refused_after_the_real_rotation() {
        let gk = [7u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk), dev(4, gk)];
        meet(&mut d);
        let (a_id, x_id) = (d[0].id.clone(), d[3].id.clone());
        let (s_a, k_a) = d[0].remove(&x_id);
        let mut x = Dev { id: x_id.clone(), keys: DeviceKeys::from_seed(&[4; 32]), m: d[3].m.clone(), gk, epoch: 2 };
        let (s_x, _) = x.remove(&a_id); // epoch 3, removes A
        assert_eq!(deliver(&mut d[1], &s_a), CtlOutcome::Rekeyed { group_key: k_a, epoch: 2 });
        assert_eq!(deliver(&mut d[1], &s_x), CtlOutcome::Nothing);
        assert_eq!(d[1].gk, k_a);
        assert!(!d[1].m.removed.contains(&a_id));
    }

    /// ★ The key a member unwraps must match the statement's commitment; a statement that fails
    /// any check changes nothing (no tombstones from it).
    #[test]
    fn unverified_statement_changes_nothing() {
        let gk = [8u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let (k1, k2) = ([41u8; 32], [42u8; 32]);
        let b_id = d[1].id.clone();
        let env = wrap(&k2, 2, &b_id, &d[0].m.trusted[&b_id].x_pub).unwrap();
        let body = serde_json::to_string(&Rekey { epoch_new: 2, members: vec![d[0].id.clone(), b_id.clone()], removed: vec![d[2].id.clone()], commit: key_commit(&k1, 2), envelopes: vec![env], ts: 1 }).unwrap();
        let ctl = sign(&d[0].keys, KIND_REKEY, &d[0].id.clone(), body);
        let before = d[1].m.clone();
        assert_eq!(deliver(&mut d[1], &ctl), CtlOutcome::Nothing);
        assert_eq!(d[1].m, before);
    }

    /// Epochs may jump (a device missed rotations), but not arbitrarily far, and never overflow.
    #[test]
    fn epoch_jump_is_bounded() {
        let gk = [9u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk)];
        meet(&mut d);
        let aid = d[0].id.clone();
        let ok = d[0].m.prepare_removal("00000000000000000000000000000000", &d[0].keys, &aid, MAX_EPOCH_JUMP).unwrap();
        let bad = d[0].m.prepare_removal("00000000000000000000000000000000", &d[0].keys, &aid, MAX_EPOCH_JUMP + 1).unwrap();
        assert_eq!(deliver(&mut d[1], &bad.ctl), CtlOutcome::Nothing);
        assert!(matches!(deliver(&mut d[1], &ok.ctl), CtlOutcome::Rekeyed { .. }));
        assert!(d[0].m.prepare_removal("x", &d[0].keys, &aid, u32::MAX).is_err());
    }

    /// A removed device remembers it and refuses to author a rotation.
    #[test]
    fn removed_device_cannot_author() {
        let gk = [10u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let (c_id, b_id) = (d[2].id.clone(), d[1].id.clone());
        deliver_removal(&mut d, 0, &c_id);
        assert_eq!(d[2].m.removed_at, Some(2));
        assert!(d[2].m.prepare_removal(&b_id, &d[2].keys, &c_id, 1).is_err());
    }

    /// A device paired after the last rotation (it proved the current key) is included by the
    /// next author, but cannot author one itself until a statement lists it.
    #[test]
    fn device_paired_after_rotation_is_included_next_time() {
        let gk = [11u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let c_id = d[2].id.clone();
        let (_, k) = deliver_removal(&mut d, 0, &c_id);
        let mut e = dev(5, k);
        e.epoch = 2;
        let ann = e.ann();
        deliver(&mut d[0], &ann);
        assert!(d[0].m.current_members(&d[0].id.clone(), 2).contains(&e.id));
        e.m = d[0].m.clone();
        assert!(e.m.prepare_removal(&d[1].id.clone(), &e.keys, &e.id.clone(), 2).is_err(), "not listed yet");
        let b_id = d[1].id.clone();
        let (s, _) = d[0].remove(&b_id);
        assert!(matches!(deliver(&mut e, &s), CtlOutcome::Rekeyed { .. }));
    }

    /// ★ A rotation persisted in members.json whose key never reached the key store rolls back
    /// (tombstones included); one whose config epoch was lost gets it back.
    #[test]
    fn reconcile_repairs_a_half_persisted_rotation() {
        let gk = [12u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let c_id = d[2].id.clone();
        let (_, k) = d[0].remove(&c_id);
        let mut m = d[0].m.clone();
        assert_eq!(m.reconcile(&k, 1), Some(2), "the key was stored, the epoch was not");
        let mut m = d[0].m.clone();
        assert_eq!(m.reconcile(&gk, 1), None);
        assert_eq!(m.epoch, 1);
        assert!(!m.removed.contains(&c_id), "the rollback restores the tombstones too");
        let mut m = d[0].m.clone();
        assert_eq!(m.reconcile(&k, 2), None);
        assert_eq!(m.epoch, 2);
    }

    /// A statement for an epoch we already have is ignored (the relay orders rotations).
    #[test]
    fn same_epoch_rival_is_ignored() {
        let gk = [13u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk), dev(4, gk)];
        meet(&mut d);
        let (x_id, y_id) = (d[2].id.clone(), d[3].id.clone());
        let mut b2 = Dev { id: d[1].id.clone(), keys: DeviceKeys::from_seed(&[2; 32]), m: d[1].m.clone(), gk, epoch: 1 };
        let (s_a, k_a) = d[0].remove(&x_id);
        let (s_b, _) = b2.remove(&y_id);
        let mut c = Dev { id: d[2].id.clone(), keys: DeviceKeys::from_seed(&[3; 32]), m: d[2].m.clone(), gk, epoch: 1 };
        let _ = &mut c;
        let mut e = Dev { id: d[3].id.clone(), keys: DeviceKeys::from_seed(&[4; 32]), m: d[3].m.clone(), gk, epoch: 1 };
        let _ = &mut e;
        // a member that got A's first stays on it
        let mut m = Dev { id: d[1].id.clone(), keys: DeviceKeys::from_seed(&[2; 32]), m: d[1].m.clone(), gk, epoch: 1 };
        assert!(matches!(deliver(&mut m, &s_a), CtlOutcome::Rekeyed { .. }));
        assert_eq!(deliver(&mut m, &s_b), CtlOutcome::Nothing);
        assert_eq!(m.gk, k_a);
    }

    /// A removed device that pairs again gets a new identity (its old id stays removed).
    #[test]
    fn repair_after_removal_gets_a_new_identity() {
        let dir = std::env::temp_dir().join(format!("clipsync-repair-{}", to_hex(&crypto::random_bytes::<6>())));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.json");
        std::fs::write(&cfg, r#"{"device_uuid":"11111111111111111111111111111111"}"#).unwrap();
        assert!(identity_patch_for_repair(&cfg).is_none(), "not removed: keep the identity");
        let m = Membership { removed_at: Some(3), ..Default::default() };
        m.save(&dir.join("members.json")).unwrap();
        let patch = identity_patch_for_repair(&cfg).unwrap();
        assert_ne!(patch["device_uuid"], "11111111111111111111111111111111");
        assert_eq!(patch["prev_device_uuids"][0], "11111111111111111111111111111111");
        assert!(!dir.join("members.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
