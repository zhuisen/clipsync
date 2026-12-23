# clipsync P0 — 交付报告 (2026-06-14)

**目标**：P0 MVP（纯文本剪贴板 E2EE 同步）执行完成 + 测试落地 + 交付。
**状态**：✅ **可运行、全部测试通过、本机真机验证**。这是 P0 垂直切片；P1–P5（图片/大文件/OpenMLS 硬化/打包/虚拟文件）已在 spec 中规划，未在本轮实现。

---

## 1. 实现了什么

| 组件 | 语言 | 说明 |
|---|---|---|
| `clipsync-daemon` | Rust (2.9M release, **常驻 16.7MB RSS**) | 剪贴板监听 + E2EE + 同步状态机。`ClipboardAdapter` trait 四后端：macOS(NSPasteboard/objc) · Windows(CF_DIBV5/Win32) · Android(JNI) · mock(内存)；DIB↔PNG 转换单独放 `platform/dib.rs`（不做 cfg 门控，才能在 mac 上字节级单测 Windows 的图片路径） |
| `clipsync-relay` | Go (8.3M) | content-confidential WS hub：路由/广播/cursor/last-clip 快照/ACK；**只见密文+ct_len，从不解密/记明文** |

**已落地的 spec v1.1 关键点**：
- 🔐 GK→HKDF→`K_clip`/`K_event_id` 子密钥；XChaCha20-Poly1305 内容加密
- 🔐 **`event_id = HMAC(K_event_id, epoch‖origin‖seq)`，不含明文哈希**（修复 CRIT-1：relay 无猜测 oracle）
- 🔐 **定长二进制 AAD**（58B BE）绑进 AEAD（非 canonical_json）
- 🔐 配对握手（ephemeral X25519 + pair_secret 进 HKDF key schedule + 全零 DH 拒绝 + 双向 key confirmation）— 已单测，未接入 relay 线（P0 用预共享 GK 模式跑 E2E）
- 🔁 防回环：write-token marker(app-private 格式) + 最近写入 LRU(8) + ≤500ms hash 抑制；**不永久去重**
- 🔁 文本规范化 CRLF→LF + 拒 NUL（不做 Unicode normalization）
- 🕐 HLC + 抗时钟回拨（max_known_wall_ms）；LWW 全序 `(wall,logical,origin)`
- 🚦 敏感跳过：Concealed/Transient（macOS）
- 🔌 WS：hello/event(带 cursor)/ack/sync_begin/sync_complete/ping-pong

---

## 2. 测试结果（全部通过）

### 单元测试（Rust，10/10）
```
cargo test -p clipsync-daemon
```
- `event_id_independent_of_plaintext`（CRIT-1 回归）
- `aead_roundtrip_and_aad_tamper_fails`（AAD 防篡改）
- `subkeys_distinct_and_deterministic`
- `pairing_both_sides_agree_and_transfer_gk` / `pairing_wrong_pair_secret_fails`
- `hlc_monotonic_under_rollback`
- AAD 定长 / bundle 往返 / hex / CRLF 规范化

### E2E 集成（mock 双设备，5/5）— `tests/e2e_local.sh`
- A→B 文本同步（CJK 无损）✓
- 双向 B→A ✓
- 再复制同一文本仍同步（不被永久去重）✓
- 敏感(密码)内容拦截 ✓
- **relay 日志零明文**（只 routing+ct_len）✓

### 真 macOS 剪贴板冒烟（3/3）— `tests/macos_smoke.sh`
- pbcopy → daemon → relay → 远端（macOS 读路径）✓
- 远端 → daemon → 真实剪贴板（pbpaste 验证，macOS 写路径）✓
- 防回环：恰好 2 个 relay 事件，无回环风暴 ✓

### Spike-0（macOS 26.5 真机）— `spike-0/`
- 裸 CLI 轮询 NSPasteboard changeCount + 读 text(CJK 无损) + types 数组，未被隐私阻断 ✓

---

## 3. 怎么跑

