# 跨平台剪贴板同步系统 — 深度调研报告

> 生成日期：2026-06-14
> 方法：deep-research workflow（107 agents / 3.94M tokens / 25 源 / 124 claims 提取 → 25 条对抗验证 → 22 确认 / 3 否决 / 12 综合）
> 目标读者：后续 omc ask codex/gemini 三方架构评审 + 落地构建

---

## 0. 锁定约束（已与 CEO 确认）

| 维度 | 决策 | 架构含义 |
|---|---|---|
| 产出形态 | **自建轻量原生 App** | 不采购成品；研究为从零构建提供决策依据 |
| 网络拓扑 | **纯 VPS relay** | 所有同步经自有 VPS（43.160.251 段，本项目用 203.0.113.20）中转，不做 P2P / Tailscale 直连 |
| 加密 | **强制 E2E、零知识 relay** | relay 永远只见密文 + 最小元数据 |
| 数据范围 | **文本 + 图片 + 任意文件（含大附件）** | 传输层需分块上传 / 断点续传 / 临时 blob 暂存 + TTL |

---

## 1. 核心结论（一句话）

> **该架构工程上完全可行，且有多个开源参考实现可拆解借鉴；但没有任何单一现成项目同时满足「纯 relay + 真零知识 E2EE + 任意大文件分块续传」三大约束——必须组合落地，不是照搬。**

最佳组合路径：
- **拓扑 / 客户端骨架** ← `clipboardwire`（Rust，tokio+axum WebSocket relay，7MiB 单二进制托盘 App，已证明「纯 relay + 菜单栏常驻 + Rust 低占用」主路径可行）
- **E2EE 加密层** ← `UniClipboard`（XChaCha20-Poly1305 + Argon2id，加密与传输解耦，relay 只见密文）的设计 + `Azure Blob 客户端加密`（信封加密 CEK/KEK + AES-256-GCM 4MiB 认证分块）的密码学范式
- **大文件分块续传** ← `tusd`（tus 协议官方服务端，Apache 开源，S3/MinIO Multipart 桥接，断点续传内建）——**不必自研**
- **多设备密钥 / 配对** ← `Nextcloud E2EE`（零知识设计目标 + 可信圈）+ `Signal Sesame`（多设备会话）的协议结构（**借鉴设计，不照搬实现**——Nextcloud 实现已被学术论文攻破）

---

## 2. 市场现状与产品形态对比

### 2.1 三个高相关开源参考（本轮一手验证，high confidence）

