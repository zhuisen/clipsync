//! What never leaves this device (v0.10): copies from ignored apps, text matching an ignore
//! pattern, text that looks like a credential, and — unless the user turns it on — items that
//! arrived through Apple's Universal Clipboard.
//!
//! ★ A filtered copy takes exactly the concealed-content path in `poll_clipboard`: the change is
//! consumed (last_change advances), nothing is broadcast, nothing goes into history, and the
//! content counts as unsynced-local so a remote clip cannot overwrite it.
use crate::platform::ClipSnapshot;
use regex::Regex;
use std::sync::OnceLock;

#[derive(Clone, Debug)]
pub struct Filters {
    /// Bundle ids (macOS) or executable names (Windows), compared case-insensitively.
    pub ignore_apps: Vec<String>,
    pub ignore_regex: Vec<Regex>,
    pub detect_secrets: bool,
    /// Off by default: Apple devices already share these among themselves, and forwarding them
    /// is what made one Mac's copy arrive twice on the other (review_sync_health P6).
    pub forward_universal_clipboard: bool,
}

impl Default for Filters {
    fn default() -> Self {
        Self { ignore_apps: Vec::new(), ignore_regex: Vec::new(), detect_secrets: true, forward_universal_clipboard: false }
    }
}

impl Filters {
    /// Build from config values. Invalid patterns are skipped and returned, for the UI.
    pub fn new(ignore_apps: &[String], ignore_regex: &[String], detect_secrets: bool, forward_universal_clipboard: bool) -> (Self, Vec<String>) {
        let mut bad = Vec::new();
        let mut res = Vec::new();
        for p in ignore_regex.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            match Regex::new(p) {
                Ok(r) => res.push(r),
                Err(_) => bad.push(p.to_string()),
            }
        }
        let apps = ignore_apps.iter().map(|a| a.trim().to_lowercase()).filter(|a| !a.is_empty()).collect();
        (Self { ignore_apps: apps, ignore_regex: res, detect_secrets, forward_universal_clipboard }, bad)
    }

    pub fn from_config(f: &crate::config::FileConfig) -> (Self, Vec<String>) {
        Self::new(
            f.ignore_apps.as_deref().unwrap_or_default(),
            f.ignore_regex.as_deref().unwrap_or_default(),
            f.detect_secrets.unwrap_or(true),
            f.forward_universal_clipboard.unwrap_or(false),
        )
    }

    /// Why this snapshot must not be synced, or None.
    pub fn check(&self, snap: &ClipSnapshot) -> Option<&'static str> {
        if snap.remote && !self.forward_universal_clipboard {
            return Some("universal clipboard item");
        }
        if let Some(app) = &snap.source_app {
            if self.ignore_apps.iter().any(|a| a.eq_ignore_ascii_case(app)) {
                return Some("ignored app");
            }
        }
        if let Some(t) = &snap.text {
            if self.ignore_regex.iter().any(|r| r.is_match(t)) {
                return Some("ignore pattern");
            }
            if self.detect_secrets && looks_like_secret(t) {
                return Some("looks like a credential");
            }
        }
        None
    }
}

/// High-confidence credential shapes only: a false positive silently stops a normal copy from
/// syncing, so generic "long random string" heuristics are deliberately left out.
pub fn looks_like_secret(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(concat!(
            r"-----BEGIN (?:[A-Z]+ )*PRIVATE KEY-----",
            r"|\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            r"|\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
            r"|\bgh[pousr]_[A-Za-z0-9]{36,}\b",
            r"|\bgithub_pat_[A-Za-z0-9_]{60,}\b",
            r"|\bxox[baprs]-[A-Za-z0-9-]{10,}",
            r"|\bsk-[A-Za-z0-9_-]{20,}",
            r"|\bAIza[0-9A-Za-z_-]{35}\b",
            r"|\b[rs]k_live_[0-9A-Za-z]{20,}\b",
        ))
        .expect("secret patterns compile")
    });
    re.is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(text: &str) -> ClipSnapshot {
        ClipSnapshot {
            unanswered: false,
            read_ok: true,
            change_count: 1,
            text: Some(text.into()),
            image: None,
            rtf: None,
            concealed: false,
            transient: false,
            our_marker: None,
            remote: false,
            source_app: None,
        }
    }

    /// Fake credentials, assembled at run time so no scanner (ours, GitHub push protection)
    /// mistakes this file for a leak.
    fn fake(prefix: &str, body: &str) -> String {
        format!("{prefix}{body}")
    }

    #[test]
    fn secret_corpus() {
        let x = |n: usize| "aB3".repeat(n)[..n].to_string();
        let hits = [
            fake("-----BEGIN RSA PRIVATE ", "KEY-----\nMIIEow"),
            fake("-----BEGIN OPENSSH PRIVATE ", "KEY-----"),
            fake("-----BEGIN PRIVATE ", "KEY-----"),
            fake("key = AKI", "A0000000000000000"),
            format!("{}.{}.{}", fake("eyJ", &x(20)), fake("eyJ", &x(20)), x(30)),
            fake("gh", &format!("p_{}", x(36))),
            fake("xox", "b-1234567890-abcdefghij"),
            fake("sk-", &format!("ant-api03-{}", x(30))),
            fake("AIz", &format!("a{}", x(35))),
            fake("sk_li", &format!("ve_{}", x(24))),
        ];
        for h in &hits {
            assert!(looks_like_secret(h), "missed: {h}");
        }
        let misses = [
            "task-force meeting at 3pm",
            "季度报告已经发出",
            "https://github.com/zhuisen/clipsync/pull/12",
            "-----BEGIN PUBLIC KEY-----",
            "-----BEGIN CERTIFICATE-----",
            "AKIA is a prefix but this is short",
            "eyJ only",
            "my desk-lamp sku is 12345",
            "the gh_cli tool",
        ];
        for m in misses {
            assert!(!looks_like_secret(m), "false positive: {m}");
        }
    }

    #[test]
    fn universal_clipboard_items_are_held_back_unless_enabled() {
        let mut s = snap("from my iPhone");
        s.remote = true;
        assert_eq!(Filters::default().check(&s), Some("universal clipboard item"));
        let (on, _) = Filters::new(&[], &[], true, true);
        assert_eq!(on.check(&s), None);
    }

    #[test]
    fn app_and_pattern_rules() {
        let (f, bad) = Filters::new(&["com.1Password.1Password".into(), "KeePassXC.exe".into()], &[r"^\d{6}$".into(), "(".into()], true, false);
        assert_eq!(bad, vec!["(".to_string()], "an invalid pattern is reported, not fatal");
        let mut s = snap("hello");
        s.source_app = Some("com.1password.1password".into());
        assert_eq!(f.check(&s), Some("ignored app"));
        s.source_app = Some("keepassxc.exe".into());
        assert_eq!(f.check(&s), Some("ignored app"));
        s.source_app = Some("com.apple.Notes".into());
        assert_eq!(f.check(&s), None);
        assert_eq!(f.check(&snap("123456")), Some("ignore pattern"), "e.g. one-time codes");
        assert_eq!(f.check(&snap("1234567")), None);
        let (off, _) = Filters::new(&[], &[], false, false);
        assert_eq!(off.check(&snap(&fake("AKI", "A0000000000000000"))), None, "secret detection can be turned off");
    }
}
