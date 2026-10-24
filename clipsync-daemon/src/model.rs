//! Wire model: ids, hex, HLC, canonical bundle, fixed-width binary AAD, frames.
//!
//! Per spec v1.1: AAD for clip-event is a STRICT fixed-width big-endian binary
//! struct (never canonical_json), bound into the AEAD so the relay cannot tamper
//! with any header field without breaking decryption.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

// ---------- hex (no extra crate) ----------

pub fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from_digit((b >> 4) as u32, 16).unwrap());
        s.push(char::from_digit((b & 0xf) as u32, 16).unwrap());
    }
    s
}

pub fn from_hex16(s: &str) -> Result<[u8; 16], String> {
    let v = from_hex(s)?;
    v.try_into().map_err(|_| "expected 16 bytes".to_string())
}

pub fn from_hex(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("odd hex length".into());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let hi = (b[i] as char).to_digit(16).ok_or("bad hex")?;
        let lo = (b[i + 1] as char).to_digit(16).ok_or("bad hex")?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Ok(out)
}

// ---------- time ----------

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------- HLC ----------

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hlc {
    pub wall_ms: u64,
    pub logical: u32,
}

impl Hlc {
    /// Total order key for LWW (tie-break with origin id at call site).
    pub fn order_key(&self) -> (u64, u32) {
        (self.wall_ms, self.logical)
    }
}

/// HLC generator that survives clock rollback (NTP jump / sleep) by never
/// letting `wall` decrease below the max ever seen.
#[derive(Debug, Clone)]
pub struct HlcState {
    last: Hlc,
    pub max_known_wall_ms: u64,
}

impl HlcState {
    pub fn new(max_known_wall_ms: u64) -> Self {
        Self {
            last: Hlc { wall_ms: 0, logical: 0 },
            max_known_wall_ms,
        }
    }

    /// Generate a new local event timestamp.
    pub fn tick(&mut self) -> Hlc {
        let phys = now_ms().max(self.max_known_wall_ms);
        let next = if phys > self.last.wall_ms {
            Hlc { wall_ms: phys, logical: 0 }
        } else {
            Hlc { wall_ms: self.last.wall_ms, logical: self.last.logical + 1 }
        };
        self.last = next;
        self.max_known_wall_ms = self.max_known_wall_ms.max(next.wall_ms);
        next
    }

    /// Merge a received remote HLC into local state (monotonic).
    pub fn merge(&mut self, remote: Hlc) {
        let phys = now_ms();
        let wall = self
            .last
            .wall_ms
            .max(remote.wall_ms)
            .max(phys)
            .max(self.max_known_wall_ms);
        let logical = if wall == self.last.wall_ms && wall == remote.wall_ms {
            self.last.logical.max(remote.logical) + 1
        } else if wall == self.last.wall_ms {
            self.last.logical + 1
        } else if wall == remote.wall_ms {
            remote.logical + 1
        } else {
            0
        };
        self.last = Hlc { wall_ms: wall, logical };
        self.max_known_wall_ms = self.max_known_wall_ms.max(wall);
    }
}

// ---------- text canonicalization ----------

/// Normalize CRLF/CR -> LF; reject embedded NUL. NO unicode normalization
/// (would alter passwords). Used before hashing/encrypting and before
/// computing the loop-guard hash.
pub fn canonicalize_text(s: &str) -> Result<String, String> {
    if s.contains('\u{0}') {
        return Err("text contains embedded NUL".into());
    }
    Ok(s.replace("\r\n", "\n").replace('\r', "\n"))
}

pub fn bundle_hash(text_lf: &str) -> String {
    bundle_hash_bytes(text_lf.as_bytes())
}

/// The 16-byte device id (hex) derived from a device label. LEGACY helper kept for
/// reference/tests — the engine's identity is now the persisted random device_uuid
/// (config.device_uuid), NOT this label hash.
pub fn device_id_hex(label: &str) -> String {
    to_hex(&blake3::hash(label.as_bytes()).as_bytes()[..16])
}

/// Content hash over raw bytes (text bytes or image bytes) — used for the
/// loop-guard / dedup regardless of content type.
pub fn bundle_hash_bytes(b: &[u8]) -> String {
    to_hex(blake3::hash(b).as_bytes())
}

/// Max decoded image size. A few-KB PNG can decode to gigabytes of raw RGBA (a
/// decompression bomb), so `MAX_IMAGE_BYTES` on the *compressed* stream is not enough —
/// we also bound the pixel count before any full decode. 64 MP ⇒ ≤256 MB decoded RGBA,
/// comfortably above any real multi-monitor high-DPI screenshot.
pub const MAX_IMAGE_PIXELS: u64 = 8192 * 8192;

/// Read ONLY the PNG header (IHDR) and report whether the image is a decodable PNG within
/// [`MAX_IMAGE_PIXELS`], WITHOUT decoding the pixels. Guards every full-decode entry point
/// (fingerprinting and the Windows CF_DIB conversion) against decompression bombs.
pub fn png_within_limits(png: &[u8]) -> bool {
    use image::ImageDecoder;
    match image::codecs::png::PngDecoder::new(std::io::Cursor::new(png)) {
        Ok(dec) => {
            let (w, h) = dec.dimensions();
            (w as u64) * (h as u64) <= MAX_IMAGE_PIXELS
        }
        Err(_) => false,
    }
}

