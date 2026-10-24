//! Clipboard history on disk: SQLite (history.db), replacing history.json.
//!
//! history.json was one JSON document rewritten in full on every change, images base64-inlined:
//! 200 items had grown to 29 MB, re-serialized and rewritten every few seconds. Here each save
//! writes only what changed since the last one (new rows, a moved/pinned row, deleted rows),
//! images are plain BLOBs, and text + OCR text are indexed for search (FTS5, trigram tokenizer:
//! CJK has no word breaks, and the default tokenizer would treat a whole Chinese sentence as one
//! token, so 报告 would never find 季度报告).
//!
//! The in-memory `Vec<HistoryItem>` stays the engine's working set; this module only mirrors it.
//! Plain SQLite (not encrypted), owner-only 0600 — the same protection history.json had.
use crate::model::{bundle_hash, bundle_hash_bytes, image_fp};
use crate::sync::HistoryItem;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::Path;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS items(
  id INTEGER PRIMARY KEY,
  key TEXT NOT NULL UNIQUE,
  ts_ms INTEGER NOT NULL,
  origin TEXT NOT NULL,
  from_self INTEGER NOT NULL,
  text TEXT,
  rtf TEXT,
  image BLOB,
  pinned INTEGER NOT NULL DEFAULT 0,
  ocr TEXT,
  ocr_state INTEGER NOT NULL DEFAULT 0
);
CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5(text, ocr, content='items', content_rowid='id', tokenize='trigram');
CREATE TRIGGER IF NOT EXISTS items_ai AFTER INSERT ON items BEGIN
  INSERT INTO items_fts(rowid, text, ocr) VALUES (new.id, new.text, new.ocr);
END;
CREATE TRIGGER IF NOT EXISTS items_ad AFTER DELETE ON items BEGIN
  INSERT INTO items_fts(items_fts, rowid, text, ocr) VALUES ('delete', old.id, old.text, old.ocr);
END;
CREATE TRIGGER IF NOT EXISTS items_au AFTER UPDATE OF text, ocr ON items BEGIN
  INSERT INTO items_fts(items_fts, rowid, text, ocr) VALUES ('delete', old.id, old.text, old.ocr);
  INSERT INTO items_fts(rowid, text, ocr) VALUES (new.id, new.text, new.ocr);
END;
";

/// OCR states: 0 = not yet looked at, 1 = done (text or none), 2 = not applicable / failed.
pub const OCR_PENDING: i64 = 0;
pub const OCR_DONE: i64 = 1;

/// The row key of an item: its content fingerprint (the identity every lookup uses), or the
/// timestamp for a legacy row without one — the same rule as `sync::clip_key_matches`.
pub fn item_key(h: &HistoryItem) -> String {
    h.fp.clone().unwrap_or_else(|| h.ts_ms.to_string())
}

/// Open (creating if needed) with the file 0600 FROM CREATION: SQLite gives its -wal / -shm
/// files the database file's permissions, so the whole set stays owner-only.
pub fn open(path: &Path) -> Result<Connection, String> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if !path.exists() {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        o.open(path).map_err(|e| e.to_string())?;
    }
    crate::config::restrict_perms(path);
    let c = Connection::open(path).map_err(|e| e.to_string())?;
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=3000;")
        .map_err(|e| e.to_string())?;
    c.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
    Ok(c)
}

/// Load the history, oldest first. On first run after the upgrade, history.json next to the db
/// is imported (fingerprints computed for its legacy rows) and renamed to history.json.bak.
pub fn load(db_path: &Path) -> Vec<HistoryItem> {
    let Ok(c) = open(db_path) else { return Vec::new() };
    let empty: bool = c.query_row("SELECT count(*) = 0 FROM items", [], |r| r.get(0)).unwrap_or(true);
    let json = db_path.with_file_name("history.json");
    if empty && json.exists() {
        let mut items = crate::sync::load_history(&json);
        for h in items.iter_mut() {
            if h.fp.is_none() {
                h.fp = Some(match (&h.image, &h.text) {
                    (Some(png), _) => image_fp(png).unwrap_or_else(|| bundle_hash_bytes(png)),
                    (None, Some(t)) => bundle_hash(t),
                    (None, None) => h.ts_ms.to_string(),
                });
            }
        }
        // Two legacy rows can share a fingerprint (the old dedup compared bytes): keep the newest.
        let mut seen = std::collections::HashSet::new();
        items.reverse();
        items.retain(|h| seen.insert(item_key(h)));
        items.reverse();
        match save(db_path, &items) {
            Ok(_) => {
                let _ = std::fs::rename(&json, db_path.with_file_name("history.json.bak"));
                tracing::info!(items = items.len(), "history.json imported into history.db");
            }
            Err(e) => tracing::warn!("history.json import failed ({e}); keeping it"),
        }
    }
    read_all(&c)
}

