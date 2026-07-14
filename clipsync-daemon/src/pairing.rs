//! Device pairing (Phase 2): short-code + relay rendezvous + SPAKE2 handshake.
//!
//! A fresh "guest" device links to an existing "host" with a short one-time code
//! `nameplate-secret`. The relay's `/pair` mailbox (keyed by `nameplate`) only shuttles
//! opaque handshake payloads; the `secret` never leaves the two devices. Both run a balanced
//! PAKE (SPAKE2) with the code's `secret` as the password, so the low-entropy code *blinds*
//! the key agreement: an active man-in-the-middle (including a malicious relay) is reduced to
//! one online guess per attempt instead of an offline brute force of the ~30-bit secret. Each
//! side derives a session key, confirms the peer derived the same one (rejects a wrong code /
//! MITM), and the host then sends its config (account / group_key / token / …) encrypted under
//! that key. The relay never sees the secret or the config. Same design as magic-wormhole.
//!
//! This module is the transport-independent core (pure functions + tests). The WS wiring to
//! the relay `/pair` endpoint lives in `pairing_ws`.

use crate::crypto;
use serde::{Deserialize, Serialize};
use spake2::{Ed25519Group, Identity, Password, Spake2};

/// The config a host transfers to a guest so it joins the same sync group.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PairBundle {
    pub relay: String,
    pub account: String,
    pub token: String,
    pub group_key: String, // 64-hex
    pub epoch: u32,
}

/// Session keys derived from the SPAKE2 output — separate keys for confirm HMAC vs bundle AEAD.
pub struct PairKeys {
    confirm: [u8; 32],
    seal: [u8; 32],
}

/// SPAKE2 identity — binds the session to the app + nameplate. Both sides call
/// `start_symmetric` with the same (password, identity); a MITM that relays into a different
/// nameplate/app derives a different key. The `secret` is the password (never in the identity).
fn pair_identity(nameplate: &str) -> Vec<u8> {
    let mut id = Vec::new();
    crypto::lp(&mut id, b"clipsync-pair-v2");
    crypto::lp(&mut id, nameplate.as_bytes());
    id
}

/// Canonical, side-independent handshake transcript — both parties build it identically
/// (SPAKE2 messages are always in host-then-guest order regardless of who we are).
fn transcript(nameplate: &str, msg_host: &[u8], msg_guest: &[u8]) -> Vec<u8> {
    let mut t = Vec::new();
    crypto::lp(&mut t, b"clipsync-pair-2");
    crypto::lp(&mut t, b"SPAKE2-Ed25519-XChaCha20");
    crypto::lp(&mut t, nameplate.as_bytes());
    crypto::lp(&mut t, msg_host);
    crypto::lp(&mut t, msg_guest);
    t
}

const LABEL_HOST: &[u8] = b"host-confirm";
const LABEL_GUEST: &[u8] = b"guest-confirm";

/// Begin the SPAKE2 exchange. Returns the move-once state (consumed by [`finish`]) and our
/// outbound message, which must be sent to the peer over the relay before we can finish.
pub fn start(nameplate: &str, secret: &str) -> (Spake2<Ed25519Group>, Vec<u8>) {
    Spake2::<Ed25519Group>::start_symmetric(
        &Password::new(secret.as_bytes()),
        &Identity::new(&pair_identity(nameplate)),
    )
}

/// Finish the exchange: consume the SPAKE2 state with the peer's message, derive the session
/// key, our confirm tag, and the canonical transcript. A wrong code yields a different SPAKE2
/// key on each side → the peer's confirm won't verify and the sealed bundle won't decrypt.
pub fn finish(
    state: Spake2<Ed25519Group>,
    is_host: bool,
    nameplate: &str,
    my_msg: &[u8],
    their_msg: &[u8],
) -> Result<(PairKeys, [u8; 32], Vec<u8>), String> {
    let spake_key = state
        .finish(their_msg)
        .map_err(|e| format!("SPAKE2 finish failed: {e:?}"))?;
    let (msg_host, msg_guest) = if is_host {
        (my_msg, their_msg)
    } else {
        (their_msg, my_msg)
    };
    let t = transcript(nameplate, msg_host, msg_guest);
    let (confirm, seal) = crypto::pair_subkeys(&spake_key, &t);
    let keys = PairKeys { confirm, seal };
    let my_label = if is_host { LABEL_HOST } else { LABEL_GUEST };
    let my_confirm = crypto::confirm_tag(&keys.confirm, my_label, &t);
    Ok((keys, my_confirm, t))
}

