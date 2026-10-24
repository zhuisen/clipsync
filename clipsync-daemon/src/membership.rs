//! Device keys, group membership and key rotation (v1.0).
//!
//! Before v1.0 every device held the same group_key and nothing else, so "removing" a device
//! could only hide it locally: the removed machine kept the key and could read everything.
//! Now each device has its own key pair, derived from a seed in the OS credential store:
//!   * Ed25519 signs this device's control messages (announce / rekey);
//!   * X25519 receives the next group_key when the group rotates.
//!
//! Removing device D = a member generates a new group_key, bumps the epoch, and sends it to
//! every remaining member wrapped to that member's X25519 key — but not to D. D keeps the OLD
//! key; every event from then on is encrypted under the new one and carries the new epoch.
//!
//! Trust is first-use (TOFU): a device's keys are learned from its `announce`, which must carry
//! a MAC under the CURRENT group key (only members can introduce a device) and is signed by the
//! announced key. A device_id is bound to its keys on first sight and never rebound.
//! Relay restarts lose the stored rekey messages, so any device already on the new epoch that
//! sees an old-epoch announce from a member re-wraps the key for that member ("rewrap").
//!
//! Limits, stated plainly (also in the UI and docs): a removed device can still reach the relay
//! with the global token and see metadata and ciphertext lengths; it cannot read anything new.
//! TOFU means an existing member could have announced false keys for a device that had not
//! announced yet — acceptable inside a group of one user's own machines.
use crate::crypto;
use crate::model::{from_hex, from_hex16, to_hex};
use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::path::Path;
use x25519_dalek::{PublicKey, StaticSecret};

pub const KIND_ANNOUNCE: &str = "announce";
pub const KIND_REKEY: &str = "rekey";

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
    /// HMAC under the current group key (announce only): proves the announcer is a member.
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

#[derive(Serialize, Deserialize)]
struct Rekey {
    epoch_new: u32,
    members: Vec<String>,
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
    /// A member is still on an older epoch: wrap our current key for it.
    Rewrap { to: String },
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
    /// Who signed the rotation that set `epoch` (for the concurrent-rotation tie-break).
    pub rekey_signer: Option<String>,
    /// Devices last seen on a pre-v1.0 protocol (see sync::reliable::on_devices).
    #[serde(default)]
    pub legacy: std::collections::BTreeSet<String>,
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

/// Concurrent rotations to the same epoch: the lower blake3(signer) wins, on every device.
fn tie_rank(signer: &str) -> [u8; 32] {
    *blake3::hash(signer.as_bytes()).as_bytes()
}

impl Membership {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let json = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        crate::config::write_secure(path, &json).map_err(|e| e.to_string())
    }

    /// Current members: the list from the last rotation, or everyone we trust plus ourselves.
    pub fn current_members(&self, my_id: &str) -> Vec<String> {
        let mut m = self.members.clone().unwrap_or_else(|| self.trusted.keys().cloned().collect());
        if !m.iter().any(|x| x == my_id) {
            m.push(my_id.to_string());
        }
        m.sort();
        m.dedup();
        m
    }

    fn is_member(&self, id: &str) -> bool {
        match &self.members {
            Some(m) => m.iter().any(|x| x == id),
            None => self.trusted.contains_key(id),
        }
    }

