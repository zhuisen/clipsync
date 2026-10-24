//! Tiny line-based TCP control plane for the MOCK backend only (tests/demos).
//! Commands:
//!   COPY <text>      simulate a user text copy
//!   COPYSEC <text>   simulate a concealed (password-manager) copy
//!   READ             -> current clipboard text or <none>
//!   IMG              -> "image <bytes> <hash12>" or <no-image>
//!   STASHADD <path>  add a file to the shared stash
//!   RMDEV <device_id> remove a device (fresh group key here); result in the log
//!   SLIST            -> list stash entries "name|bytes|hash12"
//!   PING             -> PONG
//!   DEVS             -> "label|online|offline|unknown ; ..." (unknown = no roster this session)

use crate::model::bundle_hash_bytes;
use crate::platform::mock::MockClipboard;
use crate::sync::{CmdTx, Devices, EngineCmd, Flags, Stash};
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

pub async fn run(
    addr: String,
    clip: Arc<MockClipboard>,
    cmd_tx: Option<CmdTx>,
    stash: Option<Stash>,
    devices: Option<Devices>,
    flags: Option<Flags>,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind(&addr).await?;
    loop {
        let (sock, _) = listener.accept().await?;
        let clip = clip.clone();
        let cmd_tx = cmd_tx.clone();
        let stash = stash.clone();
        let devices = devices.clone();
        let flags = flags.clone();
        tokio::spawn(async move {
            let (r, mut w) = sock.into_split();
            let mut lines = BufReader::new(r).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let resp = handle(&line, &clip, &cmd_tx, &stash, &devices, &flags);
                        if w.write_all(resp.as_bytes()).await.is_err() {
                            break;
                        }
                        let _ = w.write_all(b"\n").await;
                    }
                    _ => break,
                }
            }
        });
    }
}

fn mime_of(path: &str) -> String {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn handle(
    line: &str,
    clip: &MockClipboard,
    cmd_tx: &Option<CmdTx>,
    stash: &Option<Stash>,
    devices: &Option<Devices>,
    flags: &Option<Flags>,
) -> String {
    let (cmd, rest) = line.split_once(' ').unwrap_or((line, ""));
    match cmd.trim() {
        // ★ Probes count "online" rows to decide PASS. Since a disconnect keeps the last-known
        // roster (it no longer rewrites it to offline), an unmasked DEVS would report devices
        // online on stale data — a check reading its own leftovers as a pass (review #11).
        "DEVS" => {
            let fresh = flags
                .as_ref()
                .is_some_and(|f| f.roster_fresh.load(std::sync::atomic::Ordering::SeqCst));
            match devices {
                Some(d) => match d.lock() {
                    Ok(v) if v.is_empty() => "<none>".to_string(),
                    Ok(v) => v
                        .iter()
                        .map(|x| {
                            let state = if !fresh {
                                "unknown"
                            } else if x.online {
                                "online"
                            } else {
                                "offline"
                            };
                            format!("{}|{}", if x.label.is_empty() { "?" } else { &x.label }, state)
                        })
                        .collect::<Vec<_>>()
                        .join(" ; "),
                    Err(_) => "ERR lock".to_string(),
                },
                None => "ERR no devices".to_string(),
            }
        }
        "COPY" => {
            clip.user_copy(rest, false, false);
            "OK".to_string()
        }
        "COPYSEC" => {
            clip.user_copy(rest, true, false);
            "OK".to_string()
        }
        "READ" => clip.current().unwrap_or_else(|| "<none>".to_string()),
        "IMG" => match clip.current_image() {
            Some(b) => format!("image {} {}", b.len(), &bundle_hash_bytes(&b)[..12]),
            None => "<no-image>".to_string(),
        },
        "IMGADD" => {
            let path = rest.trim();
            match std::fs::read(path) {
                Ok(bytes) => {
                    clip.user_copy_image(bytes);
                    "OK".to_string()
                }
                Err(e) => format!("ERR read: {e}"),
            }
        }
        "RMDEV" => {
            // Remove a device (this device switches to a fresh group key); the outcome goes to the log.
            let (reply, rx) = tokio::sync::oneshot::channel();
            match cmd_tx {
                Some(tx) if tx.send(EngineCmd::RemoveDevice { device_id: rest.trim().to_string(), reply }).is_ok() => {
                    tokio::spawn(async move {
                        match rx.await {
                            Ok(Ok(others)) => tracing::info!(must_repair = ?others, "RMDEV done"),
                            Ok(Err(e)) => tracing::warn!("RMDEV failed: {e}"),
                            Err(_) => tracing::warn!("RMDEV: engine dropped the request"),
                        }
                    });
                    "SENT".to_string()
                }
                _ => "ERR no engine".to_string(),
            }
        }
        "STASHADD" => {
            let path = rest.trim();
            match std::fs::read(path) {
                Ok(bytes) => {
                    let name = Path::new(path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file")
                        .to_string();
                    let mime = mime_of(path);
                    if let Some(tx) = cmd_tx {
                        let _ = tx.send(EngineCmd::AddStash { name, mime, bytes });
                        "OK".to_string()
                    } else {
                        "ERR no engine".to_string()
                    }
                }
                Err(e) => format!("ERR read: {e}"),
            }
        }
        "SLIST" => match stash {
            Some(s) => match s.lock() {
                Ok(v) => {
                    if v.is_empty() {
                        "<empty>".to_string()
                    } else {
                        v.iter()
                            .map(|e| format!("{}|{}|{}", e.name, e.bytes.len(), &bundle_hash_bytes(&e.bytes)[..12]))
                            .collect::<Vec<_>>()
                            .join(" ; ")
                    }
                }
                Err(_) => "ERR lock".to_string(),
            },
            None => "ERR no stash".to_string(),
        },
        "PING" => "PONG".to_string(),
        other => format!("ERR unknown cmd {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::DeviceInfo;
    use crate::sync::EngineFlags;
    use std::sync::Mutex;

    /// Probes count "online" rows to decide PASS. With no roster this session, the last-known
    /// list must read "unknown" — never "online" — or a check would pass on its own leftovers.
    #[test]
    fn devs_reports_unknown_while_the_roster_is_stale() {
        let clip = MockClipboard::new();
        let devices: Option<Devices> = Some(Arc::new(Mutex::new(vec![DeviceInfo {
            device_id: "pc".into(), label: "PC".into(), online: true, last_seen: 1, proto: 0,
        }])));
        let flags: Option<Flags> = Some(Arc::new(EngineFlags::new(false, true, 50, 0)));
        assert_eq!(handle("DEVS", &clip, &None, &None, &devices, &flags), "PC|unknown");
        flags.as_ref().unwrap().roster_fresh.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(handle("DEVS", &clip, &None, &None, &devices, &flags), "PC|online");
    }
}
