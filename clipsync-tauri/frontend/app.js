// clipsync front-end — talks to the Rust backend via window.__TAURI__
const T = window.__TAURI__;
const invoke = (c, a) => T.core.invoke(c, a);
// Single download handler for ALL entry points (main card / sidebar button / sidebar row):
// guards against re-clicks while in flight (a download can clone a large item per click), and
// distinguishes a fresh save from a byte-identical re-download so a working download never looks
// like a failure. The backend also reveals the file in Finder/Explorer on success.
async function runDownload(el, id, isFolder, btn) {
  if (!id || el.dataset.busy) return;
  el.dataset.busy = "1";
  let label;
  if (btn) { label = el.textContent; el.textContent = "保存中…"; }
  try {
    const r = await invoke("download_stash", { id });
    const p = (r && r.path) || "";
    if (r && r.already_present) toast("已在下载文件夹（内容相同，未重复保存）：" + p);
    else toast((isFolder ? "已解压到 " : "已保存到 ") + p);
  } catch (e) { toast("下载失败：" + e); }
  finally { delete el.dataset.busy; if (btn) el.textContent = label; }
}
// This same page is loaded in two windows: the main panel ("main") and the standalone
// settings window ("settings"). The settings window renders config-only.
let IS_SETTINGS = false;
try { IS_SETTINGS = T.window.getCurrentWindow().label === "settings"; } catch (e) {}

let tab = "clip";
let search = "";
// Full-text search runs in history.db (text + OCR of images); until its answer arrives the
// list filters by title, so typing never shows a blank list.
let searchKeys = null, searchSeq = 0, searchTimer = null;
function clipMatches(key, title, kind) {
  const q = search.trim().toLowerCase();
  if (!q) return true;
  if (searchKeys) return searchKeys.has(key);
  return kind !== "img" && (title || "").toLowerCase().includes(q);
}
function setSearch(v, rerender) {
  search = v; searchKeys = null;
  if (searchTimer) clearTimeout(searchTimer);
  rerender();
  const q = v.trim();
  if (!q) return;
  const seq = ++searchSeq;
  searchTimer = setTimeout(async () => {
    try {
      const keys = await invoke("search_history", { q });
      if (seq === searchSeq) { searchKeys = new Set(keys); rerender(); }
    } catch (e) { /* keep the title filter */ }
  }, 150);
}
let cfg = {};
let unreadSeen = 0;   // newest unread_copy_at already shown
let lastState = { history: [], stash: [], device: "" };
let pinned = false;
let toolbarTab = null;   // which tab's toolbar is currently mounted
let lastRev = "";        // revision gate — only re-render when content changed
let selIndex = -1;       // keyboard-selected clip index (clip tab)
let appVer = "";         // current app version (from the Rust app_version command)

