use super::*;
use crate::model::*;
use std::collections::HashMap;
use tracing::warn;

/// Persisted watermark state: per-origin max APPLIED order_key, the cross-origin LWW
/// high-water, and the HLC wall ceiling. Written atomically (0600) by the engine. Bound
/// to the security domain (account + epoch + group-key fingerprint): a re-pair replaces
/// account/group_key, and the old domain's high-water must not judge the new domain's
/// first events (two groups can legitimately share account="me" + epoch=1 with different
/// group_keys — the fingerprint is what tells them apart).
#[derive(serde::Serialize, serde::Deserialize, Default)]
pub(super) struct WatermarkFile {
    /// Security domain binding (see load_watermark): mismatched file = different domain,
    /// start fresh (its events would fail AEAD under the new key anyway).
    #[serde(default)]
    pub(super) account: String,
    #[serde(default)]
    pub(super) epoch: u32,
    /// blake3(group_key)[..16] hex — irreversible, stable per group.
    #[serde(default)]
    pub(super) gk_fp: String,
    /// origin_hex -> (wall_ms, logical) = the newest event APPLIED from that origin.
    #[serde(default)]
    pub(super) wm: std::collections::HashMap<String, (u64, u32)>,
    /// cross-origin LWW high-water: ((wall, logical), origin_hex).
    #[serde(default)]
    pub(super) last_applied: Option<((u64, u32), String)>,
    /// HLC wall ceiling at save time (ordering stability across restarts; clamped on load).
    #[serde(default)]
    pub(super) hlc_wall: u64,
    /// The relay cursor this device last committed (protocol 2): sent in hello so the relay
    /// replays exactly the events missed while the app was closed, not just the newest one.
    #[serde(default)]
    pub(super) cursor: u64,
}

/// Irreversible group-key fingerprint for the watermark's domain binding (hex of the first
/// 16 bytes of blake3(group_key)).
pub(super) fn gk_fingerprint(gk: &[u8; 32]) -> String {
    to_hex(&blake3::hash(gk).as_bytes()[..16])
}

/// How far ahead of the local clock a persisted HLC wall may be before it's treated as
/// poison and clamped on load (a fast-clock peer's ceiling must not become permanent).
pub(super) const HLC_MAX_SKEW_MS: u64 = 10 * 60 * 1000;

pub(super) fn save_watermark(path: &std::path::Path, st: &State, cfg: &EngineConfig) -> bool {
    let f = WatermarkFile {
        account: cfg.account.clone(),
        epoch: cfg.epoch,
        gk_fp: gk_fingerprint(&cfg.group_key),
        wm: st.hlc_watermark.iter().map(|(k, v)| (to_hex(k), *v)).collect(),
        last_applied: st.last_applied.map(|(ok, o)| (ok, to_hex(&o))),
        hlc_wall: st.hlc.max_known_wall_ms,
        cursor: super::reliable::resume_cursor(st),
    };
    match serde_json::to_vec(&f) {
        Ok(json) => match crate::config::write_secure(path, &json) {
            Ok(()) => true,
            Err(e) => {
                // A checkpoint is confirmed ONLY by a successful write: keep the dirty flag
                // so the next tick retries instead of losing the anti-replay state silently.
                warn!("watermark save failed (will retry): {e}");
                false
            }
        },
        Err(e) => {
            warn!("watermark serialize failed: {e}");
            false
        }
    }
}

