# clipsync 架构三方评审综合 + 决策记录 (ADR v1)

> 日期：2026-06-14
> 三方：Claude（deep-research 原报告）/ Gemini（务实·低内存视角）/ Codex gpt-5.5 xhigh（安全工程·带一手引用）
> 三方一致结论：**GO-with-changes**。拓扑成立，但当前还不是"可写代码"的规格——必须先闭合协议状态机、文件剪贴板语义、恶意 relay 下的正确性。
> 原始产物：`review_brief_architecture.md` / `~/.omc/artifacts/ask/gemini-…2026-06-14T12-07.md` / `~/.omc/artifacts/ask/codex-…2026-06-14T12-16.md`

---

## A. 三方一致（直接锁定，无需再议）

| # | 共识 | 来源 | 对原方案的修正 |
|---|---|---|---|
| A1 | **「大文件 download-on-demand → 写剪贴板」当前不可行** | Gemini + Codex 独立指出 | `CF_HDROP` / macOS `public.file-url` 都要求接收端**已有本地真实路径**。懒下载需 Windows 虚拟文件(`IDataObject`+`CFSTR_FILEDESCRIPTOR/FILECONTENTS`) / macOS `NSFilePromiseProvider`——原生平台工程，非 clipboard plugin 能力。**MVP 必须改为：完整预取 + 校验 + 原子 rename 后才写剪贴板** |
| A2 | **MinIO 是过度设计** | Gemini + Codex | 单 VPS 单盘用 MinIO 不带来冗余。改为 **Go 单 relay + 嵌入式 tusd filestore + SQLite + janitor**（Codex）/ 甚至 Go 二进制 + 本地 FS + HTTP Range（Gemini）。砍掉 MinIO |
| A3 | **Windows 用事件不用轮询** | Codex（引 MS Learn）+ Gemini | message-only HWND + `AddClipboardFormatListener` + `WM_CLIPBOARDUPDATE`；`GetClipboardSequenceNumber` 只做缓存/竞争检测，不做 polling。`OpenClipboard` 失败必须有限退避重试（10–100ms） |
| A4 | **CF_HTML / CF_DIBV5 保真坑** | Codex + Gemini | `CF_HTML` 强制带偏移量 header（`StartHTML:…`），直接塞 macOS HTML 会崩；图片走 `CF_DIBV5/CF_DIB`，canonical 用 PNG |
| A5 | **"原语清单 ≠ 协议"** | Codex（最强）+ Gemini | `X25519/NaCl box/Argon2id` 没定义身份认证、设备授权、epoch、撤销、重放、transcript binding。**配对必须带 OOB 验证（QR + SAS）抗 MITM** |
| A6 | **客户端要拆进程降内存** | Gemini + Codex | 常驻部分纯 Rust（剪贴板+加密+同步，<10–15MB）；UI 按需启动。Tauri 的 WebView 常驻 50–100MB 与"低内存"冲突 |
| A7 | **防回环必须有内容哈希屏障 + origin id** | Gemini + Codex | 写入系统剪贴板前记录 `last_written_hash`；监听到变化若 == 该 hash 则丢弃（是自己写的）。⚠️ Codex 关键补充：**不可永久按内容 hash 去重**，否则用户稍后再复制同一文本不会同步——用短时(2-3s)抑制 + 事件 marker |
| A8 | **遗漏：图片内存爆破 + relay GC + 漫游心跳** | Gemini + Codex | 源端复制 200MB 无损 TIFF 会吃爆内存/网络 → 源端格式判断 + 压缩(PNG/WebP)；relay 必须 LRU/TTL 防磁盘满；Wi-Fi↔热点漫游需应用层 heartbeat 检测半开连接 |
| A9 | **"零知识"表述过强** | Codex | relay 仍见 IP、设备连接图、时间、大小、blob 访问模式，且能丢弃/延迟/重放/分叉状态。**真零知识 = 内容机密性，≠ 元数据隐私**。文档要诚实标注威胁模型边界 |

---

## B. 三方分歧（需 CEO 拍板的真决策）