/// Downscale a clipboard PNG to fit a `max_dim`×`max_dim` box and return it as a data URL
/// for UI list payloads. The full image never travels to the renderer in list views — a
/// 200-item history of MB-scale screenshots otherwise re-encodes + ships hundreds of MB
/// through IPC on every refresh (I-15/C1). Aspect + alpha preserved; decompression-bomb
/// guarded via png_within_limits before any full decode.
pub fn thumbnail_data_url(png: &[u8], max_dim: u32) -> Option<String> {
    if !png_within_limits(png) {
        return None;
    }
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?;
    // imageops::thumbnail STRETCHES to the exact box; compute the aspect-preserving target
    // ourselves and resize to it (a 2:1 screenshot must stay 2:1, not become a square).
    let (w, h) = (img.width().max(1), img.height().max(1));
    let scale = (max_dim as f64 / w.max(h) as f64).min(1.0);
    let (tw, th) = (
        ((w as f64 * scale).round() as u32).max(1),
        ((h as f64 * scale).round() as u32).max(1),
    );
    let thumb = image::imageops::resize(&img, tw, th, image::imageops::FilterType::Triangle);
    let mut out = Vec::new();
    thumb
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    Some(format!("data:image/png;base64,{}", STANDARD.encode(out)))
}

/// Canonical *pixel-level* fingerprint of a PNG image: BLAKE3 over a version tag,
/// width, height and the RGB planes — **alpha is deliberately ignored**.
///
/// The loop guard used to hash the raw PNG bytes, but a PNG that round-trips
/// through the Windows clipboard comes back as CF_DIB and is re-encoded to a
/// *different* byte stream (`dib_to_png`), so a byte hash of the read-back image
/// never matches the byte hash of what we wrote → the clip is misread as a fresh
/// user copy and re-broadcast → infinite image ping-pong across devices.
///
/// Hashing decoded pixels makes the fingerprint invariant to PNG/DIB re-encoding.
/// Alpha is dropped because the 32bpp `BI_RGB` DIB round-trip flattens transparency
/// (the `image` BMP decoder discards the 4th byte → alpha becomes 255), so an
/// alpha-sensitive fingerprint would still drift between platforms.
pub fn image_fp(png: &[u8]) -> Option<String> {
    if !png_within_limits(png) {
        return None; // oversized / undecodable — fall back to the byte hash (content_fp)
    }
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    if w == 0 || h == 0 {
        return None; // 0-dim is unreachable (PNG IHDR forbids it) but chunks_exact(0) panics
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"clipsync:image-content:v1\0");
    hasher.update(&w.to_be_bytes());
    hasher.update(&h.to_be_bytes());
    // Feed the RGB plane a ROW at a time instead of 3 bytes per pixel: an 8 MP screenshot
    // is ~8M `update` calls the old way, which throws away BLAKE3's SIMD block advantage on
    // a hot path (every local image copy + every remote image apply). Same byte stream
    // (R,G,B,R,G,B,… in pixel order, alpha stripped) ⇒ identical fingerprint.
    let raw = rgba.as_raw(); // tightly-packed RGBA, len = w*h*4
    let mut rgb: Vec<u8> = Vec::with_capacity(w as usize * 3);
    for row in raw.chunks_exact(w as usize * 4) {
        rgb.clear();
        for px in row.chunks_exact(4) {
            rgb.extend_from_slice(&px[..3]); // R,G,B — ignore alpha
        }
        hasher.update(&rgb);
    }
    Some(to_hex(hasher.finalize().as_bytes()))
}

// ---------- canonical bundle (plaintext, encrypted) ----------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Bundle {
    pub formats: BTreeMap<String, String>,
    pub bundle_hash: String,
    pub created_ms: u64,
}

impl Bundle {
    pub fn text(text_lf: &str, created_ms: u64) -> Self {
        let mut formats = BTreeMap::new();
        formats.insert("text/plain".to_string(), text_lf.to_string());
        Self {
            formats,
            bundle_hash: bundle_hash(text_lf),
            created_ms,
        }
    }

    /// Image clip (PNG bytes, stored base64 in the encrypted bundle).
    pub fn image_png(png: &[u8], created_ms: u64) -> Self {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        let mut formats = BTreeMap::new();
        formats.insert("image/png".to_string(), STANDARD.encode(png));
        Self {
            formats,
            bundle_hash: bundle_hash_bytes(png),
            created_ms,
        }
    }

    /// A large image sent as clip_chunk frames: the event carries only this reference, and the
    /// receiver resolves it to the bytes once every chunk is in. Older peers see an unknown
    /// format and ignore the clip (no text, no image) instead of failing on it.
    pub fn image_ref(r: &ImageRef, created_ms: u64) -> Self {
        let mut formats = BTreeMap::new();
        formats.insert(IMAGE_REF_FORMAT.to_string(), serde_json::to_string(r).unwrap_or_default());
        Self { formats, bundle_hash: r.b3.clone(), created_ms }
    }

