use super::*;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// Mirrors of clipsync-relay/main.go constants. Duplicated deliberately: they live in another
/// language and cannot be imported, so the coupling is asserted by a test instead of hoped for.
/// CHANGING EITHER SIDE MUST CHANGE BOTH.
pub(super) const RELAY_PING_PERIOD_MS: u64 = 30_000; // main.go: pingPeriod
pub(super) const RELAY_WRITE_WAIT_MS: u64 = 30_000; // main.go: writeWait

/// Pure liveness decision (separated for fault-injection tests): the link counts as
/// half-open once no frame has arrived for longer than LIVENESS_TIMEOUT_MS. Guaranteed
/// reachable in the session loop because every out_tx handoff is try_send, never a
/// blocking .await on the bounded writer queue. MONOTONIC — immune to wall-clock jumps.
pub(super) fn liveness_expired(last_rx: std::time::Instant, now: std::time::Instant) -> bool {
    now.checked_duration_since(last_rx)
        .is_some_and(|d| d > Duration::from_millis(LIVENESS_TIMEOUT_MS))
}

/// The writer queue must drain SOMETHING within this window: a bounded queue that stays
/// full this long is a dead link, not backpressure (a 50 MiB stash upload = ~200 chunks
/// drains in seconds on any real link). Long enough to never false-fire on legit uploads.
pub(super) const WRITER_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Pure writer-stall decision (fault-injection testable): Full-queue since `since` for
/// longer than WRITER_STALL_TIMEOUT means the link is dead (reconnect), not merely busy.
pub(super) fn writer_stall_expired(since: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    since.is_some_and(|s| now.checked_duration_since(s).is_some_and(|d| d > WRITER_STALL_TIMEOUT))
}

/// A rising writer-fed count proves the OUTBOUND queue is draining, so a full-but-draining
/// queue (a bulk stash upload) is not mistaken for a stall. That is all it proves.
///
/// ★ It must NOT touch the inbound liveness clock. Draining means the writer task handed bytes
/// to the kernel socket — which keeps succeeding for minutes on a half-open link, so refreshing
/// `last_rx` here launders our own sending into evidence that the peer is still there. That
/// degraded half-open detection from LIVENESS_TIMEOUT_MS to the TCP retransmit timeout, and
/// behind a userspace stack that ACKs locally (Clash TUN) it may never recover at all.
///
/// The upload false-positive this used to paper over cannot recur, but NOT for the reason first
/// written here: what actually keeps `last_rx` fresh during a bulk upload is the relay's own WS
/// ping every 30s, which is a real inbound frame. WRITER_QUEUE_RESERVE only keeps the outbound
/// queue from being monopolised; it proves nothing about the peer.
///
/// Pure + testable; returns whether progress was observed since `last_fed`.
pub(super) fn note_writer_progress(
    fed_now: u64,
    last_fed: &mut u64,
    stalled: &mut Option<std::time::Instant>,
) -> bool {
    if fed_now != *last_fed {
        *last_fed = fed_now;
        *stalled = None;
        true
    } else {
        false
    }
}

/// Outcome of one try_send to the writer — every handoff in the session loop must handle
/// all three uniformly (Full = maybe-backpressure, Closed = dead link NOW). Refused is the
/// overflow path of enqueue_stash_del: the delete was NOT accepted at all (no tombstone,
/// no frame), so the caller must keep the item locally instead of hiding it.
pub(super) enum WriterSend {
    Ok,
    Full,
    Closed,
    Refused,
}

/// One uniform try_send + writer-health update: success CLEARS any stall mark (the writer
/// is provably making progress); Full starts/keeps the stall mark (the stall timeout
/// decides); Closed is for the caller to break the session immediately.
pub(super) fn writer_try_send(
    tx: &tokio::sync::mpsc::Sender<Message>,
    frame: Message,
    stalled_since: &mut Option<std::time::Instant>,
) -> WriterSend {
    match tx.try_send(frame) {
        Ok(()) => {
            *stalled_since = None;
            WriterSend::Ok
        }
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            if stalled_since.is_none() {
                *stalled_since = Some(std::time::Instant::now());
            }
            WriterSend::Full
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => WriterSend::Closed,
    }
}

/// WebSocket message/frame cap. Stash items ship as 256 KiB protocol-v2 chunk frames, so this
/// no longer has to carry a whole item — it bounds the remaining big single frames (legacy
/// whole-item stash from an old peer, lastClip fanout), which inflate ~1.8x on the wire
/// (base64 -> encrypt -> base64). 128 MiB leaves headroom above the relay's own 64 MiB read
/// limit, i.e. we never reject a frame the relay was willing to forward.
pub(super) const MAX_WS_MESSAGE_BYTES: usize = 128 * 1024 * 1024;

pub(super) fn ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    let mut c = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    c.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
    c.max_frame_size = Some(MAX_WS_MESSAGE_BYTES);
    c
}