/// Load the durable watermark. Returns (wm, last_applied, hlc_wall, clamped_anything).
/// Fail-CLOSED by design: only a missing file means "first run". An unreadable or corrupt
/// checkpoint is a security-relevant error — the file is quarantined aside and the error
/// aborts engine startup (no sync is better than silently re-opening the A2 replay hole).
/// A file from a DIFFERENT security domain (re-pair changed account/epoch) is a clean
/// slate, not an error (its events would fail AEAD under the new key anyway).
pub(super) fn load_watermark(
    path: &std::path::Path,
    cfg: &EngineConfig,
) -> Result<(HashMap<[u8; 16], (u64, u32)>, Option<((u64, u32), [u8; 16])>, u64, bool), String> {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((HashMap::new(), None, 0, false)); // first run: no checkpoint exists yet
        }
        Err(e) => {
            let quarantined = quarantine(path);
            return Err(format!("watermark 文件不可读（{e}）{quarantined}。已中止同步以关闭重放漏洞，请检查文件后重启应用"));
        }
    };
    let f: WatermarkFile = match serde_json::from_slice(&data) {
        Ok(f) => f,
        Err(e) => {
            let quarantined = quarantine(path);
            return Err(format!("watermark 文件损坏（{e}）{quarantined}。已中止同步以关闭重放漏洞，可将该文件删除后重启应用"));
        }
    };
    // Shape validation BEFORE anything trusts the content: every checkpoint we ever wrote
    // carries a non-empty account and gk fingerprint, and every origin is a 16-byte hex.
    // An empty/missing field or a malformed origin means the file is NOT one of ours (or
    // was tampered/truncated) — fail closed, never a silent fresh start.
    let corrupt = |why: &str| {
        let quarantined = quarantine(path);
        Err(format!("watermark 文件内容非法（{why}）{quarantined}。已中止同步以关闭重放漏洞，可将该文件删除后重启应用"))
    };
    if f.account.is_empty() {
        return corrupt("缺少 account 字段");
    }
    if f.epoch == 0 {
        return corrupt("缺少 epoch 字段"); // epoch >= 1 in every checkpoint we write
    }
    if f.gk_fp.is_empty() {
        return corrupt("缺少 group-key 指纹字段");
    }
    if f.wm.keys().any(|k| from_hex16(k).is_err()) {
        return corrupt("存在非法 origin hex");
    }
    if let Some((_, o)) = &f.last_applied {
        if from_hex16(o).is_err() {
            return corrupt("last_applied 的 origin 非法");
        }
    }
    if f.account != cfg.account || f.epoch != cfg.epoch || f.gk_fp != gk_fingerprint(&cfg.group_key) {
        // Different security domain (re-paired): clean slate — not an error, and the next
        // save overwrites the stale file with the new domain's watermarks.
        return Ok((HashMap::new(), None, 0, false));
    }
    // Clamp every persisted wall to now+SKEW: a fast-clock peer's future timestamps are
    // poison by definition and must not survive a restart — for the ceiling AND for the
    // per-origin watermarks / LWW high-water used in the actual loser comparisons.
    let clamp_to = now_ms() + HLC_MAX_SKEW_MS;
    let mut clamped = false;
    let mut clamp_wall = |wall: u64| {
        if wall > clamp_to {
            clamped = true;
            clamp_to
        } else {
            wall
        }
    };
    let wm = f
        .wm
        .iter()
        .filter_map(|(k, v)| from_hex16(k).ok().map(|b| (b, (clamp_wall(v.0), v.1))))
        .collect();
    let la = f
        .last_applied
        .and_then(|(ok, o)| from_hex16(&o).ok().map(|b| ((clamp_wall(ok.0), ok.1), b)));
    let wall = clamp_wall(f.hlc_wall);
    // `clamped` => the on-disk values were corrected — the caller starts DIRTY so the
    // corrected state is written back (otherwise the poisoned values keep re-clamping to
    // a new now+SKEW on every restart, sliding forward forever).
    Ok((wm, la, wall, clamped))
}

/// The persisted relay cursor, or 0 (first run, another security domain, or any read problem —
/// load_watermark is the fail-closed gate; a lost cursor only costs a fuller ring replay).
pub(super) fn load_cursor(path: &std::path::Path, cfg: &EngineConfig) -> u64 {
    let Ok(data) = std::fs::read(path) else { return 0 };
    let Ok(f) = serde_json::from_slice::<WatermarkFile>(&data) else { return 0 };
    if f.account != cfg.account || f.epoch != cfg.epoch || f.gk_fp != gk_fingerprint(&cfg.group_key) {
        return 0;
    }
    f.cursor
}

/// Move a corrupt/unreadable checkpoint aside (best effort) so the user's recovery path
/// doesn't involve hunting it down; the suffix tells them what happened. Keeps the full
/// filename visible: watermark.json.corrupt-<ms>, NOT watermark.corrupt-<ms>.
pub(super) fn quarantine(path: &std::path::Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "watermark.json".into());
    let aside = path.with_file_name(format!("{name}.corrupt-{}", now_ms()));
    match std::fs::rename(path, &aside) {
        Ok(()) => format!("（已隔离到 {}）", aside.display()),
        Err(_) => String::new(),
    }
}