    /// Our own announce for this session.
    pub fn announce(&mut self, keys: &DeviceKeys, my_id: &str, epoch: u32, gk: &[u8; 32]) -> Ctl {
        self.trusted.entry(my_id.into()).or_insert(Peer { ed_pub: to_hex(&keys.ed_pub), x_pub: to_hex(&keys.x_pub) });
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
    /// `self` (and, for Rekeyed, the new key — BEFORE switching to it).
    pub fn handle(&mut self, ctl: &Ctl, keys: &DeviceKeys, my_id: &str, my_epoch: u32, gk: &[u8; 32]) -> CtlOutcome {
        if ctl.from == my_id {
            return CtlOutcome::Nothing;
        }
        match ctl.kind.as_str() {
            KIND_ANNOUNCE => self.handle_announce(ctl, my_id, my_epoch, gk),
            KIND_REKEY => self.handle_rekey(ctl, keys, my_id, my_epoch, gk),
            _ => CtlOutcome::Nothing,
        }
    }

    fn handle_announce(&mut self, ctl: &Ctl, my_id: &str, my_epoch: u32, gk: &[u8; 32]) -> CtlOutcome {
        let Ok(a) = serde_json::from_str::<Announce>(&ctl.body) else { return CtlOutcome::Nothing };
        if a.device_id != ctl.from || !verify(&a.ed_pub, ctl) {
            return CtlOutcome::Nothing;
        }
        match self.trusted.get(&ctl.from) {
            Some(p) if p.ed_pub != a.ed_pub || p.x_pub != a.x_pub => {
                tracing::warn!(device = %ctl.from, "announce with different keys for a known device — ignored (keys are never rebound)");
                return CtlOutcome::Nothing;
            }
            Some(_) => {}
            None => {
                // First sight: only a holder of the CURRENT group key may introduce a device.
                let mac_ok = a.epoch == my_epoch
                    && subtle::ConstantTimeEq::ct_eq(ctl.mac.as_bytes(), ctl_mac(gk, &ctl.from, &ctl.body).as_bytes()).into();
                if !mac_ok {
                    return CtlOutcome::Nothing;
                }
                self.trusted.insert(ctl.from.clone(), Peer { ed_pub: a.ed_pub.clone(), x_pub: a.x_pub.clone() });
                // It holds the current key (the MAC proved it), so it is a current member — e.g.
                // a device paired after the last rotation.
                if let Some(m) = &mut self.members {
                    if !m.contains(&ctl.from) {
                        m.push(ctl.from.clone());
                    }
                }
                return CtlOutcome::Nothing;
            }
        }
        if a.epoch < my_epoch && self.is_member(&ctl.from) && self.is_member(my_id) {
            return CtlOutcome::Rewrap { to: ctl.from.clone() };
        }
        CtlOutcome::Nothing
    }

    fn handle_rekey(&mut self, ctl: &Ctl, keys: &DeviceKeys, my_id: &str, my_epoch: u32, cur_gk: &[u8; 32]) -> CtlOutcome {
        let Some(signer) = self.trusted.get(&ctl.from) else { return CtlOutcome::Nothing };
        if !verify(&signer.ed_pub.clone(), ctl) || !self.is_member(&ctl.from) {
            return CtlOutcome::Nothing;
        }
        let Ok(r) = serde_json::from_str::<Rekey>(&ctl.body) else { return CtlOutcome::Nothing };
        let newer = r.epoch_new > my_epoch;
        let wins_tie = r.epoch_new == my_epoch
            && self.rekey_signer.as_deref().is_some_and(|s| s != ctl.from && tie_rank(&ctl.from) < tie_rank(s));
        if !newer && !wins_tie {
            return CtlOutcome::Nothing;
        }
        if !r.members.iter().any(|m| m == my_id) {
            return if newer { CtlOutcome::Removed { epoch: r.epoch_new } } else { CtlOutcome::Nothing };
        }
        let Some(gk) = r.envelopes.iter().filter(|e| e.to == my_id).find_map(|e| unwrap(e, r.epoch_new, my_id, keys)) else {
            return CtlOutcome::Nothing; // a rewrap addressed to someone else
        };
        if r.epoch_new == my_epoch && gk == *cur_gk {
            return CtlOutcome::Nothing; // a re-wrap of the key we already hold: nothing to switch
        }
        self.members = Some(r.members);
        self.epoch = r.epoch_new;
        self.rekey_signer = Some(ctl.from.clone());
        CtlOutcome::Rekeyed { group_key: gk, epoch: r.epoch_new }
    }

    /// Remove `target`: a new group key for every other member. Returns the signed rekey, the new
    /// key, its epoch, and the members it could NOT be wrapped for (no known key: a device still
    /// on a pre-v1.0 build) — those lose access too and must pair again. `self` is updated; the
    /// caller persists the new key first, then `self`, then switches.
    pub fn remove(&mut self, target: &str, keys: &DeviceKeys, my_id: &str, my_epoch: u32) -> Result<(Ctl, [u8; 32], u32, Vec<String>), String> {
        if target == my_id {
            return Err("不能移除本机".into());
        }
        let members = self.current_members(my_id);
        if !members.iter().any(|m| m == target) {
            return Err("该设备不在当前成员中".into());
        }
        let gk = crypto::random_bytes::<32>();
        let epoch = my_epoch + 1;
        let remaining: Vec<String> = members.into_iter().filter(|m| m != target).collect();
        let mut envelopes = Vec::new();
        let mut unreachable = Vec::new();
        for m in remaining.iter().filter(|m| *m != my_id) {
            match self.trusted.get(m).and_then(|p| wrap(&gk, epoch, m, &p.x_pub)) {
                Some(e) => envelopes.push(e),
                None => unreachable.push(m.clone()),
            }
        }
        let body = serde_json::to_string(&Rekey { epoch_new: epoch, members: remaining.clone(), envelopes, ts: crate::model::now_ms() })
            .map_err(|e| e.to_string())?;
        let ctl = sign(keys, KIND_REKEY, my_id, body);
        self.members = Some(remaining);
        self.epoch = epoch;
        self.rekey_signer = Some(my_id.into());
        Ok((ctl, gk, epoch, unreachable))
    }

    /// Re-send our current key to the members, for one (`to`) that is still on an older epoch.
    /// ★ It carries an envelope for EVERY current member, not just `to`: the relay keeps only
    /// the latest rekey per sender, so a single-envelope re-wrap would replace this device's
    /// full rotation message and strand the other members that have not fetched it yet.
    pub fn rewrap(&self, to: &str, gk: &[u8; 32], epoch: u32, keys: &DeviceKeys, my_id: &str) -> Option<Ctl> {
        self.trusted.get(to)?;
        let members = self.current_members(my_id);
        let envelopes: Vec<Envelope> = members
            .iter()
            .filter(|m| *m != my_id)
            .filter_map(|m| wrap(gk, epoch, m, &self.trusted.get(m)?.x_pub))
            .collect();
        if !envelopes.iter().any(|e| e.to == to) {
            return None;
        }
        let body = serde_json::to_string(&Rekey { epoch_new: epoch, members, envelopes, ts: crate::model::now_ms() }).ok()?;
        Some(sign(keys, KIND_REKEY, my_id, body))
    }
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
        fn remove(&mut self, target: &str) -> (Ctl, [u8; 32], u32, Vec<String>) {
            let (id, epoch) = (self.id.clone(), self.epoch);
            self.m.remove(target, &self.keys, &id, epoch).unwrap()
        }
        fn ann(&mut self, epoch: u32, gk: &[u8; 32]) -> Ctl {
            let id = self.id.clone();
            self.m.announce(&self.keys, &id, epoch, gk)
        }
    }

