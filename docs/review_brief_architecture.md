你是一名资深系统 + 安全架构师。请对下面这个【跨平台剪贴板同步系统】的架构方案做**对抗式批判评审**——目标是在写第一行代码前把致命缺陷、过度设计、被忽略的更简方案全部挖出来。不要恭维，直接给具体、可执行的批判。

# 背景
- 单人开发者，自建一个跨平台（macOS + Windows）剪贴板同步 App（菜单栏/托盘常驻、低内存、低延迟、原生体验，类似 Apple Universal Clipboard 但跨 Windows 且自托管）。
- 自有一台公网 VPS（Linux）作中转。

# 锁定约束（不可推翻，请在此前提下评审；若你认为某约束本身是错的，可单独指出但仍按约束给方案）
1. **纯 VPS relay 拓扑**：所有同步经自有 VPS 中转，不做 P2P、不做 Tailscale 直连。
2. **强制端到端加密 + 零知识 relay**：relay 永远只见密文 + 最小元数据，无任何解密能力（即使 VPS 被攻破也不泄露剪贴板）。
3. **数据范围**：文本 + 图片 + 任意文件（含大附件，可能 100MB+），需分块上传 / 断点续传 / 临时 blob 暂存 + TTL。

# 拟定架构（请逐项批判）

## 客户端（macOS + Windows）
- 栈：**Rust + Tauri 2**；剪贴板能力用社区插件 **CrossCopy/tauri-plugin-clipboard**（因为 Tauri 官方 clipboard-manager 只支持 text/HTML/image，不支持任意文件/RTF，且不提供变更监听）。
- 剪贴板监听：macOS 用 NSPasteboard `changeCount` 轮询；Windows 用 `AddClipboardFormatListener` 事件。
- 敏感内容过滤：跳过 macOS `org.nspasteboard.TransientType`（瞬时）与 `org.nspasteboard.ConcealedType`（密码管理器机密，不落盘不入历史）；Windows 侧识别 `ExcludeClipboardContentFromMonitorProcessing`。

## 服务端 relay（VPS）
- 栈：**Go 单二进制**。
- 实时通道：**WebSocket** hub（广播 + 缓存 last-clip，供后加入设备拿当前值）。
- 大文件：**tusd**（tus 可续传协议官方服务端，Apache）+ **MinIO/S3** blob 存储，TTL 自动清理。
- TLS：**Caddy** 反向代理（自动 HTTPS）。
- 可选硬化：relay 管理面绑定到 Tailscale，仅公网暴露 wss + blob 端点。

## 数据流
- **小负载**（文本/小图）：源端 E2EE 加密（XChaCha20-Poly1305 AEAD）→ WebSocket 直发 → relay 广播 → 对端解密写剪贴板。
- **大附件**：源端信封加密（每 blob 一次性 CEK，AES-256-GCM，4MiB 认证分块，借鉴 Azure Blob 客户端加密 v2）→ tus 分块断点续传到 relay blob → WebSocket 只广播**密文 manifest**（blob id + 被 wrap 的 CEK + 元数据）→ 对端 download-on-demand 下载 → 解密 → 写剪贴板。

## 密码学
- payload：XChaCha20-Poly1305（32B key + 24B nonce，OS CSPRNG）。
- blob：信封加密（CEK + AES-256-GCM + 4MiB 认证分块）。
- KDF：Argon2id（~128MB/3 iters/4 threads）。
- 设备配对/密钥协商：X25519 / NaCl box。
- 密钥存储：OS keyring（macOS Keychain / Windows Credential Manager）。
- **禁用 AES-CBC**（Azure 客户端加密 v1 的 CBC 有 CVE-2022-30187 padding-oracle）。

# 已知未取证空白（请给你最强的具体方案，这是评审重点）
A. **Windows 剪贴板工程**：`CF_HDROP ↔ macOS file URI` 双向映射、`AddClipboardFormatListener` vs 轮询的功耗/延迟、`ExcludeClipboardContentFromMonitorProcessing` 正确用法、富文本/图片格式（CF_HTML/CF_DIB vs RTF/PNG/TIFF）保真。
B. **传输选型**：纯 relay + E2EE + 双向 + 大文件信令场景下，WebSocket vs SSE/MQTT/gRPC stream/WebRTC data channel 的取舍（我们目前只选了 WebSocket，请确认或推翻）。
C. **E2EE 多设备密钥协议**：设备配对（QR/TOFU）、多设备密钥分发、rekey/撤销，全程 relay 零知识。请给具体协议草案 + 攻击面（配对期 MITM、重放、nonce 复用、密钥复用、恶意 relay）。注意 Nextcloud E2EE 实现已被论文 eprint 2024/546 攻破，不要照搬。
D. **防回环 / 去重 / 冲突（last-writer-wins）+ 变更检测**：多设备同时改剪贴板时如何用内容哈希 + origin id + 单调/向量时钟去重，避免广播风暴和无限回环。请给具体算法。

# 请逐条回答（务必具体、带取舍理由，不要泛泛）
1. 这个「纯 relay + 零知识 E2EE + 分块 blob」整体设计是否成立？有无致命缺陷（安全/正确性/可用性）？
2. 哪里**过度设计**？在不破坏 3 个锁定约束的前提下，有没有更简单的等价方案？
3. 针对空白 C，给一个**具体的 E2EE 多设备配对 + 密钥分发 + 撤销协议**，保证 relay 零知识；列出主要攻击面与对策。
4. 针对空白 B，传输层最终推荐什么？为什么？
5. 针对空白 D，给**具体的防回环/去重/LWW 算法**。
6. 针对空白 A，Windows 剪贴板工程的关键正确做法与坑。
7. 技术栈：客户端 Rust+Tauri / 服务端 Go 是否认同？有无更优选择（含开发效率 vs 维护成本权衡）？
8. Top 5 风险排序 + 每个的缓解措施。
9. 这份方案**遗漏**了什么重要维度？
10. 最终结论：**GO / GO-with-changes / RECONSIDER**，并给出**最重要的那一个改动**。

输出请用清晰分节（按上面 1-10），具体、批判、可执行。
