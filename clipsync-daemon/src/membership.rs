//! Device keys, group membership and key rotation (v1.0).
//!
//! Before v1.0 every device held the same group_key and nothing else, so "removing" a device
//! could only hide it locally: the removed machine kept the key and could read everything.
//! Now each device has its own key pair, derived from a seed in the OS credential store:
//!   * Ed25519 signs this device's control messages (announce / rekey / rewrap);
//!   * X25519 receives the next group_key when the group rotates.
//!
//! Removing device D = a member generates a new group_key, bumps the epoch, and signs a
//! ROTATION STATEMENT: the new epoch, the member list, the cumulative set of removed devices
//! (tombstones) and a commitment to the new key. The key travels wrapped to each remaining
//! member's X25519 key — never to D.
//!
//! Rules that make this hold against a removed device that still has the old key, the relay
//! token and its signing key (review 2026-10-24):
//!   * Tombstones are cumulative and permanent: once any statement from a member says D was
//!     removed, nothing signed by D is accepted again (unless D re-pairs and proves it holds the
//!     CURRENT key, which only pairing can give it).
//!   * At the same epoch, a statement that removes the other's author wins; otherwise the lower
//!     blake3(author) wins. Every device applies the same rule, so they converge.
//!   * The key a member unwraps must match the statement's commitment, so a re-wrapper cannot
//!     substitute a key and an author cannot hand different members different keys.
//!   * A re-wrap (for a member that missed a rotation) is its own message kind that CARRIES the
//!     author's signed statement unchanged; it never changes members, author or tombstones.
//!   * Epochs may jump (a device that missed several rotations), but by at most MAX_EPOCH_JUMP.
//!
//! Trust is first-use (TOFU): a device's keys are learned from its `announce`, which must carry
//! a MAC under the CURRENT group key (only members can introduce a device) and is signed by the
//! announced key. A device_id is bound to its keys on first sight; a rebind needs that MAC too.
//!
//! Limits, stated plainly (also in the UI and docs): a removed device can still reach the relay
//! with the global token and see metadata and ciphertext lengths; it cannot read anything new.
//! A device that misses a rotation for longer than the relay keeps it (7 days) and is then fed a
//! forged statement by the removed device before any member re-wraps for it could be misled;
//! members detect it (its announce shows a foreign epoch) and it must pair again.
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
pub const KIND_REWRAP: &str = "rewrap";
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

/// A rotation statement, signed by its author.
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

/// A re-wrap: the author's statement, unchanged, plus envelopes from the re-wrapper.
#[derive(Serialize, Deserialize)]
struct Rewrap {
    stmt: Ctl,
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
}