    fn dev(n: u8, gk: [u8; 32]) -> Dev {
        Dev { id: to_hex(&[n; 16]), keys: DeviceKeys::from_seed(&[n; 32]), m: Membership::default(), gk, epoch: 1 }
    }

    /// Everyone announces to everyone (what happens on connect).
    fn meet(devs: &mut [Dev]) {
        let anns: Vec<Ctl> = devs.iter_mut().map(|d| d.m.announce(&d.keys, &d.id.clone(), d.epoch, &d.gk)).collect();
        for d in devs.iter_mut() {
            for a in &anns {
                d.m.handle(a, &d.keys, &d.id.clone(), d.epoch, &d.gk.clone());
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
        let (a_id, c_id) = (d[0].id.clone(), d[2].id.clone());
        let (ctl, new_gk, epoch, unreachable) = d[0].remove(&c_id);
        assert!(unreachable.is_empty());
        assert_eq!(epoch, 2);
        assert_eq!(deliver(&mut d[1], &ctl), CtlOutcome::Rekeyed { group_key: new_gk, epoch: 2 });
        assert_eq!(deliver(&mut d[2], &ctl), CtlOutcome::Removed { epoch: 2 });
        assert_eq!(d[2].gk, gk, "the removed device still has only the old key");
        // even a removed device that forges itself into the member list cannot open an envelope
        let r: Rekey = serde_json::from_str(&ctl.body).unwrap();
        for e in &r.envelopes {
            assert!(unwrap(e, 2, &c_id, &d[2].keys).is_none());
        }
    }

    /// ★ Only a trusted member's signature moves anyone to a new key.
    #[test]
    fn forged_rekey_by_nonmember_rejected() {
        let gk = [2u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk)];
        meet(&mut d);
        let mut outsider = dev(9, [9u8; 32]); // never announced with the group key
        let b_id = d[1].id.clone();
        outsider.m.trusted.insert(b_id.clone(), Peer { ed_pub: to_hex(&d[1].keys.ed_pub), x_pub: to_hex(&d[1].keys.x_pub) });
        let a_id = d[0].id.clone();
        outsider.m.trusted.insert(a_id.clone(), Peer { ed_pub: to_hex(&d[0].keys.ed_pub), x_pub: to_hex(&d[0].keys.x_pub) });
        let (forged, _, _, _) = outsider.m.remove(&a_id, &outsider.keys, &outsider.id.clone(), 1).unwrap();
        assert_eq!(deliver(&mut d[1], &forged), CtlOutcome::Nothing, "signer is not a trusted member");
        // a valid member's rekey with a tampered body fails the signature
        let (mut ctl, _, _, _) = { let mut t = Dev { id: d[0].id.clone(), keys: DeviceKeys::from_seed(&[1; 32]), m: d[0].m.clone(), gk: d[0].gk, epoch: 1 }; t.remove(&b_id) };
        ctl.body = ctl.body.replace("\"epoch_new\":2", "\"epoch_new\":3");
        assert_eq!(deliver(&mut d[1], &ctl), CtlOutcome::Nothing);
        // an announce without a valid group-key MAC is not trusted
        let mut stranger = dev(8, [8u8; 32]);
        let ann = stranger.m.announce(&stranger.keys, &stranger.id.clone(), 1, &[8u8; 32]);
        deliver(&mut d[1], &ann);
        assert!(!d[1].m.trusted.contains_key(&stranger.id));
    }

    /// Keys bound to a device_id on first sight are never replaced.
    #[test]
    fn known_device_keys_are_never_rebound() {
        let gk = [3u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk)];
        meet(&mut d);
        let before = d[0].m.trusted.get(&d[1].id).cloned();
        let impostor = DeviceKeys::from_seed(&[77u8; 32]);
        let mut m = Membership::default();
        let ann = m.announce(&impostor, &d[1].id.clone(), 1, &gk);
        deliver(&mut d[0], &ann);
        assert_eq!(d[0].m.trusted.get(&d[1].id).cloned(), before);
    }