fn read_all(c: &Connection) -> Vec<HistoryItem> {
    let Ok(mut q) = c.prepare("SELECT key, ts_ms, origin, from_self, text, rtf, image, pinned FROM items ORDER BY ts_ms, id") else {
        return Vec::new();
    };
    q.query_map([], |r| {
        let key: String = r.get(0)?;
        Ok(HistoryItem {
            ts_ms: r.get::<_, i64>(1)? as u64,
            origin: r.get(2)?,
            from_self: r.get::<_, i64>(3)? != 0,
            text: r.get(4)?,
            rtf: r.get(5)?,
            image: r.get(6)?,
            pinned: r.get::<_, i64>(7)? != 0,
            fp: Some(key),
        })
    })
    .map(|rows| rows.filter_map(Result::ok).collect())
    .unwrap_or_default()
}

/// What one save wrote.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SaveStats {
    pub inserted: usize,
    pub updated: usize,
    pub deleted: usize,
}

/// Make the db match `items`, writing only the difference, in one transaction.
pub fn save(db_path: &Path, items: &[HistoryItem]) -> Result<SaveStats, String> {
    let mut c = open(db_path)?;
    save_with(&mut c, items)
}

pub fn save_with(c: &mut Connection, items: &[HistoryItem]) -> Result<SaveStats, String> {
    let tx = c.transaction().map_err(|e| e.to_string())?;
    let mut have: HashMap<String, (i64, bool)> = HashMap::new();
    {
        let mut q = tx.prepare("SELECT key, ts_ms, pinned FROM items").map_err(|e| e.to_string())?;
        let rows = q
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)? != 0)))
            .map_err(|e| e.to_string())?;
        for row in rows.flatten() {
            have.insert(row.0, (row.1, row.2));
        }
    }
    let mut stats = SaveStats::default();
    for h in items {
        let key = item_key(h);
        match have.remove(&key) {
            None => {
                tx.execute(
                    "INSERT INTO items(key, ts_ms, origin, from_self, text, rtf, image, pinned, ocr_state) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![key, h.ts_ms as i64, h.origin, h.from_self as i64, h.text, h.rtf, h.image, h.pinned as i64, if h.image.is_some() { OCR_PENDING } else { OCR_DONE }],
                )
                .map_err(|e| e.to_string())?;
                stats.inserted += 1;
            }
            Some((ts, pinned)) if ts != h.ts_ms as i64 || pinned != h.pinned => {
                tx.execute(
                    "UPDATE items SET ts_ms = ?2, pinned = ?3, origin = ?4, from_self = ?5 WHERE key = ?1",
                    params![key, h.ts_ms as i64, h.pinned as i64, h.origin, h.from_self as i64],
                )
                .map_err(|e| e.to_string())?;
                stats.updated += 1;
            }
            Some(_) => {}
        }
    }
    for key in have.keys() {
        tx.execute("DELETE FROM items WHERE key = ?1", params![key]).map_err(|e| e.to_string())?;
        stats.deleted += 1;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(stats)
}

