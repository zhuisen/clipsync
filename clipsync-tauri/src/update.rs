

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

/// Which installer this copy of the app updates with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    MacDmg,
    WinSetup,
    WinPortable,
}

/// The release asset for `ver` + the plausible size range in bytes. The range catches a wrong
/// upload (v0.8.0 shipped the 13MB bare exe as the "installer"), not a tampered one — the
/// digest does that.
pub(crate) fn asset_for(ver: &str, kind: Kind) -> (String, std::ops::RangeInclusive<u64>) {
    const MB: u64 = 1024 * 1024;
    match kind {
        Kind::MacDmg => (format!("Clipsync-{ver}-macos.dmg"), 2 * MB..=20 * MB),
        Kind::WinSetup => (format!("Clipsync-{ver}-windows-setup.exe"), 2 * MB..=10 * MB),
        Kind::WinPortable => (format!("Clipsync-{ver}-windows-portable.zip"), 2 * MB..=12 * MB),
    }
}

/// A release version as the UI sends it: digits and dots only (it ends up in a file name).
pub(crate) fn valid_version(v: &str) -> bool {
    !v.is_empty() && v.len() <= 20 && v.chars().all(|c| c.is_ascii_digit() || c == '.') && !v.contains("..")
}

/// The downloaded bytes must match the release asset: same size, same sha256.
pub(crate) fn check_download(bytes: &[u8], size: u64, digest: &str) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    if bytes.len() as u64 != size {
        return Err(format!("下载不完整：{} / {} 字节", bytes.len(), size));
    }
    let want = digest.strip_prefix("sha256:").ok_or("发布页没有提供 sha256 校验值")?;
    let got: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
    if !got.eq_ignore_ascii_case(want) {
        return Err("校验失败：下载的文件与发布页不一致，已丢弃".into());
    }
    Ok(())
}

fn this_kind() -> Result<Kind, String> {
    #[cfg(target_os = "macos")]
    {
        Ok(Kind::MacDmg)
    }
    #[cfg(target_os = "windows")]
    {
        // The installer puts uninstall.exe next to the app; a portable copy has none.
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let installed = exe.parent().is_some_and(|d| d.join("uninstall.exe").exists());
        Ok(if installed { Kind::WinSetup } else { Kind::WinPortable })
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Err("此平台没有安装包".into())
    }
}

/// Run `gh` with the first install location that exists.
fn gh_run(args: &[&str]) -> Result<std::process::Output, String> {
    for gh in gh_paths() {
        if let Ok(out) = std::process::Command::new(gh).args(args).output() {
            if out.status.success() {
                return Ok(out);
            }
            return Err(String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("gh 执行失败").to_string());
        }
    }
    Err("未找到 gh CLI".into())
}

/// Download the release asset for `ver`, verify it and save it into `dest`. Returns the path.
fn fetch_verified(ver: &str, kind: Kind, dest: &std::path::Path) -> Result<String, String> {
    let (name, range) = asset_for(ver, kind);
    let tag = format!("v{ver}");
    let out = gh_run(&["release", "view", &tag, "--repo", REPO, "--json", "assets"])?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("解析失败：{e}"))?;
    let asset = v["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["name"].as_str() == Some(name.as_str())))
        .ok_or_else(|| format!("发布 {tag} 里没有 {name}"))?;
    let size = asset["size"].as_u64().unwrap_or(0);
    if !range.contains(&size) {
        return Err(format!("{name} 的大小 {size} 字节不在正常范围，已停止（可能挂错了文件）"));
    }
    let digest = asset["digest"].as_str().unwrap_or("").to_string();
    let tmp = std::env::temp_dir().join(format!("clipsync-update-{}", clipsync_daemon::model::to_hex(&clipsync_daemon::crypto::random_bytes::<6>())));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let result = (|| {
        gh_run(&["release", "download", &tag, "--repo", REPO, "--pattern", &name, "--dir", &tmp.to_string_lossy(), "--clobber"])?;
        let bytes = std::fs::read(tmp.join(&name)).map_err(|e| format!("读取下载文件失败：{e}"))?;
        check_download(&bytes, size, &digest)?;
        let (path, _) = crate::save_to_dir(dest, &name, &bytes)?;
        Ok::<_, String>(path)
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

fn download_blocking(ver: &str) -> Result<String, String> {
    let kind = this_kind()?;
    let dest = crate::downloads_dir().ok_or("找不到「下载」文件夹")?;
    let path = fetch_verified(ver, kind, &dest)?;
    match kind {
        Kind::MacDmg => {
            crate::spawn_and_reap(std::process::Command::new("open").arg(&path));
        }
        Kind::WinSetup => {
            crate::spawn_and_reap(&mut std::process::Command::new(&path));
        }
        Kind::WinPortable => crate::reveal_in_file_manager(&path),
    }
    Ok(path)
}

/// One-click update: download this platform's installer for `version` with the user's `gh`
/// login, check its size and sha256 against the release, save it to Downloads and open it
/// (the portable build only reveals the zip). Returns the saved path.
#[tauri::command]
pub(crate) async fn download_update(version: String) -> Result<String, String> {
    if !valid_version(&version) {
        return Err("版本号格式不对".into());
    }
    tokio::task::spawn_blocking(move || download_blocking(&version)).await.map_err(|e| e.to_string())?
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[test]
    fn version_must_be_plain() {
        assert!(valid_version("1.0.0"));
        for bad in ["", "1.0.0/../x", "1..0", "1.0.0 -x", "v1.0.0", "1.0.0*"] {
            assert!(!valid_version(bad), "{bad}");
        }
    }

    #[test]
    fn size_range_rejects_the_bare_exe_as_setup() {
        let (name, r) = asset_for("1.0.0", Kind::WinSetup);
        assert_eq!(name, "Clipsync-1.0.0-windows-setup.exe");
        assert!(r.contains(&5_471_542)); // the real v0.9.6 setup
        assert!(!r.contains(&(13 * 1024 * 1024))); // the bare exe v0.8.0 shipped by mistake
        assert!(asset_for("1.0.0", Kind::MacDmg).1.contains(&7_371_747));
        assert!(asset_for("1.0.0", Kind::WinPortable).1.contains(&5_309_709));
    }

    /// Real download of a published release through the local `gh` login (network, slow).
    #[test]
    #[ignore]
    fn fetches_and_verifies_a_real_release() {
        let dir = std::env::temp_dir().join("clipsync-update-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = fetch_verified("0.9.6", Kind::MacDmg, &dir).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 7_371_747);
        assert!(fetch_verified("0.9.6", Kind::WinSetup, &dir).is_ok());
        assert!(fetch_verified("0.0.1", Kind::MacDmg, &dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn download_must_match_size_and_digest() {
        let data = b"abc";
        let good = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(check_download(data, 3, good).is_ok());
        assert!(check_download(data, 4, good).is_err());
        assert!(check_download(b"abd", 3, good).is_err());
        assert!(check_download(data, 3, "").is_err()); // no digest = no install
    }
}