    /// ★ The relay keeps rekeys only in memory: a member that missed the rotation is re-wrapped
    /// by any device already on the new epoch when it announces.
    #[test]
    fn rewrap_for_stale_member() {
        let gk = [4u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let (a_id, c_id) = (d[0].id.clone(), d[2].id.clone());
        let (ctl, new_gk, _, _) = d[0].remove(&c_id);
        d[0].gk = new_gk;
        d[0].epoch = 2;
        // B never saw `ctl` (relay restarted). It reconnects and announces on epoch 1.
        let b_id = d[1].id.clone();
        let ann = d[1].ann(1, &gk);
        let out = deliver(&mut d[0], &ann);
        assert_eq!(out, CtlOutcome::Rewrap { to: b_id.clone() });
        let rw = d[0].m.rewrap(&b_id, &new_gk, 2, &d[0].keys, &a_id).unwrap();
        assert_eq!(deliver(&mut d[1], &rw), CtlOutcome::Rekeyed { group_key: new_gk, epoch: 2 });
        // the removed device announcing on epoch 1 gets nothing
        let ann_c = d[2].ann(1, &gk);
        assert_eq!(deliver(&mut d[0], &ann_c), CtlOutcome::Nothing);
        let _ = ctl;
    }

    /// ★ A removed device keeps its old trust entries, so it can still sign — its rekey must
    /// still be refused (it is no longer a member), even when it would win the tie-break.
    #[test]
    fn removed_device_cannot_rotate_back_in() {
        let gk = [7u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let (a_id, c_id) = (d[0].id.clone(), d[2].id.clone());
        let (ctl, new_gk, _, _) = d[0].remove(&c_id);
        deliver(&mut d[1], &ctl);
        assert_eq!(d[1].gk, new_gk);
        let (evil, _, _, _) = d[2].remove(&a_id); // C, still on epoch 1, "removes" A -> epoch 2
        assert_eq!(deliver(&mut d[1], &evil), CtlOutcome::Nothing);
        assert_eq!(d[1].gk, new_gk);
    }

    /// Two members removing at the same time end on the same key everywhere.
    #[test]
    fn concurrent_rotations_converge() {
        let gk = [5u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk), dev(4, gk)];
        meet(&mut d);
        let ids: Vec<String> = d.iter().map(|x| x.id.clone()).collect();
        let (r1, k1, _, _) = d[0].remove(&ids[3]);
        let (r2, k2, _, _) = d[1].remove(&ids[3]);
        d[0].gk = k1;
        d[0].epoch = 2;
        d[1].gk = k2;
        d[1].epoch = 2;
        for (i, c) in [(0usize, &r2), (1, &r1), (2, &r1), (2, &r2)] {
            deliver(&mut d[i], c);
        }
        assert_eq!(d[0].gk, d[1].gk);
        assert_eq!(d[1].gk, d[2].gk);
    }

    /// A device paired after a rotation holds the current key: its announce makes it a member.
    #[test]
    fn device_paired_after_rotation_becomes_member() {
        let gk = [6u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk)];
        meet(&mut d);
        let (a_id, b_id) = (d[0].id.clone(), d[1].id.clone());
        let (_, new_gk, _, _) = d[0].remove(&b_id);
        d[0].gk = new_gk;
        d[0].epoch = 2;
        let mut fresh = dev(5, new_gk);
        fresh.epoch = 2;
        let ann = fresh.m.announce(&fresh.keys, &fresh.id.clone(), 2, &new_gk);
        deliver(&mut d[0], &ann);
        assert!(d[0].m.current_members(&a_id).contains(&fresh.id));
    }

