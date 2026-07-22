//! WS transport for device pairing: drives the [`crate::pairing`] SPAKE2 handshake over the
//! relay's `/pair` mailbox. Host opens a mailbox (relay assigns a nameplate), shows
//! `nameplate-secret`, waits for a guest, runs the PAKE, and sends its config encrypted under
//! the derived key. Guest joins by code, runs the PAKE, decrypts the config, and returns it.
//!
//! The relay only forwards opaque `pair_msg` payloads keyed by nameplate; it never sees the
//! secret or the config. Both sides send their SPAKE2 message right after `pair_joined`, then
//! finish on the peer's message, exchange confirm tags, and finally the host seals the bundle.

use crate::crypto;
use crate::pairing::{self, PairBundle};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

const PAIR_TIMEOUT_SECS: u64 = 120;
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789"; // matches the relay's nameplate set

fn b64(b: &[u8]) -> String {
    STANDARD.encode(b)
}
fn unb64(s: &str) -> Result<Vec<u8>, String> {
    STANDARD.decode(s).map_err(|_| "bad base64".to_string())
}

/// 6-char secret half of the pairing code (~29 bits from an unambiguous alphabet). Rejection
/// sampling keeps every character uniform (no modular bias from `byte % 30`).
fn gen_secret() -> String {
    let n = CODE_ALPHABET.len();
    let limit = (256 / n * n) as u8; // largest multiple of n <= 256 (=240 for n=30); reject above
    let mut out = String::with_capacity(6);
    while out.len() < 6 {
        let b = crypto::random_bytes::<1>()[0];
        if b < limit {
            out.push(CODE_ALPHABET[b as usize % n] as char);
        }
    }
    out
}

async fn recv_frame(
    read: &mut (impl StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin),
) -> Result<Value, String> {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(PAIR_TIMEOUT_SECS), read.next())
            .await
            .map_err(|_| "配对超时".to_string())?
            .ok_or_else(|| "连接已关闭".to_string())?
            .map_err(|e| e.to_string())?;
        if let Message::Text(t) = msg {
            return serde_json::from_str(&t).map_err(|e| e.to_string());
        }
        // ignore ping/binary/etc.
    }
}

fn pair_msg(step: Value) -> Message {
    Message::Text(json!({ "type": "pair_msg", "payload": step }).to_string())
}