/// Keys of the items whose text or OCR text contains `q` (case-insensitive), newest first.
/// FTS (trigram) needs at least 3 characters; shorter queries use LIKE.
pub fn search(db_path: &Path, q: &str) -> Result<Vec<String>, String> {
    let q = q.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let c = open(db_path)?;
    let rows: Vec<String> = if q.chars().count() >= 3 {
        let phrase = format!("\"{}\"", q.replace('"', "\"\""));
        let mut st = c
            .prepare("SELECT items.key FROM items_fts JOIN items ON items.id = items_fts.rowid WHERE items_fts MATCH ?1 ORDER BY items.ts_ms DESC")
            .map_err(|e| e.to_string())?;
        let r = st.query_map(params![phrase], |r| r.get(0)).map_err(|e| e.to_string())?;
        r.flatten().collect()
    } else {
        let like = format!("%{}%", q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        let mut st = c
            .prepare("SELECT key FROM items WHERE text LIKE ?1 ESCAPE '\\' OR ocr LIKE ?1 ESCAPE '\\' ORDER BY ts_ms DESC")
            .map_err(|e| e.to_string())?;
        let r = st.query_map(params![like], |r| r.get(0)).map_err(|e| e.to_string())?;
        r.flatten().collect()
    };
    Ok(rows)
}

/// The next image waiting for OCR: (key, png).
pub fn next_ocr(db_path: &Path) -> Option<(String, Vec<u8>)> {
    let c = open(db_path).ok()?;
    c.query_row(
        "SELECT key, image FROM items WHERE ocr_state = ?1 AND image IS NOT NULL ORDER BY ts_ms DESC LIMIT 1",
        params![OCR_PENDING],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .ok()
    .flatten()
}

/// Record an OCR result (None = nothing recognised / not possible); the FTS index follows.
pub fn set_ocr(db_path: &Path, key: &str, text: Option<&str>, state: i64) -> Result<(), String> {
    let c = open(db_path)?;
    c.execute("UPDATE items SET ocr = ?2, ocr_state = ?3 WHERE key = ?1", params![key, text, state])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_db() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("clipsync-hdb-{}", crate::model::to_hex(&crate::crypto::random_bytes::<8>())));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("history.db")
    }

    fn text(t: &str, ts: u64) -> HistoryItem {
        HistoryItem { ts_ms: ts, origin: "o".into(), from_self: true, text: Some(t.into()), image: None, pinned: false, rtf: None, fp: Some(bundle_hash(t)) }
    }

    /// ★ The point of the change: a save writes the difference, not the whole history.
    #[test]
    fn db_sync_writes_only_delta() {
        let p = tmp_db();
        let mut items: Vec<HistoryItem> = (0..200).map(|i| text(&format!("clip {i}"), 1000 + i)).collect();
        assert_eq!(save(&p, &items).unwrap(), SaveStats { inserted: 200, updated: 0, deleted: 0 });
        assert_eq!(save(&p, &items).unwrap(), SaveStats::default(), "nothing changed, nothing written");
        items.remove(0);
        items.push(text("new", 5000));
        items[10].pinned = true;
        assert_eq!(save(&p, &items).unwrap(), SaveStats { inserted: 1, updated: 1, deleted: 1 });
        let back = load(&p);
        assert_eq!(back.len(), 200);
        assert_eq!(back.last().unwrap().text.as_deref(), Some("new"), "order is oldest first");
        assert!(back.iter().any(|h| h.pinned));
    }

    /// The import from history.json keeps every item, byte for byte, and retires the file.
    #[test]
    fn migration_roundtrip_byte_equal() {
        let p = tmp_db();
        let png = {
            let mut out = Vec::new();
            image::DynamicImage::ImageRgb8(image::RgbImage::new(3, 2)).write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
            out
        };
        let legacy = vec![
            HistoryItem { fp: None, ..text("老的一条", 1) },
            HistoryItem { ts_ms: 2, origin: "x".into(), from_self: false, text: None, image: Some(png.clone()), pinned: true, rtf: None, fp: None },
            HistoryItem { rtf: Some("{\\rtf1 hi}".into()), ..text("rich", 3) },
        ];
        let json = p.with_file_name("history.json");
        crate::sync::save_history_json_for_tests(&json, &legacy);
        let got = load(&p);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].text.as_deref(), Some("老的一条"));
        assert_eq!(got[1].image.as_deref(), Some(png.as_slice()));
        assert!(got[1].pinned);
        assert_eq!(got[2].rtf.as_deref(), Some("{\\rtf1 hi}"));
        assert!(got.iter().all(|h| h.fp.is_some()), "legacy rows get a fingerprint");
        assert!(!json.exists() && p.with_file_name("history.json.bak").exists());
    }

    /// ★ CJK search must find a substring inside a sentence (the default tokenizer would not).
    #[test]
    fn cjk_substring_found() {
        let p = tmp_db();
        save(&p, &[text("第三季度报告已经发出", 1), text("Quarterly Report", 2), text("无关内容", 3), text("10 apples", 4)]).unwrap();
        let k = |t: &str| bundle_hash(t);
        assert_eq!(search(&p, "度报告已").unwrap(), vec![k("第三季度报告已经发出")]);
        assert_eq!(search(&p, "报告").unwrap(), vec![k("第三季度报告已经发出")], "2-char query via LIKE");
        assert_eq!(search(&p, "report").unwrap(), vec![k("Quarterly Report")], "case-insensitive");
        assert!(search(&p, "1%").unwrap().is_empty(), "LIKE wildcards are literal: '1%' must not match '10 apples'");
        set_ocr(&p, &k("无关内容"), Some("截图里的发票号码"), OCR_DONE).unwrap();
        assert_eq!(search(&p, "发票号").unwrap(), vec![k("无关内容")], "OCR text is searchable");
    }

    #[cfg(unix)]
    #[test]
    fn files_are_0600() {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp_db();
        save(&p, &[text("x", 1)]).unwrap();
        let _c = open(&p).unwrap(); // keep it open so -wal / -shm exist
        for f in [p.clone(), p.with_extension("db-wal"), p.with_extension("db-shm")] {
            if let Ok(m) = std::fs::metadata(&f) {
                assert_eq!(m.permissions().mode() & 0o777, 0o600, "{} is not owner-only", f.display());
            }
        }
        assert!(p.with_extension("db-wal").exists(), "WAL mode must be on");
    }

    #[test]
    fn ocr_queue() {
        let p = tmp_db();
        let img = HistoryItem { ts_ms: 1, origin: "o".into(), from_self: true, text: None, image: Some(vec![1, 2, 3]), pinned: false, rtf: None, fp: Some("imgfp".into()) };
        save(&p, &[img, text("t", 2)]).unwrap();
        assert_eq!(next_ocr(&p).map(|x| x.0).as_deref(), Some("imgfp"));
        set_ocr(&p, "imgfp", None, OCR_DONE).unwrap();
        assert!(next_ocr(&p).is_none());
    }
}
