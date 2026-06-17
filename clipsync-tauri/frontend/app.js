// clipsync front-end — talks to the Rust backend via window.__TAURI__
const T = window.__TAURI__;
const invoke = (c, a) => T.core.invoke(c, a);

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
    tr.innerHTML =
      `<div class="count" id="count">0 条</div>` +
      `<div class="mini" id="clearBtn">清空</div>` +
      `<div class="search"><svg width="13" height="13" viewBox="0 0 13 13"><circle cx="5" cy="5" r="4" fill="none" stroke="currentColor" stroke-width="1.5"/><line x1="8" y1="8" x2="12" y2="12" stroke="currentColor" stroke-width="1.5"/></svg><input id="searchInput" placeholder="搜索文本…"/></div>`;
    document.getElementById("clearBtn").onclick = async () => { await invoke("clear_history"); lastRev = ""; refresh(); };
    const si = document.getElementById("searchInput");
    si.value = search;
    si.oninput = (e) => { search = e.target.value; selIndex = -1; renderList(lastState); };
  } else {
    tr.innerHTML =
      `<div class="mini" id="addBtn">➕ 添加文件</div>` +
      `<div class="count" id="count">0 项</div>`;
    document.getElementById("addBtn").onclick = async () => {
      try { const n = await invoke("add_stash"); if (n > 0) toast("已加入收纳箱(" + n + ")，同步中"); }
      catch (e) { toast("添加失败：" + e); }
    };
  }
}

function renderConn(status) {
  const el = document.getElementById("connStatus");
  if (!el) return;
  const map = { 0: ["off", "离线"], 1: ["connecting", "连接中"], 2: ["online", "已同步"] };
  const s = map[status] || map[0];
  el.className = "sync-pill " + s[0];
  el.textContent = s[1];
  el.title = "同步状态：" + s[1];
}

async function refresh() {
  let st;
  try { st = await invoke("get_state"); } catch (e) { return; }
  lastState = st;
  renderConn(st.sync_status);
  document.querySelector('[data-tab="stash"]').textContent = `收纳箱 (${st.stash.length})`;
  ensureToolbar();
  const cnt = document.getElementById("count");
  if (cnt) cnt.textContent = tab === "clip" ? `${st.history.length} 条` : `${st.stash.length} 项`;
  renderList(st);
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
      const who = i.from_self ? "本机" : "远端";
      return `<div class="card${i.pinned ? " pinned" : ""}" data-copy="${i.key}">${badge}<div class="card-main"><div class="card-title">${esc(i.title)}</div><div class="card-meta">${who} · ${rel(i.ts)}</div></div><div class="card-pin${i.pinned ? " on" : ""}" data-pin="${i.key}" title="${i.pinned ? "取消置顶" : "置顶"}">📌</div></div>`;
    }).join("");
    list.querySelectorAll("[data-copy]").forEach((el) => el.onclick = async () => {
      await invoke("copy_item", { key: Number(el.dataset.copy) }); toast("已复制到剪贴板");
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
      return `<div class="card">${badge}<div class="card-main"><div class="card-title">${esc(s.name)}</div><div class="card-meta">${human(s.size)} · ${rel(s.ts)}${st}</div></div><div class="card-act"><div class="card-btn primary" data-dl="${esc(s.id)}">下载</div><div class="card-btn" data-del="${esc(s.id)}">删除</div></div></div>`;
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
  const cnt = document.getElementById("count");
  if (cnt) cnt.textContent = tab === "clip" ? `${lastState.history.length} 条` : `${lastState.stash.length} 项`;
  renderList(lastState);
});

// config sheet
const sheet = document.getElementById("sheet");
document.getElementById("openConfig").onclick = async () => { 
  try { const c = await invoke("get_config"); if (c) cfg = c; } catch (e) { console.error(e); } 
  try { applyConfigUI(); } catch (e) { console.error("UI error:", e); }
  sheet.classList.add("show"); 
};
document.getElementById("closeConfig").onclick = () => { cancelHotkeyCapture(); sheet.classList.remove("show"); };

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

// pin / always-on-top
document.getElementById("pin").onclick = async () => {
  pinned = !pinned;
  document.getElementById("pin").classList.toggle("on", pinned);
  try { await invoke("set_always_on_top", { on: pinned }); } catch (e) {}
};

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
(async function setupDrop() {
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
  toast(plain ? "已复制（纯文本）" : "已复制到剪贴板");
  if (close) { try { await T.window.getCurrentWindow().hide(); } catch (e) {} }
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

// revision-gated polling: cheap get_revision each tick; only re-render on change
async function tick() {
  let rev;
  try { rev = await invoke("get_revision"); } catch (e) { return; }
  if (rev !== lastRev) { lastRev = rev; await refresh(); }
}

// boot
(async () => {
  try {
    const c = await invoke("get_config");
    if (c) cfg = c; // populate global cfg at boot so auto-update-check works before the config panel is ever opened
    applyTheme(c.theme || "dark");
    document.body.classList.toggle("popover", (c.panel_mode || "window") === "popover");
  } catch (e) { applyTheme("dark"); }
})();
ensureToolbar();
refresh();
setInterval(tick, 300); // revision check is cheap (no image encoding) — poll often so stash/clip sync feels live

// keep the device list live while the config sheet is open
setInterval(async () => {
  if (!sheet.classList.contains("show")) return;
  try {
    const c = await invoke("get_config");
    if (c) { cfg.devices = c.devices; renderDevices(); }
  } catch (e) {}
}, 2000);
