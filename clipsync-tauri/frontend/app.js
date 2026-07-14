// clipsync front-end — talks to the Rust backend via window.__TAURI__
const T = window.__TAURI__;
const invoke = (c, a) => T.core.invoke(c, a);
// This same page is loaded in two windows: the main panel ("main") and the standalone
// settings window ("settings"). The settings window renders config-only.
let IS_SETTINGS = false;
try { IS_SETTINGS = T.window.getCurrentWindow().label === "settings"; } catch (e) {}

let tab = "clip";
let search = "";
let cfg = {};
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
    // count moved into the seg-tab label; 清空 moved to 配置 → 存储 (out of the quick-paste path)
    tr.innerHTML =
      `<div class="search"><svg width="13" height="13" viewBox="0 0 13 13"><circle cx="5" cy="5" r="4" fill="none" stroke="currentColor" stroke-width="1.5"/><line x1="8" y1="8" x2="12" y2="12" stroke="currentColor" stroke-width="1.5"/></svg><input id="searchInput" placeholder="搜索文本…"/></div>`;
    const si = document.getElementById("searchInput");
    si.value = search;
    si.oninput = (e) => { search = e.target.value; selIndex = -1; renderList(lastState); };
  } else {
    tr.innerHTML = `<div class="mini" id="addBtn">➕ 添加文件</div>`;
    document.getElementById("addBtn").onclick = async () => {
      try { const n = await invoke("add_stash"); if (n > 0) toast("已加入收纳箱(" + n + ")，同步中"); }
      catch (e) { toast("添加失败：" + e); }
    };
  }
}

function renderConn(status) {
  const map = { 0: ["off", "离线"], 1: ["connecting", "连接中"], 2: ["online", "已同步"] };
  const s = map[status] || map[0];
  // when online, carry the online-peer count in the chip (Snapslate-style informative sub-chip);
  // falls back to the bare state word when the device roster isn't loaded yet.
  let text = s[1];
  if (status === 2) {
    const n = (cfg.devices || []).filter((d) => d.online && !d.is_self).length;
    if (n > 0) text += ` · ${n} 台设备`;
  }
  for (const id of ["connStatus", "connStatus2"]) {   // popover pill + notesview sidebar pill
    const el = document.getElementById(id);
    if (!el) continue;
    el.className = "sync-pill " + s[0];
    el.textContent = text;
    el.title = "同步状态：" + s[1];
  }
}

async function refresh() {
  let st;
  try { st = await invoke("get_state"); } catch (e) { return; }
  lastState = st;
  renderConn(st.sync_status);
  document.querySelector('[data-tab="clip"]').textContent = `剪贴板 (${st.history.length})`;
  document.querySelector('[data-tab="stash"]').textContent = `收纳箱 (${st.stash.length})`;
  ensureToolbar();
  renderList(st);
  renderNotes();   // large-window 2-pane browser (no-op when its DOM is hidden)
}

