//! Crypto core (spec v1.1 §2/§3):
//! - GK -> HKDF -> K_clip / K_event_id (no multi-purpose use of GK)
//! - content AEAD = XChaCha20-Poly1305 with fixed-width binary AAD
//! - event_id = HMAC(K_event_id, epoch||origin||seq)[..16]  (NO plaintext hash)
//! - pairing = SPAKE2 balanced PAKE over the short code (see `pairing.rs`); the
//!   primitives here (lp/confirm_tag/ct_eq) only build the transcript + key
//!   confirmation on top of the SPAKE2 session key.

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::Sha256;
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone)]
pub struct SubKeys {
    pub k_clip: [u8; 32],
    pub k_event_id: [u8; 32],
}

pub fn derive_subkeys(gk: &[u8; 32]) -> SubKeys {
    let hk = Hkdf::<Sha256>::new(None, gk);
    let mut k_clip = [0u8; 32];
    let mut k_event_id = [0u8; 32];
    hk.expand(b"clipsync/clip/v1", &mut k_clip).expect("hkdf clip");
    hk.expand(b"clipsync/eventid/v1", &mut k_event_id).expect("hkdf eventid");
    SubKeys { k_clip, k_event_id }
}

pub fn event_id(k_event_id: &[u8; 32], epoch: u32, origin: &[u8; 16], seq: u64) -> [u8; 16] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(k_event_id).expect("hmac key");
    mac.update(&epoch.to_be_bytes());
    mac.update(origin);
    mac.update(&seq.to_be_bytes());
    let tag = mac.finalize().into_bytes();
    let mut out = [0u8; 16];
    out.copy_from_slice(&tag[..16]);
    out
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    OsRng.fill_bytes(&mut b);
    b
}

pub fn encrypt(k_clip: &[u8; 32], nonce: &[u8; 24], aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = XChaCha20Poly1305::new(k_clip.into());
    cipher
        .encrypt(XNonce::from_slice(nonce), Payload { msg: plaintext, aad })
        .map_err(|_| "encrypt failed".to_string())
}

pub fn decrypt(k_clip: &[u8; 32], nonce: &[u8; 24], aad: &[u8], ct: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = XChaCha20Poly1305::new(k_clip.into());
    cipher
        .decrypt(XNonce::from_slice(nonce), Payload { msg: ct, aad })
        .map_err(|_| "decrypt/auth failed".to_string())
}

// ---------- pairing transcript / key-confirmation helpers ----------

/// length-prefixed append (u32 BE len || bytes) for unambiguous transcripts.
pub fn lp(buf: &mut Vec<u8>, x: &[u8]) {
    buf.extend_from_slice(&(x.len() as u32).to_be_bytes());
    buf.extend_from_slice(x);
}

/// Expand the raw SPAKE2 output into *independent* confirm + seal subkeys, each bound to the
/// full pairing transcript. Key separation: the confirm HMAC key and the AEAD key are never the
/// same value, so revealing a confirm tag cannot interact with the sealed-bundle cipher.
pub fn pair_subkeys(spake_key: &[u8], transcript: &[u8]) -> ([u8; 32], [u8; 32]) {
    let hk = Hkdf::<Sha256>::new(Some(b"clipsync-pair-v2"), spake_key);
    let (mut confirm, mut seal) = ([0u8; 32], [0u8; 32]);
    let mut info_confirm = transcript.to_vec();
    info_confirm.extend_from_slice(b"|confirm");
    let mut info_seal = transcript.to_vec();
    info_seal.extend_from_slice(b"|seal");
    hk.expand(&info_confirm, &mut confirm).expect("hkdf pair confirm key");
    hk.expand(&info_seal, &mut seal).expect("hkdf pair seal key");
    (confirm, seal)
}

pub fn confirm_tag(k_pair: &[u8; 32], label: &[u8], transcript: &[u8]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(k_pair).expect("hmac key");
    mac.update(label);
    mac.update(transcript);
    mac.finalize().into_bytes().into()
}

/// Constant-time equality (subtle) — used to compare confirm tags without a
/// timing side channel the compiler could reintroduce on a hand-rolled loop.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{aad_bytes, Hlc, MSG_TYPE_CLIP};

    #[test]
    fn subkeys_distinct_and_deterministic() {
        let gk = [7u8; 32];
        let a = derive_subkeys(&gk);
        let b = derive_subkeys(&gk);
        assert_eq!(a.k_clip, b.k_clip);
        assert_eq!(a.k_event_id, b.k_event_id);
        assert_ne!(a.k_clip, a.k_event_id, "subkeys must differ");
        assert_ne!(a.k_clip, gk, "must not equal GK");
    }

    #[test]
    fn event_id_independent_of_plaintext() {
        // The whole point of CRIT-1: event_id depends only on (epoch,origin,seq),
        // never on content -> relay gets no guessing oracle.
        let k = [3u8; 32];
        let origin = [1u8; 16];
        let id1 = event_id(&k, 1, &origin, 42);
        let id2 = event_id(&k, 1, &origin, 42);
        let id3 = event_id(&k, 1, &origin, 43);
        assert_eq!(id1, id2);
        assert_ne!(id1, id3);
    }

    #[test]
    fn aead_roundtrip_and_aad_tamper_fails() {
        let keys = derive_subkeys(&[9u8; 32]);
        let origin = [2u8; 16];
        let hlc = Hlc { wall_ms: 100, logical: 0 };
        let eid = event_id(&keys.k_event_id, 1, &origin, 5);
        let aad = aad_bytes(1, MSG_TYPE_CLIP, 1, &origin, 5, &hlc, &eid);
        let nonce = random_bytes::<24>();
        let pt = b"secret clipboard password123";
        let ct = encrypt(&keys.k_clip, &nonce, &aad, pt).unwrap();
        // correct AAD decrypts
        assert_eq!(decrypt(&keys.k_clip, &nonce, &aad, &ct).unwrap(), pt);
        // tampered AAD (relay flips seq) -> auth failure
        let bad_aad = aad_bytes(1, MSG_TYPE_CLIP, 1, &origin, 6, &hlc, &eid);
        assert!(decrypt(&keys.k_clip, &nonce, &bad_aad, &ct).is_err());
    }

    #[test]
    fn pair_subkeys_separated_transcript_bound_and_confirm_matches() {
        let spake = [5u8; 32]; // stand-in for a raw SPAKE2 output
        let mut t1 = Vec::new();
        lp(&mut t1, b"clipsync-pair-2");
        lp(&mut t1, b"msg-a");
        lp(&mut t1, b"msg-b");
        let mut t2 = t1.clone();
        lp(&mut t2, b"extra"); // a different transcript

        let (c1, s1) = pair_subkeys(&spake, &t1);
        let (c1b, s1b) = pair_subkeys(&spake, &t1);
        let (c2, _s2) = pair_subkeys(&spake, &t2);
        assert_eq!((c1, s1), (c1b, s1b), "deterministic for same inputs");
        assert_ne!(c1, s1, "confirm and seal keys must be independent");
        assert_ne!(c1, c2, "different transcript -> different confirm key");

        // confirm tags: same key+label+transcript agree in constant time; a
        // tampered transcript or the wrong role label diverges.
        let tag = confirm_tag(&c1, b"host-confirm", &t1);
        assert!(ct_eq(&tag, &confirm_tag(&c1, b"host-confirm", &t1)));
        assert!(!ct_eq(&tag, &confirm_tag(&c1, b"guest-confirm", &t1)));
        assert!(!ct_eq(&tag, &confirm_tag(&c1, b"host-confirm", &t2)));
    }
}