    #[test]
    fn device_keys_are_deterministic_per_seed() {
        assert_eq!(DeviceKeys::from_seed(&[1; 32]).ed_pub, DeviceKeys::from_seed(&[1; 32]).ed_pub);
        assert_ne!(DeviceKeys::from_seed(&[1; 32]).x_pub, DeviceKeys::from_seed(&[2; 32]).x_pub);
    }

    /// ★ The relay keeps only the latest rekey per sender, so a re-wrap replaces the original
    /// rotation in its store: it must carry an envelope for EVERY member, or a second member that
    /// missed the rotation is stranded. A member already on the key ignores it (no switch).
    #[test]
    fn rewrap_carries_every_member_and_is_a_noop_for_current_ones() {
        let gk = [8u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk), dev(4, gk)];
        meet(&mut d);
        let (a_id, d_id) = (d[0].id.clone(), d[3].id.clone());
        let (_ctl, new_gk, _, _) = d[0].remove(&d_id);
        d[0].gk = new_gk;
        d[0].epoch = 2;
        // B and C both missed the rotation; only B's announce reaches A.
        let b_id = d[1].id.clone();
        let ann = d[1].ann(1, &gk);
        assert_eq!(deliver(&mut d[0], &ann), CtlOutcome::Rewrap { to: b_id.clone() });
        let rw = d[0].m.rewrap(&b_id, &new_gk, 2, &d[0].keys, &a_id).unwrap();
        assert_eq!(deliver(&mut d[1], &rw), CtlOutcome::Rekeyed { group_key: new_gk, epoch: 2 });
        assert_eq!(deliver(&mut d[2], &rw), CtlOutcome::Rekeyed { group_key: new_gk, epoch: 2 }, "C is unlocked by the same message");
        assert_eq!(deliver(&mut d[3], &rw), CtlOutcome::Removed { epoch: 2 }, "the removed device still gets nothing");
        // B is on the key now: the same message again changes nothing (no outbox-clearing switch)
        assert_eq!(deliver(&mut d[1], &rw), CtlOutcome::Nothing);
    }

    /// ★ A re-wrap of the key a device already holds never makes it switch — even when its
    /// signer would win the tie-break against the rotation's original signer. A switch clears
    /// the outbox: re-wraps arrive on every reconnect, so that would drop outgoing clips.
    #[test]
    fn rewrap_of_the_held_key_never_switches() {
        let gk = [9u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk), dev(4, gk)];
        meet(&mut d);
        // the rotator R loses the tie-break against the re-wrapper W
        let (mut r, mut w) = (0usize, 1usize);
        if tie_rank(&d[w].id) > tie_rank(&d[r].id) {
            std::mem::swap(&mut r, &mut w);
        }
        let (c, x) = (2usize, 3usize);
        let x_id = d[x].id.clone();
        let (ctl, k, _, _) = d[r].remove(&x_id);
        d[r].gk = k;
        d[r].epoch = 2;
        assert_eq!(deliver(&mut d[w], &ctl), CtlOutcome::Rekeyed { group_key: k, epoch: 2 });
        assert_eq!(deliver(&mut d[c], &ctl), CtlOutcome::Rekeyed { group_key: k, epoch: 2 });
        let (w_id, c_id) = (d[w].id.clone(), d[c].id.clone());
        let rw = d[w].m.rewrap(&c_id, &k, 2, &d[w].keys, &w_id).unwrap();
        assert_eq!(deliver(&mut d[c], &rw), CtlOutcome::Nothing, "same key, same epoch: nothing to switch");
    }
}