### B1. 传输层：WebSocket vs SSE+REST
- **Gemini**：改用 **SSE 下行 + REST 上行**。理由：WS 在 macOS 睡眠/唤醒周期易半开假死；单条 WS 混发小文本+大文件信令有队头阻塞。
- **Codex**：**保留 WebSocket 控制通道 + HTTPS/tus blob 通道**。理由：WS 天然双向，契合 event/ACK/heartbeat/membership；SSE 单向需额外 POST 通道；blob 本就走独立 HTTP 不会阻塞 WS。
- **我的综合判断**：**Codex 更对**。Gemini 的睡眠/唤醒担忧是真的，但解法是**应用层 heartbeat + 重连 resume cursor**，不是退回单向 SSE。大文件本来就走独立 tus 通道，不占 WS。→ **推荐 WebSocket 控制面 + tus blob 面**，WS 协议升级为 `HELLO(last_cursor,epoch)→snapshot→EVENT→ACK` + 心跳；小消息硬上限 256KiB，超限走 blob。

### B2. E2EE 协议：MLS(RFC 9420) vs 分阶段自研 GroupKey
- **Codex**：直接上 **MLS RFC 9420（Rust OpenMLS）** + 应用层 root-signed admin 授权 + 高熵 QR 配对。理由：MLS 已定义 Add/Remove/Commit/Welcome/epoch/前向安全(FS)/后泄露安全(PCS)/不可信投递服务，别自造群组协议。
- **Gemini**：**简化 GroupKey 模型**——单一对称 GK 加密所有内容，X25519 ECDH 配对(带 OOB 二维码验证)分发 GK，单调时间戳防重放，踢设备时 rekey 重发 GK。
- **我的综合判断**：MLS 是金标准但对单人 MVP 是重型负担（OpenMLS 集成 + 概念曲线）。Codex 的**核心批判成立**（必须有 epoch/rekey/认证配对），但不必 MVP 就上全套 MLS。→ **推荐分阶段**：MVP 用「**GroupKey + epoch 计数器 + OOB-SAS 配对 + 单调时间戳防重放**」（满足 Gemini 简洁 + Codex 的认证/epoch 底线），**消息信封预留 epoch 字段**，P3 硬化阶段按需迁移到 OpenMLS（多设备 + PCS 真正重要时）。**这是最大的成本/安全权衡，请 CEO 定。**

### B3. 客户端 UI：纯 Rust daemon + localhost UI vs Rust core + Tauri UI
- **Gemini**：彻底干掉 Tauri，纯 Rust 后台 + 点设置时浏览器打开 localhost HTML（常驻 <10MB）。
- **Codex**：Rust core 负责协议/剪贴板/状态机；Tauri 只做托盘/设置/updater，**不作为 clipboard 正确性边界**。
- **我的综合判断**：两者收敛于**拆进程**。→ **推荐：纯 Rust 常驻 daemon（正确性+剪贴板+加密+同步）+ 按需 UI**。UI 起步用 localhost HTML（零 WebView，最省），后续若需富交互再引 Tauri。剪贴板/加密**绝不放进 WebView 侧**。

---

## C. Codex 额外的高价值具体方案（直接采纳为设计输入）

- **配对协议（具体步骤）**：首设备生成 account root（Ed25519）+ 单成员 group；新设备出示 QR(`pair_id + 256-bit pair_secret + KeyPackage/身份key hash + expiry`)；admin 扫码并**逐字节校验 hash**、签发设备证书、加入群产生 Commit+Welcome，额外发 `HMAC(pair_secret, transcript_hash‖Welcome_hash‖root_pub)`；新设备验 HMAC + SAS 双显确认；pair secret 一次性销毁。撤销 = admin 发 Remove+Commit 进新 epoch + relay 撤 token。
- **去重/LWW 事件结构**：`dot=(origin_device_id,persistent_seq)` + `version_vector` + `hlc=(wall_ms,logical)` + `bundle_hash=BLAKE3(...)` + `event_id`。并发用 `(hlc.wall_ms,hlc.logical,origin_device_id)` 确定性排序选 winner（**因果优先 + 并发确定性收敛**，承认离线无可信全局时钟下"真 LWW"不可达）。写系统剪贴板时附私有格式 `com.clipsync.event-id` 作 marker，listener 见 marker 不广播；marker 被第三方剥离时用短时 bundle_hash 抑制。
- **blob 加密 MVP 简化**：别自造 4MiB AES-GCM 容器，先用 **libsodium `secretstream_xchacha20poly1305`** 把文件加密成本地临时密文(原生检测截断/删除/重排/重复)，再 tus 上传稳定密文。代价：~1x 额外本地磁盘 + 不能随机解密；真需要多 GB 并行 range 解密时再上版本化独立认证 chunk。
- **安全硬化清单**：文件名防 `../`/绝对路径/保留名/ADS/symlink；下载文件打 macOS quarantine / Windows MOTW（防绕过 Gatekeeper/SmartScreen）；token 放 Authorization header 不放 URL；Argon2id 只用于 recovery bundle 且参数校准到 300–750ms（非硬编码 128MB/3/4）；Commit/Welcome 保留期 ≫ blob TTL（如 30 天），超离线窗口的设备需重新配对。
- **遗漏维度补全**：relay token 轮换/quota/磁盘耗尽保护；本地明文生命周期(temp/swap/crash dump/Spotlight/备份)；上传期源文件 TOCTOU(先 staging 不可变快照)；协议版本/降级攻击/最低安全版本；更新签名+notarization+code signing+rollback protection；设备/admin 全丢失的恢复流程；macOS 26.x 真机后台读剪贴板的隐私可行性 spike。