| 项目 | 语言/栈 | 拓扑 | 加密 | 数据类型 | 常驻形态 | 对本项目价值 |
|---|---|---|---|---|---|---|
| **clipboardwire** | Rust (tokio+axum) | **纯 relay（hub-and-spoke，非 P2P）** | ❌ 仅 TLS 传输加密，**hub 见明文**，E2EE 仅草案 | 文本（+协议可扩展） | 7MiB 单二进制，菜单栏（macOS LSUIElement 无 Dock） | ⭐ **拓扑 + 客户端骨架最佳范本**；但必须自叠 E2EE |
| **UniClipboard** | Rust + Tauri 2 | **P2P-first（iroh QUIC）**，encrypted relay 仅 fallback | ✅ XChaCha20-Poly1305 + Argon2id(128MB/3/4)，keyring，零知识（厂商自述，无第三方审计） | 文本 + 富 | 桌面托盘，低占用 | ⭐ **E2EE 设计最佳范本**（加密与传输解耦）；但拓扑相反，**不可作拓扑范本** |
| **ClipCascade** | Spring Boot (Java) | 双模：server-relay（默认，WS `/clipsocket`）+ P2P（STUN） | ✅ E2E | 文本/图片/**文件**（Win/macOS/Linux/Android；iOS ❌） | Docker 自托管 / JAR | 证明「自托管 WS relay + 全类型 + 文件按需下载」生产可行；relay 模式默认 1MiB 上限、文件走 download-on-demand |

**关键反面教训（clipboardwire 作者原话）**：`Not for: clipboard sync over the public internet to untrusted infrastructure` —— 即本项目的目标场景正是它当前明确不覆盖的（因为缺 E2EE）。这恰好定义了我们必须补的那一层。

**关键正面印证（ClipCascade 文件机制）**：文件采用 `download-on-demand`（托盘通知 + 保留路径，"clipboard does not store files"），而非把文件字节塞进 OS 剪贴板。→ **印证本项目「大附件走分块上传 + 临时 blob，不走整 payload WebSocket」的方向正确。**

### 2.2 商业 / 系统级产品（背景参照，非本轮一手验证）

> 以下为通用认知，用于定位 UX 标杆，落地前若需精确对比应再取证：

- **Apple Universal Clipboard / Handoff**：P2P（Bluetooth LE + Wi-Fi，无服务器），仅 Apple 生态，文本/图片/文件，体验标杆但**不跨 Windows**、不可自建。
- **Windows Cloud Clipboard（Win+V）**：微软云中转，文本/图片（<4MB），需微软账号，非零知识。
- **Maccy / Ditto / CopyQ**：单机剪贴板历史管理器，**无跨设备同步**，可借鉴其轻量托盘 UX。
- **Paste / Pastebot**：macOS 商业剪贴板，iCloud 同步（仅 Apple 生态）。

> **定位结论**：市面成熟产品要么锁生态（Apple/微软），要么无 E2EE/无自托管。本项目的差异化价值 = **跨 macOS+Windows + 自托管零知识 + 大文件**，无直接竞品同时满足——这也是必须自建的根本原因。

---

## 3. 推荐架构（零知识 relay + E2EE + 分块大文件）

```
┌─────────────────── Device A (macOS / Windows) ───────────────────┐
│  剪贴板监听 (changeCount 轮询 / AddClipboardFormatListener 事件)   │
│      │  过滤 TransientType(跳过) / ConcealedType(跳过·不落盘)       │
│      ▼                                                             │
│  分流 by size ──── 小 (文本/小图) ──► E2EE 加密 (XChaCha20-Poly1305)│
│                └── 大 (文件/大图) ──► 信封加密 (CEK/AES-256-GCM,    │
│                                       4MiB 认证分块) ─► tus 分块上传 │
└───────────────────────────────┬───────────────┬──────────────────┘
                                 │ wss:// (密文)  │ tus PATCH (密文分块)
                                 ▼               ▼
        ┌──────────────── VPS Relay (203.0.113.20) ───────────────┐
        │  Caddy (自动 HTTPS / TLS 终止)                              │
        │     ├─ WebSocket Hub: 广播 + last-clip 缓存 (只见密文+元数据)│
        │     └─ tusd + MinIO/S3 blob 存储 (TTL 自动清理)             │
        │           ★ 零知识：relay 无任何解密能力                     │
        └───────────────────────────────┬───────────────┬──────────┘
                                 wss:// 广播密文/manifest │ blob 下载
                                         ▼               ▼
┌─────────────────── Device B (macOS / Windows) ───────────────────┐
│  小: 收密文 ─► 解密 ─► 写剪贴板                                     │
│  大: 收 manifest(blob id + wrapped CEK) ─► download-on-demand 下载  │
│      ─► 解密 ─► 写剪贴板                                            │
└──────────────────────────────────────────────────────────────────┘
```

**数据流要点**：
- **小负载**（文本、小图）：源端 E2EE 加密 → WebSocket 直发 → relay 广播 → 对端解密写入。
- **大附件**：源端信封加密（每 blob 一个一次性 CEK，AES-256-GCM，4MiB 认证分块）→ tus 断点续传上传到 relay blob 存储 → WebSocket 只广播**密文 manifest**（blob id + 被 wrap 的 CEK + 元数据）→ 对端按需下载 blob → 解密 → 写剪贴板。
- **relay 零知识**：只转发密文 + 缓存 last-clip + 暂存加密 blob，无任何密钥、无解密能力。即使 VPS 被攻破也不泄露剪贴板。

---

## 4. 技术栈选型

### 4.1 客户端（常驻低占用托盘 App）

| 候选 | 验证状态 | 优势 | 风险/缺口 |
|---|---|---|---|
| **Rust + Tauri 2** ⭐推荐 | 被 clipboardwire + UniClipboard 双实战验证 | 单二进制、低占用、跨平台、加密库生态(RustCrypto/libsodium)强 | **官方 `clipboard-manager` 插件只支持 text/HTML/image，不支持任意文件/RTF，且不提供变更监听**（纯 read/write）。→ 必须用社区插件 `CrossCopy/tauri-plugin-clipboard`（含文件/RTF + onClipboardChange/TEXT_CHANGED 事件）或自写原生层 |
| 纯 Go (gogpu/systray) | 可行但极不成熟 | 零 CGO、单二进制、交叉编译 | v0.1.0 / 3 天写成 / ~19 stars / 0 fork / 无性能基准。**系统托盘成熟度是主要风险** |
| C++/Qt · .NET MAUI · Electron | 未深入 | — | Electron 内存占用高（与「轻量」目标冲突）；Qt/MAUI 打包/分发成本高 |

> **客户端推荐：Rust + Tauri 2**，剪贴板能力用 `CrossCopy/tauri-plugin-clipboard` 补齐（官方插件不够用，这是本轮验证的硬结论）。剪贴板变更监听底层可参考 `doumanash/clipboard-master`（Rust 跨平台变更监听库）。

### 4.2 服务端 relay

| 候选 | 推荐度 | 说明 |
|---|---|---|
| **Go** ⭐ | 高 | 单二进制部署、WebSocket/并发生态成熟、tusd 本身就是 Go；运维最省 |
| Rust (tokio+axum) | 高 | clipboardwire 已验证；若想客户端+服务端同栈复用加密代码可选此 |
| Node | 中 | 生态熟但单二进制/内存不如 Go/Rust |

- **实时传输：WebSocket**（本轮唯一被多个 relay 实现 clipboardwire/ClipCascade 验证为生产可行的方案；SSE/MQTT/gRPC stream/WebRTC 本轮**未取得对比证据**，见 §7 待办）。
- **大文件：tusd + MinIO/S3**（断点续传内建，PATCH→S3 part→complete）。
- **TLS：Caddy** 反向代理（自动 HTTPS）。

### 4.3 密码学选型（明确避坑）

- 小负载 payload：**XChaCha20-Poly1305 AEAD**（32B key + 24B nonce，OS CSPRNG）。
- 大 blob：**信封加密**（一次性 CEK + AES-256-GCM + 4MiB 认证分块，可配块长）。
- 密钥派生：**Argon2id**（参考 128MB/3 iters/4 threads），存系统 keyring（macOS Keychain / Windows Credential Manager）。
- 设备密钥协商：**X25519 / NaCl box**。
- ⚠️ **禁用 AES-CBC**：Azure 客户端加密 v1 的 CBC 实现有已知漏洞 **CVE-2022-30187（padding-oracle）**，一律用 GCM 等认证加密。

---

## 5. 跨平台剪贴板工程难点与坑

1. **敏感内容标记（macOS，行业事实标准 nspasteboard.org）**——本轮 high confidence 验证：
   - `org.nspasteboard.TransientType`：瞬时内容（"几秒内会被恢复/替换"）→ 同步时应**跳过**，避免抓到一闪而过的中间态。
   - `org.nspasteboard.ConcealedType`：机密内容（密码管理器，KeePassXC/Bitwarden/1Password 实测采用）→ "应视为机密，避免写入文件，或考虑加密" → 同步系统应**忽略或至少不落盘、不入历史**。
   - ⚠️ 采用不一致（浏览器扩展复制路径常漏设），且**生产端 + 消费端都支持才端到端生效**。
   - Windows 对应机制 = `ExcludeClipboardContentFromMonitorProcessing`（本轮**未独立取证**，见 §7）。
2. **格式保真**：macOS NSPasteboard（text/RTF/HTML/PNG/TIFF/file URI）vs Windows Clipboard（CF_UNICODETEXT/CF_HTML/CF_DIB/CF_HDROP）——富文本与图片格式需建立双向映射表，避免丢格式。
3. **文件字节流跨平台映射**：macOS file URI ↔ Windows CF_HDROP（拖放文件列表）——本轮未取证，落地需查 Windows Clipboard API 一手文档。
4. **事件 vs 轮询**：macOS 用 `changeCount` 轮询（无原生事件），Windows 用 `AddClipboardFormatListener` 事件——需统一抽象 + 权衡功耗/延迟。
5. **防回环 / 去重 / 冲突（LWW）**：多设备同时改剪贴板时用内容哈希 + origin id + 单调时钟去重，避免广播风暴与无限回环（本轮**无 confirmed claim 覆盖**，需自行设计，见 §7）。

---

## 6. 安全与运维

- **E2EE 多设备密钥扩展**：参考 Nextcloud「可信圈（trusted circle）」+ Signal Sesame 多设备会话；新设备配对走 QR/TOFU（类 Signal Desktop 二维码流），在 relay 不见私钥的前提下完成密钥分发与撤销。
- **⚠️ Nextcloud 警示**：其 E2EE **实现**已被学术论文（eprint.iacr.org/2024/546, Albrecht et al.）证明可被恶意服务器攻破——**借鉴其设计目标，不照搬实现，密码学正确性须自审**。
- **relay 最小信任面**：设备 token 鉴权 + 速率限制 + 防滥用；relay 只见密文 + 连接元数据。
- **暂存 blob**：客户端加密后再上传（relay 永不见明文）+ TTL 自动清理。
- **VPS 部署**：单二进制 或 Docker（relay + MinIO + Caddy compose）；Caddy 自动 HTTPS。
- **可选硬化（利用现有 Tailscale）**：虽然拓扑选纯 relay，但可把 relay 的**管理/admin 面**绑定到 Tailscale，仅公网暴露 wss + blob 端点，进一步收缩攻击面。
- **⚠️ License**：`UniClipboard` 是 **AGPL-3.0**——若做闭源/商业产品，只借鉴其设计、**不可直接复制代码**；`tusd` 是 Apache-2.0（可安全使用）；`clipboardwire` license 落地前需确认。

---

## 7. 仍需补证的开放问题（落地前/早期必须解决）

> ⚠️ 诚实披露：以下是本轮**未取得 confirmed 证据**的关键空白，omc 三方评审前应优先补齐。

1. **Windows 剪贴板工程细节（未取证）**：`ExcludeClipboardContentFromMonitorProcessing`（机密排除）、`CF_HDROP ↔ file URI` 双向映射、`AddClipboardFormatListener` 事件 vs 轮询的功耗/延迟。一手文档线索：MS Learn `clipboard-formats` / `shell/clipboard` / `html-clipboard-format`，Rust 库 `doumanash/clipboard-master`。
2. **实时传输横向对比（仅 WebSocket 验证）**：SSE/MQTT/gRPC stream/WebRTC 在「纯 relay + E2EE + 双向 + 大文件信令」场景的延迟/重连/离线队列/资源占用，未量化。建议先按 WebSocket 落地，但保留抽象层。
3. **E2EE 多设备密钥协议的具体 UX**：配对（QR/TOFU）、X25519 协商 vs UniClipboard 的 Argon2id+keyring、可信圈加入/撤销的协议级设计——需对照 Signal Sesame + Nextcloud 做一手设计并避开已知缺陷。
4. **防回环/去重/冲突（LWW）+ 变更检测算法**：多设备并发的去重与回环抑制、changeCount 轮询 vs Windows 事件的统一抽象——本轮无 confirmed claim 覆盖此**核心运行时逻辑**。

### 本轮被对抗验证否决的 3 条断言（避免误用）
- ClipCascade 1MiB 上限的「naive relay 不能处理大文件」**推断**被 1-2 否决（但底层 download-on-demand 机制本身已确认）。
- Nextcloud「私钥跨设备分发是最难的零知识问题」的具体框定被 1-2 否决。
- 「Tauri 桌面三端剪贴板能力一致无限制」被 1-2 否决（恰相反：官方插件有明显缺口）。

---

## 8. 自建落地阶段路线

| 阶段 | 目标 | 关键交付 | 验收标准 |
|---|---|---|---|
| **P0 MVP** | 文本同步打通闭环 | Rust+Tauri 托盘客户端 + Go WS relay + Caddy TLS + 设备 token | A 复制文本 → B 1 秒内出现；relay 仅转发 |
| **P1 图片 + 卫生** | 图片 + 防回环 + 敏感过滤 | PNG/TIFF/DIB 映射；内容哈希去重 + origin id；Transient/Concealed 过滤 | 截图同步；密码管理器内容不同步、不落盘；无回环风暴 |
| **P2 大文件** | 分块续传 + 暂存 | tusd + MinIO blob + download-on-demand manifest + TTL | 拷贝 100MB+ 文件断网重连可续传；blob 到期清理 |
| **P3 E2EE 硬化** | 真零知识 | 设备配对(QR/TOFU) + X25519 + XChaCha20 payload + 信封加密 blob + keyring + 可信圈 | relay 抓包仅见密文；新设备配对可加入/撤销 |
| **P4 打包分发** | 可交付 | macOS 公证(notarize) + Windows Authenticode 签名 + 自动更新 + 安装包 | 双平台安装即用、自动更新 |

> **构建前置动作**：用 `omc ask codex` + `omc ask gemini`（**inline 人工 framed brief，不走 cross-review workflow**——后者是 diff 评审，本项目是架构设计评审）对本架构做三方评审，重点压测 §7 的 4 个开放问题 + E2EE 协议正确性，再开 P0。

---

## 9. 引用来源（一手为主）

**核心参考实现**
- clipboardwire — https://github.com/davefx/clipboardwire （+ PROTOCOL.md/ARCHITECTURE.md）；作者博客 davefx.com
- UniClipboard — https://www.uniclipboard.app/ + /blog/whitepaper + https://github.com/UniClipboard/UniClipboard
- ClipCascade — https://github.com/Sathvik-Rao/ClipCascade

**架构 / 密码学**
- tusd s3store — https://github.com/tus/tusd （pkg.go.dev s3store）；tus.io 设计博客
- Azure Blob 客户端加密 — https://learn.microsoft.com/en-us/azure/storage/blobs/client-side-encryption （CVE-2022-30187）
- Nextcloud E2EE — 35C3 talk media.ccc.de/v/35c3oio-68 + nextcloud.com/encryption；**攻击论文** eprint.iacr.org/2024/546
- X25519+AES-256-GCM 范式 — blog.vitalvas.com/post/2025/07/24/private-messages-x25519-aes256-gcm/
- Signal Sesame — https://signal.org/docs/specifications/sesame/
- Matrix E2EE — matrix.org/blog/2018/11/02/...

**技术栈 / 剪贴板**
- Tauri clipboard 插件 — https://v2.tauri.app/plugin/clipboard/ ；缺口 issue plugins-workspace#2582；社区插件 github.com/CrossCopy/tauri-plugin-clipboard
- gogpu/systray — https://github.com/gogpu/systray
- nspasteboard.org — https://nspasteboard.org/
- Windows Clipboard — learn.microsoft.com/en-us/windows/win32/dataxchg/clipboard-formats（及 shell/clipboard、html-clipboard-format）
- doumanash/clipboard-master — https://github.com/doumanash/clipboard-master
- Tauri vs Electron — gethopp.app/blog/tauri-vs-electron
- 传输对比 — rxdb.info/articles/websockets-sse-polling-webrtc-webtransport.html ; websocket.org/comparisons/
- 运维 — Caddy（hostmycode.com 2026）；MinIO TLS（github.com/minio/minio docs/sts/tls.md）

---

## 10. 一页式决策摘要（给 omc 评审用）

- **客户端**：Rust + Tauri 2 + `CrossCopy/tauri-plugin-clipboard`（官方插件不够，必补）。
- **服务端**：Go 单二进制 relay（WebSocket hub + last-clip 缓存）+ tusd + MinIO + Caddy。
- **拓扑**：纯 relay，零知识；小负载走 WS，大文件走 tus 分块 + blob + download-on-demand manifest。
- **加密**：XChaCha20-Poly1305（payload）+ 信封 AES-256-GCM 4MiB 分块（blob）+ Argon2id + X25519 配对 + keyring；**禁 CBC**。
- **必须自研/自审**：防回环去重 LWW、Windows 剪贴板格式映射、E2EE 多设备协议、传输选型最终拍板。
- **最大风险**：① 无现成项目满足三约束，需组合；② 多数「低占用/零知识」为厂商自报无审计；③ Windows 侧 + 传输选型 + 去环路本轮未取证。
