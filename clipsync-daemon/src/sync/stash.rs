use super::*;
use crate::crypto::{self};
use crate::model::*;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use std::sync::{Arc, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

/// The maximum pending stash_del tombstones. Deletes are user-driven, so 64 is generous;
/// the tick drains them as soon as the relay is reachable.
pub(super) const MAX_PENDING_STASH_DEL: usize = 64;

/// Register a stash_del tombstone and try an immediate send. The tombstone is the source
/// of truth — it is ONLY retired by the relay's stash_removed echo, never by enqueue. On
/// overflow the NEW delete is REFUSED entirely (no tombstone, no frame): the caller must
/// keep the item locally (the relay still holds it and the user can retry) rather than
/// silently hiding it. Returns the writer outcome so the caller honors the three-state
/// contract (Full → stall check, Closed → reconnect).
pub(super) fn enqueue_stash_del(
    st: &mut State,
    tx: &tokio::sync::mpsc::Sender<Message>,
    id: String,
) -> WriterSend {
    if st.pending_stash_del.len() >= MAX_PENDING_STASH_DEL {
        warn!("pending stash_del queue full ({MAX_PENDING_STASH_DEL}): delete of {id} refused — re-delete after the relay catches up");
        return WriterSend::Refused;
    }
    st.pending_stash_del.push_back((id.clone(), 0));
    match serde_json::to_string(&ClientMsg::StashDel { id }) {
        Ok(f) => writer_try_send(tx, Message::Text(f), &mut st.writer_stalled_since),
        Err(_) => WriterSend::Ok, // serialization of a plain id cannot fail; nothing to send
    }
}

/// A pending stash_del tombstone is retired by the relay's stash_removed ECHO (the only
/// delivery confirmation); after this many resend attempts we stop retrying (the delete
/// may resurrect once on the next replay — logged, user can re-delete).
pub(super) const MAX_DEL_ATTEMPTS: u8 = 10;

/// Upload state of a stash item, surfaced to the UI. A stash send is async +
/// bandwidth-bound; without this the user can't tell whether the upload worked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StashStatus {
    Synced,
    Uploading,
    Failed,
}

/// A deliberately-stashed file/image (the shared temporary inbox).
#[derive(Clone)]
pub struct StashEntry {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
    pub origin: String,
    pub ts_ms: u64,
    pub status: StashStatus,
}

/// Reassembly buffer for an inbound chunked stash item (protocol-v2). Holds the
/// per-chunk plaintext until every chunk has arrived, then concatenated -> StashEntry.
pub(super) struct ChunkAccum {
    pub(super) total: u32,
    pub(super) name: String,
    pub(super) mime: String,
    pub(super) ts_ms: u64,   // the item's created timestamp (survives snapshot replay)
    pub(super) last_ms: u64, // last chunk arrival — TTL evicts on INACTIVITY so a slow upload survives
    pub(super) parts: Vec<Option<Vec<u8>>>,
    pub(super) have: u32,
}

pub type Stash = Arc<Mutex<Vec<StashEntry>>>;


pub(super) fn put_stash(stash: &Option<Stash>, entry: StashEntry) {
    if let Some(s) = stash {
        if let Ok(mut v) = s.lock() {
            if let Some(e) = v.iter_mut().find(|e| e.id == entry.id) {
                // Already present — typically our own optimistic item echoed back by
                // the relay. Mark it confirmed so the UI flips "上传中" -> "已同步".
                e.status = StashStatus::Synced;
            } else {
                v.push(entry);
            }
        }
    }
    ui_changed().notify_one();
}

/// Drop every trace of a chunk set that has been deleted — the partial reassembly, the repair
/// budget AND the completed-id memory. The last one matters: a peer's item deleted here is
/// removed locally but the relay refuses a non-owner delete and replays it on the next
/// reconnect, and the documented behaviour is that it comes back. Remembering it as completed
/// would have hidden it for the rest of this process's life (review finding #3).
pub(super) fn forget_chunk_set(st: &mut State, id: &str) {
    st.incoming_chunks.remove(id);
    st.chunk_repairs.remove(id);
    st.completed_chunk_ids.remove(id);
}