const esc = (s) => (s || "").replace(/[&<>"]/g, (m) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[m]));
function rel(ts) {
  const s = Math.floor((Date.now() - ts) / 1000);
  if (s < 5) return "刚刚";
  if (s < 60) return s + "秒前";
  if (s < 3600) return Math.floor(s / 60) + "分钟前";
  return Math.floor(s / 3600) + "小时前";
}
function human(n) {
  if (n < 1024) return n + " B";
  if (n < 1048576) return Math.round(n / 1024) + " KB";
  return (n / 1048576).toFixed(1) + " MB";
}
function toast(msg) {
  const t = document.getElementById("toast");
  t.textContent = msg;
  t.classList.add("show");
  clearTimeout(t._h);
  t._h = setTimeout(() => t.classList.remove("show"), 2200);
}
function emptyHtml(title, sub) {
  return `<div class="empty"><div class="empty-icon"><div class="empty-glyph"></div></div><div><div class="empty-title">${title}</div><div class="empty-sub">${sub}</div></div></div>`;
}

// Toolbar is mounted once per tab so the search field keeps focus across refreshes.
function ensureToolbar() {
  if (toolbarTab === tab) return;
  toolbarTab = tab;
  const tr = document.getElementById("toolrow");
  if (tab === "clip") {
    // search is now persistent in the popover header (design 03, search-first); clip toolrow is empty.
    tr.innerHTML = "";
  } else {
    tr.innerHTML = `<div class="mini" id="addBtn">➕ 添加文件</div><div class="mini" id="addFolderBtn">📁 添加文件夹</div>`;
    document.getElementById("addBtn").onclick = pickStashFiles;
    document.getElementById("addFolderBtn").onclick = pickStashFolder;
  }
}

// One implementation for both entry points (popover 收纳箱 tab, main-window 收纳箱 view).
async function pickStashFiles() {
  try {
    const r = await invoke("add_stash");
    const added = (r && r.added) || 0, big = (r && r.too_big) || 0;
    if (added && big) toast(`已加入收纳箱 ${added} 个，同步中；${big} 个超过 100MB 上限，没有加入`);
    else if (added) toast(`已加入收纳箱 ${added} 个，同步中`);
    else if (big) toast(`${big} 个文件超过 100MB 上限，没有加入`);
    // nothing picked (cancelled): stay quiet
  } catch (e) { toast("添加失败：" + e); }
}
async function pickStashFolder() {
  try {
    const n = await invoke("add_stash_folder");
    if (n > 0) toast("文件夹已打包加入收纳箱，同步中");
  } catch (e) { toast("添加失败：" + e); }
}

function renderConn(status) {
  const map = { 0: ["off", "离线"], 1: ["connecting", "连接中"], 2: ["online", "已同步"] };
  const s = map[status] || map[0];
  // when online, carry the online-peer count in the chip (Snapslate-style informative sub-chip);
  // falls back to the bare state word when the device roster isn't loaded yet.
  let text = s[1], title = "同步状态：" + s[1];
  if (cfg.needs_repair) { s[0] = "off"; text = "⚠ 需要重新配对"; title = "另一台设备更换了密钥。这台设备需要重新配对"; }
  else if (status === 2 && cfg.roster_fresh) {   // never count peers from a stale roster
    const n = (cfg.devices || []).filter((d) => d.online && !d.is_self).length;
    if (n > 0) text += ` · ${n} 台设备`;
  }
  for (const id of ["connStatus", "connStatus2", "connStatus3"]) {   // popover / notesview sidebar / quick-settings
    const el = document.getElementById(id);
    if (!el) continue;
    el.className = "sync-pill " + s[0];
    el.textContent = text;
    el.title = title;
  }
}

async function refresh() {
  let st;
  try { st = await invoke("get_state"); } catch (e) { return false; } // 失败不提交 revision，下一 tick 重试
  lastState = st;
  // 引擎异常（如设备身份持久化失败）优先于一切连接状态显示——离线 ≠ 网络问题。
  // 持久 chip + title 承载详情（不在此 toast——refresh 高频触发会刷屏）。
  if (st.engine_error) {
    for (const id of ["connStatus", "connStatus2", "connStatus3"]) {
      const el = document.getElementById(id);
      if (!el) continue;
      el.className = "sync-pill off";
      el.textContent = "⚠ 引擎未启动";
      el.title = st.engine_error;
    }
  } else {
    renderConn(st.sync_status);
  }
  document.querySelector('[data-tab="clip"]').textContent = `剪贴板 (${st.history.length})`;
  document.querySelector('[data-tab="stash"]').textContent = `收纳箱 (${st.stash.length})`;
  ensureToolbar();
  renderList(st);
  renderNotes();   // large-window 2-pane browser (no-op when its DOM is hidden)
  // A copy the source app never delivered was not synced: say so, or it is lost silently.
  if (st.unread_copy_at > unreadSeen) {
    unreadSeen = st.unread_copy_at;
    if (Date.now() - unreadSeen < 600000) toast("有一次复制没有读到内容（来源应用没有响应），没有同步。请再复制一次");
  }
  return true;
}

// Bring `box` to `rows` ([key, html] in order) touching only what differs: an unchanged row keeps
// its element (and its click handlers, hover, armed confirm). One new clip in a 200-row list used
// to rebuild every row, longer than a 120 Hz frame. `bind(root)` wires the newly built rows.
// Any other writer of box.innerHTML must go through setPlain, or the row map goes stale.
function syncRows(box, rows, bind) {
  const old = box._rows || new Map(), next = new Map(), fresh = [];
  if (!box._rows) box.textContent = "";
  for (const [k0, html] of rows) {
    let k = k0; while (next.has(k)) k += "'";   // legacy rows without a fingerprint can share a key
    const el = old.get(k);
    if (el && el._html === html) next.set(k, el);
    else { next.set(k, null); fresh.push([k, html]); }
  }
  if (fresh.length) {
    const t = document.createElement("template");
    t.innerHTML = fresh.map((f) => f[1]).join("");
    const els = Array.from(t.content.children);
    bind(t.content);
    fresh.forEach(([k, html], i) => { els[i]._html = html; next.set(k, els[i]); });
  }
  for (const [k, el] of old) if (next.get(k) !== el) el.remove();
  let cur = box.firstElementChild;
  for (const el of next.values()) {
    if (el === cur) cur = cur.nextElementSibling;
    else box.insertBefore(el, cur);
  }
  box._rows = next;
}
function setPlain(box, html) { box._rows = null; box.innerHTML = html; }

function renderList(st) {
  const list = document.getElementById("list");
  const appEl = document.getElementById("app");
  const st0 = list ? list.scrollTop : 0; // keep the user's scroll position across re-renders
  if (appEl) appEl.classList.remove("aurora");
  if (tab === "clip") {
    let items = st.history.slice().reverse();
    items = items.filter((i) => clipMatches(i.key, i.title, i.kind));
    items.sort((a, b) => (b.pinned ? 1 : 0) - (a.pinned ? 1 : 0)); // pinned first (stable sort keeps recency within each group)
    if (items.length === 0) {
      const unconfigured = !cfg.has_token || !cfg.has_group_key;
      setPlain(list, unconfigured
        ? emptyHtml("欢迎使用 Clipsync", "先链接你的第一台设备，剪贴板历史就开始跨设备同步了")
        : emptyHtml("还没有内容", "复制文字或图片，就会同步到这里。"));
      if (unconfigured) {
        // 首启引导：未配置时旧文案「复制就会同步」是假的（引擎没起）——CTA 直达配对版块
        const cta = document.createElement("div");
        cta.className = "mini";
        cta.style.cssText = "margin:12px auto 0;display:inline-block;cursor:pointer;";
        cta.textContent = "链接第一台设备 →";
        cta.onclick = () => {
          try { localStorage.setItem("focusSection", "pair"); } catch (_) {}
          invoke("open_settings").catch(() => {});
        };
        const emptyEl = list.querySelector(".empty");
        if (emptyEl) emptyEl.appendChild(cta);
      }
      if (appEl) appEl.classList.add("aurora");
      return;
    }
    syncRows(list, items.map((i) => {
      const badge = i.kind === "img"
        ? `<div class="badge img">${i.image ? `<img src="${esc(i.image)}"/>` : ""}</div>`
        : `<div class="badge ${i.kind}">${i.kind.toUpperCase()}</div>`;
      const who = i.device || (i.from_self ? "本机" : "远端");
      return [i.key, `<div class="card${i.pinned ? " pinned" : ""}" data-copy="${i.key}" title="${esc((i.title || "").slice(0, 500))}">${badge}<div class="card-main"><div class="card-title">${esc(i.title)}</div><div class="card-meta">${esc(who)} · ${rel(i.ts)}</div></div><div class="card-pin${i.pinned ? " on" : ""}" data-pin="${i.key}" title="${i.pinned ? "取消置顶" : "置顶"}">📌</div></div>`];
    }), (root) => {
    root.querySelectorAll("[data-copy]").forEach((el) => el.onclick = async () => {
      // popover is a quick-paste surface: copy + close (the disappearing window is the
      // confirmation, so no toast). Window mode keeps the panel open + toasts.
      if (document.body.classList.contains("popover")) copyByKey(el.dataset.copy, true);
      else { try { await invoke("copy_item", { key: el.dataset.copy }); toast("已复制到剪贴板"); } catch (e) { toast("复制失败：" + e); } }
    });
    root.querySelectorAll("[data-pin]").forEach((el) => el.onclick = async (e) => {
      e.stopPropagation(); // don't trigger the card's copy handler
      try { await invoke("toggle_pin", { key: el.dataset.pin }); lastRev = ""; refresh(); }
      catch (err) { toast("置顶失败：" + err); }
    });
    });
    highlightSel();
    list.scrollTop = st0;
  } else {
    const items = st.stash.slice().reverse();
    if (items.length === 0) { setPlain(list, emptyHtml("收纳箱是空的", "添加文件/文件夹/图片，所有设备都能看到并下载。")); return; }
    syncRows(list, items.map((s) => {
      const isImg = s.mime.startsWith("image/");
      const isFolder = s.mime === "application/x-clipsync-folder+zip";
      const badge = isImg ? `<div class="badge img">${s.image ? `<img src="${esc(s.image)}"/>` : ""}</div>`
        : isFolder ? `<div class="badge file">📁</div>` : `<div class="badge file">📄</div>`;
      const st = s.status === "uploading" ? ` · <span class="stash-st up">⏳ 上传中</span>`
        : s.status === "failed" ? ` · <span class="stash-st fail">⚠️ 上传失败</span>` : "";
      const dl = isFolder
        ? `<div class="card-btn primary" data-dl="${esc(s.id)}" data-folder="1">解压下载</div>`
        : `<div class="card-btn primary" data-dl="${esc(s.id)}">下载</div>`;
      return ["s:" + s.id, `<div class="card">${badge}<div class="card-main"><div class="card-title">${esc(s.name)}</div><div class="card-meta">${human(s.size)} · ${esc(s.device || "设备")} · ${rel(s.ts)}${st}</div></div><div class="card-act">${dl}<div class="card-btn" data-del="${esc(s.id)}">删除</div></div></div>`];
    }), (root) => {
    root.querySelectorAll("[data-dl]").forEach((el) => el.onclick = () => runDownload(el, el.dataset.dl, !!el.dataset.folder, true));
    root.querySelectorAll("[data-del]").forEach((el) => el.onclick = async () => {
      armConfirm(el, "确认删除？", async () => {
        try { await invoke("delete_stash", { id: el.dataset.del }); lastRev = ""; refresh(); }
        catch (e) { toast("删除未成功：" + e); }
      });
    });
    });
    list.scrollTop = st0;
  }
}

// tabs
document.querySelectorAll(".seg-item").forEach((el) => el.onclick = () => {
  document.querySelectorAll(".seg-item").forEach((x) => x.classList.remove("active"));
  el.classList.add("active");
  tab = el.dataset.tab;
  selIndex = -1;
  ensureToolbar();
  renderList(lastState);
});

// 两段式确认（webview 安全，不依赖 confirm()）：第一次点击武装 3 秒，第二次点击执行。
// 计时器存在元素上并在重新武装时清除——否则旧计时器会提前解除新一轮武装。
function armConfirm(el, label, fn) {
  const disarm = () => {
    el.dataset.arm = "";
    el.textContent = el.dataset.orig || el.textContent;
    if (el._armTimer) { clearTimeout(el._armTimer); el._armTimer = null; }
  };
  if (el.dataset.arm === "1") {
    disarm();
    fn();
    return;
  }
  el.dataset.arm = "1";
  el.dataset.orig = el.textContent;
  el.textContent = label;
  if (el._armTimer) clearTimeout(el._armTimer);
  el._armTimer = setTimeout(disarm, 3000);
}

// config sheet
const sheet = document.getElementById("sheet");
// Open the config UI as a standalone settings window on BOTH platforms — a single
// scrolling macOS-prefs-style page. The Windows blank/hang was a non-async command
// deadlock (fixed: open_settings is now async), not the second window itself.
function openConfigPanel() {
  invoke("open_settings").catch(() => {});
}
// popover ⚙ → in-place quick settings (design 04); everywhere else → full settings window (design 02)
document.getElementById("openConfig").onclick = () => {
  if (document.body.classList.contains("popover")) openQuickSettings();
  else openConfigPanel();
};
document.getElementById("closeConfig").onclick = () => {
  cancelHotkeyCapture();
  if (IS_SETTINGS) { try { T.window.getCurrentWindow().close(); } catch (e) {} }
  else sheet.classList.remove("show");
};
// 清空 lives in 配置 → 存储 now (moved out of the quick-paste toolrow)
{ const ch = document.getElementById("clearHistoryBtn"); if (ch) ch.onclick = async () => {
  armConfirm(ch, "确认清空（含置顶）？", async () => {
    try { await invoke("clear_history"); lastRev = ""; refresh(); } catch (e) { toast("清空失败：" + e); }
  });
}; }

// ---- app-level keyboard shortcuts (any view, both windows; not gated by the clipboard
// nav handler). ⌘W close settings / hide panel · ⌘, open settings (macOS standard) ·
// ⌘⇧P toggle 置顶 keep-on-top (main panel only). ----
document.addEventListener("keydown", (e) => {
  if (!(e.metaKey || e.ctrlKey)) return;
  const k = (e.key || "").toLowerCase();
  if (k === "w") {
    e.preventDefault();
    try { IS_SETTINGS ? T.window.getCurrentWindow().close() : T.window.getCurrentWindow().hide(); } catch (_) {}
  } else if (k === ",") {
    e.preventDefault();
    openConfigPanel();
  } else if (e.shiftKey && k === "p") {
    e.preventDefault();
    if (!IS_SETTINGS) togglePin();
  } else if (k === "f" && !e.shiftKey) {
    if (IS_SETTINGS || sheet.classList.contains("show")) return; // no clipboard search in the settings window
    e.preventDefault();
    const si = document.getElementById(document.body.classList.contains("popover") ? "searchInput" : "nvSearch");
    if (si) si.focus();
  }
});
// custom title-bar ✕ on the settings window
{ const sc = document.getElementById("settingsClose"); if (sc) sc.onclick = () => { try { T.window.getCurrentWindow().close(); } catch (_) {} }; }

// The app's landing view is always the main clipboard list. The config panel is a
// transient overlay, so whenever the panel is HIDDEN (popover blur-hide, Esc, tray
// toggle, ⌘V-paste close, app hide), dismiss config and reset tab/search/selection —
// reopening then always lands on a clean main view instead of wherever you left off.
// visibilitychange fires on macOS when the window is ordered out (hidden/occluded),
// which is exactly "exited"; mere focus loss in window mode does NOT hide, so it won't
// wrongly reset while you're mid-config and just switched apps.
function resetToMain() {
  cancelHotkeyCapture();
  sheet.classList.remove("show");
  document.body.classList.remove("qs-open");   // dismiss in-place quick settings (popover)
  search = ""; searchKeys = null; searchSeq++;
  selIndex = -1;
  if (tab !== "clip") {
    tab = "clip";
    document.querySelectorAll(".seg-item").forEach((x) => x.classList.toggle("active", x.dataset.tab === "clip"));
  }
  ensureToolbar();
  const si = document.getElementById("searchInput"); if (si) si.value = "";
  renderList(lastState);
}
// main-window only: the settings window must never reset/hide itself this way.
if (!IS_SETTINGS) {
  document.addEventListener("visibilitychange", () => { if (document.hidden) resetToMain(); });
  if (T && T.event && T.event.listen) {
    // Rust emits "reset-view" on every user-initiated reopen (hotkey / tray) — backstop
    // in case visibilitychange doesn't fire on a given hide path.
    T.event.listen("reset-view", () => resetToMain());
    // the settings window changed theme / panel_mode — re-apply live on the main window
    T.event.listen("config-changed", async () => {
      try { const c = await invoke("get_config"); if (c) cfg = c; } catch (e) { return; }
      applyTheme(cfg.theme || "dark");
      document.body.classList.toggle("popover", (cfg.panel_mode || "window") === "popover");
      lastRev = ""; refresh();
    });
  }
}

// config section nav (settings window side-nav, design 02) — one section at a time + title
function activateSection(sec) {
  const tab = document.querySelector(`#cfgNav .cfg-tab[data-sec="${sec}"]`);
  document.querySelectorAll("#cfgNav .cfg-tab").forEach((x) => x.classList.toggle("active", x === tab));
  document.querySelectorAll(".cfg-sec").forEach((s) => s.classList.toggle("active", s.dataset.sec === sec));
  const title = document.getElementById("cfgTitle");
  if (title && tab) title.textContent = tab.textContent;
}
document.querySelectorAll("#cfgNav .cfg-tab").forEach((t) => t.onclick = () => activateSection(t.dataset.sec));

function setToggle(id, on) { document.getElementById(id).classList.toggle("on", !!on); }
function applyConfigUI() {
  setToggle("t-sync", cfg.sync_enabled);
  setToggle("t-image", cfg.image_sync);
  const days = cfg.retention_days ?? 0;
  document.querySelectorAll("#daysSeg .seg-opt").forEach((o) => o.classList.toggle("active", Number(o.dataset.days) === days));
  setToggle("t-secrets", cfg.detect_secrets);
  setToggle("t-uc", cfg.forward_universal_clipboard);
  setToggle("t-autopaste", cfg.auto_paste);
  for (const [id, key] of [["ignoreApps", "ignore_apps"], ["ignoreRegex", "ignore_regex"]]) {
    const ta = document.getElementById(id);
    if (ta && document.activeElement !== ta) ta.value = (cfg[key] || []).join("\n"); // never clobber typing
  }
  { const is = document.getElementById("ignoreStatus");
    if (is) { const bad = cfg.bad_patterns || []; is.className = "pair-status" + (bad.length ? " bad" : "");
      is.textContent = bad.length ? "这些规则无效，已忽略：" + bad.join("、") : ""; } }
  setToggle("t-launch", cfg.launch_at_login);
  document.getElementById("retention").value = cfg.retention || 200;
  document.getElementById("retentionVal").textContent = cfg.retention || 200;
  updateSliderFill();
  renderDevices();
  renderPairCode();
  document.querySelectorAll("#themeSeg .seg-opt").forEach((o) => o.classList.toggle("active", o.dataset.theme === (cfg.theme || "dark")));
  const pm = cfg.panel_mode || "window";
  document.querySelectorAll("#modeSeg .seg-opt").forEach((o) => o.classList.toggle("active", o.dataset.mode === pm));
  document.body.classList.toggle("popover", pm === "popover");
  const warn = document.getElementById("cfgWarn");
  if (!cfg.has_token || !cfg.has_group_key) {
    warn.style.display = "block";
    warn.textContent = "尚未配置同步 — 到下方「配对」版块链接一台已有设备即可开始（密钥经加密握手传输，无需手改配置文件）。";
  } else if (cfg.needs_repair) {
    warn.style.display = "block";
    warn.textContent = "另一台设备移除了一台设备，并更换了密钥。这台设备收不到新内容。要恢复同步，请到「配对」版块，用那台设备的短码重新链接。";
  } else warn.style.display = "none";
  { const b = document.getElementById("keyStoreBadge"), sub = document.getElementById("keyStoreSub");
    if (b && sub) {
      if (cfg.secrets_in_keychain) {
        b.textContent = "系统钥匙串"; b.className = "pill-status green";
        sub.textContent = document.documentElement.classList.contains("win") ? "令牌和密钥存放在 Windows 凭据管理器" : "令牌和密钥存放在 macOS 钥匙串";
      } else {
        b.textContent = "配置文件"; b.className = "pill-status amber";
        sub.textContent = cfg.secret_warning || "令牌和密钥存放在本机配置文件里";
      }
    } }
  const e2ee = document.getElementById("e2eeBadge");
  const e2eeSub = document.getElementById("e2eeSub");
  if (e2ee && e2eeSub) {
    if (cfg.has_group_key) {
      e2ee.innerHTML = '<span class="lock-ico"></span>已启用'; e2ee.className = "pill-status green";
      e2eeSub.textContent = "XChaCha20-Poly1305 · 中转服务器只见密文";
    } else {
      e2ee.textContent = "未加密"; e2ee.className = "pill-status amber";
      e2eeSub.textContent = "未配置密钥 — 同步未加密";
    }
  }
  // about / update section
  setToggle("t-autoupdate", cfg.auto_update_check);
  if (appVer) { for (const id of ["verNum", "cfgSideVer", "qsVer"]) { const e = document.getElementById(id); if (e) e.textContent = "v" + appVer; } }
  // settings-window sidebar footer status: online count + E2EE
  { const ss = document.getElementById("cfgSideStatus");
    if (ss) { const on = (cfg.devices || []).filter((d) => d.online).length;
      const who = cfg.roster_fresh ? `${on} 台在线` : "设备状态未知";
      ss.className = "sync-pill online"; ss.textContent = `${who} · ${cfg.has_group_key ? "端到端加密" : "未加密"}`; } }
  applyTheme(cfg.theme || "dark");
  renderHotkey();
}
// paint the retention slider's filled track (blue) + white thumb (design: 存储 卡)
function updateSliderFill() {
  const r = document.getElementById("retention");
  if (!r) return;
  const pct = ((Number(r.value) - Number(r.min)) / (Number(r.max) - Number(r.min))) * 100;
  r.style.background = `linear-gradient(to right, var(--cs-blue) 0%, var(--cs-blue) ${pct}%, rgba(255,255,255,0.14) ${pct}%, rgba(255,255,255,0.14) 100%)`;
}
function renderDevices() {
  const el = document.getElementById("deviceList");
  if (!el) return;
  const all = cfg.devices || [];
  let hidden = cfg.hidden_devices || [];
  // a removed device that came back ONLINE is a live device — un-remove it for good
  const revive = all.filter((d) => d.online && hidden.includes(d.device_id)).map((d) => d.device_id);
  if (revive.length) {
    hidden = hidden.filter((x) => !revive.includes(x));
    // revive 不走 patchCfg（其失败回滚+重渲染会让 revive 再次发起保存形成重试环）——
    // 直发即可：失败也无妨，下一次渲染天然再试（自愈语义）。renderDevices 是同步函数。
    invoke("set_config", { patch: { hidden_devices: hidden } }).then(() => { cfg.hidden_devices = hidden; }).catch(() => {});
  }
  const visible = all.filter((d) => d.online || !hidden.includes(d.device_id));
  if (!visible.length) {
    el.innerHTML = `<div class="dev-empty"><div class="row-sub">同账号 + 同 group_key 的设备会自动出现在这里。</div></div>`;
    return;
  }
  // ★ roster_fresh=false: this session has no roster from the relay yet (startup, or OUR link
  // dropped). Every row is UNKNOWN — not offline — and nothing may be removed or folded on the
  // strength of it. Uses the last-known state only to grey the dot.
  const known = !!cfg.roster_fresh;
  // fold same-name offline duplicates of an online device into one collapsed 「N 条旧记录」 row
  // (design 02: 同名设备的历史配对默认折叠, humanized time — not flattened into the main list).
  const onlineNames = new Set(visible.filter((d) => d.online).map((d) => d.label || "设备"));
  const stale = known ? visible.filter((d) => !d.online && !d.is_self && onlineNames.has(d.label || "设备")) : [];
  const staleIds = new Set(stale.map((d) => d.device_id));
  const primary = visible.filter((d) => !staleIds.has(d.device_id));
  const rowHtml = (d) => {
    const name = esc(d.label || "设备");
    const self = d.is_self ? `<span class="dev-self">这台</span>` : "";
    const stat = !known
      ? `<div class="dev-stat off"><span class="d"></span>状态未知</div>`
      : d.online
      ? `<div class="dev-stat on"><span class="d"></span>在线</div>`
      : `<div class="dev-stat off"><span class="d"></span>${d.last_seen ? esc(rel(d.last_seen)) : "离线"}</div>`;
    // remove (forget) only offline, non-self devices — a live device can't be removed, and a
    // device whose state is unknown must not be offered for removal as if it were offline
    const del = (known && !d.online && !d.is_self && d.device_id)
      ? `<div class="dev-del" data-del-dev="${esc(d.device_id)}" title="从列表移除（该设备再次上线会重新出现）">✕</div>` : "";
    // 移出 = a real removal: the group key is rotated and the device can no longer read new clips
    const rm = (known && !d.is_self && d.device_id) ? `<div class="dev-rm" data-rm-dev="${esc(d.device_id)}" title="移出同步组并更换密钥">移出</div>` : "";
    return `<div class="dev-row${d.online ? "" : " offline"}"><div class="dev-box"><span class="dev-ic"></span></div><div class="dev-name"><span class="nm">${name}</span>${self}</div>${stat}${rm}${del}</div>`;
  };
  let html = `<div class="group">${primary.map(rowHtml).join("")}</div>`;
  if (stale.length) {
    const names = stale.map((d) => esc(d.label || "设备")).join("、");
    html += `<div class="dev-stale"><div class="dev-stale-main"><div class="dev-stale-t">${stale.length} 条旧记录</div><div class="dev-stale-s">同名设备的历史配对（${names}），默认折叠</div></div><div class="btn ghost" id="devStaleClear">清理</div></div>`;
  }
  el.innerHTML = html;
  el.querySelectorAll("[data-del-dev]").forEach((b) => b.onclick = async (e) => {
    e.stopPropagation();
    const id = b.dataset.delDev;
    const hid = (cfg.hidden_devices || []).filter((x) => x !== id);
    hid.push(id);
    // 不预改 cfg：patchCfg 自己 assign 并负责失败回滚（预改会让 prev 快照到新值）
    if (await patchCfg({ hidden_devices: hid })) {
      renderDevices();
      toast("已从列表移除");
    } // 失败时 patchCfg 已回滚并提示——不再叠加「已移除」的假成功提示
  });
  el.querySelectorAll("[data-rm-dev]").forEach((b) => b.onclick = (e) => { e.stopPropagation(); openRemoveDialog(b.dataset.rmDev); });
  const sc = document.getElementById("devStaleClear");
  if (sc) sc.onclick = async () => {
    const hid = (cfg.hidden_devices || []).slice();
    stale.forEach((d) => { if (d.device_id && !hid.includes(d.device_id)) hid.push(d.device_id); });
    if (await patchCfg({ hidden_devices: hid })) { renderDevices(); toast("已清理旧记录"); }
  };
}
// Device removal confirm. Only THIS device gets the new key (rekey.rs): the dialog names every
// other device, because each one must pair again.
function openRemoveDialog(id) {
  const all = cfg.devices || [];
  const t = all.find((d) => d.device_id === id);
  if (!t) return;
  const name = esc(t.label || "设备");
  const others = all.filter((d) => !d.is_self && d.device_id !== id).map((d) => esc(d.label || "设备"));
  document.getElementById("rmTitle").textContent = `把「${t.label || "设备"}」移出同步组？`;
  document.getElementById("rmBody").innerHTML =
    `<p>本机会换用新密钥。${name} 之后读不到新的剪贴内容和收纳箱文件。</p>` +
    (others.length ? `<p class="warn-list">其余设备也要重新配对，才能继续同步：${others.join("、")}。在每台设备上输入本机的配对短码。</p>` : "") +
    `<p>${name} 仍能连上中转服务器，但只能看到密文。</p>`;
  const mask = document.getElementById("rmDialog");
  const ok = document.getElementById("rmOk");
  mask.classList.add("show");
  document.getElementById("rmCancel").onclick = () => mask.classList.remove("show");
  ok.onclick = async () => {
    if (ok.dataset.busy) return;
    ok.dataset.busy = "1"; ok.textContent = "正在更换密钥…";
    try {
      const others = await invoke("remove_device", { deviceId: id });
      mask.classList.remove("show");
      toast(others.length ? `已移出 ${t.label || "设备"}。请在这些设备上重新配对：${others.join("、")}` : `已移出 ${t.label || "设备"}，密钥已更换`);
    } catch (err) {
      toast("移出失败：" + err);
    } finally { delete ok.dataset.busy; ok.textContent = "移出并更换密钥"; }
  };
}
async function patchCfg(p) {
  const prev = {};
  for (const k of Object.keys(p)) prev[k] = cfg[k];
  Object.assign(cfg, p);
  try { await invoke("set_config", { patch: p }); return true; }
  catch (e) {
    // 失败回滚：后端是「先执行后落盘」，失败时什么也没生效——开关绝不说谎。
    Object.assign(cfg, prev);
    try { applyConfigUI(); } catch (_) {}
    toast("保存失败：" + e);
    return false;
  }
}
function bindToggle(id, key) {
  document.getElementById(id).onclick = async () => {
    const v = !document.getElementById(id).classList.contains("on");
    setToggle(id, v);
    await patchCfg({ [key]: v });
  };
}
bindToggle("t-sync", "sync_enabled");
bindToggle("t-image", "image_sync");
bindToggle("t-secrets", "detect_secrets");
bindToggle("t-uc", "forward_universal_clipboard");
bindToggle("t-autopaste", "auto_paste");
document.querySelectorAll("#daysSeg .seg-opt").forEach((o) => o.onclick = async () => {
  const d = Number(o.dataset.days);
  document.querySelectorAll("#daysSeg .seg-opt").forEach((x) => x.classList.toggle("active", x === o));
  if (!(await patchCfg({ retention_days: d }))) applyConfigUI();
});
for (const [id, key] of [["ignoreApps", "ignore_apps"], ["ignoreRegex", "ignore_regex"]]) {
  const ta = document.getElementById(id);
  if (ta) ta.onchange = async () => {
    const list = ta.value.split("\n").map((x) => x.trim()).filter(Boolean);
    const st = document.getElementById("ignoreStatus");
    if (await patchCfg({ [key]: list })) {
      try { Object.assign(cfg, await invoke("get_config")); } catch (_) {}
      applyConfigUI();
      if (st && !(cfg.bad_patterns || []).length) { st.className = "pair-status"; st.textContent = "已保存"; }
    }
  };
}
bindToggle("t-launch", "launch_at_login");

const ret = document.getElementById("retention");
ret.oninput = () => { document.getElementById("retentionVal").textContent = ret.value; updateSliderFill(); };
ret.onchange = async () => { await patchCfg({ retention: Number(ret.value) }); };

document.querySelectorAll("#themeSeg .seg-opt").forEach((o) => o.onclick = async () => {
  document.querySelectorAll("#themeSeg .seg-opt").forEach((x) => x.classList.remove("active"));
  o.classList.add("active");
  applyTheme(o.dataset.theme);
  await patchCfg({ theme: o.dataset.theme });
});

// floating mode (big window vs menu-bar popover)
document.querySelectorAll("#modeSeg .seg-opt").forEach((o) => o.onclick = async () => {
  document.querySelectorAll("#modeSeg .seg-opt").forEach((x) => x.classList.remove("active"));
  o.classList.add("active");
  const m = o.dataset.mode;
  cfg.panel_mode = m;
  document.body.classList.toggle("popover", m === "popover");
  try { await invoke("set_panel_mode", { mode: m }); } catch (e) { toast("切换失败：" + e); }
});

function applyTheme(t) {
  const real = t === "system" ? (matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark") : t;
  document.documentElement.dataset.theme = real;
}

// ---- global hotkey: display the bound accelerator + record a new one in-panel ----
const IS_MAC = /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent || "");
let hkRecording = false;

// accelerator token -> display glyph (platform-aware)
function hotkeyGlyphs(accel) {
  const mac = { CommandOrControl: "⌘", CmdOrCtrl: "⌘", Command: "⌘", Cmd: "⌘", Super: "⌘", Meta: "⌘", Control: "⌃", Ctrl: "⌃", Alt: "⌥", Option: "⌥", Shift: "⇧" };
  const win = { CommandOrControl: "Ctrl", CmdOrCtrl: "Ctrl", Command: "⊞", Cmd: "⊞", Super: "⊞", Meta: "⊞", Control: "Ctrl", Ctrl: "Ctrl", Alt: "Alt", Option: "Alt", Shift: "Shift" };
  const m = IS_MAC ? mac : win;
  return (accel || "").split("+").filter(Boolean).map((t) => m[t] || t);
}
function renderHotkey() {
  const el = document.getElementById("hotkeyCap");
  if (!el || hkRecording) return;
  el.innerHTML = hotkeyGlyphs(cfg.hotkey || "CommandOrControl+Shift+V").map((p) => `<div class="keycap">${esc(p)}</div>`).join("");
}
// KeyboardEvent.code -> Tauri accelerator key token
function codeToKey(code) {
  if (/^Key[A-Z]$/.test(code)) return code.slice(3);
  if (/^Digit[0-9]$/.test(code)) return code.slice(5);
  if (/^F([1-9]|1[0-9]|2[0-4])$/.test(code)) return code;
  return { Space: "Space", Enter: "Enter", Tab: "Tab", Backspace: "Backspace",
    ArrowUp: "Up", ArrowDown: "Down", ArrowLeft: "Left", ArrowRight: "Right",
    Minus: "Minus", Equal: "Equal", Comma: "Comma", Period: "Period", Slash: "Slash" }[code] || null;
}
async function startHotkeyCapture() {
  if (hkRecording) return;
  try { await invoke("suspend_hotkey"); } catch (e) {} // let raw keys reach the page
  hkRecording = true;
  const el = document.getElementById("hotkeyCap");
  if (el) { el.classList.add("recording"); el.innerHTML = `<div class="keycap rec">按下组合键… Esc 取消</div>`; }
}
async function cancelHotkeyCapture() {
  if (!hkRecording) return;
  hkRecording = false;
  const el = document.getElementById("hotkeyCap");
  if (el) el.classList.remove("recording");
  // re-arm the previous binding; a failure here must be audible (no silent hotkey-less state)
  try { await invoke("set_hotkey", { accel: cfg.hotkey || "CommandOrControl+Shift+V" }); }
  catch (e) { toast("快捷键恢复失败（当前无快捷键，请重新设置）：" + e); }
  renderHotkey();
}
async function commitHotkey(accel) {
  hkRecording = false;
  const el = document.getElementById("hotkeyCap");
  if (el) el.classList.remove("recording");
  const prev = cfg.hotkey || "CommandOrControl+Shift+V";
  try { await invoke("set_hotkey", { accel }); cfg.hotkey = accel; toast("快捷键已更新 " + hotkeyGlyphs(accel).join("")); }
  catch (e) {
    // OS 级冲突等失败：回滚显示并重挂旧绑定；重挂也失败要如实说（当前无快捷键），
    // 绝不留「快捷键静默失效」状态。
    try { await invoke("set_hotkey", { accel: prev }); toast("设置失败（可能与其他应用冲突），已保留原快捷键：" + e); }
    catch (e2) { toast("设置失败，原快捷键恢复也失败（当前无快捷键，请重新设置）：" + e2); }
  }
  renderHotkey();
}
document.addEventListener("keydown", (e) => {
  if (!hkRecording) return;
  e.preventDefault(); e.stopPropagation();
  if (e.key === "Escape") { cancelHotkeyCapture(); return; }
  if (["Shift", "Control", "Alt", "Meta", "CapsLock"].includes(e.key)) return; // wait for the non-modifier key
  const key = codeToKey(e.code);
  if (!key) { toast("不支持的按键"); return; }
  const mods = [];
  if (e.metaKey || e.ctrlKey) mods.push("CommandOrControl");
  if (e.altKey) mods.push("Alt");
  if (e.shiftKey) mods.push("Shift");
  if (!mods.length) { toast("至少要含一个修饰键（⌘/Ctrl/⌥/⇧）"); return; }
  commitHotkey([...mods, key].join("+"));
}, true);
{
  const hk = document.getElementById("hotkeyCap");
  if (hk) hk.onclick = startHotkeyCapture;
}

// ---- device pairing (copy-paste short code) ----
async function renderPairCode() {
  const el = document.getElementById("pairCode");
  if (!el) return;
  try {
    el.textContent = await invoke("generate_pair_code");
    el.dataset.ok = "1"; el.style.cursor = "pointer";
  } catch (e) {
    el.textContent = "（本机尚未配置，无法生成配对码）";
    el.dataset.ok = ""; el.style.cursor = "default";
  }
}
{
  const pc = document.getElementById("pairCode");
  if (pc) pc.onclick = async () => {
    if (pc.dataset.ok !== "1") return;
    // 配对码含 E2EE 根密钥：走 Rust 侧私密写入（macOS Concealed+Transient /
    // Windows 排除监视），不进历史、不同步到其他设备、第三方剪贴板管理器也忽略。
    try { await invoke("copy_secret_text", { text: pc.textContent }); toast("已复制配对码（私密模式：不进历史/不同步）"); }
    catch (e) { toast("复制失败：" + e); }
  };
  const pi = document.getElementById("pairImport");
  if (pi) pi.onclick = async () => {
    const code = (document.getElementById("pairInput").value || "").trim();
    const dev = (document.getElementById("pairDevice").value || "").trim();
    if (!code) { toast("请先粘贴配对码"); return; }
    try { await invoke("import_pair_code", { code, device: dev || null }); }
    catch (e) { toast("导入失败：" + e); return; }
    toast("已导入，正在重启…");
    setTimeout(() => { invoke("restart_app").catch(() => {}); }, 700);
  };
}

// ---- device pairing (short code + relay rendezvous X25519 handshake) ----
{
  const hostBtn = document.getElementById("pairHostBtn");
  const codeEl = document.getElementById("pairShortCode");
  const hostStatus = document.getElementById("pairHostStatus");
  const copyBtn = document.getElementById("pairCopyBtn");
  if (hostBtn) hostBtn.onclick = async () => {
    if (codeEl) codeEl.textContent = "";   // box stays laid out (design: 生成/码/复制 三件套一行)
    if (hostStatus) hostStatus.textContent = "正在生成配对码…";
    try { await invoke("pair_host_start"); }
    catch (e) { if (hostStatus) hostStatus.textContent = "失败：" + e; }
  };
  if (copyBtn) copyBtn.onclick = async () => {
    const t = (codeEl && codeEl.textContent || "").trim();
    if (!t) { toast("请先生成配对码"); return; }
    try { await invoke("copy_secret_text", { text: t }); toast("已复制配对码（私密模式）"); }
    catch (e) { toast("复制失败：" + e); }
  };
  const joinBtn = document.getElementById("pairJoinBtn");
  const joinStatus = document.getElementById("pairJoinStatus");
  // 短码同样是私密写入：nameplate-secret 是 PAKE 口令，不该留在剪贴板历史/被同步。
  if (codeEl) codeEl.onclick = async () => {
    const t = (codeEl.textContent || "").trim();
    if (!t) return;
    try { await invoke("copy_secret_text", { text: t }); toast("已复制配对码（私密模式）"); }
    catch (e) { toast("复制失败：" + e); }
  };
  if (joinBtn) joinBtn.onclick = async () => {
    const code = (document.getElementById("pairJoinInput").value || "").trim();
    const dev = (document.getElementById("pairJoinDevice").value || "").trim();
    if (!code) { if (joinStatus) joinStatus.textContent = "请先输入配对码"; return; }
    if (joinStatus) joinStatus.textContent = "正在链接…（须在另一台点‘生成配对码’后 2 分钟内）";
    try {
      await invoke("pair_guest_join", { code, device: dev || null });
      if (joinStatus) joinStatus.textContent = "已链接，正在重启…";
      setTimeout(() => { invoke("restart_app").catch(() => {}); }, 700);
    } catch (e) { if (joinStatus) joinStatus.textContent = "失败：" + e; }
  };
  if (T && T.event) {
    T.event.listen("pair-code", (e) => {
      if (codeEl) codeEl.textContent = e.payload || "";
      if (hostStatus) hostStatus.textContent = "把这个码输入到新设备（2 分钟内有效）";
    });
    T.event.listen("pair-result", (e) => {
      const ok = e.payload && e.payload.ok;
      if (hostStatus) hostStatus.textContent = ok ? "✓ 新设备已链接" : ("失败：" + ((e.payload && e.payload.error) || ""));
      if (!ok && codeEl) codeEl.textContent = "";
    });
  }
}

// ---- about / update check (queries the private GitHub repo's latest release) ----
const HOMEPAGE = "https://github.com/zhuisen/clipsync";
(async () => {
  try { appVer = await invoke("app_version"); const e = document.getElementById("verNum"); if (e) e.textContent = "v" + appVer; } catch (e) {}
})();

function renderUpdateResult(info, errMsg) {
  const row = document.getElementById("updateRow");
  const msg = document.getElementById("updateMsg");
  const link = document.getElementById("updateLink");
  if (!row || !msg || !link) return;
  if (errMsg) { row.style.display = "flex"; msg.textContent = errMsg; msg.style.color = "#ffcf99"; link.style.display = "none"; return; }
  if (!info) { row.style.display = "none"; return; }
  row.style.display = "flex";
  if (info.newer) {
    msg.textContent = "发现新版本 v" + info.latest + "（当前 v" + info.current + "）"; msg.style.color = "#9cd67e";
    link.style.display = "inline"; link.dataset.url = info.url; link.dataset.ver = info.latest; delete link.dataset.page; link.textContent = "下载并安装 →";
  } else {
    msg.textContent = "已是最新 v" + info.current; msg.style.color = ""; link.style.display = "none";
  }
}
async function doCheckUpdate(silent) {
  const btn = document.getElementById("checkUpdate");
  if (btn && !silent) btn.textContent = "检查中…";
  try {
    const info = await invoke("check_update");
    if (!silent) renderUpdateResult(info);
    else if (info && info.newer) { toast("发现新版本 v" + info.latest); renderUpdateResult(info); }
    return info;
  } catch (e) {
    if (!silent) renderUpdateResult(null, String(e));
    return null;
  } finally {
    if (btn && !silent) btn.textContent = "检查更新";
  }
}
{
  const cb = document.getElementById("checkUpdate"); if (cb) cb.onclick = () => doCheckUpdate(false);
  const hl = document.getElementById("homeLink"); if (hl) hl.onclick = (e) => { e.preventDefault(); invoke("open_url", { url: HOMEPAGE }).catch(() => {}); };
  const ul = document.getElementById("updateLink"); if (ul) ul.onclick = async (e) => {
    e.preventDefault();
    if (ul.dataset.page) { if (ul.dataset.url) invoke("open_url", { url: ul.dataset.url }).catch(() => {}); return; }
    if (!ul.dataset.ver || ul.dataset.busy) return;
    const msg = document.getElementById("updateMsg");
    ul.dataset.busy = "1"; ul.textContent = "下载中…";
    try {
      const path = await invoke("download_update", { version: ul.dataset.ver });
      msg.textContent = "已下载并打开安装包：" + path; msg.style.color = "#9cd67e"; ul.style.display = "none";
    } catch (err) {
      // the release page stays one click away when the one-click path fails
      msg.textContent = "一键更新失败：" + err; msg.style.color = "#ffcf99"; ul.textContent = "打开发布页 →"; ul.dataset.page = "1";
    } finally { delete ul.dataset.busy; }
  };
}
bindToggle("t-autoupdate", "auto_update_check");
// auto-check: once a few seconds after boot, then every 12h — silent, toast on newer
function maybeAutoCheck() { if (cfg && cfg.auto_update_check) doCheckUpdate(true); }
setTimeout(maybeAutoCheck, 8000);
setInterval(maybeAutoCheck, 12 * 3600 * 1000);

// pin / always-on-top (mirrored on both the popover pin and the notesview sidebar pin)
async function togglePin() {
  pinned = !pinned;
  document.getElementById("pin")?.classList.toggle("on", pinned);
  document.getElementById("pin2")?.classList.toggle("on", pinned);
  try { await invoke("set_always_on_top", { on: pinned }); } catch (e) {}
}
document.getElementById("pin").onclick = togglePin;
{ const p2 = document.getElementById("pin2"); if (p2) p2.onclick = togglePin; }
{ const o2 = document.getElementById("openConfig2"); if (o2) o2.onclick = () => document.getElementById("openConfig").click(); }

// drag-drop files into the stash
async function handleDrop(paths) {
  if (!paths || !paths.length) { toast("拖入未识别到文件路径"); return; }
  let n = 0, big = 0, lastErr = "";
  for (const p of paths) {
    try { await invoke("add_stash_path", { path: p }); n++; }
    catch (err) { big++; lastErr = String(err); }
  }
  if (n > 0) {
    if (tab !== "stash") document.querySelector('[data-tab="stash"]').click();
    lastRev = "";
    toast("已加入收纳箱(" + n + ")" + (big > 0 ? "，" + big + " 个被跳过" : ""));
  } else if (big > 0) {
    // 如实显示后端原因（超限 / 未配置 / 不可读），不再一律猜成「文件太大」
    toast("添加失败：" + (lastErr || "未知原因"));
  }
}
function setDragHL(on) { const a = document.getElementById("app"); if (a) a.classList.toggle("dragover", !!on); }

let lastDropAt = 0;
function onDropPaths(paths) {
  const now = Date.now();
  if (now - lastDropAt < 400) return; // dedupe multiple listeners firing for one drop
  lastDropAt = now;
  handleDrop(paths || []);
}
function onDragPayload(p) {
  const ty = p && p.type;
  if (ty === "enter" || ty === "over") setDragHL(true);
  else if (ty === "leave") setDragHL(false);
  else if (ty === "drop") { setDragHL(false); onDropPaths((p && p.paths) || []); }
}

document.addEventListener("dragover", (e) => e.preventDefault());
document.addEventListener("drop", (e) => e.preventDefault());

// Register ALL available drag-drop channels (webview + window + global) — whichever
// the runtime delivers will fire; onDropPaths dedupes so files aren't added twice.
// (skip in the settings window — drag-to-stash is a main-window/clipboard feature)
if (!IS_SETTINGS) (async function setupDrop() {
  try {
    const wv = T && T.webview && T.webview.getCurrentWebview ? T.webview.getCurrentWebview() : null;
    if (wv && wv.onDragDropEvent) await wv.onDragDropEvent((e) => onDragPayload(e.payload));
  } catch (e) {}
  try {
    const w = T && T.window && T.window.getCurrentWindow ? T.window.getCurrentWindow() : null;
    if (w && w.onDragDropEvent) await w.onDragDropEvent((e) => onDragPayload(e.payload));
  } catch (e) {}
  if (T && T.event) {
    try {
      T.event.listen("tauri://drag-enter", () => setDragHL(true));
      T.event.listen("tauri://drag-over", () => setDragHL(true));
      T.event.listen("tauri://drag-leave", () => setDragHL(false));
      T.event.listen("tauri://drag-drop", (e) => { setDragHL(false); onDropPaths((e.payload && e.payload.paths) || e.payload || []); });
    } catch (e) {}
  }
})();

// ---- keyboard-first navigation for the clipboard list ----
function clipCards() {
  return tab === "clip" ? Array.from(document.querySelectorAll('#list .card[data-copy]')) : [];
}
function highlightSel() {
  const cards = clipCards();
  if (selIndex >= cards.length) selIndex = cards.length - 1;
  cards.forEach((c, i) => c.classList.toggle("selected", i === selIndex));
  if (selIndex >= 0 && cards[selIndex]) cards[selIndex].scrollIntoView({ block: "nearest" });
}
async function copyByKey(key, close, plain) {
  if (close && cfg.auto_paste) {                 // auto-paste: the backend copies, hides and pastes
    try { await invoke("paste_item", { key, plain: !!plain }); } catch (e) { toast(String(e)); }
    return;
  }
  try { await invoke(plain ? "copy_item_plain" : "copy_item", { key }); }
  catch (e) { toast("复制失败：" + e); return; } // 静默失败是整类 bug 的根：全部要有声
  if (close) { try { await T.window.getCurrentWindow().hide(); } catch (e) {} }   // window vanishing IS the confirmation
  else { toast(plain ? "已复制（纯文本）" : "已复制到剪贴板"); }
}
document.addEventListener("keydown", (e) => {
  if (hkRecording) return;                       // hotkey capture owns the keyboard
  if (sheet.classList.contains("show")) return;  // config panel open
  if (tab !== "clip") return;
  const cards = clipCards();
  if (e.key === "Escape") { try { T.window.getCurrentWindow().hide(); } catch (_) {} return; }
  if (e.key === "ArrowDown") {
    e.preventDefault();
    if (cards.length) { selIndex = Math.min((selIndex < 0 ? -1 : selIndex) + 1, cards.length - 1); highlightSel(); }
    return;
  }
  if (e.key === "ArrowUp") {
    e.preventDefault();
    if (cards.length) { selIndex = Math.max((selIndex < 0 ? cards.length : selIndex) - 1, 0); highlightSel(); }
    return;
  }
  if (e.key === "Enter") {
    const c = cards[selIndex] || cards[0];
    if (c) { e.preventDefault(); copyByKey(c.dataset.copy, true, e.shiftKey); } // Shift+Enter = paste as plain text
    return;
  }
  if ((e.metaKey || e.ctrlKey) && /^[1-9]$/.test(e.key)) {
    const c = cards[Number(e.key) - 1];
    if (c) { e.preventDefault(); copyByKey(c.dataset.copy, true, e.shiftKey); }
  }
});

// ===== large-window 2-pane Notes-style browser (.notesview) =====
// Reuses get_state data + copy_item/toggle_pin/download_stash/delete_stash. Sidebar
// filters client-side; the list groups by 置顶 then 今天/过去7天/更早.
let nvFilter = "all";

function nvTimeBucket(ts) {
  const d = new Date(ts), now = new Date();
  if (d.toDateString() === now.toDateString()) return "今天";
  if (Date.now() - ts < 7 * 86400000) return "过去 7 天";
  return "更早";
}
function nvClipKind(k) { return k === "img" ? "img" : k === "url" ? "url" : "text"; }

function nvRows() {
  const hist = (lastState.history || []).slice().reverse();   // newest first
  const stash = (lastState.stash || []).slice().reverse();
  const clip = hist.map((i) => ({
    type: "clip", key: i.key, kind: nvClipKind(i.kind), badge: i.kind, pinned: !!i.pinned,
    ts: i.ts, from_self: i.from_self, device: i.device || "设备", title: i.title,
    // no separate preview line for clips — the 2-line clamped title carries the content
    // (showing title+preview was the same text twice). stash keeps its size/meta preview.
    preview: "", image: i.image || null,
  }));
  const stsh = stash.map((s) => {
    const isImg = s.mime.startsWith("image/");
    const tag = s.status === "uploading" ? " · ⏳上传中" : s.status === "failed" ? " · ⚠️上传失败" : "";
    return {
      type: "stash", id: s.id, kind: isImg ? "img" : "file", badge: isImg ? "img" : "file",
      pinned: false, ts: s.ts, from_self: s.from_self, device: s.device || "设备",
      title: s.name, preview: human(s.size) + tag, image: s.image || null,
    };
  });
  let rows;
  if (nvFilter.startsWith("dev:")) {
    const dev = nvFilter.slice(4);
    rows = clip.concat(stsh).filter((r) => r.device === dev);
  } else switch (nvFilter) {
    case "pinned": rows = clip.filter((r) => r.pinned); break;
    case "text":   rows = clip.filter((r) => r.kind === "text"); break;
    case "url":    rows = clip.filter((r) => r.kind === "url"); break;
    case "img":    rows = clip.filter((r) => r.kind === "img"); break;
    case "stash":  rows = stsh; break;
    default:       rows = clip.concat(stsh); break;   // all
  }
  const q = search.trim().toLowerCase();
  if (q) rows = rows.filter((r) => r.type === "clip" ? clipMatches(r.key, r.title, r.kind) : (r.title || "").toLowerCase().includes(q));
  return rows;
}

function nvBadge(r) {
  if (r.badge === "img") return `<div class="badge img">${r.image ? `<img src="${esc(r.image)}"/>` : ""}</div>`;
  if (r.badge === "file") return `<div class="badge file">📄</div>`;
  return `<div class="badge ${r.badge}">${(r.badge || "txt").toUpperCase()}</div>`;
}
function nvRowHtml(r) {
  const who = r.device || (r.from_self ? "本机" : "远端");
  const pv = r.preview ? `<div class="nv-pv">${esc(r.preview)}</div>` : "";
  const acts = r.type === "stash"
    ? `<div class="nv-acts"><div class="nv-ab primary" data-dl="${esc(r.id)}">下载</div><div class="nv-ab" data-del="${esc(r.id)}">删除</div></div>`
    : `<div class="nv-acts"><div class="nv-ab primary" data-copy="${r.key}">复制</div><div class="nv-ab" data-pin="${r.key}">${r.pinned ? "取消置顶" : "📌 置顶"}</div></div>`;
  const rowAttr = r.type === "stash" ? `data-srow="${esc(r.id)}"` : `data-crow="${r.key}"`;
  return `<div class="nv-it" ${rowAttr}>${nvBadge(r)}<div class="nv-mid"><div class="nv-t" title="${esc((r.title || "").slice(0, 500))}">${esc(r.title)}</div>${pv}<div class="nv-mt">${rel(r.ts)} · ${esc(who)}</div></div>${r.pinned ? '<div class="nv-pin">📌</div>' : ""}${acts}</div>`;
}

function nvUpdateCounts() {
  const h = lastState.history || [], s = lastState.stash || [];
  const set = (f, n) => { const e = document.querySelector(`#nvSrcs .nv-src[data-f="${f}"] .nv-c`); if (e) e.textContent = n || ""; };
  set("all", h.length + s.length);
  set("pinned", h.filter((i) => i.pinned).length);
  set("text", h.filter((i) => i.kind !== "img" && i.kind !== "url").length);
  set("url", h.filter((i) => i.kind === "url").length);
  set("img", h.filter((i) => i.kind === "img").length);
  set("stash", s.length);
}
// Render the 设备 filter from the ACTUAL device names in history+stash (each filterable),
// instead of a static 本机/远端.
function renderNvDevices() {
  const dv = document.getElementById("nvDevices");
  if (!dv) return;
  const counts = {};
  (lastState.history || []).forEach((i) => { const d = i.device || "设备"; counts[d] = (counts[d] || 0) + 1; });
  (lastState.stash || []).forEach((s) => { const d = s.device || "设备"; counts[d] = (counts[d] || 0) + 1; });
  const names = Object.keys(counts).sort();
  const grp = document.getElementById("nvDevGrp");
  if (grp) grp.style.display = names.length ? "" : "none";
  dv.innerHTML = names.map((n) =>
    `<div class="nv-src" data-f="dev:${esc(n)}"><span class="nv-ic"><span class="dev-ic"></span></span><span class="nv-n">${esc(n)}</span><span class="nv-c">${counts[n]}</span></div>`
  ).join("");
}

function renderNotes() {
  const el = document.getElementById("nvList");
  // notesview hidden (popover mode / settings sheet open): skip the full DOM rebuild AND
  // the embedded <img> decode work — it re-renders from lastState on the next refresh
  // after the layout flips back to window mode.
  if (!el || el.offsetParent === null) return;
  const st0 = el.scrollTop; // keep the user's scroll position across re-renders
  nvUpdateCounts();
  { // status-bar counts (design 01): 今天 N 条 · 全部 M 条
    const nc = document.getElementById("nvCounts");
    if (nc) {
      const allRows = (lastState.history || []).concat(lastState.stash || []);
      const today = allRows.filter((r) => nvTimeBucket(r.ts) === "今天").length;
      nc.textContent = `今天 ${today} 条 · 全部 ${allRows.length} 条`;
    }
  }
  renderNvDevices();
  document.querySelectorAll("#nvSrcs .nv-src").forEach((x) => x.classList.toggle("active", x.dataset.f === nvFilter));
  // The stash can also be filled by picking files, not only by dragging them in.
  for (const id of ["nvAddFile", "nvAddFolder"]) {
    const b = document.getElementById(id);
    if (b) b.style.display = nvFilter === "stash" ? "" : "none";
  }
  const rows = nvRows();
  if (!rows.length) {
    const unconfigured = !cfg.has_token || !cfg.has_group_key;
    setPlain(el, unconfigured ? `<div class="nv-empty">欢迎使用 Clipsync — 先链接你的第一台设备，剪贴板就开始同步了</div>` : `<div class="nv-empty">${nvFilter === "stash" ? "收纳箱是空的。点右上角「＋ 添加文件」，或把文件拖进来。" : "没有内容"}</div>`);
    if (unconfigured) {
      const cta = document.createElement("div");
      cta.className = "mini";
      cta.style.cssText = "margin:12px auto 0;display:inline-block;cursor:pointer;";
      cta.textContent = "链接第一台设备 →";
      cta.onclick = () => {
        try { localStorage.setItem("focusSection", "pair"); } catch (_) {}
        invoke("open_settings").catch(() => {});
      };
      const emptyEl = el.querySelector(".nv-empty");
      if (emptyEl) emptyEl.appendChild(cta);
    }
    return;
  }
  const showPin = (nvFilter === "all" || nvFilter === "pinned");
  const out = [], head = (g) => out.push(["g:" + g, `<div class="nv-ghead">${g}</div>`]);
  const push = (rs) => rs.forEach((r) => out.push([(r.type === "stash" ? "s:" + r.id : r.key), nvRowHtml(r)]));
  if (showPin) {
    const pinned = rows.filter((r) => r.pinned);
    if (pinned.length) { head("置顶"); push(pinned); }
  }
  const rest = showPin ? rows.filter((r) => !r.pinned) : rows;
  const groups = {};
  rest.forEach((r) => { const g = nvTimeBucket(r.ts); (groups[g] = groups[g] || []).push(r); });
  for (const g of ["今天", "过去 7 天", "更早"]) {
    if (groups[g]) { head(g); push(groups[g]); }
  }
  syncRows(el, out, (root) => {
  root.querySelectorAll("[data-copy]").forEach((b) => b.onclick = async (e) => { e.stopPropagation(); try { await invoke("copy_item", { key: b.dataset.copy }); toast("已复制到剪贴板"); } catch (err) { toast("复制失败：" + err); } });
  root.querySelectorAll("[data-pin]").forEach((b) => b.onclick = async (e) => { e.stopPropagation(); try { await invoke("toggle_pin", { key: b.dataset.pin }); lastRev = ""; refresh(); } catch (err) { toast("置顶失败：" + err); } });
  root.querySelectorAll("[data-dl]").forEach((b) => b.onclick = (e) => { e.stopPropagation(); runDownload(b, b.dataset.dl, !!b.dataset.folder, true); });
  root.querySelectorAll("[data-del]").forEach((b) => b.onclick = async (e) => {
    e.stopPropagation();
    armConfirm(b, "确认删除？", async () => {
      try { await invoke("delete_stash", { id: b.dataset.del }); lastRev = ""; refresh(); }
      catch (err) { toast("删除未成功：" + err); }
    });
  });
  root.querySelectorAll("[data-crow]").forEach((row) => row.onclick = async () => { try { await invoke("copy_item", { key: row.dataset.crow }); toast("已复制到剪贴板"); } catch (err) { toast("复制失败：" + err); } });
  root.querySelectorAll("[data-srow]").forEach((row) => row.onclick = () => runDownload(row, row.dataset.srow, false, false));
  });
  el.scrollTop = st0;
}

// one-time: wire sidebar filter clicks (delegated — device rows render dynamically from
// the actual device names) + search.
(function setupNotes() {
  const src = document.getElementById("nvSrcs");
  if (src) src.addEventListener("click", (e) => {
    const el = e.target.closest(".nv-src");
    if (!el || !el.dataset.f) return;
    nvFilter = el.dataset.f;
    renderNotes();
  });
  const nvs = document.getElementById("nvSearch");
  if (nvs) nvs.oninput = (e) => setSearch(e.target.value, renderNotes);
  const af = document.getElementById("nvAddFile");
  if (af) af.onclick = pickStashFiles;
  const ad = document.getElementById("nvAddFolder");
  if (ad) ad.onclick = pickStashFolder;
  // persistent popover search (design 03 header — search-first, not remounted per tab)
  const si = document.getElementById("searchInput");
  if (si) si.oninput = (e) => { selIndex = -1; setSearch(e.target.value, () => renderList(lastState)); };
})();

// revision-gated refresh: the backend's "state-changed" event triggers it, a slow poll backs it up.
// lastRev commits ONLY after a successful refresh (a transient get_state failure then
// retries next tick instead of stalling forever); single-flight so the interval and the
// visibilitychange burst can't interleave/out-order refreshes.
let tickRunning = false, tickAgain = false;
async function tick() {
  if (tickRunning) { tickAgain = true; return; } // a change during a refresh is not lost
  if (document.hidden) return; // 窗口不可见时暂停轮询（省电）；visible 时立即补一次
  tickRunning = true;
  try {
    let rev;
    try { rev = await invoke("get_revision"); } catch (e) { return; }
    if (rev !== lastRev) {
      const ok = await refresh();
      if (ok) lastRev = rev;
    }
  } finally { tickRunning = false; }
  if (tickAgain) { tickAgain = false; tick(); }
}
document.addEventListener("visibilitychange", () => {
  if (document.hidden) return;
  if (lastRev && !IS_SETTINGS) { renderList(lastState); renderNotes(); } // ages ("3分钟前") moved on; the data only if the revision did
  tick();
  // popover opens focused on search (design: 弹窗打开即聚焦搜索框)
  if (!IS_SETTINGS && document.body.classList.contains("popover") && !document.body.classList.contains("qs-open")) {
    const si = document.getElementById("searchInput"); if (si) setTimeout(() => si.focus(), 30);
  }
});

// boot
if (IS_SETTINGS) {
  // Standalone settings window. Set the classes SYNCHRONOUSLY (before any await) so it
  // never flashes the main clipboard UI for a frame; html class too so the opaque window
  // background applies (no vibrancy on this window). Esc closes the window.
  document.documentElement.classList.add("settings-window");
  document.body.classList.add("settings-window");
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") { e.preventDefault(); try { T.window.getCurrentWindow().close(); } catch (_) {} }
  });
}
(async () => {
  try {
    const c = await invoke("get_config");
    if (c) cfg = c; // populate global cfg at boot so auto-update-check works before the config panel is ever opened
    applyTheme(c.theme || "dark");
    document.body.classList.toggle("popover", (c.panel_mode || "window") === "popover");
  } catch (e) { applyTheme("dark"); }
  if (IS_SETTINGS) {
    try { applyConfigUI(); } catch (e) { console.error(e); }
    sheet.classList.add("show");
    // 首启 CTA 等外部入口带来的版块定位：滚动到目标配置版块（默认在配对上）
    try {
      const fs = localStorage.getItem("focusSection");
      if (fs) {
        localStorage.removeItem("focusSection");
        if (document.querySelector(`#cfgNav .cfg-tab[data-sec="${fs}"]`)) activateSection(fs);
      }
    } catch (_) {}
  }
})();
if (!IS_SETTINGS) {
  ensureToolbar();
  refresh();
  if (T && T.event && T.event.listen) T.event.listen("state-changed", tick);
  setInterval(tick, 2000); // backstop only: changes arrive through state-changed
}