```bash
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"

# 构建
cargo build --release -p clipsync-daemon          # -> target/release/clipsync-daemon
go -C clipsync-relay build -o clipsync-relay .     # -> clipsync-relay/clipsync-relay

# 全部测试
cargo test -p clipsync-daemon
bash tests/e2e_local.sh        # mock 双设备 E2E
bash tests/macos_smoke.sh      # 真实 macOS 剪贴板（会临时占用并还原系统剪贴板）

# 手动跑两设备（mock）
./clipsync-relay/clipsync-relay -addr 127.0.0.1:9099 -token testtoken &
GK=2b7e151628aed2a6abf7158809cf4f3c2b7e151628aed2a6abf7158809cf4f3c
./target/release/clipsync-daemon --account me --device A --relay ws://127.0.0.1:9099/ws \
  --token testtoken --group-key $GK --clipboard mock --control 127.0.0.1:7001 &
./target/release/clipsync-daemon --account me --device B --relay ws://127.0.0.1:9099/ws \
  --token testtoken --group-key $GK --clipboard mock --control 127.0.0.1:7002 &
printf 'COPY hello 你好\n' | nc -w1 127.0.0.1 7001   # 在 A "复制"
printf 'READ\n'           | nc -w1 127.0.0.1 7002   # 在 B 读取 -> hello 你好

# 真实 macOS 剪贴板模式：--clipboard macos（去掉 --control）
```

---

## 4. 本轮范围外（已在 spec v1.1 规划，未实现）

诚实清单——下列为 P1+，**未编码**：
- **Windows 客户端**（本机无 Windows，无法编译/测试；实现路径见 `spike-0/README.md`）
- 配对握手接入 relay 线（P0 用预共享 GK 跑 E2E；握手密码学已单测）
- durable outbox 持久化 / per-origin replay bitmap / 完整 sync-barrier 重连恢复（当前为 happy-path）
- 图片(P1)、大文件 tus 分块+blob(P2)、OpenMLS(P3)、TLS/Caddy+VPS 部署、打包签名(P4)、虚拟文件(P5)
- OS keyring 存密钥（当前 P0 用 --group-key 传入；keyring 接入待 P3）
- token 仍为 in-band hello（spec 要求 Authorization header）

> 这些不是遗漏，是 P0 的明确边界。核心同步+加密+防回环管线已完整跑通并测试。

---

## 5b. 跨平台构建产物（`dist/`，`bash build_release.sh`）

| 文件 | 体积 | 验证 |
|---|---|---|
| `clipsync-daemon-macos-arm64` | 2.9M | ✅ 本机运行 + 全测试 |
| `clipsync-daemon-windows-x64.exe` | 6.0M | ✅ 交叉编译，`file` 确认 PE32+ x86-64；⚠️ 未在真 Windows 运行（本机无 Windows）|
| `clipsync-relay-linux-amd64` | 8.7M | 给 VPS（203.0.113.20）|
| `clipsync-relay-macos-arm64` | 8.3M | 本地 relay |

**Windows 客户端验证状态**：代码 `cargo check --target x86_64-pc-windows-gnu` 全绿（类型对齐真 Win32 绑定）+ 链接成 PE32+。共享的 crypto/sync 核心与已测的 macOS 路径完全相同；剩下的是 Windows 真机 runtime 测试（需一台 Windows）。

### Mac ↔ Windows 互通用法（需要可达的 relay）
```bash
# relay（任一台可达机器，或 VPS）
./clipsync-relay-...   -addr 0.0.0.0:9099 -token <共享密钥>
# macOS
./clipsync-daemon-macos-arm64 --clipboard macos --relay ws://<relay>:9099/ws \
  --account you --token <共享密钥> --group-key <同一32字节hex>
# Windows（cmd/powershell）
clipsync-daemon-windows-x64.exe --clipboard windows --relay ws://<relay>:9099/ws ^
  --account you --token <共享密钥> --group-key <同一32字节hex>
```
在任一端复制文本 → 另一端自动出现。