/// Persisted next to config.json (members.json).
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct Membership {
    /// device_id -> keys, bound on first sight (a rebind needs a current-key MAC).
    pub trusted: BTreeMap<String, Peer>,
    /// The member list of the current epoch; None until the first rotation (everyone trusted is
    /// a member).
    pub members: Option<Vec<String>>,
    /// The epoch this state belongs to.
    pub epoch: u32,
    /// Author of the statement that set `epoch` (for the concurrent-rotation tie-break).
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
    /// The author's statement for the current epoch (re-sent, and carried by re-wraps).
    #[serde(default)]
    pub stmt: Option<Ctl>,
    /// This device was removed at this epoch (it must pair again).
    #[serde(default)]
    pub removed_at: Option<u32>,
    #[serde(default)]
    pub prev: Option<Box<EpochState>>,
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

/// Concurrent rotations to the same epoch: the lower blake3(author) wins, on every device.
fn tie_rank(signer: &str) -> [u8; 32] {
    *blake3::hash(signer.as_bytes()).as_bytes()
}

/// The epoch a control message is about (0 for announces): replayed messages are applied in
/// this order, so a rotation that removes D is seen before anything D signed later.
pub fn ctl_epoch(ctl: &Ctl) -> u32 {
    let body = match ctl.kind.as_str() {
        KIND_REKEY => ctl.body.clone(),
        KIND_REWRAP => match serde_json::from_str::<Rewrap>(&ctl.body) {
            Ok(r) => r.stmt.body,
            Err(_) => return u32::MAX,
        },
        _ => return 0,
    };
    serde_json::from_str::<Rekey>(&body).map(|r| r.epoch_new).unwrap_or(u32::MAX)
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

impl Membership {
    pub fn load(path: &Path) -> Self {
        load_checked(path).0
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let json = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        crate::config::write_secure(path, &json).map_err(|e| e.to_string())
    }

    /// Current members: the list from the last rotation, or everyone we trust plus ourselves.
    pub fn current_members(&self, my_id: &str) -> Vec<String> {
        let mut m = self.members.clone().unwrap_or_else(|| self.trusted.keys().cloned().collect());
        m.retain(|x| !self.removed.contains(x));
        if !m.iter().any(|x| x == my_id) {
            m.push(my_id.to_string());
        }
        m.sort();
        m.dedup();
        m
    }

    fn is_member(&self, id: &str) -> bool {
        if self.removed.contains(id) {
            return false;
        }
        match &self.members {
            Some(m) => m.iter().any(|x| x == id),
            None => self.trusted.contains_key(id),
        }
    }

    /// Was `id` a member of the epoch before the current one (for a same-epoch contest)?
    fn was_member(&self, id: &str) -> bool {
        if self.removed.contains(id) {
            return false;
        }
        match self.prev.as_ref().and_then(|p| p.members.as_ref()) {
            Some(m) => m.iter().any(|x| x == id),
            None => self.trusted.contains_key(id),
        }
    }

    fn snapshot(&self) -> EpochState {
        EpochState {
            epoch: self.epoch,
            members: self.members.clone(),
            rekey_signer: self.rekey_signer.clone(),
            commit: self.commit.clone(),
            stmt: self.stmt.clone(),
        }
    }

    /// On start: make members.json agree with the key we actually hold. Returns the epoch to
    /// write back to the config when only the config's epoch was lost; rolls back to the previous
    /// epoch when the rotation was persisted here but its key never reached the key store.
    pub fn reconcile(&mut self, gk: &[u8; 32], cfg_epoch: u32) -> Option<u32> {
        let Some(c) = self.commit.clone() else { return None };
        if key_commit(gk, cfg_epoch) == c {
            return None;
        }
        if key_commit(gk, self.epoch) == c {
            return Some(self.epoch);
        }
        if let Some(p) = self.prev.take() {
            if p.commit.as_deref().is_none_or(|pc| key_commit(gk, p.epoch) == pc) {
                tracing::warn!(epoch = self.epoch, back_to = p.epoch, "rotation was not fully persisted; rolled back");
                self.epoch = p.epoch;
                self.members = p.members;
                self.rekey_signer = p.rekey_signer;
                self.commit = p.commit;
                self.stmt = p.stmt;
                return (p.epoch != cfg_epoch).then_some(p.epoch);
            }
        }
        tracing::warn!("members.json does not match the group key; key rotation state reset");
        self.commit = None;
        self.stmt = None;
        None
    }

    /// Our own announce for this session.
    pub fn announce(&mut self, keys: &DeviceKeys, my_id: &str, epoch: u32, gk: &[u8; 32]) -> Ctl {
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
        if ctl.from == my_id {
            return CtlOutcome::Nothing;
        }
        match ctl.kind.as_str() {
            KIND_ANNOUNCE => self.handle_announce(ctl, my_id, my_epoch, gk),
            KIND_REKEY => self.handle_stmt(ctl, None, keys, my_id, my_epoch, gk),
            KIND_REWRAP => self.handle_rewrap(ctl, keys, my_id, my_epoch, gk),
            _ => CtlOutcome::Nothing,
        }
    }

    fn handle_announce(&mut self, ctl: &Ctl, my_id: &str, my_epoch: u32, gk: &[u8; 32]) -> CtlOutcome {
        let Ok(a) = serde_json::from_str::<Announce>(&ctl.body) else { return CtlOutcome::Nothing };
        if a.device_id != ctl.from || !verify(&a.ed_pub, ctl) {
            return CtlOutcome::Nothing;
        }
        // Holding the CURRENT key (only pairing can give it to a device) proves membership.
        let holds_current = a.epoch == my_epoch
            && subtle::ConstantTimeEq::ct_eq(ctl.mac.as_bytes(), ctl_mac(gk, &ctl.from, &ctl.body).as_bytes()).into();
        let peer = Peer { ed_pub: a.ed_pub.clone(), x_pub: a.x_pub.clone() };
        match self.trusted.get(&ctl.from) {
            Some(p) if *p != peer && !holds_current => {
                tracing::warn!(device = %ctl.from, "announce with different keys for a known device — ignored");
                return CtlOutcome::Nothing;
            }
            None if !holds_current => return CtlOutcome::Nothing,
            _ => {}
        }
        if holds_current {
            // New, re-keyed (a new seed) or re-paired after a removal: a current member.
            self.trusted.insert(ctl.from.clone(), peer);
            self.removed.remove(&ctl.from);
            if let Some(m) = &mut self.members {
                if !m.contains(&ctl.from) {
                    m.push(ctl.from.clone());
                }
            }
            return CtlOutcome::Nothing;
        }
        if a.epoch < my_epoch && self.is_member(&ctl.from) && self.is_member(my_id) {
            return CtlOutcome::Rewrap { to: ctl.from.clone() };
        }
        CtlOutcome::Nothing
    }

    fn handle_rewrap(&mut self, ctl: &Ctl, keys: &DeviceKeys, my_id: &str, my_epoch: u32, gk: &[u8; 32]) -> CtlOutcome {
        let Some(w) = self.trusted.get(&ctl.from) else { return CtlOutcome::UnknownSigner };
        if !verify(&w.ed_pub.clone(), ctl) || self.removed.contains(&ctl.from) {
            return CtlOutcome::Nothing;
        }
        let Ok(rw) = serde_json::from_str::<Rewrap>(&ctl.body) else { return CtlOutcome::Nothing };
        if rw.stmt.kind != KIND_REKEY {
            return CtlOutcome::Nothing;
        }
        // The re-wrapper must be a member of the statement it re-wraps.
        let Ok(r) = serde_json::from_str::<Rekey>(&rw.stmt.body) else { return CtlOutcome::Nothing };
        if !r.members.iter().any(|m| *m == ctl.from) {
            return CtlOutcome::Nothing;
        }
        self.handle_stmt(&rw.stmt, Some(&rw.envelopes), keys, my_id, my_epoch, gk)
    }

    /// A rotation statement (from a rekey, or carried by a re-wrap with its own envelopes).
    fn handle_stmt(&mut self, stmt: &Ctl, extra: Option<&[Envelope]>, keys: &DeviceKeys, my_id: &str, my_epoch: u32, gk: &[u8; 32]) -> CtlOutcome {
        let author = stmt.from.clone();
        if author == my_id {
            return CtlOutcome::Nothing;
        }
        let Some(a) = self.trusted.get(&author) else { return CtlOutcome::UnknownSigner };
        if !verify(&a.ed_pub.clone(), stmt) || self.removed.contains(&author) {
            return CtlOutcome::Nothing;
        }
        let Ok(r) = serde_json::from_str::<Rekey>(&stmt.body) else { return CtlOutcome::Nothing };
        if r.epoch_new > my_epoch.saturating_add(MAX_EPOCH_JUMP) || r.commit.is_empty() {
            return CtlOutcome::Nothing;
        }
        let newer = r.epoch_new > my_epoch;
        let same = r.epoch_new == my_epoch;
        if !newer && !same {
            return CtlOutcome::Nothing;
        }
        if newer && !self.is_member(&author) {
            return CtlOutcome::Nothing;
        }
        let mut wins = true;
        if same {
            if self.commit.as_deref() == Some(r.commit.as_str()) || key_commit(gk, my_epoch) == r.commit {
                return CtlOutcome::Nothing; // the key we already hold
            }
            if !self.was_member(&author) {
                return CtlOutcome::Nothing;
            }
            let cur = self.rekey_signer.clone();
            let cur_removed: Vec<String> = self
                .stmt
                .as_ref()
                .and_then(|s| serde_json::from_str::<Rekey>(&s.body).ok())
                .map(|x| x.removed)
                .unwrap_or_default();
            // It removing OUR author wins outright (ours removing ITS author was rejected above:
            // that author is tombstoned); otherwise the lower blake3(author) wins.
            wins = match &cur {
                Some(_) if cur_removed.contains(&author) => false,
                Some(c) if r.removed.contains(c) => true,
                Some(c) => tie_rank(&author) < tie_rank(c),
                None => true, // our key came from pairing, with no statement to compare
            };
        }
        // A valid statement from a member — winner or same-epoch loser: its removals hold. (A
        // removed device's statement never gets here: its author is tombstoned by the rotation
        // that removed it, which the relay's arrival order puts first.)
        for x in &r.removed {
            if x != my_id {
                self.removed.insert(x.clone());
            }
        }
        if !wins {
            return CtlOutcome::Nothing;
        }
        if !r.members.iter().any(|m| m == my_id) || r.removed.iter().any(|m| m == my_id) {
            if newer {
                self.removed_at = Some(r.epoch_new);
                return CtlOutcome::Removed { epoch: r.epoch_new };
            }
            return CtlOutcome::Nothing;
        }
        let envs: Vec<&Envelope> = r.envelopes.iter().chain(extra.unwrap_or(&[]).iter()).filter(|e| e.to == my_id).collect();
        let Some(new_gk) = envs.iter().find_map(|e| unwrap(e, r.epoch_new, my_id, keys)) else {
            return CtlOutcome::Nothing; // not wrapped for us (a re-wrap for someone else)
        };
        if key_commit(&new_gk, r.epoch_new) != r.commit {
            tracing::warn!(author = %author, "rotation key does not match its commitment — rejected");
            return CtlOutcome::Nothing;
        }
        self.prev = Some(Box::new(EpochState { epoch: my_epoch, ..self.snapshot() }));
        self.members = Some(r.members.into_iter().filter(|m| !self.removed.contains(m)).collect());
        self.epoch = r.epoch_new;
        self.rekey_signer = Some(author);
        self.commit = Some(r.commit);
        self.stmt = Some(stmt.clone());
        self.removed_at = None;
        CtlOutcome::Rekeyed { group_key: new_gk, epoch: r.epoch_new }
    }

    /// Remove `target`: a new group key for every other member. Returns the signed statement, the
    /// new key, its epoch, and the members it could NOT be wrapped for (no known key: a device
    /// still on a pre-v1.0 build) — those lose access too and must pair again. A target that
    /// never announced (a lost pre-v1.0 device) is removed all the same: it still holds the key.
    /// `self` is updated; the caller persists it, then the key, then switches.
    pub fn remove(&mut self, target: &str, keys: &DeviceKeys, my_id: &str, my_epoch: u32) -> Result<(Ctl, [u8; 32], u32, Vec<String>), String> {
        if target == my_id {
            return Err("不能移除本机".into());
        }
        if self.removed_at.is_some() {
            return Err("本机已被移出同步组，需要重新配对".into());
        }
        let epoch = my_epoch.checked_add(1).ok_or("epoch overflow")?;
        let gk = crypto::random_bytes::<32>();
        let mut removed = self.removed.clone();
        removed.insert(target.to_string());
        let remaining: Vec<String> = self.current_members(my_id).into_iter().filter(|m| m != target).collect();
        let mut envelopes = Vec::new();
        let mut unreachable = Vec::new();
        for m in remaining.iter().filter(|m| *m != my_id) {
            match self.trusted.get(m).and_then(|p| wrap(&gk, epoch, m, &p.x_pub)) {
                Some(e) => envelopes.push(e),
                None => unreachable.push(m.clone()),
            }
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
        self.prev = Some(Box::new(EpochState { epoch: my_epoch, ..self.snapshot() }));
        self.removed = removed;
        self.members = Some(remaining);
        self.epoch = epoch;
        self.rekey_signer = Some(my_id.into());
        self.commit = Some(commit);
        self.stmt = Some(ctl.clone());
        Ok((ctl, gk, epoch, unreachable))
    }

    /// A tombstoned device that the current key was still wrapped for (a concurrent rotation that
    /// lost the tie-break had removed it): the current author must rotate again.
    pub fn tombstoned_member(&self) -> Option<String> {
        self.members.as_ref()?.iter().find(|m| self.removed.contains(*m)).cloned()
    }

    /// Re-send the current epoch's statement with our own envelopes, for one member (`to`) that
    /// is still on an older epoch. ★ Envelopes for EVERY current member, not just `to`: the relay
    /// keeps only the latest re-wrap per sender. The author's statement rides along unchanged,
    /// so the re-wrap cannot alter members, author or tombstones.
    pub fn rewrap(&self, to: &str, gk: &[u8; 32], epoch: u32, keys: &DeviceKeys, my_id: &str) -> Option<Ctl> {
        self.trusted.get(to)?;
        let stmt = self.stmt.clone()?;
        if self.epoch != epoch || self.commit.as_deref() != Some(key_commit(gk, epoch).as_str()) {
            return None;
        }
        let envelopes: Vec<Envelope> = self
            .current_members(my_id)
            .iter()
            .filter(|m| *m != my_id)
            .filter_map(|m| wrap(gk, epoch, m, &self.trusted.get(m)?.x_pub))
            .collect();
        if !envelopes.iter().any(|e| e.to == to) {
            return None;
        }
        let body = serde_json::to_string(&Rewrap { stmt, envelopes, ts: crate::model::now_ms() }).ok()?;
        Some(sign(keys, KIND_REWRAP, my_id, body))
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
        assert_eq!(deliver(&mut d[1], &forged), CtlOutcome::UnknownSigner, "signer is not a trusted member: held, not applied");
        assert_eq!(d[1].epoch, 1);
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

    /// Keys bound to a device_id are replaced only by an announce that proves the CURRENT group
    /// key (a device that re-paired with a new seed). Anyone holding only an old key — a removed
    /// device — cannot rebind.
    #[test]
    fn known_device_keys_rebind_only_with_the_current_key() {
        let gk = [3u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let c_id = d[2].id.clone();
        let (ctl, new_gk, _, _) = d[0].remove(&c_id);
        d[0].gk = new_gk;
        d[0].epoch = 2;
        let before = d[0].m.trusted.get(&d[1].id).cloned();
        let impostor = DeviceKeys::from_seed(&[77u8; 32]);
        let ann_old = Membership::default().announce(&impostor, &d[1].id.clone(), 1, &gk);
        deliver(&mut d[0], &ann_old);
        assert_eq!(d[0].m.trusted.get(&d[1].id).cloned(), before, "an old key cannot rebind");
        let ann_cur = Membership::default().announce(&impostor, &d[1].id.clone(), 2, &new_gk);
        deliver(&mut d[0], &ann_cur);
        assert_eq!(d[0].m.trusted.get(&d[1].id).map(|p| p.ed_pub.clone()), Some(to_hex(&impostor.ed_pub)));
        let _ = ctl;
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

    // ---- review 2026-10-24, round B ----

    /// ★ The critical one: a removed device D still has the old key, the relay token and its
    /// signing key. A device B that missed the rotation gets A's rotation and then D's forged one
    /// (the relay's arrival order: D can only react after being removed). B must stay on A's key.
    #[test]
    fn removed_devices_forged_rotation_is_rejected_by_a_stale_member() {
        let gk = [30u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk), dev(4, gk)];
        meet(&mut d);
        let (a_id, x_id) = (d[0].id.clone(), d[3].id.clone());
        let (s_a, k_a, _, _) = d[0].remove(&x_id);
        // D forges: same epoch removing A, and a higher epoch too
        let (s_d2, _, _, _) = d[3].remove(&a_id);
        let s_d3 = { let x = &mut d[3]; x.m.remove(&a_id, &x.keys, &x_id.clone(), 2).unwrap().0 };
        assert_eq!(deliver(&mut d[1], &s_a), CtlOutcome::Rekeyed { group_key: k_a, epoch: 2 });
        assert_eq!(deliver(&mut d[1], &s_d2), CtlOutcome::Nothing, "same-epoch forgery by the removed device");
        assert_eq!(deliver(&mut d[1], &s_d3), CtlOutcome::Nothing, "higher-epoch forgery by the removed device");
        assert_eq!(d[1].gk, k_a);
        assert!(d[1].m.removed.contains(&x_id));
        assert!(!d[1].m.removed.contains(&a_id), "the removed device's statement must not tombstone a real member");
        assert!(d[1].m.current_members(&d[1].id.clone()).contains(&a_id));
    }

    /// ★ Two members rotate at the same epoch, each removing someone. Every device ends on the
    /// same key whatever order it sees them in, and both removals hold (the winner's author
    /// re-rotates if its key still covered the loser's removed device).
    #[test]
    fn concurrent_rotations_converge_and_keep_both_removals() {
        let gk = [31u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk), dev(4, gk), dev(5, gk), dev(6, gk)];
        meet(&mut d);
        let (x_id, y_id) = (d[3].id.clone(), d[4].id.clone());
        let (s_a, k_a, _, _) = d[0].remove(&x_id);
        let (s_c, k_c, _, _) = d[2].remove(&y_id);
        d[0].gk = k_a;
        d[0].epoch = 2;
        d[2].gk = k_c;
        d[2].epoch = 2;
        let mut b = Dev { id: d[1].id.clone(), keys: DeviceKeys::from_seed(&[2; 32]), m: d[1].m.clone(), gk, epoch: 1 };
        let mut e = Dev { id: d[5].id.clone(), keys: DeviceKeys::from_seed(&[6; 32]), m: d[5].m.clone(), gk, epoch: 1 };
        deliver(&mut b, &s_a);
        deliver(&mut b, &s_c);
        deliver(&mut e, &s_c);
        deliver(&mut e, &s_a);
        assert_eq!(b.gk, e.gk, "same key regardless of order");
        assert!(b.gk == k_a || b.gk == k_c);
        for dv in [&b, &e] {
            assert!(dv.m.removed.contains(&x_id) && dv.m.removed.contains(&y_id), "both removals hold");
        }
        // the two authors agree too, and the winner sees it must rotate again
        deliver(&mut d[0], &s_c);
        deliver(&mut d[2], &s_a);
        assert_eq!(d[0].gk, d[2].gk);
        let winner = if b.gk == k_a { &d[0] } else { &d[2] };
        assert!(winner.m.tombstoned_member().is_some(), "the winning key still covers the loser's removed device");
    }

    /// ★ The key a member unwraps must match the statement's commitment.
    #[test]
    fn key_not_matching_the_commitment_is_rejected() {
        let gk = [32u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk)];
        meet(&mut d);
        let (k1, k2) = ([41u8; 32], [42u8; 32]);
        let b_id = d[1].id.clone();
        let env = wrap(&k2, 2, &b_id, &d[0].m.trusted[&b_id].x_pub).unwrap();
        let body = serde_json::to_string(&Rekey { epoch_new: 2, members: vec![d[0].id.clone(), b_id.clone()], removed: vec![], commit: key_commit(&k1, 2), envelopes: vec![env], ts: 1 }).unwrap();
        let ctl = sign(&d[0].keys, KIND_REKEY, &d[0].id.clone(), body);
        assert_eq!(deliver(&mut d[1], &ctl), CtlOutcome::Nothing);
        assert_eq!(d[1].epoch, 1);
    }

    /// Epochs may jump (a device missed rotations), but not arbitrarily far.
    #[test]
    fn epoch_jump_is_bounded() {
        let gk = [33u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk)];
        meet(&mut d);
        let aid = d[0].id.clone();
        let a = &d[0];
        let far = 1 + MAX_EPOCH_JUMP;
        let (ok_ctl, _, _, _) = a.m.clone().remove("00000000000000000000000000000000", &a.keys, &aid, far - 1).unwrap();
        let (bad_ctl, _, _, _) = a.m.clone().remove("00000000000000000000000000000000", &a.keys, &aid, far).unwrap();
        assert_eq!(deliver(&mut d[1], &bad_ctl), CtlOutcome::Nothing);
        assert!(matches!(deliver(&mut d[1], &ok_ctl), CtlOutcome::Rekeyed { .. }));
        assert!(d[0].m.clone().remove("x", &d[0].keys, &aid, u32::MAX).is_err(), "no overflow");
    }

    /// A removed device remembers it (persisted), refuses to rotate, and a device that re-pairs
    /// (it then holds the current key) is a member again.
    #[test]
    fn removed_marker_persists_and_repair_readmits() {
        let gk = [34u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let c_id = d[2].id.clone();
        let (s, k, _, _) = d[0].remove(&c_id);
        d[0].gk = k;
        d[0].epoch = 2;
        assert_eq!(deliver(&mut d[2], &s), CtlOutcome::Removed { epoch: 2 });
        assert_eq!(d[2].m.removed_at, Some(2));
        let b_id = d[1].id.clone();
        let (cx, cid) = (&mut d[2], c_id.clone());
        assert!(cx.m.remove(&b_id, &cx.keys, &cid, 1).is_err(), "a removed device cannot rotate");
        // re-paired: C now holds k at epoch 2 and announces with it
        let ann = { let c = &mut d[2]; c.m.announce(&c.keys, &c_id, 2, &k) };
        deliver(&mut d[0], &ann);
        assert!(!d[0].m.removed.contains(&c_id) && d[0].m.current_members(&d[0].id.clone()).contains(&c_id));
    }

    /// ★ A rotation persisted in members.json whose key never reached the key store (a crash
    /// between the two writes) rolls back; one whose config epoch was lost gets it back.
    #[test]
    fn reconcile_repairs_a_half_persisted_rotation() {
        let gk = [35u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let c_id = d[2].id.clone();
        let (_s, k, _, _) = d[0].remove(&c_id);
        // the key reached the store, the epoch did not
        let mut m = d[0].m.clone();
        assert_eq!(m.reconcile(&k, 1), Some(2));
        // the key never reached the store: back to epoch 1
        let mut m = d[0].m.clone();
        assert_eq!(m.reconcile(&gk, 1), None);
        assert_eq!(m.epoch, 1);
        assert!(m.members.as_ref().is_none_or(|v| v.contains(&c_id)));
        // consistent: untouched
        let mut m = d[0].m.clone();
        assert_eq!(m.reconcile(&k, 2), None);
        assert_eq!(m.epoch, 2);
    }

    /// A re-wrapper that is not a member of the statement it carries is ignored.
    #[test]
    fn rewrap_by_a_non_member_of_the_statement_is_ignored() {
        let gk = [36u8; 32];
        let mut d = vec![dev(1, gk), dev(2, gk), dev(3, gk)];
        meet(&mut d);
        let c_id = d[2].id.clone();
        let (s, k, _, _) = d[0].remove(&c_id);
        // C (removed, not in the statement's members) wraps a statement it saw
        let env = wrap(&k, 2, &d[1].id.clone(), &d[2].m.trusted[&d[1].id].x_pub).unwrap();
        let body = serde_json::to_string(&Rewrap { stmt: s, envelopes: vec![env], ts: 1 }).unwrap();
        let rw = sign(&d[2].keys, KIND_REWRAP, &c_id, body);
        assert_eq!(deliver(&mut d[1], &rw), CtlOutcome::Nothing);
    }
}