function renderList(st) {
  const list = document.getElementById("list");
  const appEl = document.getElementById("app");
  if (appEl) appEl.classList.remove("aurora");
  if (tab === "clip") {
    let items = st.history.slice().reverse();
    const q = search.trim().toLowerCase();
    if (q) items = items.filter((i) => i.kind !== "img" && i.title.toLowerCase().includes(q));
    items.sort((a, b) => (b.pinned ? 1 : 0) - (a.pinned ? 1 : 0)); // pinned first (stable sort keeps recency within each group)
    if (items.length === 0) { list.innerHTML = emptyHtml("还没有内容", "复制文字或图片，就会同步到这里。"); if (appEl) appEl.classList.add("aurora"); return; }
    list.innerHTML = items.map((i) => {
      const badge = i.kind === "img"
        ? `<div class="badge img">${i.image ? `<img src="${esc(i.image)}"/>` : ""}</div>`
        : `<div class="badge ${i.kind}">${i.kind.toUpperCase()}</div>`;
      const who = i.device || (i.from_self ? "本机" : "远端");
      return `<div class="card${i.pinned ? " pinned" : ""}" data-copy="${i.key}" title="${esc((i.title || "").slice(0, 500))}">${badge}<div class="card-main"><div class="card-title">${esc(i.title)}</div><div class="card-meta">${who} · ${rel(i.ts)}</div></div><div class="card-pin${i.pinned ? " on" : ""}" data-pin="${i.key}" title="${i.pinned ? "取消置顶" : "置顶"}">📌</div></div>`;
    }).join("");
    list.querySelectorAll("[data-copy]").forEach((el) => el.onclick = async () => {
      // popover is a quick-paste surface: copy + close (the disappearing window is the
      // confirmation, so no toast). Window mode keeps the panel open + toasts.
      if (document.body.classList.contains("popover")) copyByKey(el.dataset.copy, true);
      else { await invoke("copy_item", { key: Number(el.dataset.copy) }); toast("已复制到剪贴板"); }
    });
    list.querySelectorAll("[data-pin]").forEach((el) => el.onclick = async (e) => {
      e.stopPropagation(); // don't trigger the card's copy handler
      await invoke("toggle_pin", { key: Number(el.dataset.pin) });
      lastRev = ""; refresh();
    });
    highlightSel();
  } else {
    const items = st.stash.slice().reverse();
    if (items.length === 0) { list.innerHTML = emptyHtml("收纳箱是空的", "添加文件/图片，所有设备都能看到并下载。"); return; }
    list.innerHTML = items.map((s) => {
      const isImg = s.mime.startsWith("image/");
      const badge = isImg ? `<div class="badge img">${s.image ? `<img src="${esc(s.image)}"/>` : ""}</div>` : `<div class="badge file">📄</div>`;
      const st = s.status === "uploading" ? ` · <span class="stash-st up">⏳ 上传中</span>`
        : s.status === "failed" ? ` · <span class="stash-st fail">⚠️ 上传失败</span>` : "";
      return `<div class="card">${badge}<div class="card-main"><div class="card-title">${esc(s.name)}</div><div class="card-meta">${human(s.size)} · ${esc(s.device || "设备")} · ${rel(s.ts)}${st}</div></div><div class="card-act"><div class="card-btn primary" data-dl="${esc(s.id)}">下载</div><div class="card-btn" data-del="${esc(s.id)}">删除</div></div></div>`;
    }).join("");
    list.querySelectorAll("[data-dl]").forEach((el) => el.onclick = async () => {
      try { const p = await invoke("download_stash", { id: el.dataset.dl }); toast("已保存到 " + p); } catch (e) { toast("下载失败：" + e); }
    });
    list.querySelectorAll("[data-del]").forEach((el) => el.onclick = async () => {
      await invoke("delete_stash", { id: el.dataset.del }); lastRev = ""; refresh();
    });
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

// config sheet
const sheet = document.getElementById("sheet");
// Open the config UI as a standalone settings window on BOTH platforms — a single
// scrolling macOS-prefs-style page. The Windows blank/hang was a non-async command
// deadlock (fixed: open_settings is now async), not the second window itself.
function openConfigPanel() {
  invoke("open_settings").catch(() => {});
}
document.getElementById("openConfig").onclick = openConfigPanel;
document.getElementById("closeConfig").onclick = () => {
  cancelHotkeyCapture();
  if (IS_SETTINGS) { try { T.window.getCurrentWindow().close(); } catch (e) {} }
  else sheet.classList.remove("show");
};
// 清空 lives in 配置 → 存储 now (moved out of the quick-paste toolrow)
{ const ch = document.getElementById("clearHistoryBtn"); if (ch) ch.onclick = async () => { await invoke("clear_history"); lastRev = ""; refresh(); }; }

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
  search = "";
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

// config section nav — show ONE short section at a time so it fits a small window
document.querySelectorAll("#cfgNav .cfg-tab").forEach((t) => t.onclick = () => {
  const sec = t.dataset.sec;
  document.querySelectorAll("#cfgNav .cfg-tab").forEach((x) => x.classList.toggle("active", x === t));
  document.querySelectorAll(".cfg-sec").forEach((s) => s.classList.toggle("active", s.dataset.sec === sec));
});

function setToggle(id, on) { document.getElementById(id).classList.toggle("on", !!on); }
function applyConfigUI() {
  setToggle("t-sync", cfg.sync_enabled);
  setToggle("t-image", cfg.image_sync);
  setToggle("t-autoclean", cfg.autoclean_7d);
  setToggle("t-launch", cfg.launch_at_login);
  document.getElementById("retention").value = cfg.retention || 200;
  document.getElementById("retentionVal").textContent = cfg.retention || 200;
  renderDevices();
  renderPairCode();
  document.querySelectorAll("#themeSeg .theme-opt").forEach((o) => o.classList.toggle("active", o.dataset.theme === (cfg.theme || "dark")));
  const pm = cfg.panel_mode || "window";
  document.querySelectorAll("#modeSeg .theme-opt").forEach((o) => o.classList.toggle("active", o.dataset.mode === pm));
  document.body.classList.toggle("popover", pm === "popover");
  const warn = document.getElementById("cfgWarn");
  if (!cfg.has_token || !cfg.has_group_key) {
    warn.style.display = "block";
    warn.textContent = "尚未填好 token / group_key —— 同步不会工作。编辑配置文件 " + (cfg.cfg_path || "config.json") + " 后重启。";
  } else warn.style.display = "none";
  const e2ee = document.getElementById("e2eeBadge");
  const e2eeSub = document.getElementById("e2eeSub");
  if (e2ee && e2eeSub) {
    if (cfg.has_group_key) {
      e2ee.textContent = "🔒"; e2ee.className = "e2ee on";
      e2eeSub.textContent = "已启用 · XChaCha20-Poly1305，中转服务器只见密文";
    } else {
      e2ee.textContent = "⚠️"; e2ee.className = "e2ee off";
      e2eeSub.textContent = "未配置密钥 — 同步未加密";
    }
  }
  // about / update section
  setToggle("t-autoupdate", cfg.auto_update_check);
  { const vn = document.getElementById("verNum"); if (vn && appVer) vn.textContent = "v" + appVer; }
  applyTheme(cfg.theme || "dark");
  renderHotkey();
}
function renderDevices() {
  const el = document.getElementById("deviceList");
  if (!el) return;
  const all = cfg.devices || [];
  let hidden = cfg.hidden_devices || [];
  // a removed device that came back ONLINE is a live device — un-remove it for good
  const revive = all.filter((d) => d.online && hidden.includes(d.device_id)).map((d) => d.device_id);
  if (revive.length) { hidden = hidden.filter((x) => !revive.includes(x)); cfg.hidden_devices = hidden; patchCfg({ hidden_devices: hidden }); }
  const list = all.filter((d) => d.online || !hidden.includes(d.device_id));
  if (!list.length) {
    el.innerHTML = `<div class="row"><div class="row-main"><div class="row-sub">同账号 + 同 group_key 的设备会自动出现在这里。</div></div></div>`;
    return;
  }
  el.innerHTML = list.map((d) => {
    const dot = d.online ? `<div class="dot on"></div>` : `<div class="dot off"></div>`;
    const name = esc(d.label || "设备") + (d.is_self ? " · 这台" : "");
    const status = d.online ? "在线" : (d.last_seen ? rel(d.last_seen) : "离线");
    // remove (forget) only offline, non-self devices — a live device can't be removed
    const del = (!d.online && !d.is_self && d.device_id)
      ? `<div class="dev-del" data-del-dev="${esc(d.device_id)}" title="从列表移除（该设备再次上线会重新出现）">✕</div>` : "";
    return `<div class="row">${dot}<div class="row-main"><div class="row-label">${name}</div></div><div class="row-sub">${status}</div>${del}</div>`;
  }).join("");
  el.querySelectorAll("[data-del-dev]").forEach((b) => b.onclick = async (e) => {
    e.stopPropagation();
    const id = b.dataset.delDev;
    const hid = (cfg.hidden_devices || []).filter((x) => x !== id);
    hid.push(id);
    cfg.hidden_devices = hid;
    await patchCfg({ hidden_devices: hid });
    renderDevices();
    toast("已从列表移除");
  });
}
async function patchCfg(p) { Object.assign(cfg, p); try { await invoke("set_config", { patch: p }); } catch (e) { toast("保存失败：" + e); } }
function bindToggle(id, key) {
  document.getElementById(id).onclick = async () => {
    const v = !document.getElementById(id).classList.contains("on");
    setToggle(id, v);
    await patchCfg({ [key]: v });
  };
}
bindToggle("t-sync", "sync_enabled");
bindToggle("t-image", "image_sync");
bindToggle("t-autoclean", "autoclean_7d");
bindToggle("t-launch", "launch_at_login");

const ret = document.getElementById("retention");
ret.oninput = () => { document.getElementById("retentionVal").textContent = ret.value; };
ret.onchange = async () => { await patchCfg({ retention: Number(ret.value) }); };

document.querySelectorAll("#themeSeg .theme-opt").forEach((o) => o.onclick = async () => {
  document.querySelectorAll("#themeSeg .theme-opt").forEach((x) => x.classList.remove("active"));
  o.classList.add("active");
  applyTheme(o.dataset.theme);
  await patchCfg({ theme: o.dataset.theme });
});

// floating mode (big window vs menu-bar popover)
document.querySelectorAll("#modeSeg .theme-opt").forEach((o) => o.onclick = async () => {
  document.querySelectorAll("#modeSeg .theme-opt").forEach((x) => x.classList.remove("active"));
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
  try { await invoke("set_hotkey", { accel: cfg.hotkey || "CommandOrControl+Shift+V" }); } catch (e) {} // re-arm the previous binding
  renderHotkey();
}
async function commitHotkey(accel) {
  hkRecording = false;
  const el = document.getElementById("hotkeyCap");
  if (el) el.classList.remove("recording");
  try { await invoke("set_hotkey", { accel }); cfg.hotkey = accel; toast("快捷键已更新 " + hotkeyGlyphs(accel).join("")); }
  catch (e) { toast("设置失败：" + e); }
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
  if (pc) pc.onclick = () => {
    if (pc.dataset.ok !== "1") return;
    const r = document.createRange(); r.selectNodeContents(pc);
    const sel = window.getSelection(); sel.removeAllRanges(); sel.addRange(r);
    toast("已选中配对码，按 ⌘C 复制");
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
  if (hostBtn) hostBtn.onclick = async () => {
    if (codeEl) { codeEl.style.display = "none"; codeEl.textContent = ""; }
    if (hostStatus) hostStatus.textContent = "正在生成配对码…";
    try { await invoke("pair_host_start"); }
    catch (e) { if (hostStatus) hostStatus.textContent = "失败：" + e; }
  };
  const joinBtn = document.getElementById("pairJoinBtn");
  const joinStatus = document.getElementById("pairJoinStatus");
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
      if (codeEl) { codeEl.textContent = e.payload || ""; codeEl.style.display = "block"; }
      if (hostStatus) hostStatus.textContent = "把这个码输入到新设备（2 分钟内有效）";
    });
    T.event.listen("pair-result", (e) => {
      const ok = e.payload && e.payload.ok;
      if (hostStatus) hostStatus.textContent = ok ? "✓ 新设备已链接" : ("失败：" + ((e.payload && e.payload.error) || ""));
      if (!ok && codeEl) codeEl.style.display = "none";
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
    link.style.display = "inline"; link.dataset.url = info.url; link.textContent = "下载 →";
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
  const ul = document.getElementById("updateLink"); if (ul) ul.onclick = (e) => { e.preventDefault(); if (ul.dataset.url) invoke("open_url", { url: ul.dataset.url }).catch(() => {}); };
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
  let n = 0, big = 0;
  for (const p of paths) {
    try { await invoke("add_stash_path", { path: p }); n++; }
    catch (err) { big++; }
  }
  if (n > 0) {
    if (tab !== "stash") document.querySelector('[data-tab="stash"]').click();
    lastRev = "";
    toast("已加入收纳箱(" + n + ")");
  } else if (big > 0) {
    toast("添加失败（文件可能 >50MB）");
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
  try { await invoke(plain ? "copy_item_plain" : "copy_item", { key: Number(key) }); } catch (e) { return; }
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
  if (q) rows = rows.filter((r) => r.kind !== "img" && (r.title || "").toLowerCase().includes(q));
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
  return `<div class="nv-it" ${rowAttr}>${nvBadge(r)}<div class="nv-mid"><div class="nv-t" title="${esc((r.title || "").slice(0, 500))}">${esc(r.title)}</div>${pv}<div class="nv-mt">${rel(r.ts)} · ${who}</div></div>${r.pinned ? '<div class="nv-pin">📌</div>' : ""}${acts}</div>`;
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
    `<div class="nv-src" data-f="dev:${esc(n)}"><span class="nv-ic">🖥</span><span class="nv-n">${esc(n)}</span><span class="nv-c">${counts[n]}</span></div>`
  ).join("");
}

function renderNotes() {
  const el = document.getElementById("nvList");
  if (!el) return;
  nvUpdateCounts();
  renderNvDevices();
  document.querySelectorAll("#nvSrcs .nv-src").forEach((x) => x.classList.toggle("active", x.dataset.f === nvFilter));
  const rows = nvRows();
  if (!rows.length) { el.innerHTML = `<div class="nv-empty">没有内容</div>`; return; }
  const showPin = (nvFilter === "all" || nvFilter === "pinned");
  let html = "";
  if (showPin) {
    const pinned = rows.filter((r) => r.pinned);
    if (pinned.length) html += `<div class="nv-ghead">置顶</div>` + pinned.map(nvRowHtml).join("");
  }
  const rest = showPin ? rows.filter((r) => !r.pinned) : rows;
  const groups = {};
  rest.forEach((r) => { const g = nvTimeBucket(r.ts); (groups[g] = groups[g] || []).push(r); });
  for (const g of ["今天", "过去 7 天", "更早"]) {
    if (groups[g]) html += `<div class="nv-ghead">${g}</div>` + groups[g].map(nvRowHtml).join("");
  }
  el.innerHTML = html;
  el.querySelectorAll("[data-copy]").forEach((b) => b.onclick = async (e) => { e.stopPropagation(); await invoke("copy_item", { key: Number(b.dataset.copy) }); toast("已复制到剪贴板"); });
  el.querySelectorAll("[data-pin]").forEach((b) => b.onclick = async (e) => { e.stopPropagation(); await invoke("toggle_pin", { key: Number(b.dataset.pin) }); lastRev = ""; refresh(); });
  el.querySelectorAll("[data-dl]").forEach((b) => b.onclick = async (e) => { e.stopPropagation(); try { const p = await invoke("download_stash", { id: b.dataset.dl }); toast("已保存到 " + p); } catch (err) { toast("下载失败：" + err); } });
  el.querySelectorAll("[data-del]").forEach((b) => b.onclick = async (e) => { e.stopPropagation(); await invoke("delete_stash", { id: b.dataset.del }); lastRev = ""; refresh(); });
  el.querySelectorAll("[data-crow]").forEach((row) => row.onclick = async () => { await invoke("copy_item", { key: Number(row.dataset.crow) }); toast("已复制到剪贴板"); });
  el.querySelectorAll("[data-srow]").forEach((row) => row.onclick = async () => { try { const p = await invoke("download_stash", { id: row.dataset.srow }); toast("已保存到 " + p); } catch (err) { toast("下载失败：" + err); } });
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
  if (nvs) nvs.oninput = (e) => { search = e.target.value; renderNotes(); };
})();

// revision-gated polling: cheap get_revision each tick; only re-render on change
async function tick() {
  let rev;
  try { rev = await invoke("get_revision"); } catch (e) { return; }
  if (rev !== lastRev) { lastRev = rev; await refresh(); }
}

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
  }
})();
if (!IS_SETTINGS) {
  ensureToolbar();
  refresh();
  setInterval(tick, 300); // revision check is cheap (no image encoding) — poll often so stash/clip sync feels live
}

// keep the device list live while the config sheet is open (always true in the settings window)
setInterval(async () => {
  if (!sheet.classList.contains("show")) return;
  try {
    const c = await invoke("get_config");
    if (c) { cfg.devices = c.devices; cfg.hidden_devices = c.hidden_devices; renderDevices(); }
  } catch (e) {}
}, 2000);
