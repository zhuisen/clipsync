use super::*;
use crate::model::*;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use std::sync::{Arc, Mutex};

/// One item shown in the UI history panel.
#[derive(Clone)]
pub struct HistoryItem {
    pub ts_ms: u64,
    pub origin: String,
    pub from_self: bool,
    pub text: Option<String>,
    pub image: Option<Vec<u8>>,
    /// Pinned items stay on top and are exempt from the retention cap + autoclean.
    pub pinned: bool,
    /// RTF representation for text clips (preserves formatting), if any.
    pub rtf: Option<String>,
    /// Canonical content fingerprint (pixel-level for images, canonical-text hash for
    /// text), captured at ingest where it's already computed for the loop guard. Serves
    /// as: dedup key (no full-byte memcmp), UI thumbnail cache key (ts_ms is only
    /// millisecond-resolution and collides across devices), and future identity.
    /// None for items loaded from pre-fp history.json files.
    pub fp: Option<String>,
}

pub type History = Arc<Mutex<Vec<HistoryItem>>>;

/// THE single identity resolver for a history item's UI key: content fingerprint first
/// (the modern identity, unique across devices), with a ts_ms-string fallback for pre-fp
/// legacy rows. Every lookup (find / copy / pin / full-image) MUST go through this —
/// ts_ms alone is millisecond-resolution and collides across devices, and having two
/// inline implementations of this rule is how wrong-item copies/pins happen.
pub fn clip_key_matches(h: &HistoryItem, key: &str) -> bool {
    h.fp.as_deref() == Some(key) || h.ts_ms.to_string() == key
}


pub(super) fn push_history(hist: &Option<History>, mut item: HistoryItem, cap: usize, autoclean_7d: bool) {
    if let Some(h) = hist {
        if let Ok(mut v) = h.lock() {
            // move-to-top dedup: drop any existing entry with identical content, then
            // append the fresh one. Re-copying the same text/image moves it to the top
            // instead of duplicating (Maccy/Paste behaviour). Carry a pin across the
            // dedup so re-copying a pinned clip stays pinned. Compare by CONTENT
            // FINGERPRINT when both sides have one (O(1) per row — the old full-byte
            // memcmp scanned hundreds of MB across a history of images); byte-compare
            // only for pre-fp legacy rows.
            let same = |e: &HistoryItem| {
                match (&e.fp, &item.fp) {
                    (Some(a), Some(b)) => a == b,
                    _ => {
                        let same_text = matches!((&e.text, &item.text), (Some(a), Some(b)) if a == b);
                        let same_image = matches!((&e.image, &item.image), (Some(a), Some(b)) if a == b);
                        same_text || same_image
                    }
                }
            };
            if v.iter().any(|e| same(e) && e.pinned) {
                item.pinned = true;
            }
            v.retain(|e| !same(e));
            v.push(item);
            // auto-clean entries older than 7 days (config panel toggle) — never evict
            // pinned items.
            if autoclean_7d {
                let cutoff = now_ms().saturating_sub(SEVEN_DAYS_MS);
                v.retain(|e| e.pinned || e.ts_ms >= cutoff);
            }
            // enforce the retention cap by dropping only the OLDEST UNPINNED entries.
            let cap = cap.max(1);
            while v.len() > cap {
                match v.iter().position(|e| !e.pinned) {
                    Some(i) => {
                        v.remove(i);
                    }
                    None => break, // everything is pinned; keep them all
                }
            }
            // Byte budget (count cap above bounds rows only): same oldest-unpinned-first rule.
            let size_of = |e: &HistoryItem| {
                e.text.as_ref().map(|t| t.len()).unwrap_or(0)
                    + e.image.as_ref().map(|i| i.len()).unwrap_or(0)
                    + e.rtf.as_ref().map(|r| r.len()).unwrap_or(0)
            };
            while v.iter().map(size_of).sum::<usize>() > history_bytes_cap() {
                match v.iter().position(|e| !e.pinned) {
                    Some(i) => {
                        v.remove(i);
                    }
                    None => break, // everything is pinned; keep them all
                }
            }
        }
    }
}

pub(super) fn current_cap(flags: &Option<Flags>) -> usize {
    use std::sync::atomic::Ordering;
    flags
        .as_ref()
        .map(|f| f.history_cap.load(Ordering::Relaxed))
        .unwrap_or(HISTORY_CAP)
}

pub(super) fn current_autoclean(flags: &Option<Flags>) -> bool {
    use std::sync::atomic::Ordering;
    flags
        .as_ref()
        .map(|f| f.autoclean_7d.load(Ordering::Relaxed))
        .unwrap_or(false)
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct PersistedItem {
    pub(super) ts_ms: u64,
    pub(super) origin: String,
    pub(super) from_self: bool,
    #[serde(default)]
    pub(super) text: Option<String>,
    #[serde(default)]
    pub(super) image_b64: Option<String>,
    #[serde(default)]
    pub(super) pinned: bool,
    #[serde(default)]
    pub(super) rtf: Option<String>,
    #[serde(default)]
    pub(super) fp: Option<String>,
}

/// Load clipboard history from disk (empty Vec on any error — best-effort).
pub fn load_history(path: &std::path::Path) -> Vec<HistoryItem> {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let items: Vec<PersistedItem> = match serde_json::from_slice(&data) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    items
        .into_iter()
        .map(|p| HistoryItem {
            ts_ms: p.ts_ms,
            origin: p.origin,
            from_self: p.from_self,
            text: p.text,
            image: p.image_b64.and_then(|b| STANDARD.decode(b).ok()),
            pinned: p.pinned,
            rtf: p.rtf,
            fp: p.fp, // None for pre-fp history files (dedup/cache keys fall back to bytes/ts_ms)
        })
        .collect()
}

/// Persist clipboard history (images base64-encoded) via atomic temp-write + rename.
pub fn save_history(path: &std::path::Path, items: &[HistoryItem]) {
    let persisted: Vec<PersistedItem> = items
        .iter()
        .map(|h| PersistedItem {
            ts_ms: h.ts_ms,
            origin: h.origin.clone(),
            from_self: h.from_self,
            text: h.text.clone(),
            image_b64: h.image.as_ref().map(|b| STANDARD.encode(b)),
            pinned: h.pinned,
            rtf: h.rtf.clone(),
            fp: h.fp.clone(),
        })
        .collect();
    if let Ok(json) = serde_json::to_vec(&persisted) {
        let _ = crate::config::write_secure(path, &json); // atomic, 0600 from creation
    }
}

/// Cheap change signature so the periodic saver skips no-op writes.
pub fn history_sig(items: &[HistoryItem]) -> (usize, u64, usize) {
    let last = items.last().map(|h| h.ts_ms).unwrap_or(0);
    let pinned = items.iter().filter(|h| h.pinned).count();
    (items.len(), last, pinned)
}

// ---------- durable anti-replay watermark (fable A2) ----------