    pub fn image_ref_of(&self) -> Option<ImageRef> {
        self.formats.get(IMAGE_REF_FORMAT).and_then(|s| serde_json::from_str(s).ok())
    }

    pub fn text_plain(&self) -> Option<&str> {
        self.formats.get("text/plain").map(|s| s.as_str())
    }

    /// RTF representation, if the bundle carries one (added on top of text/plain).
    pub fn rtf(&self) -> Option<&str> {
        self.formats.get("text/rtf").map(|s| s.as_str())
    }

    pub fn is_image(&self) -> bool {
        self.formats.contains_key("image/png")
    }

    pub fn image_png_bytes(&self) -> Option<Vec<u8>> {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        self.formats
            .get("image/png")
            .and_then(|b| STANDARD.decode(b).ok())
    }

    /// Canonical content fingerprint used by the loop guard / receiver de-dup.
    /// Images use the pixel-level [`image_fp`] (invariant to PNG/DIB re-encoding);
    /// text uses [`bundle_hash`] over the already-canonicalized (LF) text. Both are
    /// stable across a clipboard round-trip, so a clip we just applied is recognised
    /// when it bounces back and is never re-broadcast. Falls back to the byte hash
    /// only if an image fails to decode (never `None`).
    pub fn content_fp(&self) -> String {
        if let Some(png) = self.image_png_bytes() {
            if let Some(fp) = image_fp(&png) {
                return fp;
            }
        }
        self.bundle_hash.clone()
    }

    pub fn to_plaintext_bytes(&self) -> Vec<u8> {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        // Binary v1 (was serde_json): the JSON form base64s the image bytes INSIDE the
        // plaintext, and the ws frame then base64s the ciphertext again — 1.78x wire
        // inflation for image clips. Binary carries the image raw: ~1.33x. COMPAT: a
        // peer on an older build parses this as JSON, fails, and drops the clip
        // (post-auth) — roll out to all devices together.
        let mut out = Vec::with_capacity(64);
        out.push(BUNDLE_BIN_V1);
        out.extend_from_slice(&self.created_ms.to_be_bytes());
        let hash = self.bundle_hash.as_bytes();
        out.push(hash.len().min(255) as u8);
        out.extend_from_slice(&hash[..hash.len().min(255)]);
        out.push(self.formats.len().min(255) as u8);
        for (k, v) in &self.formats {
            let kb = k.as_bytes();
            out.push(kb.len().min(255) as u8);
            out.extend_from_slice(&kb[..kb.len().min(255)]);
            // binary-flag the image payload: raw PNG bytes instead of base64 text
            if k == "image/png" {
                let raw = STANDARD.decode(v).unwrap_or_default();
                out.push(BUNDLE_FMT_BINARY);
                out.extend_from_slice(&(raw.len() as u32).to_be_bytes());
                out.extend_from_slice(&raw);
            } else {
                let vb = v.as_bytes();
                out.push(0u8);
                out.extend_from_slice(&(vb.len() as u32).to_be_bytes());
                out.extend_from_slice(vb);
            }
        }
        out
    }

    pub fn from_plaintext_bytes(b: &[u8]) -> Result<Self, String> {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        if b.first() != Some(&BUNDLE_BIN_V1) {
            // legacy JSON bundle (pre-binary peers) — parse unchanged
            return serde_json::from_slice(b).map_err(|e| e.to_string());
        }
        fn take<'a>(b: &'a [u8], n: usize, p: &mut usize) -> Result<&'a [u8], String> {
            if b.len() - *p < n {
                return Err("truncated binary bundle".into());
            }
            let s = &b[*p..*p + n];
            *p += n;
            Ok(s)
        }
        let mut p = 1usize;
        let created_ms = u64::from_be_bytes(take(b, 8, &mut p)?.try_into().map_err(|_| "created_ms".to_string())?);
        let hl = take(b, 1, &mut p)?[0] as usize;
        let bundle_hash = String::from_utf8(take(b, hl, &mut p)?.to_vec()).map_err(|_| "bad bundle_hash utf8".to_string())?;
        let nfmt = take(b, 1, &mut p)?[0] as usize;
        let mut formats = BTreeMap::new();
        for _ in 0..nfmt {
            let kl = take(b, 1, &mut p)?[0] as usize;
            let key = String::from_utf8(take(b, kl, &mut p)?.to_vec()).map_err(|_| "bad fmt key utf8".to_string())?;
            let flags = take(b, 1, &mut p)?[0];
            if flags & !BUNDLE_FMT_BINARY != 0 {
                return Err("unknown fmt flags".into());
            }
            let vl = u32::from_be_bytes(take(b, 4, &mut p)?.try_into().map_err(|_| "val len".to_string())?) as usize;
            let val = take(b, vl, &mut p)?;
            let s = if flags & BUNDLE_FMT_BINARY != 0 {
                STANDARD.encode(val) // restore the base64-string shape the struct expects
            } else {
                String::from_utf8(val.to_vec()).map_err(|_| "bad fmt val utf8".to_string())?
            };
            formats.insert(key, s);
        }
        if p != b.len() {
            return Err("trailing bytes in binary bundle".into());
        }
        Ok(Self { formats, bundle_hash, created_ms })
    }
}

