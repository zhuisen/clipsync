#!/usr/bin/env python3
"""Frontend gate: the incremental list (app.js syncRows) must equal a full rebuild after any change.

Runs the real frontend with a mocked backend (needs `playwright` + chromium). Checks, for the popover
and the large window: 300 random steps (new / re-copied / removed / pinned rows, stash status flips),
untouched rows keep their element, clicks reach the backend with the right key, a pushed
state-changed event refreshes the panel, and an undelivered copy raises the toast once.
"""
import pathlib, sys
from playwright.sync_api import sync_playwright

FRONT = pathlib.Path(__file__).resolve().parent.parent / "clipsync-tauri" / "frontend" / "index.html"
MOCK = """
(() => {
  const now = Date.now(); let n = 0; const calls = [], on = {};
  const mk = () => ({ key: 'k' + n, kind: n % 5 ? 'txt' : 'url', from_self: true, device: n % 2 ? 'Mac' : 'PC', ts: now - 1e6 + n++, title: 'row <b>' + n, image: null, pinned: false });
  const st = { configured: true, device: 'Mac', history: [], stash: [], sync_status: 2, engine_error: null, unread_copy_at: 0 };
  for (let i = 0; i < 60; i++) st.history.push(mk());
  for (let i = 0; i < 5; i++) st.stash.push({ id: 'f' + i, name: 'f' + i, mime: 'text/plain', size: 10, ts: now - i, image: null, status: 'synced', from_self: true, device: 'Mac' });
  const cfg = { has_token: true, has_group_key: true, panel_mode: PANEL, theme: 'dark', devices: [], hidden_devices: [], roster_fresh: true, retention: 200 };
  let rev = 0;
  window.__m = { st, mk, calls, on, bump() { rev++; } };
  const invoke = async (c, a) => { calls.push([c, a]); return c === 'get_state' ? JSON.parse(JSON.stringify(st)) : c === 'get_config' ? { ...cfg } : c === 'get_revision' ? 'r' + rev : null; };
  const w = { label: 'main', onDragDropEvent: async () => () => {}, hide() {}, close() {} };
  window.__TAURI__ = { core: { invoke }, window: { getCurrentWindow: () => w }, webview: { getCurrentWebview: () => w }, event: { listen: async (e, f) => { on[e] = f; return () => {}; } }, app: { getVersion: async () => 'x' } };
})();
"""
CHECK = """
async (popover) => {
  const M = window.__m, bad = [], ids = ['list', 'nvList'];
  const html = () => ids.map((i) => document.getElementById(i).innerHTML);
  let seed = 7; const rnd = (k) => (seed = (seed * 1103515245 + 12345) % 2147483648) % k;
  await refresh();
  let kept = 0;
  for (let s = 0; s < 300 && !bad.length; s++) {
    const h = M.st.history, op = rnd(6), i = rnd(h.length || 1);
    if (op === 0) h.push(M.mk());
    else if (op === 1 && h.length) h.push({ ...h.splice(i, 1)[0], ts: Date.now() });
    else if (op === 2 && h.length > 5) h.splice(i, 1);
    else if (op === 3 && h.length) h[i].pinned = !h[i].pinned;
    else if (op === 4) M.st.stash[rnd(5)].status = ['synced', 'uploading', 'failed'][rnd(3)];
    else h.push({ ...h[i % h.length] });                       // a duplicate key
    const before = new Set(document.querySelectorAll('#list > *'));
    if (s % 40 === 0) { tab = tab === 'clip' ? 'stash' : 'clip'; }
    await refresh();
    kept += [...document.querySelectorAll('#list > *')].filter((e) => before.has(e)).length;
    const want = tab === 'clip' ? M.st.history.length : M.st.stash.length, got = document.querySelectorAll('#list > .card').length;
    if (got !== want) bad.push(`step ${s} op ${op}: ${got} rows for ${want} items`);
    const inc = html();
    ids.forEach((i) => { document.getElementById(i)._rows = null; });
    renderList(lastState); renderNotes();
    const full = html();
    ids.forEach((id, k) => { if (inc[k] !== full[k]) bad.push(`step ${s} op ${op}: ${id} differs from a full rebuild`); });
  }
  if (!kept) bad.push('no row was ever reused');
  tab = 'clip'; await refresh();
  const box = document.getElementById(popover ? 'list' : 'nvList');
  M.st.history.push(M.mk()); await refresh();                  // one fresh row on top of reused ones
  for (const el of [...box.querySelectorAll('[data-copy]')].filter((_, i) => i === 0 || i === 20)) {
    M.calls.length = 0; el.click(); await new Promise((r) => setTimeout(r, 5));
    const c = M.calls.filter((c) => c[0] === 'copy_item');
    if (c.length !== 1 || c[0][1].key !== el.dataset.copy) bad.push('click on ' + el.dataset.copy + ' -> ' + JSON.stringify(c));
  }
  await tick();
  const n = M.st.history.push({ ...M.mk(), title: 'PUSHED' }); M.bump();
  M.on['state-changed'](); await new Promise((r) => setTimeout(r, 60));
  if (!box.textContent.includes('PUSHED')) bad.push('state-changed did not refresh the panel');
  const t = document.getElementById('toast'); t.textContent = '';
  M.st.unread_copy_at = Date.now(); await refresh();
  if (!t.textContent.includes('没有读到内容')) bad.push('undelivered copy: no toast');
  t.textContent = ''; await refresh();
  if (t.textContent) bad.push('undelivered copy: toast repeated');
  return { rows: box.querySelectorAll('[data-copy]').length, kept, bad };
}
"""
fail = False
with sync_playwright() as p:
    try:
        b = p.chromium.launch()
    except Exception:
        b = p.chromium.launch(channel="chrome")  # no bundled browser for this playwright version
    for mode in ("popover", "window"):
        pg = b.new_page(viewport={"width": 900, "height": 620})
        errs = []
        pg.on("pageerror", lambda e: errs.append(str(e)))
        pg.add_init_script(MOCK.replace("PANEL", repr(mode)))
        pg.goto(FRONT.as_uri())
        pg.wait_for_function("document.querySelectorAll('#list > .card').length > 0")
        r = pg.evaluate(CHECK, mode == "popover")
        ok = not r["bad"] and not errs and r["rows"] > 20
        fail |= not ok
        print("PASS" if ok else "FAIL", mode, r, errs)
    b.close()
sys.exit(fail)