---

## D. 修正后的架构（v2，待 CEO 确认 B1–B3 后定稿）

```
客户端 = [纯 Rust 常驻 daemon]  +  [按需 UI: localhost HTML / 可选 Tauri]
  daemon: 剪贴板监听(macOS changeCount 轮询 / Windows 事件) + 敏感过滤(Transient/Concealed/Exclude)
        + 源端格式归一(canonical bundle) + 图片压缩 + E2EE + 同步状态机(epoch/version-vector/HLC)
  小负载(≤256KiB): E2EE(XChaCha20-Poly1305) → WS 控制面 → relay 广播 → 对端解密 → eager 写剪贴板
  大文件: secretstream 加密本地密文 → tus 断点续传 → WS 广播密文 manifest
        → 对端【完整预取+校验+原子 rename】→ 写 CF_HDROP/file-url (非懒下载)

relay(VPS 203.0.113.20) = Go 单二进制
  Caddy(自动 HTTPS) → WS hub(HELLO/cursor/ACK/heartbeat + last-clip 快照)
                    → 嵌入式 tusd filestore + SQLite + janitor(LRU/TTL)
  零知识(内容) / 但见元数据；token 轮换 + quota + 磁盘保护
```

## E. 修正后的落地路线

| 阶段 | 目标 | 关键变化(vs 原 P0-P4) |
|---|---|---|
| **Spike-0** | 验可行性 | macOS 26.x 后台读剪贴板隐私可行性 + Windows message-only HWND 事件监听 + Rust 平台 adapter |
| **P0 MVP** | 文本同步闭环 | 纯 Rust daemon + Go relay(WS+嵌入 tusd) + Caddy；GroupKey+epoch+OOB-SAS 配对；内容哈希防回环 + event marker |
| **P1 图片+卫生** | 图片+敏感过滤 | canonical bundle(PNG/CF_DIBV5)+源端压缩；Transient/Concealed/Exclude 过滤；version-vector/HLC 去重 |
| **P2 大文件** | 分块+eager 预取 | secretstream + tus 续传 + janitor TTL；**eager 全量预取写剪贴板**(不做虚拟文件) |
| **P3 E2EE 硬化** | 可信多设备 | 按需迁移 OpenMLS(若多设备/PCS 需要)；撤销/rekey；recovery bundle；安全硬化清单 |
| **P4 打包分发** | 可交付 | notarization + code signing + rollback protection + 自动更新 |
| **P5(可选)** | 无缝大文件 | Windows 虚拟文件 + macOS file promise（高难，独立立项）|

---

## F. CEO 已定稿决策（2026-06-14，全部采纳推荐）
1. ✅ **B1 传输 = WebSocket 控制面 + tus blob 面**。WS 升级为 `HELLO(cursor,epoch)→snapshot→EVENT→ACK` + 应用层 heartbeat + 重连 resume cursor；小消息硬上限 256KiB，超限走 blob。
2. ✅ **B2 加密 = 分阶段**。MVP：GroupKey + epoch 计数器 + OOB-SAS 配对 + 单调时间戳防重放；消息信封预留 `epoch` 字段。P3 硬化：按需迁 OpenMLS（多设备 + PCS 真正需要时）。
3. ✅ **B3 客户端 = 纯 Rust 常驻 daemon + 按需 localhost UI**。剪贴板/加密/同步全在 daemon（<10-15MB）；设置用浏览器开 localhost HTML，零常驻 WebView。后续需富交互再考虑 Tauri，但正确性边界绝不进 WebView。
4. ✅ **大文件 MVP = eager 全量预取后写剪贴板**。对端收 manifest → 后台完整下载 + 校验 + 原子 rename → 写 `CF_HDROP`/file-url。虚拟文件(file promise)推迟到 P5 独立立项。

> 决策已锁定，D 节架构 v2 即定稿。下一步：Spike-0 可行性验证 → P0 MVP 规格 → 编码。