pub const IMAGE_REF_FORMAT: &str = "image/png-ref";

/// Where a chunked image's bytes live and how to check them once reassembled.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    pub id: String, // hex16 clip_chunk set id
    pub total: u32,
    pub len: u64,
    /// bundle_hash_bytes(png): the same hash an inline image bundle carries.
    pub b3: String,
}

/// First byte of the binary bundle plaintext (JSON bundles start with '{', no collision).
const BUNDLE_BIN_V1: u8 = 0xC1;
/// fmt entry flag: value is raw binary (base64-encoded into the struct on parse).
const BUNDLE_FMT_BINARY: u8 = 0x01;

// ---------- fixed-width binary AAD ----------

pub const MSG_TYPE_CLIP: u8 = 0x01;

/// Strict fixed-width big-endian AAD (58 bytes). Bound into the clip AEAD.
/// Layout: ver(1) type(1) epoch(4) origin(16) seq(8) hlc_wall(8) hlc_logical(4) event_id(16)
pub fn aad_bytes(
    v: u8,
    msg_type: u8,
    epoch: u32,
    origin: &[u8; 16],
    seq: u64,
    hlc: &Hlc,
    event_id: &[u8; 16],
) -> Vec<u8> {
    let mut b = Vec::with_capacity(58);
    b.push(v);
    b.push(msg_type);
    b.extend_from_slice(&epoch.to_be_bytes());
    b.extend_from_slice(origin);
    b.extend_from_slice(&seq.to_be_bytes());
    b.extend_from_slice(&hlc.wall_ms.to_be_bytes());
    b.extend_from_slice(&hlc.logical.to_be_bytes());
    b.extend_from_slice(event_id);
    b
}

// ---------- stash (deliberate temporary shared inbox) ----------

pub const MSG_TYPE_STASH: u8 = 0x02;

/// AAD for a stash item: ver(1) type(1) origin(16) id(16) = 34 bytes.
pub fn stash_aad(v: u8, origin: &[u8; 16], id: &[u8; 16]) -> Vec<u8> {
    let mut b = Vec::with_capacity(34);
    b.push(v);
    b.push(MSG_TYPE_STASH);
    b.extend_from_slice(origin);
    b.extend_from_slice(id);
    b
}

/// Encrypted stash item on the wire (relay stores & rebroadcasts this verbatim).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct StashEnvelope {
    pub v: u8,
    pub id: String,     // hex16
    pub origin: String, // hex16
    pub ts: u64,
    pub nonce: String, // b64 (24B)
    pub ct: String,    // b64 AEAD(K_clip, stash_aad, StashPlain json)
}

/// Decrypted stash payload.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct StashPlain {
    pub name: String,
    pub mime: String,
    pub data: String, // base64 file bytes
}

pub const MSG_TYPE_STASH_CHUNK: u8 = 0x03;

/// AAD for one stash chunk: ver(1) type(1) origin(16) id(16) seq(4 BE) total(4 BE)
/// = 42 bytes. Binding seq+total stops a chunk being replayed at another position
/// or spliced across items.
pub fn stash_chunk_aad(v: u8, origin: &[u8; 16], id: &[u8; 16], seq: u32, total: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(42);
    b.push(v);
    b.push(MSG_TYPE_STASH_CHUNK);
    b.extend_from_slice(origin);
    b.extend_from_slice(id);
    b.extend_from_slice(&seq.to_be_bytes());
    b.extend_from_slice(&total.to_be_bytes());
    b
}

/// One encrypted chunk of a large stash item (per-chunk AEAD). The relay forwards
/// these to other devices and stores them for snapshot; it never decrypts.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChunkEnvelope {
    pub v: u8,
    pub id: String,     // hex16, shared by all chunks of the item
    pub origin: String, // hex16
    pub seq: u32,
    pub total: u32,
    pub ts: u64,
    pub nonce: String, // b64 (24B)
    pub ct: String,    // b64 AEAD(K_clip, stash_chunk_aad, ChunkPlain json)
}

/// Decrypted chunk payload. name/mime ride on every chunk (small) so reassembly
/// needs no particular chunk to arrive first.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChunkPlain {
    pub name: String,
    pub mime: String,
    pub data: String, // base64 of this chunk's file-byte slice
}

// ---------- binary stash chunk (v2 wire, no base64) ----------
//
// The JSON `ChunkEnvelope` above base64-encodes the data TWICE (once as `data`, once
// as the whole `ct`), inflating a stash upload ~1.8x on the wire. v2 sends each chunk
// as a raw WS BINARY frame instead: a fixed routing header the relay reads + the AEAD
// ciphertext of a binary plaintext, so a file goes over the wire at ~1x. The relay only
// reads the header (id/seq/total/origin); nonce+ct stay opaque (content-confidential).