/// HOST side: open a mailbox, hand the `nameplate-secret` code to `on_code`, then run the
/// handshake and transfer `bundle`. Resolves Ok once the guest acknowledges receipt.
pub async fn host_link<F: FnOnce(String)>(
    pair_url: &str,
    bundle: PairBundle,
    on_code: F,
) -> Result<(), String> {
    crate::install_crypto_provider(); // rustls provider must be set before any wss connect
    let (ws, _) = tokio_tungstenite::connect_async(pair_url)
        .await
        .map_err(|e| e.to_string())?;
    let (mut write, mut read) = ws.split();
    write
        .send(Message::Text(json!({ "type": "pair_open" }).to_string()))
        .await
        .map_err(|e| e.to_string())?;

    let mut on_code = Some(on_code);
    let mut nameplate = String::new();
    let mut spake: Option<spake2::Spake2<spake2::Ed25519Group>> = None;
    let mut my_msg: Vec<u8> = Vec::new();
    let mut k: Option<pairing::PairKeys> = None;
    let mut transcript: Vec<u8> = Vec::new();

    loop {
        let v = recv_frame(&mut read).await?;
        match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
            "pair_opened" => {
                nameplate = v
                    .get("nameplate")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                if nameplate.is_empty() {
                    return Err("relay 未分配 nameplate".into());
                }
                let secret = gen_secret();
                let (st, msg) = pairing::start(&nameplate, &secret);
                spake = Some(st);
                my_msg = msg;
                if let Some(cb) = on_code.take() {
                    cb(format!("{}-{}", nameplate, secret));
                }
            }
            "pair_joined" => {
                write
                    .send(pair_msg(json!({ "step": "pake", "msg": b64(&my_msg) })))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            "pair_msg" => {
                let p = v.get("payload").cloned().unwrap_or(Value::Null);
                match p.get("step").and_then(|x| x.as_str()).unwrap_or("") {
                    "pake" => {
                        let their = unb64(p.get("msg").and_then(|x| x.as_str()).ok_or("缺 pake msg")?)?;
                        let st = spake.take().ok_or("握手顺序错")?;
                        let (kk, my_confirm, ts) =
                            pairing::finish(st, true, &nameplate, &my_msg, &their)?;
                        k = Some(kk);
                        transcript = ts;
                        write
                            .send(pair_msg(json!({ "step": "confirm", "tag": b64(&my_confirm) })))
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    "confirm" => {
                        let kk = k.as_ref().ok_or("握手顺序错")?;
                        let tag = unb64(p.get("tag").and_then(|x| x.as_str()).ok_or("缺 tag")?)?;
                        if !pairing::verify_peer(true, kk, &transcript, &tag) {
                            return Err("配对码不匹配（可能输错或存在中间人）".into());
                        }
                        let (nonce, ct) = pairing::seal_bundle(kk, &transcript, &bundle)?;
                        write
                            .send(pair_msg(json!({ "step": "config", "nonce": b64(&nonce), "ct": b64(&ct) })))
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    "done" => return Ok(()),
                    _ => {}
                }
            }
            "pair_closed" => return Err("对方已断开".into()),
            "error" => {
                return Err(v.get("message").and_then(|x| x.as_str()).unwrap_or("relay error").to_string())
            }
            _ => {}
        }
    }
}

/// GUEST side: join by `code` (nameplate-secret), run the handshake, decrypt and return the
/// host's config bundle.
pub async fn guest_link(pair_url: &str, code: &str) -> Result<PairBundle, String> {
    let (np, sec) = code
        .trim()
        .split_once('-')
        .ok_or("配对码格式应为 XXXXX-YYYYYY")?;
    let nameplate = np.trim().to_uppercase();
    let secret = sec.trim().to_uppercase();
    if nameplate.is_empty() || secret.is_empty() {
        return Err("配对码不完整".into());
    }

    crate::install_crypto_provider(); // rustls provider must be set before any wss connect
    let (ws, _) = tokio_tungstenite::connect_async(pair_url)
        .await
        .map_err(|e| e.to_string())?;
    let (mut write, mut read) = ws.split();
    write
        .send(Message::Text(json!({ "type": "pair_join", "nameplate": nameplate }).to_string()))
        .await
        .map_err(|e| e.to_string())?;

    let mut spake: Option<spake2::Spake2<spake2::Ed25519Group>> = None;
    let mut my_msg: Vec<u8> = Vec::new();
    let mut k: Option<pairing::PairKeys> = None;
    let mut transcript: Vec<u8> = Vec::new();
    let mut peer_ok = false;
    let mut joined = false;

    loop {
        let v = match recv_frame(&mut read).await {
            Ok(v) => v,
            // Relay closed the mailbox before the handshake began → the nameplate was
            // unknown / expired / already taken. Its explicit "error" frame can race the
            // close, so a transport-level drop here means the same thing; give a clear hint
            // instead of a raw "connection reset".
            Err(e) if !joined => {
                return Err(format!("配对码无效、已过期或已被占用，请让对方重新生成（{e}）"))
            }
            Err(e) => return Err(e),
        };
        match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
            "pair_joined" => {
                joined = true;
                let (st, msg) = pairing::start(&nameplate, &secret);
                spake = Some(st);
                my_msg = msg;
                write
                    .send(pair_msg(json!({ "step": "pake", "msg": b64(&my_msg) })))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            "pair_msg" => {
                let p = v.get("payload").cloned().unwrap_or(Value::Null);
                match p.get("step").and_then(|x| x.as_str()).unwrap_or("") {
                    "pake" => {
                        let their = unb64(p.get("msg").and_then(|x| x.as_str()).ok_or("缺 pake msg")?)?;
                        let st = spake.take().ok_or("握手顺序错")?;
                        let (kk, my_confirm, ts) =
                            pairing::finish(st, false, &nameplate, &my_msg, &their)?;
                        k = Some(kk);
                        transcript = ts;
                        write
                            .send(pair_msg(json!({ "step": "confirm", "tag": b64(&my_confirm) })))
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    "confirm" => {
                        let kk = k.as_ref().ok_or("握手顺序错")?;
                        let tag = unb64(p.get("tag").and_then(|x| x.as_str()).ok_or("缺 tag")?)?;
                        if !pairing::verify_peer(false, kk, &transcript, &tag) {
                            return Err("配对码不匹配（可能输错或存在中间人）".into());
                        }
                        peer_ok = true;
                    }
                    "config" => {
                        if !peer_ok {
                            return Err("未完成确认就收到配置".into());
                        }
                        let kk = k.as_ref().ok_or("握手顺序错")?;
                        let nonce = unb64(p.get("nonce").and_then(|x| x.as_str()).ok_or("缺 nonce")?)?;
                        let ct = unb64(p.get("ct").and_then(|x| x.as_str()).ok_or("缺 ct")?)?;
                        let bundle = pairing::open_bundle(kk, &transcript, &nonce, &ct)?;
                        let _ = write.send(pair_msg(json!({ "step": "done" }))).await;
                        return Ok(bundle);
                    }
                    _ => {}
                }
            }
            "pair_closed" => return Err("对方已断开".into()),
            "error" => {
                return Err(v.get("message").and_then(|x| x.as_str()).unwrap_or("relay error").to_string())
            }
            _ => {}
        }
    }
}