## 5c. 距离「可下载、双击即用的 app」还差什么（诚实）
当前是**命令行 daemon**，互通逻辑已通。要变成你说的下载即用的应用，还需（多为需要你提供凭证/决策的工程）：
- **托盘/菜单栏 UI + 配对界面**（扫码配对、填 relay/account）——我可做，可在 macOS 测
- **安装包**：macOS `.dmg`、Windows `.msi/.exe installer` —— macOS 端我可做；Windows 安装包最好在 Windows 上打
- **代码签名 + 公证**：macOS 需你的 Apple Developer ID（$99/年）、Windows 需代码签名证书 —— 无证书我做不了，否则用户下载会被 Gatekeeper/SmartScreen 拦
- **托管 relay**：把 `clipsync-relay-linux-amd64` 部署到你的 VPS + Caddy TLS(wss) —— 这是「真·跨网络互通」的前提；需你授权我连你的服务器
- **Windows 真机 runtime 测试**：需一台 Windows

## 6. VPS relay 已上线（203.0.113.20）

- `clipsync-relay-linux-amd64` 已部署为 **systemd 服务** `clipsync-relay`，监听 `0.0.0.0:9099`，自启+常驻。**未触碰 tomskill(5055)**。
- token 在 `/tmp/clipsync_relay_token.txt`（也写进了 systemd 单元）。
- 端点：`ws://203.0.113.20:9099/ws`（9099 公网安全组已放行）。
- 健康验证：VPS loopback `curl /ws` → `400`（WS 端点正常）；经 SSH 隧道双设备同步 ✅。
- ⚠️ **未上 TLS(wss)**：内容已 E2EE，relay 只见密文，明文传输仅暴露元数据（relay 本就可见）。生产建议套 Caddy + 域名出 `wss://`。

### ✅ 端到端已验证（打包 .app + 你的 VPS relay + 真剪贴板）
通过 SSH 隧道（绕开本机 Clash，见 §7）跑通：`dist/clipsync.app` 读 config.json → 连 VPS relay → 真 macOS 剪贴板复制 → 另一设备收到。

## 7. ⚠️ 本机网络坑：Clash TUN 拦截直连 VPS（不是 clipsync 的 bug）

你 Mac 上 **Clash Verge + MihomoGuard(mihomo TUN)** 在跑，会劫持到 `203.0.113.20:9099` 的直连：
- 症状：`curl http://203.0.113.20:9099/ws` → `connect=0.003s, http_code=000`；daemon 日志 `connect attempt 0 failed: Handshake not finished`（TCP 假连上但 WS 握手过不去）。
- SSH 隧道（走 22 端口）不受影响，所以隧道测试全通。
- **修复（需你决定，我不擅自改你的 Clash）**：把 `203.0.113.20` 加进 Clash 的 DIRECT 规则（prepend-rules，参考你记忆里的 Clash/Tailscale 处理）；或给 relay 套域名+TLS 走 `wss://`（443 通常不被这样拦）；或临时用 `ssh -L 19099:localhost:9099 ubuntu@203.0.113.20` 隧道，relay 填 `ws://127.0.0.1:19099/ws`。
- **其它设备**（不开 Clash TUN 的，或正确放行的）直连 `ws://203.0.113.20:9099/ws` 没问题。

## 5d. 建议下一步
1. **代码 diff 三方评审**（cross-review workflow）后再进 P1。
2. 配对握手接 relay 线 → 去掉预共享 GK，实现真·扫码配对。
3. Windows 适配器（在 Windows 机器按 spike-0/README 落地）。
4. VPS 部署：relay 套 Caddy TLS 上 203.0.113.20。

---

## v0.2 — 液态玻璃前端重构 (2026-06-15, 方案 B)

**重构**：前端 egui → **Tauri 2 webview**（egui 无法做 `backdrop-filter` 玻璃）。对照 `~/Downloads/Clipsync B 方案报告.dc.html` + `runbook.md` 落地。引擎(clipsync-daemon)不变作后端。

| 组件 | 说明 |
|---|---|
| `clipsync-tauri/` | Tauri 2 app：Rust 后端(命令+引擎线程+vibrancy+托盘) + 静态前端(index/style/app.js，液态玻璃) |
| 玻璃 | macOS NSVisualEffectView(HudWindow) / Windows acrylic + 透明窗口 + 玻璃 token(runbook §3) |
| 标签 | 📋 剪贴板(历史 URL/TXT/IMG 卡片+搜索+清空+复制) / 📥 收纳箱(添加/拖拽/下载/删除) |
| 配置面板 | 同步开关·图片同步·保留上限滑块·自动清理·登录启动·主题·快捷键 + 设备 |
| 置顶 | 📌 always-on-top；关窗=收托盘，Cmd+Q/托盘退出 |