/// v2 binary stash-chunk frame version byte (frame[0]); distinguishes it from the JSON path.
pub const STASH_CHUNK_BIN_VER: u8 = 2;
/// Fixed header length: ver(1) + id(16) + seq(4) + total(4) + origin(16) + nonce(24).
pub const STASH_CHUNK_HDR_LEN: usize = 1 + 16 + 4 + 4 + 16 + 24;

/// Routing header of a binary stash-chunk frame (what the relay parses; ct is opaque).
pub struct ChunkHeader<'a> {
    pub id: [u8; 16],
    pub seq: u32,
    pub total: u32,
    pub origin: [u8; 16],
    pub nonce: [u8; 24],
    pub ct: &'a [u8],
}

/// clip_chunk frame version byte: same layout as the v2 stash chunk, but a transient chunk of a
/// large clipboard IMAGE (never a stash item). Its AAD uses [`MSG_TYPE_CLIP_CHUNK`], so a chunk
/// can't be replayed across the two kinds.
pub const CLIP_CHUNK_BIN_VER: u8 = 3;
pub const MSG_TYPE_CLIP_CHUNK: u8 = 0x04;

/// AAD for one clip chunk: same shape as [`stash_chunk_aad`] with its own type byte.
pub fn clip_chunk_aad(origin: &[u8; 16], id: &[u8; 16], seq: u32, total: u32) -> Vec<u8> {
    let mut b = stash_chunk_aad(CLIP_CHUNK_BIN_VER, origin, id, seq, total);
    b[1] = MSG_TYPE_CLIP_CHUNK;
    b
}

/// Build a v2 binary stash-chunk frame: header || nonce || ct.
pub fn build_chunk_frame(id: &[u8; 16], seq: u32, total: u32, origin: &[u8; 16], nonce: &[u8; 24], ct: &[u8]) -> Vec<u8> {
    build_chunk_frame_v(STASH_CHUNK_BIN_VER, id, seq, total, origin, nonce, ct)
}

/// [`build_chunk_frame`] with an explicit version byte (stash v2 or clip v3).
pub fn build_chunk_frame_v(ver: u8, id: &[u8; 16], seq: u32, total: u32, origin: &[u8; 16], nonce: &[u8; 24], ct: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(STASH_CHUNK_HDR_LEN + ct.len());
    f.push(ver);
    f.extend_from_slice(id);
    f.extend_from_slice(&seq.to_be_bytes());
    f.extend_from_slice(&total.to_be_bytes());
    f.extend_from_slice(origin);
    f.extend_from_slice(nonce);
    f.extend_from_slice(ct);
    f
}

/// Parse a v2 binary stash-chunk frame's header (bounds-checked). None if not a v2 frame.
pub fn parse_chunk_frame(frame: &[u8]) -> Option<ChunkHeader<'_>> {
    parse_chunk_frame_v(frame, STASH_CHUNK_BIN_VER)
}

/// [`parse_chunk_frame`] for an explicit version byte (stash v2 or clip v3).
pub fn parse_chunk_frame_v(frame: &[u8], ver: u8) -> Option<ChunkHeader<'_>> {
    if frame.len() < STASH_CHUNK_HDR_LEN || frame[0] != ver {
        return None;
    }
    Some(ChunkHeader {
        id: frame[1..17].try_into().ok()?,
        seq: u32::from_be_bytes(frame[17..21].try_into().ok()?),
        total: u32::from_be_bytes(frame[21..25].try_into().ok()?),
        origin: frame[25..41].try_into().ok()?,
        nonce: frame[41..65].try_into().ok()?,
        ct: &frame[STASH_CHUNK_HDR_LEN..],
    })
}

/// Binary chunk plaintext: name/mime length-prefixed (u16 BE), the item's created_ms (u64 BE,
/// same on every chunk — preserves the original timestamp through a snapshot replay), then the
/// RAW data (no base64). created_ms lives in the ENCRYPTED plaintext, so the relay never sees it.
pub fn build_chunk_plaintext(name: &str, mime: &str, created_ms: u64, data: &[u8]) -> Vec<u8> {
    let nb = &name.as_bytes()[..name.len().min(u16::MAX as usize)];
    let mb = &mime.as_bytes()[..mime.len().min(u16::MAX as usize)];
    let mut pt = Vec::with_capacity(4 + 8 + nb.len() + mb.len() + data.len());
    pt.extend_from_slice(&(nb.len() as u16).to_be_bytes());
    pt.extend_from_slice(nb);
    pt.extend_from_slice(&(mb.len() as u16).to_be_bytes());
    pt.extend_from_slice(mb);
    pt.extend_from_slice(&created_ms.to_be_bytes());
    pt.extend_from_slice(data);
    pt
}

/// Parse the binary chunk plaintext -> (name, mime, created_ms, data). None on malformed prefixes.
pub fn parse_chunk_plaintext(pt: &[u8]) -> Option<(String, String, u64, Vec<u8>)> {
    let mut o = 0usize;
    let nl = read_u16_len(pt, &mut o)?;
    let name = String::from_utf8_lossy(pt.get(o..o + nl)?).into_owned();
    o += nl;
    let ml = read_u16_len(pt, &mut o)?;
    let mime = String::from_utf8_lossy(pt.get(o..o + ml)?).into_owned();
    o += ml;
    let created_ms = u64::from_be_bytes(pt.get(o..o + 8)?.try_into().ok()?);
    o += 8;
    Some((name, mime, created_ms, pt.get(o..)?.to_vec()))
}