/// True if the local stash already holds this id fully (Synced) — nothing to reassemble.
pub(super) fn stash_holds_synced(stash: &Option<Stash>, id: &str) -> bool {
    stash.as_ref().is_some_and(|s| {
        s.lock().map(|v| v.iter().any(|e| e.id == id && e.status == StashStatus::Synced)).unwrap_or(false)
    })
}

/// Update the upload status of a local stash item by id (no-op if absent).
pub(super) fn set_stash_status(stash: &Option<Stash>, id: &str, status: StashStatus) {
    if let Some(s) = stash {
        if let Ok(mut v) = s.lock() {
            if let Some(e) = v.iter_mut().find(|e| e.id == id) {
                e.status = status;
            }
        }
    }
    ui_changed().notify_one();
}

/// Mark an item Failed ONLY if it is still Uploading, in a single lock so a concurrent
/// stash_ack (Synced) can't be clobbered by a check-then-set race (upload-timeout TOCTOU).
pub(super) fn fail_if_uploading(stash: &Option<Stash>, id: &str) {
    if let Some(s) = stash {
        if let Ok(mut v) = s.lock() {
            if let Some(e) = v.iter_mut().find(|e| e.id == id) {
                if e.status == StashStatus::Uploading {
                    e.status = StashStatus::Failed;
                }
            }
        }
    }
    ui_changed().notify_one();
}

pub(super) fn remove_stash(stash: &Option<Stash>, id: &str) {
    if let Some(s) = stash {
        if let Ok(mut v) = s.lock() {
            v.retain(|e| e.id != id);
        }
    }
    ui_changed().notify_one();
}

/// Build one encrypted stash chunk as a v2 BINARY WS frame (raw bytes, no base64 -> ~1x wire vs
/// the old JSON path's ~1.8x). Standalone (no &State) so it runs in the detached chunker task;
/// name/mime ride every chunk so reassembly needs no particular chunk to arrive first.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_stash_chunk(
    device_id: &[u8; 16],
    k_clip: &[u8; 32],
    id: &[u8; 16],
    seq: u32,
    total: u32,
    name: &str,
    mime: &str,
    created_ms: u64,
    slice: &[u8],
) -> Option<Vec<u8>> {
    let aad = stash_chunk_aad(STASH_CHUNK_BIN_VER, device_id, id, seq, total);
    let pt = build_chunk_plaintext(name, mime, created_ms, slice);
    let nonce = crypto::random_bytes::<24>();
    let ct = crypto::encrypt(k_clip, &nonce, &aad, &pt).ok()?;
    Some(build_chunk_frame(id, seq, total, device_id, &nonce, &ct))
}

/// Buffer one decrypted chunk; on the final chunk, reassemble -> StashEntry(Synced). Shared by
/// the binary (v2) and legacy-JSON receive paths. ts is the receiver's clock (no wire ts in v2).
/// TTL for a partial reassembly buffer — evict abandoned uploads (uploader died, or a chunk was
/// dropped and never resent) so their plaintext doesn't sit in memory forever.
pub(super) const INCOMING_CHUNK_TTL_MS: u64 = 5 * 60 * 1000;

/// Mirror of clipsync-relay/main.go `chunkSetCompleteTTLMs`: how long the relay keeps a COMPLETE
/// chunk set — and replays it to every device on every (re)join. Duplicated because it lives in
/// another language; `completed_chunk_memory_outlives_the_relay_replay_window` reads main.go and
/// fails if the two drift.
pub(super) const RELAY_CHUNK_SET_COMPLETE_TTL_MS: u64 = 24 * 60 * 60 * 1000;

/// How long this process remembers a chunk-set id it has fully reassembled, and ignores every
/// further replay of it. ★ Must outlive the relay's retention: forget an id while the relay still
/// replays it and the phantom-accumulator loop is back (docs/review_sync_health_20260923.md,
/// problem 1 — 281 reconnects in 4.25h, one 233-chunk item reassembled 84 times, ~11.8GB). The
/// extra hour absorbs clock skew between this machine and the relay host.
pub(super) const COMPLETED_CHUNK_ID_TTL_MS: u64 = RELAY_CHUNK_SET_COMPLETE_TTL_MS + 60 * 60 * 1000;