**dist/**：`clipsync-macos-arm64.dmg`(Tauri) · `clipsync-windows-x64.exe`/`.zip`(Tauri GUI，从 macOS 交叉编译，21M PE32+) · relay linux/macos · daemon。

**测试**：11 单测 ✓ · `tests/config_flags.sh` 4/4（暂停同步/关图片同步真生效）✓ · Tauri app 引擎连 relay account=me ✓ · Windows `cargo check`+`build`(windows-gnu) 通过 ✓（未真机 runtime 测）。

**omc 三方评审(codex+gemini)找 12 bug，已修高危**：远端 mime 注入 XSS(safe_mime 白名单+前端 esc) · 下载路径穿越(safe_name) · 入站 stash 无大小限制(DoS) · 800ms 全量 base64 轮询+搜索丢焦点(get_revision 门控) · prevent_close 致 Cmd+Q 退不出(ExitRequested 标记) · 托盘 click 双触发(只 Left+Up)。

**仍缺**：Windows 真机 runtime 测(WebView2+acrylic 未验)·大文件分块·stash TTL·代码签名·扫码配对(仍预共享 GK)·autoclean_7d/hotkey 仅持久未执行。

---

## v0.1.0 — 完整 GUI 应用 + 安装包 + 发布 (2026-06-16)

在 v0.2 Tauri 重构基础上完成产品化（品牌定名 **Clipsync**）：

- **剪贴板增强**：图片读写（macOS `public.png` / Windows `CF_DIB`↔PNG + 注册 PNG 格式）、置顶（豁免 retention + autoclean）、历史持久化（`history.json` 落盘 + 启动加载 + 退出/4s 节流保存）、RTF 富文本保留 + 纯文本粘贴、键盘导航（↑↓ / Enter / Shift+Enter 纯文本 / ⌘·Ctrl+1–9 / Esc）。
- **隐私排除补全**：macOS AutoGeneratedType + 1Password 等密码管理器 UTI；Windows `CanIncludeInClipboardHistory` / `CanUploadToCloudClipboard`(DWORD=0)。
- **同步状态指示**（顶部 pill：online/connecting/offline，源 `EngineFlags.conn_status`）+ **配对短码**（`clipsync1:base64`，新设备粘贴导入即配，免手改 config.json）。
- **可配置全局热键**（tauri-plugin-global-shortcut，默认 ⌘⇧V / Ctrl+Shift+V，面板内按键捕捉自定义）—— 此前 v0.2「仅持久未执行」已落实执行。
- **菜单栏 / 托盘 UX**（按 `~/Downloads/menubar-runbook.md`）：macOS Accessory agent（无 Dock 图标、不抢焦点）、单色 template 图标、tauri-plugin-positioner 托盘定位、**未读红点（仅在收到其他设备的新条目时亮）**、平台感知默认模式（macOS popover / Windows window）。
- **UI 重构**：分版块配置面板（同步 / 设备 / 存储 / 外观 / 配对，单版块切换，不再长滚动）、空状态极光、内容密度收紧、**可调且持久化的窗口尺寸**（resize → 失焦/退出写 `win_w`/`win_h`，重开恢复）。
- **安装包**：`build_macos_app.sh`（系统工具链出 `.app` + `.dmg`，`LSUIElement=true`）/ `build_windows_installer.sh`（cargo-xwin 交叉编译 + makensis）/ `clipsync-tauri/installer/clipsync.nsi`（NSIS per-user，`$LOCALAPPDATA\Programs\Clipsync`）。
- **延迟优化**：前端轮询门控 + `clip.change_count()` 闸（避免 Windows 每 250ms 开剪贴板阻塞 WS，修 stash 延迟）。
- **发布**：GitHub 私库 `zhuisen/clipsync` + **Release v0.1.0**（含 macOS `.dmg` + Windows `setup.exe`）。

**仍缺**：代码签名 / 公证（首启 Gatekeeper / SmartScreen 提示）· HTML 格式保留 · paste-stack · 自动粘贴（需 macOS Accessibility）· 大文件分块 · relay TLS(wss) · 扫码 QR 配对（当前为短码文本）。Windows 运行时端到端实测待真机确认。

---

## v0.1.1 — 菜单栏弹窗体验重做 (2026-06-16)

- **配置面板就地全幅重构**：菜单栏 popover 下不再是缩小版居中模态卡片（scrim + 嵌套卡片在已浮层的 popover 里造成双重圆角留白），改为**替换剪贴板视图、占满 `.body`** 的全幅视图（复用 `.body` flex 链，彻底绕开 `100vh` 浮层坑）；紧凑单行、说明转 hover；可见设置项约翻倍。
- **配置卡尺寸 flex 修复**：先前 `height: calc(100vh - …)` 在 macOS WebView 上 `100vh` > 真实窗口 → 卡片溢出被裁/底部黑边；改 flex 元素盒后消除。
- **菜单栏图标放大**：glyph 从占画布 ~72% 高放大到 ~89%（源模板留白过多显小）；未读红点同步放大。
- **置顶在 popover 真正生效**：popover 失焦自动收起此前盖过 always-on-top；新增 `pinned` 标志，置顶时抑制失焦隐藏。
- **未读红点仅远端触发**：tray 线程跟踪最新**远端**条目 ts（非历史长度），本机复制不再误触发。
- 发布 **Release v0.1.1**；README 重写为现状、DELIVERY 追加。

## v0.1.2 — 关于页 / 设备移除 / Windows 修复 (2026-06-17)

- **Windows 渲染/交互修复**：窗口为 macOS vibrancy 而创建为透明，Windows 上未被覆盖的边缘渲染成黑（黑边）、且 `apply_acrylic` 拖边时模糊每帧重算导致缩放卡顿。修法：**Windows 画不透明背景**（`html.win`，透明窗口被实心内容盖满）+ **移除 acrylic**；macOS vibrancy 不变（`.win` class 作用域隔离，已用品红"桌面"渲染验证）。
- **新增「关于」section**（配置第 6 版块）：应用名 + 版本（`CARGO_PKG_VERSION`）+ 检查更新 + 自动检查更新（12h 静默，仅新版本时 toast）+ 项目主页 + 版权。**检查更新走本机 `gh` CLI**（探测绝对路径，用现有 GitHub 登录，无 token）；gh 缺失/未登录降级浏览器。原先实现过 PAT 版（reqwest），按用户要求改 gh CLI 并移除 reqwest 依赖（包体回落 ~5MB）。
- **设备列表可移除离线设备**：离线非本机行加 ✕ → 本地隐藏（`hidden_devices` 持久化）；被移除设备**再次上线自动恢复**（名册 relay 权威，活设备不该隐藏）。`get_config` 暴露每设备 `device_id`（blake3(label)，非敏感）。真正跨设备 forget 需 relay 协议改 + 重部署，**未做**。
- 发布 **Release v0.1.2**（含 macOS `.dmg` + Windows `setup.exe`，版本号文件名）。

**仍缺**（v0.1.2 时点）：代码签名/公证 · relay TLS(wss) · 大文件分块 · stash TTL · OpenMLS 硬化 · 扫码 QR 配对 · relay 级设备 forget。

---

## v0.1.3 → v0.6.0 汇总（2026-06 ~ 2026-07-24）

上面每版一节的写法从 v0.1.3 起改为**汇总表**：每版的完整说明（New / Improved / Fixed + 根因）已写在
**[GitHub Releases](https://github.com/zhuisen/clipsync/releases)** 的 release notes 里，此处只留一行索引，
避免同一份内容维护两遍而漂移。当前状态说明看 [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) 与 `README.md`。

| 版本 | 日期 | 一句话 |
|---|---|---|
| v0.1.3 | 2026-06 | 收尾修复（GitHub 有 release，本地无 tag） |
| v0.2.0 | 07-03 | Notes 式双栏窗口 + 独立设置窗 + 收纳箱上传可靠性 |
| v0.2.1 | 07-03 | 修 Windows 设置窗白屏（transparent + decorationless） |
| v0.2.2 | 07-03 | 修剪贴板被抢占（重连快照 + 读不到的本地复制） |
| v0.2.3 | 07-03 | 修 Windows 配置白屏/卡死（改就地覆盖层，不开第二个窗） |
| v0.2.4 | 07-03 | 修 relay 崩溃 + Windows 设置窗死锁 + 入站加固（Fable5 评审） |
| v0.2.5 | 07-06 | 收纳箱下载保留原文件名（不再加时间戳前缀） |
| v0.2.6 | 07-06 | Windows 配置改独立滚动设置窗（与 macOS 一致）+ Esc 关闭 |
| v0.2.7 | 07-06 | 显示真实来源设备名（收纳箱此前恒显「本机」） |
| v0.2.8 | 07-06 | 修 Windows 剪贴板抢占：写入 CAS + sticky unsynced 标志（Fable 评审） |
| v0.2.9 | 07-10 | **修 Windows 图片无限回环**：像素级指纹 + current-content 模型 + WriteOutcome 三态（Fable + codex 双评审） |
| v0.2.10 | 07-13 | 性能 + 安全 + 正确性批次（image_fp 提速 / 配置 0600 / LWW 输家进 history / Windows 开机启动真开关） |
| v0.2.11 | 07-13 | Windows 快照读失败不再卡死同步 + 单实例守卫前置到引擎启动前 |
| v0.2.12 | 07-13 | 从别的 app 拖文件进收纳箱时菜单栏 popover 不再提前收起（NSEvent 全局 mouse monitor） |
| v0.3.0 | 07-14 | **SPAKE2 短码配对**（relay `/pair` 撮合，取代裸 X25519；agy 评审指出可离线爆破） |
| v0.3.1 | 07-14 | 修 Windows 透明图粘贴成空白（CF_DIBV5 + alpha mask + 不透明 CF_DIB 兜底） |
| v0.3.2 | 07-15 | 更大的剪贴板图片可同步 + 未配置时收纳箱给友好提示 |
| v0.3.3 | 07-16 | 收纳箱二进制分块帧 + 批量 writer，上传 ~1.8x + 可靠性加固 |
| v0.3.4 | 07-17 | 「登录时启动」提到主同步分区 |
| v0.4.0 | 07-18 | 安全与可靠性加固批次（三方评审修复）+ stash chunk-set TTL / 每账号配额 |
| v0.4.1 | 07-18 | **收纳箱上传可断点续传**（journal + 协作式 pump，重连不毁上传） |
| v0.4.2 | 07-22 | **rustls（+ring，OS+webpki 双根）取代 native-tls**，修 Windows 大文件上传 |
| v0.5.0 | 07-22 | **收纳箱支持上传文件夹**（内存 zip + mime 标记 + 接收端自动解压） |
| v0.5.1 | 07-22 | 下载遇同名文件不再失败（改名 `(2)` 插扩展名前 / 内容相同则跳过） |
| v0.5.2 | 07-22 | 自动保存失败回退原生保存面板（绕权限） |
| v0.5.3 | 07-22 | 下载完成后在访达 / 资源管理器中高亮（成功不再不可见） |
| v0.5.4 | 07-22 | 下载健壮性收尾：原子写 + already_present 提示 + 全入口防抖（codex + Fable 评审） |
| v0.6.0 | 07-24 | **D2 霓虹描边界面焕新** + 设备数实时显示（主窗口不再冻在启动值） |
| v0.6.1 | 07-24 | Windows 不再重复原生 chrome：删自绘 ─□✕ + 侧栏品牌头（原生标题栏已提供）；文档同步到现状 |
| v0.7.0 | 07-30 | **收纳箱单件上限 50→100MB**，并修好大件真正卡住的三个原因：relay 分片数上限还是 50MB 时代的值（静默丢弃）、转发丢帧后无人触发补发重连、上传死线是墙钟（等于隐藏的带宽门槛）。relay 配额按宿主内存收紧 |
| v0.8.0 | 08-03 | **Android 客户端**（第三个平台）：复用同一个 Rust 引擎与 E2EE，**relay 与桌面端零改动**。收自动 + 发手动（系统分享菜单）· **自动同步截图**（默认关，走 MediaStore 不受剪贴板限制）· 收纳箱收发文件 · Material 界面 + 自适应图标 · 后台运行 / 自动写入剪贴板两个耗电开关 |
| v0.9.0 | 08-04 | **Android 桌面微件**（快速粘贴 2×2 / 状态与操作 4×2），走 Material You 系统取色跟随壁纸；app 内「添加到桌面」。修好两处"按钮看着能用其实没做事"：微件点击无窗口焦点导致推送恒失败（通知栏同款按钮一并修）、后台运行关闭时微件点击起不了服务。★ 并修好一个更大的问题：**Android 从来没有持久化剪贴板历史**（JNI 侧是空 Vec，从不 load/save），后台运行关闭时每次离开 app 历史就被清空 |
| v0.9.1 | 08-05 | relay 迁移到新 VPS 配套：**配对会合点是写死在代码里的，不读 config.json**，迁移时若不跟着改，旧机一停配对就废。同时修正配置模板默认端点、Android「关于」显示内部 crate 版本而非 app 版本 |
| v0.10.0 | 10-25 | **重构版**（**需配合新 relay，已部署**）。★ **可靠投递**：relay 为每个账号保留有界事件环，客户端记住游标，发现缺口就补取；relay 重启后不再跳过最新一条。大图分片传输，慢链路不再反复断线重传。**密钥进系统钥匙串**（macOS Keychain / Windows 凭据管理器）。**历史改用 SQLite**，支持全文搜索（含中文）和图片文字识别（OCR）。**保留天数** 1/7/30/90/不限。**隐私过滤**：忽略指定应用、正则、识别出的密钥。**Windows 剪贴板改为事件监听**。**自动粘贴**（可选）。**一键下载并安装更新**。**移除设备**：本机换新密钥，其余设备用短码重新配对；被移除的设备读不到新内容。Android 设备列表在名册过期时显示「状态未知」 |
| v0.10.1 | 11-02 | ★ **Android 不再每天闪退**：Android 15 对 `dataSync` 类前台服务每天限 6 小时，到点 app 崩溃且重启连崩；改用不限时的 `specialUse`，系统拒绝后台运行时停下并发通知。★ **接收无感**：本机没同步出去的内容只保护 60 秒（原来要等你在这台机器上再复制一次，实测挡住远端剪贴 44 分钟）；启动时剪贴板内容先存进历史；断线重连后错过的最新一条直接落剪贴板。★ **macOS 不再弹「Pasting from … Connecting…」**：转发关闭时不读 Apple 通用剪贴板条目的数据。另修：读剪贴板中途换板不再把新内容配上旧标志、启动时剪贴板读不到会立刻重读、自动粘贴只在写入成功后发键。relay 无改动 |
| v0.10.2 | 11-08 | **大窗口收纳箱可以选择文件上传**：打开收纳箱视图时顶栏出现「＋ 添加文件」「添加文件夹」（此前大窗口只能拖拽，按钮只在菜单栏弹窗里）。取消选择不再误报「超过 50MB 上限」；超限提示改为实际的 100MB 并写明几个文件，且先按磁盘大小判断、不把超大文件读进内存。relay 无改动 |
| v0.10.3 | 11-27 | ★ **图片同步不再卡一分钟**：大图的引用事件原来先于分片发出，接收端丢一片要干等 30 秒才补、最多两轮；发送端上传慢时 relay 回「没了」，图直接丢。现在引用排在全部分片之后发，丢片静默 5 秒（慢链路按本图分片间隔放宽）就补，有进展就重置补发次数；与 v0.10.2 混跑互通。**复制粘贴卡顿定因**：剪贴板读 / 写 / 轮询 ≥100ms 记日志（只有耗时与字节数）；只读引擎会用的格式；新变化静置 200ms 再读。relay 无改动 |
| v0.10.4 | 12-24 | ★ **macOS 上复制不再拖住同步**：读剪贴板移到独立线程，来源应用迟迟不给内容时（实测最长 63 秒）收发照常；真机前后各约 15 天，≥100ms 的卡顿 947 → 21 次，最长 63.2 → 0.63 秒。★ **复制不再静默丢失**：来源应用声明了内容却没给时，原来当成「没有内容」跳过（15 天 53 次），现在 1 秒、3 秒后各重读一次，仍失败就在面板提示。**发现复制更快**：检测间隔 250 → 50ms，静置 200 → 50ms，本地链路复制到对端 p50 293 → 80ms。**图片**：被判为回环的图不再白传分片（15 天 63 组、42MB）；大图入队后立即开始上传。**面板**：macOS 按显示器刷新率渲染（120Hz 屏 60 → 120 帧）；列表只更新变化的行；内容变化由引擎通知，不再每 300ms 轮询。relay 无改动 |
| v0.9.6 | 09-30 | ★ **迁移或克隆配置后两台机器共用同一设备身份**：迁移助手会把 `config.json` 连同设备身份一起拷到新电脑，relay 于是把两台当成一台，两边互相丢掉对方的剪贴，设备名也来回被覆盖。现在设备身份和硬件指纹（哈希）绑定，换了机器就自动生成新身份，旧身份另行记录、保住收纳箱删除权；现有安装原地绑定、身份不变 |
| v0.9.5 | 09-28 | ★ **Apple 接力一直「连接中」**：Clipsync 写入的剪贴板被 macOS 当成本机新复制经接力广播回其他 Apple 设备，刚复制的那台 Mac 本地剪贴板被换成远端承诺，粘贴超时。现在 macOS 写入标记为仅本机（`currentHostOnly`）。★ **配对后单向可见（A 见 B、B 不见 A）**：relay 名册广播丢帧后永不补发，现每 5s 核对并补发（relay 已部署）|
| v0.9.4 | 09-23 | ★ **收纳箱补片死循环**：relay 每次重连都重放全部分片集（含已完成的），客户端没记住「已收齐」，被打断的重放尾巴会长出新的累加器 → 20s 停滞 → 重连 → 再重放；旧 Mac mini 上 4.25h 断线 281 次、重复下载约 11.8GB。现在已完成的 id 与本地已同步的文件直接丢弃重放分片，补片额度按文件计。★ **「已同步」与设备名册不再说谎**：原来 hello 一发出就显示已同步、断线时把所有设备改成离线且名册要等重放完才重发；现在等 relay 的 `replay_complete` 才显示已同步，断线期间设备显示「状态未知」，relay 进房先发名册。**需配合新 relay（已部署）** |
| v0.9.3 | 09-23 | ★ **macOS 27 上左键菜单栏图标只弹菜单、面板打不开**：macOS 27 会自己弹出挂在状态栏项上的菜单，抢在左右键判断之前；现在菜单只在右键时临时挂上。**「在 Finder 中显示」每点一次留一个僵尸进程**，长期运行的实例会越积越多（10 天 10 个），现已收割。新增防回环漏判诊断日志（`loop-guard miss CANDIDATE`），用于定位约 5% 的剪贴回声 |
| v0.9.2 | 08-16 | ★ **桌面端此前从不产生任何日志**（无 tracing subscriber，所有日志调用是 no-op）——同步故障无从查起，现写入 `logs/clipsync.log`。**macOS 剪贴板两处"失败报成成功"**：pasteboard 为 nil 时 `change_count` 恒 0 且仍称读取成功，引擎便宜闸永久闭合（设备在线、零广播、零日志）；图片只读 `public.png`，而 `writeObjects([NSImage])` 只产 `public.tiff`，这类复制被静默丢弃。半开检测超时按 relay 常量重新推导（40s→70s），避免收大图时误重连 |

**v0.10.4 时点仍缺**：macOS 公证 / Windows 代码签名 · OpenMLS 硬化（当前预共享 GroupKey）· 扫码 QR 配对 ·
relay 级设备 forget（v0.10.0 起移除设备会换密钥，但 relay 仍接受被移除设备连接）· 普通文件粘贴 / 虚拟文件 · 引擎宿主 API（无 stop/reconfigure）·
Android 无自动发送剪贴板（平台限制，设计取舍）/ 只出 arm64-v8a / 未走 Play 商店分发。