fn read_u16_len(pt: &[u8], o: &mut usize) -> Option<usize> {
    let n = u16::from_be_bytes(pt.get(*o..*o + 2)?.try_into().ok()?) as usize;
    *o += 2;
    Some(n)
}

// ---------- clip-event (wire) ----------

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClipEvent {
    pub v: u8,
    pub epoch: u32,
    pub origin: String,   // hex16
    pub seq: u64,
    pub hlc: Hlc,
    pub event_id: String, // hex16
    pub nonce: String,    // base64 (24B)
    pub ct: String,       // base64 AEAD ciphertext
}

// ---------- frames (client <-> relay) ----------

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub enum ClientMsg {
    /// First frame after connect. (P0: token in-band; spec calls for Authorization header — see README.)
    #[serde(rename = "hello")]
    Hello {
        account: String,
        device_id: String,
        label: String,
        token: String,
        epoch: u32,
        last_cursor: u64,
        /// Previous identities of THIS device, most notably the legacy blake3(label) id
        /// from before device_uuid existed. The relay accepts any of them as equivalent
        /// owner for stash add/delete — otherwise items uploaded pre-upgrade would become
        /// undeletable after the identity switch to the random UUID.
        #[serde(default)]
        prev_ids: Vec<String>,
        /// Protocol level ([`PROTO_RELIABLE`]); older relays ignore it.
        #[serde(default)]
        proto: u8,
        /// Chunk-set ids this device already holds in full: the relay skips them in its replay.
        #[serde(default)]
        have_sets: Vec<String>,
    },
    #[serde(rename = "event")]
    Event { event: ClipEvent },
    /// Ask the relay to re-send every ring event with cursor > `after` (protocol 2).
    #[serde(rename = "fetch")]
    Fetch { after: u64 },
    /// Ask the relay for every chunk it holds of one clip_chunk set (protocol 2).
    #[serde(rename = "clip_fetch")]
    ClipFetch { id: String },
    /// A signed membership message (announce / rekey), stored and forwarded by the relay.
    #[serde(rename = "ctl")]
    Ctl { ctl: crate::membership::Ctl },
    /// Re-post the current rotation statement (signed by its author, not by us): after a relay
    /// restart it re-establishes the relay's ordering state.
    #[serde(rename = "ctl_repost")]
    CtlRepost { ctl: crate::membership::Ctl },
    #[serde(rename = "stash_add")]
    StashAdd { item: StashEnvelope },
    #[serde(rename = "stash_chunk")]
    StashChunk { item: ChunkEnvelope },
    #[serde(rename = "stash_del")]
    StashDel { id: String },
    #[serde(rename = "ping")]
    Ping { t: u64 },
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub enum ServerMsg {
    #[serde(rename = "sync_begin")]
    SyncBegin {
        base_cursor: u64,
        /// Protocol-2 relays list what they support ("fetch", "clip_chunk"); empty on older ones.
        #[serde(default)]
        features: Vec<String>,
    },
    #[serde(rename = "event")]
    Event { cursor: u64, event: ClipEvent },
    #[serde(rename = "sync_complete")]
    SyncComplete {
        cursor: u64,
        /// Set by relays that replay the stash/chunk snapshot AFTER the barrier and signal its
        /// end with `replay_complete`. Absent (false) on older relays.
        #[serde(default)]
        replay_follows: bool,
    },
    /// The join-time stash/chunk replay is done and the relay is now reading our uplink.
    #[serde(rename = "replay_complete")]
    ReplayComplete,
    #[serde(rename = "ack")]
    Ack { event_id: String, cursor: u64 },
    #[serde(rename = "pong")]
    Pong {
        t: u64,
        /// The room's newest cursor (protocol-2 relays): reveals a missed LAST event.
        #[serde(default)]
        head: u64,
    },
    /// The relay no longer holds this clip_chunk set: stop waiting for it.
    #[serde(rename = "clip_gone")]
    ClipGone { id: String },
    /// The relay's clip_fetch queue is full: ask again later (not a failed attempt).
    #[serde(rename = "clip_busy")]
    ClipBusy { id: String },
    /// A fetch is answered: every ring event in (after, head] has been sent; `first` is the
    /// oldest cursor the ring still holds.
    #[serde(rename = "fetch_done")]
    FetchDone { after: u64, head: u64, first: u64 },
    /// The relay's verdict on a rotation we sent (accepted = it is now the epoch's rotation).
    #[serde(rename = "ctl_result")]
    CtlResult {
        kind: String,
        ok: bool,
        #[serde(default)]
        epoch: u32,
        #[serde(default)]
        reason: String,
    },
    /// `seq`: the relay's arrival order (replays are applied in it).
    #[serde(rename = "ctl")]
    Ctl {
        ctl: crate::membership::Ctl,
        #[serde(default)]
        seq: u64,
    },
    #[serde(rename = "error")]
    Error { message: String },
    #[serde(rename = "stash_item")]
    StashItem { item: StashEnvelope },
    #[serde(rename = "stash_removed")]
    StashRemoved { id: String },
    #[serde(rename = "stash_snapshot")]
    StashSnapshot { items: Vec<StashEnvelope> },
    #[serde(rename = "stash_chunk")]
    StashChunk { item: ChunkEnvelope },
    #[serde(rename = "stash_ack")]
    StashAck { id: String },
    #[serde(rename = "devices")]
    Devices { devices: Vec<DeviceInfo> },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DeviceInfo {
    pub device_id: String,
    pub label: String,
    pub online: bool,
    pub last_seen: i64,
    /// The device's protocol level from its latest hello (0 = older than v1.0).
    #[serde(default)]
    pub proto: u8,
}

/// Protocol level of this build: event ring + fetch + clip_chunk + have_sets.
pub const PROTO_RELIABLE: u8 = 2;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let b = [0u8, 1, 255, 16, 200, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17];
        let h = to_hex(&b);
        assert_eq!(h.len(), 32);
        assert_eq!(from_hex16(&h).unwrap(), b);
    }

    #[test]
    fn binary_chunk_frame_and_plaintext_roundtrip() {
        let id = [7u8; 16];
        let origin = [9u8; 16];
        let nonce = [3u8; 24];
        let ct = vec![0xABu8; 300];
        let frame = build_chunk_frame(&id, 5, 12, &origin, &nonce, &ct);
        assert_eq!(frame[0], STASH_CHUNK_BIN_VER);
        let h = parse_chunk_frame(&frame).expect("parse header");
        assert_eq!(h.id, id);
        assert_eq!((h.seq, h.total), (5, 12));
        assert_eq!(h.origin, origin);
        assert_eq!(h.nonce, nonce);
        assert_eq!(h.ct, &ct[..]);
        // a JSON/text frame (wrong version byte) is not mistaken for a v2 chunk
        assert!(parse_chunk_frame(b"{\"type\":\"ping\"}").is_none());
        assert!(parse_chunk_frame(&[STASH_CHUNK_BIN_VER; 10]).is_none(), "too short -> None");

        // plaintext with a non-ASCII name + empty mime + created_ms + raw binary data (NUL/0xFF)
        let data = vec![0u8, 255, 1, 254, 0, 128];
        let pt = build_chunk_plaintext("图 file.docx", "", 1_700_000_000_123, &data);
        let (name, mime, created_ms, got) = parse_chunk_plaintext(&pt).expect("parse plaintext");
        assert_eq!(name, "图 file.docx");
        assert_eq!(mime, "");
        assert_eq!(created_ms, 1_700_000_000_123);
        assert_eq!(got, data);
        // truncated plaintext -> None, never a panic
        assert!(parse_chunk_plaintext(&pt[..3]).is_none());
    }

    #[test]
    fn canonicalize_crlf() {
        assert_eq!(canonicalize_text("a\r\nb\rc").unwrap(), "a\nb\nc");
        assert!(canonicalize_text("a\u{0}b").is_err());
        // CJK preserved
        assert_eq!(canonicalize_text("你好\r\n世界").unwrap(), "你好\n世界");
    }

    #[test]
    fn aad_is_fixed_width() {
        let id = [9u8; 16];
        let origin = [1u8; 16];
        let a = aad_bytes(1, MSG_TYPE_CLIP, 1, &origin, 42, &Hlc { wall_ms: 5, logical: 0 }, &id);
        assert_eq!(a.len(), 58);
        // deterministic
        let b = aad_bytes(1, MSG_TYPE_CLIP, 1, &origin, 42, &Hlc { wall_ms: 5, logical: 0 }, &id);
        assert_eq!(a, b);
    }

    #[test]
    fn bundle_roundtrip_and_hash_stable() {
        let b = Bundle::text("hello 你好", 123);
        assert_eq!(b.text_plain(), Some("hello 你好"));
        let bytes = b.to_plaintext_bytes();
        let b2 = Bundle::from_plaintext_bytes(&bytes).unwrap();
        assert_eq!(b, b2);
        assert_eq!(b.bundle_hash, bundle_hash("hello 你好"));
    }

    #[test]
    fn image_bundle_roundtrip() {
        let png = b"\x89PNG\r\n\x1a\n fake-png-bytes \xff\x00\x10";
        let b = Bundle::image_png(png, 99);
        assert!(b.is_image());
        assert_eq!(b.text_plain(), None);
        let bytes = b.to_plaintext_bytes();
        let b2 = Bundle::from_plaintext_bytes(&bytes).unwrap();
        assert_eq!(b2.image_png_bytes().unwrap(), png);
        assert_eq!(b.bundle_hash, bundle_hash_bytes(png));
    }

    // The binary bundle is the wire-size fix: image bytes ride RAW inside the encrypted
    // payload instead of base64-in-JSON, cutting the total wire inflation from ~1.78x
    // (b64 * b64) to ~1.33x (frame b64 only) of the PNG size.
    #[test]
    fn binary_bundle_is_much_smaller_than_json_for_images() {
        let png: Vec<u8> = (0..3000u32).map(|i| (i * 31 % 251) as u8).collect();
        let b = Bundle::image_png(&png, 7);
        let bin = b.to_plaintext_bytes();
        let json = serde_json::to_vec(&b).unwrap();
        assert_eq!(bin[0], 0xC1, "binary bundle magic");
        assert!(bin.len() <= png.len() + 100, "binary ~= raw png + small header, got {}", bin.len());
        assert!(json.len() >= png.len() * 13 / 10, "json carries base64 (+33%), got {}", json.len());
        // roundtrip still exact
        let b2 = Bundle::from_plaintext_bytes(&bin).unwrap();
        assert_eq!(b2, b);
        assert_eq!(b2.image_png_bytes().unwrap(), png);
    }

    // Mixed-fleet: a legacy JSON bundle (pre-binary peer, or replayed old event) must
    // still parse; the sniff key is the first byte ('{' JSON vs 0xC1 binary).
    #[test]
    fn legacy_json_bundle_still_parses() {
        let b = Bundle::image_png(b"\x89PNG legacy", 5);
        let json = serde_json::to_vec(&b).unwrap();
        assert_eq!(json[0], b'{');
        let b2 = Bundle::from_plaintext_bytes(&json).unwrap();
        assert_eq!(b2, b);
    }

    // Malformed binary bundles fail closed, never panic.
    #[test]
    fn binary_bundle_rejects_garbage() {
        let b = Bundle::image_png(b"\x89PNG abc", 5);
        let bin = b.to_plaintext_bytes();
        // truncation at every boundary prefix must not panic
        for n in 0..bin.len() {
            assert!(Bundle::from_plaintext_bytes(&bin[..n]).is_err(), "truncated at {n} must error");
        }
        // trailing garbage
        let mut t = bin.clone();
        t.push(0);
        assert!(Bundle::from_plaintext_bytes(&t).is_err(), "trailing bytes must error");
        // unknown fmt flags
        let mut f = bin.clone();
        // layout: magic(1) created_ms(8) hashlen(1) hash fmtcount(1) keylen(1) key flags(1)...
        let hl = f[9] as usize;
        let flag_off = 10 + hl + 1 + 1 + f[10 + hl + 1] as usize;
        f[flag_off] = 0x40;
        assert!(Bundle::from_plaintext_bytes(&f).is_err(), "unknown flags must error");
    }

    #[test]
    fn hlc_monotonic_under_rollback() {
        let mut h = HlcState::new(1_000_000);
        let a = h.tick();
        assert!(a.wall_ms >= 1_000_000);
        // merge a remote that is far in the future
        h.merge(Hlc { wall_ms: 9_999_999_999, logical: 3 });
        let c = h.tick();
        assert!(c.order_key() > a.order_key());
        assert!(c.wall_ms >= 9_999_999_999);
    }

    // ---- S9: thumbnail pipeline ----

    fn test_png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(w, h, |x, y| image::Rgba([(x % 251) as u8, (y % 251) as u8, 7, 255]));
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
        out
    }

    #[test]
    fn thumbnail_data_url_downscales_and_stays_png() {
        let png = test_png(640, 320);
        let url = thumbnail_data_url(&png, 96).expect("a valid PNG must thumbnail");
        assert!(url.starts_with("data:image/png;base64,"));
        // decode the thumbnail back: it must fit the box and keep aspect
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        let raw = STANDARD.decode(url.trim_start_matches("data:image/png;base64,")).unwrap();
        let img = image::load_from_memory_with_format(&raw, image::ImageFormat::Png).unwrap().to_rgba8();
        assert_eq!((img.width(), img.height()), (96, 48), "aspect preserved within the box");
    }

    #[test]
    fn thumbnail_data_url_rejects_bombs_and_garbage() {
        // pixel-bomb: forge a small PNG's IHDR to claim 9999x9999 (> MAX_IMAGE_PIXELS) with a
        // CORRECT chunk CRC, so the refusal provably comes from the pixel-limit branch —
        // not from a CRC parse error. (No real 81MP image is ever allocated.)
        fn crc32(data: &[u8]) -> u32 {
            let mut crc: u32 = 0xFFFF_FFFF;
            for &b in data {
                crc ^= b as u32;
                for _ in 0..8 {
                    crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            !crc
        }
        let mut fake = test_png(4, 4);
        fake[16..20].copy_from_slice(&9999u32.to_be_bytes()); // IHDR width
        fake[20..24].copy_from_slice(&9999u32.to_be_bytes()); // IHDR height
        let crc = crc32(&fake[12..29]); // CRC covers "IHDR" + data
        fake[29..33].copy_from_slice(&crc.to_be_bytes());
        assert!(png_within_limits(&test_png(4, 4)), "sanity: the unpatched PNG is within limits");
        assert!(thumbnail_data_url(&fake, 96).is_none(), "an oversized IHDR must be refused at the pixel-limit branch");
        assert!(thumbnail_data_url(b"definitely not a png", 96).is_none(), "garbage must be refused");
    }
}