/// A partial inbound chunk set that has been quiet this long is presumed to be missing chunks
/// the relay already dropped, and we reconnect to have them replayed.
///
/// The relay forwards live chunks NON-blockingly (`deliverLossyBin`) so one slow device can't
/// pace everyone's upload: when a burst outruns the 64-frame conn queue, chunks are dropped by
/// design and the relay's contract is "the consumer catches up on (re)connect", where replay is
/// backpressured and reliable. Nothing ever triggered that reconnect, so the repair path was
/// dead code and a big item simply never arrived at an already-connected device — the receiver
/// sat on a partial set forever. This closes the loop. It only shows up on large items because
/// a set has to exceed the queue to lose anything (100 MiB = 400 frames vs a 64-frame queue).
pub(super) const CHUNK_REPAIR_STALL_MS: u64 = 20 * 1000;

/// Consecutive FRUITLESS reconnect-to-repair cycles allowed per chunk-set id (after that the set
/// arrives on a later natural reconnect, or ages out via INCOMING_CHUNK_TTL_MS). Prevents a
/// reconnect loop against a set the relay can't complete — e.g. the uploader died mid-item, so
/// the missing chunks do not exist anywhere. Counted per id in `State::chunk_repairs`; a repair
/// that brought new chunks resets the count.
pub(super) const MAX_CHUNK_REPAIRS: u32 = 3;

/// True iff some partial reassembly has stalled long enough to be worth a repair reconnect.
/// Charges the attempt to every set it applies to, so one reconnect repairs them all together
/// and the bound is per set, not per reconnect.
pub(super) fn take_chunk_repair(st: &mut State, now: u64) -> Option<(String, u32, u32)> {
    // A set already held in full is never worth a reconnect, whatever partial copy lingers.
    let done = &st.completed_chunk_ids;
    st.incoming_chunks.retain(|id, _| !done.contains_key(id));
    let mut victim = None;
    for (id, a) in st.incoming_chunks.iter_mut() {
        if a.have >= a.total || now.saturating_sub(a.last_ms) <= CHUNK_REPAIR_STALL_MS {
            continue;
        }
        let spent = st.chunk_repairs.entry(id.clone()).or_insert((0, now, 0));
        if a.have > spent.2 {
            spent.0 = 0; // the last repair brought chunks: it is working, not looping
        }
        if spent.0 >= MAX_CHUNK_REPAIRS {
            continue;
        }
        spent.0 += 1;
        spent.1 = now;
        spent.2 = a.have;
        a.last_ms = now; // the replay restarts the clock; don't re-fire on the next tick
        if victim.is_none() {
            victim = Some((id.clone(), a.have, a.total));
        }
    }
    victim
}