// Keep the device roster live EVERYWHERE (not only when the settings sheet is open): the main
// window's bottom status pill shows "已同步 · N 台设备" from cfg.devices, so it must refresh in
// the main/popover views too — otherwise the count is frozen at the boot value (empty if the
// engine hadn't yet learned its peers at boot) and reads as "0 devices". renderConn is called
// by refresh() and picks up the freshened cfg.devices; renderDevices (the settings
// list) is only re-rendered when that sheet is actually visible.
setInterval(async () => {
  try {
    const c = await invoke("get_config");
    if (!c) return;
    cfg.devices = c.devices;
    cfg.hidden_devices = c.hidden_devices;
    // ★ Must travel with devices: `online` is masked by it, and every "unknown" rendering keys on
    // it. The first version of this fix forgot it here, so it froze at whatever value the window
    // opened with — the whole unknown-roster state was dead in practice (review finding #4).
    cfg.roster_fresh = c.roster_fresh;
    cfg.needs_repair = c.needs_repair;
    if (lastState) renderConn(lastState.engine_error ? 0 : lastState.sync_status); // update the pill count now
    if (sheet.classList.contains("show")) renderDevices();
  } catch (e) {}
}, 2000);

// ---- 04 popover quick settings (macOS only): in-place page reached from the popover ⚙.
// Toggles hot-apply to the SAME config keys; jumps open the full settings window. ----
function openQuickSettings() {
  document.body.classList.add("qs-open");
  try { applyQuickUI(); } catch (e) {}
}
function applyQuickUI() {
  setToggle("qs-sync", cfg.sync_enabled);
  setToggle("qs-image", cfg.image_sync);
  setToggle("qs-launch", cfg.launch_at_login);
  const pm = cfg.panel_mode || "window";
  document.querySelectorAll("#qsModeSeg .seg-opt").forEach((o) => o.classList.toggle("active", o.dataset.mode === pm));
  const on = (cfg.devices || []).filter((d) => d.online).length;
  const qh = document.querySelector("#qsDevices .qs-hint"); if (qh) qh.textContent = cfg.roster_fresh ? `${on} 台在线` : "设备状态未知";
  if (appVer) { const qv = document.getElementById("qsVer"); if (qv) qv.textContent = "v" + appVer; }
}
{
  const qsBack = document.getElementById("qsBack");
  if (qsBack) qsBack.onclick = () => document.body.classList.remove("qs-open");
  const qsOpenFull = document.getElementById("qsOpenFull");
  if (qsOpenFull) qsOpenFull.onclick = () => { document.body.classList.remove("qs-open"); openConfigPanel(); };
  const qsDevices = document.getElementById("qsDevices");
  if (qsDevices) qsDevices.onclick = () => { try { localStorage.setItem("focusSection", "devices"); } catch (_) {} document.body.classList.remove("qs-open"); openConfigPanel(); };
  const qsPair = document.getElementById("qsPair");
  if (qsPair) qsPair.onclick = () => { try { localStorage.setItem("focusSection", "pair"); } catch (_) {} document.body.classList.remove("qs-open"); openConfigPanel(); };
  const qsBind = (id, key) => { const el = document.getElementById(id); if (!el) return;
    el.onclick = async () => { const v = !el.classList.contains("on"); setToggle(id, v); await patchCfg({ [key]: v }); }; };
  qsBind("qs-sync", "sync_enabled");
  qsBind("qs-image", "image_sync");
  qsBind("qs-launch", "launch_at_login");
  document.querySelectorAll("#qsModeSeg .seg-opt").forEach((o) => o.onclick = async () => {
    document.querySelectorAll("#qsModeSeg .seg-opt").forEach((x) => x.classList.remove("active"));
    o.classList.add("active");
    const m = o.dataset.mode; cfg.panel_mode = m;
    document.body.classList.toggle("popover", m === "popover");
    if (m !== "popover") document.body.classList.remove("qs-open"); // left popover → close quick settings
    try { await invoke("set_panel_mode", { mode: m }); } catch (e) { toast("切换失败：" + e); }
  });
}

// No custom window-control handlers: neither platform runs a decorationless window that needs
// them. Windows keeps its native title bar (a self-drawn ─ □ ✕ duplicated it), and the only
// decorationless window — the macOS settings window — closes via .cfg-x / ⌘W above.

// settings-window sidebar version (set once app_version resolves, even before applyConfigUI)
(async () => { try { if (!appVer) appVer = await invoke("app_version"); } catch (e) {}
  if (appVer) { for (const id of ["cfgSideVer", "qsVer"]) { const e = document.getElementById(id); if (e) e.textContent = "v" + appVer; } } })();
