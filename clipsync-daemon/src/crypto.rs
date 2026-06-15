//! Crypto core (spec v1.1 §2/§3):
//! - GK -> HKDF -> K_clip / K_event_id (no multi-purpose use of GK)
//! - content AEAD = XChaCha20-Poly1305 with fixed-width binary AAD
//! - event_id = HMAC(K_event_id, epoch||origin||seq)[..16]  (NO plaintext hash)
//! - pairing = ephemeral X25519 + pair_secret folded into the key schedule
//!   (Noise_NNpsk0-style), all-zero DH rejected, key confirmation both ways.

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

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

// ---------- pairing ----------

pub struct Ephemeral {
    secret: StaticSecret,
    pub public: [u8; 32],
}

pub fn gen_ephemeral() -> Ephemeral {
    let secret = StaticSecret::random_from_rng(OsRng);
    let public = PublicKey::from(&secret).to_bytes();
    Ephemeral { secret, public }
}

/// length-prefixed append (u32 BE len || bytes) for unambiguous transcripts.
pub fn lp(buf: &mut Vec<u8>, x: &[u8]) {
    buf.extend_from_slice(&(x.len() as u32).to_be_bytes());
    buf.extend_from_slice(x);
}

/// k_pair = HKDF-Expand(HKDF-Extract(salt=pair_secret, ikm=DH), info=transcript).
/// Rejects all-zero / low-order DH (RFC 7748).
pub fn derive_pair_key(
    pair_secret: &[u8; 32],
    mine: &Ephemeral,
    their_pub: &[u8; 32],
    transcript: &[u8],
) -> Result<[u8; 32], String> {
    let their = PublicKey::from(*their_pub);
    let shared = mine.secret.diffie_hellman(&their);
    if !shared.was_contributory() {
        return Err("all-zero/low-order DH rejected".to_string());
    }
    let (_prk, hk) = Hkdf::<Sha256>::extract(Some(pair_secret), shared.as_bytes());
    let mut k = [0u8; 32];
    hk.expand(transcript, &mut k).map_err(|_| "hkdf expand".to_string())?;
    Ok(k)
}

pub fn confirm_tag(k_pair: &[u8; 32], label: &[u8], transcript: &[u8]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(k_pair).expect("hmac key");
    mac.update(label);
    mac.update(transcript);
    mac.finalize().into_bytes().into()
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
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

    fn build_transcript(ek_a: &[u8; 32], ek_b: &[u8; 32], pair_id: &[u8]) -> Vec<u8> {
        let mut t = Vec::new();
        lp(&mut t, b"1");
        lp(&mut t, b"X25519-HKDFSHA256-XChaCha20");
        lp(&mut t, b"A");
        lp(&mut t, b"B");
        lp(&mut t, pair_id);
        lp(&mut t, ek_a);
        lp(&mut t, ek_b);
        t
    }

    #[test]
    fn pairing_both_sides_agree_and_transfer_gk() {
        let gk = [42u8; 32]; // A holds this
        let pair_secret = random_bytes::<32>(); // in QR, both sides have it
        let pair_id = b"pair-0001";

        let ek_a = gen_ephemeral();
        let ek_b = gen_ephemeral();
        let transcript = build_transcript(&ek_a.public, &ek_b.public, pair_id);

        // A derives, encrypts GK, makes confirm_A
        let k_a = derive_pair_key(&pair_secret, &ek_a, &ek_b.public, &transcript).unwrap();
        let nonce = random_bytes::<24>();
        let ct = encrypt(&k_a, &nonce, b"pair-deliver", &gk).unwrap();
        let confirm_a = confirm_tag(&k_a, b"A-confirm", &transcript);

        // B derives same key, verifies confirm_A, decrypts GK, makes confirm_B
        let k_b = derive_pair_key(&pair_secret, &ek_b, &ek_a.public, &transcript).unwrap();
        assert_eq!(k_a, k_b, "both sides derive identical pair key");
        let confirm_a_b = confirm_tag(&k_b, b"A-confirm", &transcript);
        assert!(ct_eq(&confirm_a, &confirm_a_b), "B verifies A's confirmation");
        let gk_recovered = decrypt(&k_b, &nonce, b"pair-deliver", &ct).unwrap();
        assert_eq!(gk_recovered, gk, "GK transferred securely");
    }

    #[test]
    fn pairing_wrong_pair_secret_fails() {
        let gk = [42u8; 32];
        let pair_secret = random_bytes::<32>();
        let wrong = random_bytes::<32>();
        let ek_a = gen_ephemeral();
        let ek_b = gen_ephemeral();
        let transcript = build_transcript(&ek_a.public, &ek_b.public, b"pid");

        let k_a = derive_pair_key(&pair_secret, &ek_a, &ek_b.public, &transcript).unwrap();
        let nonce = random_bytes::<24>();
        let ct = encrypt(&k_a, &nonce, b"pair-deliver", &gk).unwrap();

        // attacker/B with wrong pair_secret derives a different key
        let k_bad = derive_pair_key(&wrong, &ek_b, &ek_a.public, &transcript).unwrap();
        assert_ne!(k_a, k_bad);
        assert!(decrypt(&k_bad, &nonce, b"pair-deliver", &ct).is_err());
    }
}