#[allow(clippy::too_many_arguments)]
pub(super) fn buffer_chunk(st: &mut State, stash: &Option<Stash>, id_hex: String, origin_hex: String, seq: u32, total: u32, name: String, mime: String, ts_ms: u64, bytes: Vec<u8>) {
    // cap chunk count so a malicious `total` can't pre-allocate a giant Vec
    if total == 0 || seq >= total || total as usize > (MAX_STASH_BYTES / STASH_CHUNK_BYTES) + 64 {
        return;
    }
    // evict INACTIVE partial buffers (also bounds the number of live accumulators). Keyed on
    // last activity, not age, so a slow-but-progressing large upload isn't dropped mid-flight.
    let now = now_ms();
    st.incoming_chunks.retain(|_, a| now.saturating_sub(a.last_ms) <= INCOMING_CHUNK_TTL_MS);
    st.completed_chunk_ids.retain(|_, t| now.saturating_sub(*t) <= COMPLETED_CHUNK_ID_TTL_MS);
    st.chunk_repairs.retain(|_, (_, t, _)| now.saturating_sub(*t) <= COMPLETED_CHUNK_ID_TTL_MS);
    // ★ A chunk of a set we already hold is a replay, never news: the relay re-sends every set
    // it has on every (re)join. Buffering it is what grew the phantom accumulators — see
    // COMPLETED_CHUNK_ID_TTL_MS. An item already Synced in the stash (e.g. our own upload,
    // echoed back by the relay's replay) counts as held too.
    if let Some(t) = st.completed_chunk_ids.get_mut(&id_hex) {
        // Refreshed on every hit: remember the id for the full window after the relay's LAST
        // replay of it, not after our first reassembly — the relay's own retention clock is
        // reset by re-sent chunks, so a fixed deadline could expire while it still replays.
        *t = now;
        return;
    }
    if stash_holds_synced(stash, &id_hex) {
        st.incoming_chunks.remove(&id_hex);
        st.chunk_repairs.remove(&id_hex);
        st.completed_chunk_ids.insert(id_hex, now);
        return;
    }
    let complete = {
        let acc = st.incoming_chunks.entry(id_hex.clone()).or_insert_with(|| ChunkAccum {
            total,
            name,
            mime,
            ts_ms,
            last_ms: now,
            parts: (0..total).map(|_| None).collect(),
            have: 0,
        });
        if acc.total != total || (seq as usize) >= acc.parts.len() {
            return; // inconsistent total / out-of-range seq for this id
        }
        acc.last_ms = now; // activity keeps a slow upload alive past the TTL
        if acc.parts[seq as usize].is_none() {
            acc.parts[seq as usize] = Some(bytes);
            acc.have += 1;
        }
        acc.have == acc.total
    };
    if complete {
        if let Some(acc) = st.incoming_chunks.remove(&id_hex) {
            let mut data = Vec::new();
            for p in acc.parts {
                match p {
                    Some(b) => data.extend_from_slice(&b),
                    None => return,
                }
            }
            // Recorded for BOTH outcomes: an oversized item is a decision already made, and
            // re-downloading it on every replay just to reject it again is the same loop.
            st.completed_chunk_ids.insert(id_hex.clone(), now);
            if data.len() <= MAX_STASH_BYTES {
                info!("stash reassembled id={} chunks={} bytes={}", id_hex, total, data.len());
                put_stash(stash, StashEntry { id: id_hex, name: acc.name, mime: acc.mime, bytes: data, origin: origin_hex, ts_ms: acc.ts_ms, status: StashStatus::Synced });
            } else {
                warn!("stash reassembled too large id={} bytes={}", id_hex, data.len());
            }
        }
    }
}

/// Receive path for a v2 BINARY stash-chunk WS frame.
pub(super) fn accept_chunk_bin(st: &mut State, stash: &Option<Stash>, frame: &[u8]) {
    let Some(h) = parse_chunk_frame(frame) else {
        return;
    };
    // raw ct has no base64 inflation, so the per-chunk bound is tighter than the JSON path's.
    if h.total == 0 || h.seq >= h.total || h.ct.len() > STASH_CHUNK_BYTES + 4096 {
        return;
    }
    let aad = stash_chunk_aad(STASH_CHUNK_BIN_VER, &h.origin, &h.id, h.seq, h.total);
    let Ok(pt) = crypto::decrypt(&st.keys.k_clip, &h.nonce, &aad, h.ct) else {
        warn!("stash chunk decrypt/reject (binary) id={} seq={}/{}", to_hex(&h.id), h.seq, h.total);
        return;
    };
    let Some((name, mime, created_ms, bytes)) = parse_chunk_plaintext(&pt) else {
        return;
    };
    debug!("recv stash chunk (bin) id={} seq={}/{} bytes={}", to_hex(&h.id), h.seq, h.total, bytes.len());
    buffer_chunk(st, stash, to_hex(&h.id), to_hex(&h.origin), h.seq, h.total, safe_name(&name), safe_mime(&mime), created_ms, bytes);
}

