

pub(crate) const REPO: &str = "zhuisen/clipsync";
pub(crate) const HOMEPAGE: &str = "https://github.com/zhuisen/clipsync";

#[tauri::command]
pub(crate) fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Percent-decode a single path segment (only well-formed %XX pairs; anything else is
/// left as-is). Used to catch ENCODED dot segments, not to fully normalize the path.
pub(crate) fn pct_decode_segment(seg: &str) -> String {
    let b = seg.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = ((b[i + 1] as char).to_digit(16), (b[i + 2] as char).to_digit(16)) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Exact predicate behind `open_url`, kept pure for tests: https only, the bare host
/// `github.com` (no userinfo/port tricks), and the path EXACTLY the repo or a sub-page
/// of it — `clipsync.evil` / `clipsync-malicious` share the bare prefix but are NOT
/// the repo, same as `github.com.evil` is not the host.
pub(crate) fn allowed_repo_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    // The path begins ONLY at the '/' that terminates the authority — a '/' inside the
    // query or fragment does not start one: `github.com?next=/zhuisen/clipsync` has
    // browser pathname `/` (the GitHub root), not a repo page (codex S12 r3).
    let Some(i) = rest.find(['/', '?', '#']) else {
        return false; // no path at all
    };
    if rest.as_bytes()[i] != b'/' {
        return false; // authority runs straight into '?'/'#' — there is no path component
    }
    if !rest[..i].eq_ignore_ascii_case("github.com") {
        return false; // host must be exactly github.com (rejects userinfo/port/look-alikes)
    }
    let path = &rest[i + 1..];
    // Dot-segment guard (codex S12 r2): the browser NORMALIZES `.`/`..` out of the path
    // before navigating — literal or percent-encoded, separated by '/' or '\', with
    // tab/newline stripped — so `clipsync/../evil` matches the prefix above yet lands
    // OUTSIDE the repo. Reject any segment that decodes to a dot segment.
    let path_only = path.split(['?', '#']).next().unwrap_or("");
    let has_dot_segment = path_only.split(['/', '\\']).any(|seg| {
        let clean: String = seg.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
        let d = pct_decode_segment(&clean);
        d == "." || d == ".."
    });
    if has_dot_segment {
        return false;
    }
    path == "zhuisen/clipsync"
        || path.starts_with("zhuisen/clipsync/")
        || path.starts_with("zhuisen/clipsync?")
        || path.starts_with("zhuisen/clipsync#")
}

/// Open a GitHub URL in the system browser. Restricted to our own repo to avoid
/// turning this into an arbitrary URL launcher.
#[tauri::command]
pub(crate) fn open_url(url: String) -> Result<(), String> {
    if !allowed_repo_url(&url) {
        return Err("只允许打开本项目的 GitHub 链接".into());
    }
    open::that(url).map_err(|e| e.to_string())
}

#[derive(serde::Serialize)]
pub(crate) struct UpdateInfo {
    pub(crate) current: String,
    pub(crate) latest: String,
    pub(crate) newer: bool,
    pub(crate) url: String,
}

/// Numeric-component version compare: returns true if `a` is newer than `b`.
/// Tolerates a leading "v" and non-numeric suffixes (e.g. "0.1.2-beta").
pub(crate) fn version_gt(a: &str, b: &str) -> bool {
    fn parts(v: &str) -> Vec<u64> {
        v.trim_start_matches('v')
            .split('.')
            .map(|s| {
                s.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u64>()
                    .unwrap_or(0)
            })
            .collect()
    }
    let (pa, pb) = (parts(a), parts(b));
    for i in 0..pa.len().max(pb.len()) {
        let (x, y) = (pa.get(i).copied().unwrap_or(0), pb.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

/// Candidate `gh` executable paths. A bundled app launched from Finder/Explorer has
/// a minimal PATH, so we probe the common install locations, not just bare "gh".
pub(crate) fn gh_paths() -> Vec<&'static str> {
    #[cfg(target_os = "macos")]
    { vec!["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh", "gh"] }
    #[cfg(target_os = "windows")]
    { vec!["gh", "gh.exe", "C:\\Program Files\\GitHub CLI\\gh.exe"] }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    { vec!["gh", "/usr/bin/gh", "/usr/local/bin/gh"] }
}

/// Ask the locally-authenticated `gh` CLI for the repo's latest release. Uses the
/// user's existing GitHub login — no separate token. Returns (tag, release_url).
pub(crate) fn gh_latest_release() -> Result<(String, String), String> {
    let (mut found_gh, mut auth_err) = (false, false);
    for gh in gh_paths() {
        let out = match std::process::Command::new(gh)
            .args(["release", "view", "--repo", REPO, "--json", "tagName,url"])
            .output()
        {
            Ok(o) => o,
            Err(_) => continue, // no gh at this path — try the next candidate
        };
        found_gh = true;
        if out.status.success() {
            let v: serde_json::Value =
                serde_json::from_slice(&out.stdout).map_err(|e| format!("解析失败：{e}"))?;
            let tag = v["tagName"].as_str().unwrap_or("").to_string();
            let url = v["url"].as_str().unwrap_or(HOMEPAGE).to_string();
            if tag.is_empty() {
                return Err("仓库还没有 release".into());
            }
            return Ok((tag, url));
        }
        let err = String::from_utf8_lossy(&out.stderr).to_lowercase();
        if err.contains("auth") || err.contains("logged in") || err.contains("gh auth login") {
            auth_err = true;
        }
    }
    Err(if auth_err {
        "gh 未登录：在终端运行 `gh auth login` 后再试".into()
    } else if found_gh {
        "gh 无法获取 release（检查仓库名/权限）".into()
    } else {
        "未找到 gh CLI。点「项目主页」在浏览器查看 releases。".into()
    })
}

/// Check the latest release of the repo via the user's `gh` login (no token).
/// Returns current/latest versions + whether an update exists.
#[tauri::command]
pub(crate) async fn check_update() -> Result<UpdateInfo, String> {
    let (tag, url) = tokio::task::spawn_blocking(gh_latest_release)
        .await
        .map_err(|e| e.to_string())??;
    let current = env!("CARGO_PKG_VERSION").to_string();
    let latest = tag.trim_start_matches('v').to_string();
    let newer = version_gt(&latest, &current);
    Ok(UpdateInfo { current, latest, newer, url })
}