/// Verify the peer's confirm tag (constant-time). Proves they derived the same key = the user
/// typed the right code and there is no man-in-the-middle.
pub fn verify_peer(is_host: bool, keys: &PairKeys, transcript: &[u8], their_confirm: &[u8]) -> bool {
    let their_label = if is_host { LABEL_GUEST } else { LABEL_HOST };
    let expect = crypto::confirm_tag(&keys.confirm, their_label, transcript);
    crypto::ct_eq(&expect, their_confirm)
}

/// Host: seal the config bundle under the seal key (aad = transcript, binds it to this exact
/// handshake). Returns (nonce, ciphertext).
pub fn seal_bundle(
    keys: &PairKeys,
    transcript: &[u8],
    bundle: &PairBundle,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let pt = serde_json::to_vec(bundle).map_err(|e| e.to_string())?;
    let nonce = crypto::random_bytes::<24>();
    let ct = crypto::encrypt(&keys.seal, &nonce, transcript, &pt)?;
    Ok((nonce.to_vec(), ct))
}

/// Guest: open the sealed bundle. A wrong code → different key → AEAD auth failure.
pub fn open_bundle(
    keys: &PairKeys,
    transcript: &[u8],
    nonce: &[u8],
    ct: &[u8],
) -> Result<PairBundle, String> {
    let nonce: [u8; 24] = nonce.try_into().map_err(|_| "bad nonce".to_string())?;
    let pt = crypto::decrypt(&keys.seal, &nonce, transcript, ct)?;
    serde_json::from_slice(&pt).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_bundle() -> PairBundle {
        PairBundle {
            relay: "ws://relay/ws".into(),
            account: "me".into(),
            token: "tok".into(),
            group_key: "ab".repeat(32),
            epoch: 1,
        }
    }

    #[test]
    fn handshake_roundtrip_and_wrong_code_rejected() {
        let nameplate = "AB2CD";
        let secret = "EFG34H";

        let (host_state, msg_host) = start(nameplate, secret);
        let (guest_state, msg_guest) = start(nameplate, secret);
        let (kh, ch, th) = finish(host_state, true, nameplate, &msg_host, &msg_guest).unwrap();
        let (kg, cg, tg) = finish(guest_state, false, nameplate, &msg_guest, &msg_host).unwrap();
        assert_eq!(th, tg, "both build the identical transcript");
        // mutual key confirmation proves both sides derived the same session keys
        assert!(verify_peer(true, &kh, &th, &cg), "host verifies guest's confirm");
        assert!(verify_peer(false, &kg, &tg, &ch), "guest verifies host's confirm");

        // config round-trips host -> guest
        let bundle = sample_bundle();
        let (nonce, ct) = seal_bundle(&kh, &th, &bundle).unwrap();
        assert_eq!(open_bundle(&kg, &tg, &nonce, &ct).unwrap(), bundle);

        // wrong code -> different SPAKE2 key on each side -> confirm fails AND decrypt fails
        let (host_state2, msg_host2) = start(nameplate, secret);
        let (guest_state2, msg_guest2) = start(nameplate, "WRONG9");
        let (kh2, _ch2, th2) = finish(host_state2, true, nameplate, &msg_host2, &msg_guest2).unwrap();
        let (kg2, cg2, tg2) = finish(guest_state2, false, nameplate, &msg_guest2, &msg_host2).unwrap();
        assert!(!verify_peer(true, &kh2, &th2, &cg2), "wrong-code confirm must NOT verify");
        let (nonce2, ct2) = seal_bundle(&kh2, &th2, &bundle).unwrap();
        assert!(open_bundle(&kg2, &tg2, &nonce2, &ct2).is_err(), "wrong-code decrypt must fail");
    }
}