/// Legacy receive path for a JSON stash-chunk (a peer still on the pre-v2 build). Kept so a
/// mixed-version rollout still delivers files; new clients only SEND the binary frame.
pub(super) fn accept_chunk_json(st: &mut State, stash: &Option<Stash>, env: &ChunkEnvelope) {
    if env.total == 0 || env.seq >= env.total || env.ct.len() > (STASH_CHUNK_BYTES + 4096) * 2 {
        return;
    }
    let Ok(origin) = from_hex16(&env.origin) else {
        return;
    };
    let Ok(id) = from_hex16(&env.id) else {
        return;
    };
    let aad = stash_chunk_aad(env.v, &origin, &id, env.seq, env.total);
    let Ok(nonce_v) = STANDARD.decode(&env.nonce) else {
        return;
    };
    let Ok(nonce) = <[u8; 24]>::try_from(nonce_v) else {
        return;
    };
    let Ok(ct) = STANDARD.decode(&env.ct) else {
        return;
    };
    let Ok(pt) = crypto::decrypt(&st.keys.k_clip, &nonce, &aad, &ct) else {
        warn!("stash chunk decrypt/reject (json) id={} seq={}/{}", env.id, env.seq, env.total);
        return;
    };
    let Ok(plain) = serde_json::from_slice::<ChunkPlain>(&pt) else {
        return;
    };
    let Ok(bytes) = STANDARD.decode(&plain.data) else {
        return;
    };
    buffer_chunk(st, stash, env.id.clone(), env.origin.clone(), env.seq, env.total, safe_name(&plain.name), safe_mime(&plain.mime), env.ts, bytes);
}

/// Restrict a remote-supplied MIME to a safe charset (defends downstream
/// `data:<mime>;base64,...` from attribute-injection / XSS).
pub(super) fn safe_mime(m: &str) -> String {
    if !m.is_empty()
        && m.len() <= 64
        && m.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'.' | b'+' | b'-'))
    {
        m.to_string()
    } else {
        "application/octet-stream".to_string()
    }
}

/// Strip any path components from a remote-supplied file name (defends the
/// download path from traversal / absolute-path escape), then neutralize ':' —
/// a Windows drive-relative name like `C:evil.exe` has no slash, so basename
/// keeps it whole, but on Windows `Path::join` with a drive-prefixed (non-rooted)
/// component REPLACES the base path (same hardening as save_to_downloads).
pub(super) fn safe_name(n: &str) -> String {
    let base = n.rsplit(['/', '\\']).next().unwrap_or("file").trim();
    if base.is_empty() || base == "." || base == ".." {
        "file".to_string()
    } else {
        base.replace(':', "_").chars().take(180).collect()
    }
}

pub(super) fn decrypt_stash(st: &State, env: &StashEnvelope) -> Option<StashEntry> {
    let origin = from_hex16(&env.origin).ok()?;
    let id = from_hex16(&env.id).ok()?;
    let aad = stash_aad(env.v, &origin, &id);
    let nonce_v = STANDARD.decode(&env.nonce).ok()?;
    let nonce: [u8; 24] = nonce_v.try_into().ok()?;
    if env.ct.len() > (MAX_STASH_BYTES + 4096) * 2 {
        return None; // base64 of an oversized payload — reject before decode
    }
    let ct = STANDARD.decode(&env.ct).ok()?;
    let pt = crypto::decrypt(&st.keys.k_clip, &nonce, &aad, &ct).ok()?;
    let plain: StashPlain = serde_json::from_slice(&pt).ok()?;
    let bytes = STANDARD.decode(&plain.data).ok()?;
    if bytes.len() > MAX_STASH_BYTES {
        return None; // oversized inbound stash — drop (DoS guard)
    }
    // NOTE: env.ts is OUTSIDE the AEAD AAD — a relay could forge the displayed timestamp
    // of a legacy whole-item envelope (fable A8). The v2 chunked path carries created_ms
    // INSIDE the ciphertext and is unaffected; this legacy path is display-only metadata,
    // so we accept the unverifiable ts rather than reject the item. The daemon no longer
    // PRODUCES whole-item envelopes (v2 chunks only), so the surface is legacy-read-only.
    Some(StashEntry {
        id: env.id.clone(),
        name: safe_name(&plain.name),
        mime: safe_mime(&plain.mime),
        bytes,
        origin: env.origin.clone(),
        ts_ms: env.ts,
        status: StashStatus::Synced, // received from the relay => confirmed
    })
}
