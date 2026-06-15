# clipsync P0 MVP 技术规格 (v1)

> 日期：2026-06-14 · 依据 ADR `architecture_decision_3way_2026-06-14.md` 的定稿决策
> 目标：两台设备（macOS + Windows）之间**纯文本剪贴板**端到端加密同步闭环，跑通后再三方评审。

---

## 0. P0 范围与非目标

**In（P0 必做）**
- `text/plain` UTF-8 跨设备同步（双向）。
- 设备配对：GroupKey + OOB（QR + SAS）抗 MITM。
- E2EE：每条 payload 用 GroupKey XChaCha20-Poly1305 加密；relay 零知识（内容）。
- WS 控制面：`HELLO/SNAPSHOT/EVENT/ACK/PING/PONG` + 重连 resume cursor。
- 防回环 + 去重 + 基础 LWW。
- 敏感跳过：macOS `ConcealedType`（密码管理器）/`TransientType`；Windows `ExcludeClipboardContentFromMonitorProcessing`——**即使 P0 文本也必须做**（密码就是文本）。
- relay：Go 单二进制 WS hub + last-clip 快照 + SQLite（cursor/membership/token）；Caddy TLS。

**Out（P0 不做，已在 ADR 排到后续阶段）**
- 图片(P1) / 大文件 + tusd/blob(P2) / 完整 version-vector 因果(P1) / OpenMLS(P3) / 打包签名(P4) / 虚拟文件(P5) / 多账号 / >2 设备压测。

**前置 spike（P0 编码前必须先验，来自三方评审）**
- macOS 26.x 后台读 pasteboard 隐私可行性（轮询是否被限）。
- Windows message-only HWND + `AddClipboardFormatListener` + `OpenClipboard` 退避。

---

## 1. 术语与标识

| 术语 | 含义 |
|---|---|
| `account` | 一组互信设备的集合（P0 = 单账号） |
| `device_id` | 设备持久唯一 ID（128-bit random，首次启动生成，存本地） |
| `IK` | 设备 X25519 身份密钥对（`IK_priv` 存 OS keyring，`IK_pub` 公开） |
| `GroupKey (GK)` | 账号级 32B 对称密钥，加密所有剪贴板内容；存 OS keyring |
| `epoch` | GK 版本计数器（从 1 起；撤销设备时 +1 并 rotate GK，P0 仅预留字段+最简 rekey） |
| `HLC` | Hybrid Logical Clock `(wall_ms, logical)`，做并发排序 |
| `origin` | 产生事件的 `device_id` |
| `seq` | 每设备持久单调递增序号 |
| `event_id` | `BLAKE3("clip-event-v1" ‖ epoch ‖ origin ‖ seq ‖ bundle_hash)`，去重键 |
| `cursor` | relay 分配的传输层单调游标（**仅用于断线重放，不作安全/LWW 排序依据**）|

---

## 2. 配对协议（GroupKey + OOB-SAS）

P0 = 2 设备，A=首设备（持 GK），B=新设备加入。

1. **A 初始化**（首次运行）：生成 `GK`（32B CSPRNG）+ `IK_A` + `device_id_A`，`epoch=1`，GK/IK_priv 存 keyring。
2. **B 出示 QR**：B 生成 `IK_B` + `device_id_B` + 一次性 `pair_secret`（256-bit），屏幕显示 QR：
   ```
   { ver:1, pair_id, pair_secret, IK_B_pub, device_id_B, expires_at(≤120s) }
   ```
3. **A 扫码 + 派发 GK**：
   - A 算 `KEK = HKDF(X25519(IK_A_priv, IK_B_pub), info="clipsync-pair-v1")`。
   - A 经 relay 发给 B：`pair-deliver { enc = AEAD_XChaCha20(KEK, nonce, GK ‖ epoch ‖ account_meta), tag = HMAC(pair_secret, transcript) }`，其中 `transcript = BLAKE3(IK_A_pub ‖ IK_B_pub ‖ pair_id ‖ enc_nonce)`。
4. **双端 SAS 确认（抗 MITM）**：A、B 各自算 `SAS = base10_6( BLAKE3(IK_A_pub ‖ IK_B_pub ‖ pair_secret) )`（6 位数字），**用户肉眼核对两屏一致后各点确认**。不一致即中止（中间人替换了 IK 公钥）。
5. **B 收尾**：B 验 `tag`（用 pair_secret）→ 验 KEK 解 `enc` 得 GK → 存 keyring。`pair_secret` 一次性销毁。
6. **token**：配对成功后 relay 给 B 签发 `device_token`（放后续 WS 的 `Authorization` header，不放 URL）。

> 撤销（P0 最简）：A 在本地"踢出 B"→ A 生成 `GK'`、`epoch+1`，对剩余设备重新派发；relay 撤销 B 的 token。完整 PCS/前向安全留 P3 迁 OpenMLS。

**攻击面对策**：配对 MITM→高熵 QR + SAS 肉眼核对 + ≤120s 过期；重放→pair_secret 一次性 + transcript binding；恶意 relay→无 pair_secret/不过 SAS 拿不到 GK，relay 只能 DoS。

---

## 3. 消息信封（wire format）

P0 用 **JSON over WS**（可调试；二进制字段 base64）。P1 引入图片时迁 CBOR/msgpack。所有帧带 `v`（协议版本）。

### 控制帧
```jsonc
// 客户端→relay：连接后第一帧
{ "v":1, "type":"hello", "device_id":"…", "epoch":1, "last_cursor":1234 }
// relay→客户端：快照（last-clip 若比 cursor 新）+ 当前游标
{ "v":1, "type":"snapshot", "server_cursor":1240, "last_event": <clip-event 或 null> }
// relay→发送方：确认
{ "v":1, "type":"ack", "event_id":"…", "cursor":1241 }
// 心跳
{ "v":1, "type":"ping", "t":<ms> }   /   { "v":1, "type":"pong", "t":<ms> }
```

### clip-event（加密剪贴板事件，双向广播）
```jsonc
{
  "v":1, "type":"clip-event",
  "epoch":1,
  "origin":"device_id_A",
  "seq":42,
  "hlc":{ "wall_ms":1750000000000, "logical":0 },
  "event_id":"blake3-hex…",
  "nonce":"<24B base64>",
  "ct":"<AEAD 密文 base64>"
  // AAD = canonical_json(v,type,epoch,origin,seq,hlc,event_id) → 绑进 AEAD，relay 改任一字段都会解密失败
}
```
**明文 canonical bundle（加密前）**：
```jsonc
{
  "formats": { "text/plain": "<utf8 文本>" },   // P0 仅 text/plain
  "bundle_hash": "blake3(text/plain bytes)",
  "created_ms": 1750000000000
}
```

---

## 4. WS 协议状态机（客户端）

```
Disconnected ──connect wss──► Connecting ──send HELLO──► AwaitingSnapshot
   ▲                                                          │ recv SNAPSHOT(应用 last_event,记 cursor)
   │ 心跳超时/网络错                                            ▼
Reconnect(backoff) ◄──────────────────────────────────── Synced
                                                          │  本地复制→send EVENT→等 ACK(更新 cursor)
                                                          │  recv EVENT(他端)→去重/LWW→eager 写剪贴板
                                                          │  PING/PONG 每 15s；缺 PONG 30s→Reconnect
```
- **重连**：带 `last_cursor` 发 HELLO；relay 重放 cursor 之后的事件（间隔过大则只回最新 last-clip 快照）。
- relay cursor 仅传输恢复用；**LWW 顺序只信 HLC**。

---

## 5. 防回环 / 去重 / LWW（P0）

写入端（收到他端事件）：
1. 验 `epoch`==本地、`origin`!=自己、AEAD 解密成功、schema/大小合法（文本上限 256KiB，超限 P0 直接丢弃并提示）。
2. `event_id` 命中 LRU seen-set → 丢弃。
3. 解密 → 计算 `bundle_hash` → **先置 `last_written_hash=bundle_hash`，再写 OS 剪贴板**（eager）。同时设 2–3s 短抑制窗口。
4. 记 `event_id` 入 seen-set（即便较旧/被 LWW 判负也要记，避免反复处理）。

读取端（监听到本地剪贴板变化）：
1. 读内容算 `bundle_hash`；若 == `last_written_hash` 或在短抑制窗口内 → **这是我们自己刚写的，丢弃不广播**。
2. 否则递增 `seq`、更新 HLC、组 clip-event、E2EE 加密 → 发 EVENT。
3. ⚠️ **不得永久按内容 hash 去重**——只用 `last_written_hash`（单次）+ 2–3s 抑制；用户稍后再复制同一文本必须能再同步。

并发 LWW（P0 简化）：两事件并发时按 `(hlc.wall_ms, hlc.logical, origin)` 确定性排序选 winner；承认离线无可信全局时钟下是"并发确定性收敛"非真 LWW。完整 version-vector 因果留 P1。

---

## 6. relay（Go）设计 P0

- 单二进制；Caddy 反代自动 HTTPS；仅暴露 `wss://…/ws`（+ P0 配对用的 `POST /pair`，P2 再加 blob）。
- WS hub：按 account 房间广播；`last_clip`（密文事件）缓存；`server_cursor` 单调；内存 + SQLite 持久化（cursor/last_clip/membership/token）。
- 鉴权：`device_token` 走 `Authorization` header；校验 + 速率限制 + 单 account 连接数上限。
- 零知识：只存密文 + 最小元数据（device_id、cursor、时间、大小）；**绝不记录明文/payload 日志**。
- 资源保护：连接 quota、消息大小上限、SQLite 体积/条数上限（P0 last_clip 只留最新 N 条）。

---

## 7. 客户端模块划分（Rust daemon）

```
clipsync-daemon/
  platform/     ClipboardAdapter trait: watch()/read()/write()/mark_sensitive()
                  macos.rs  (NSPasteboard changeCount 轮询 + Concealed/Transient 过滤, objc2)
                  windows.rs(message-only HWND + AddClipboardFormatListener + OpenClipboard 退避 + Exclude 过滤, windows crate)
  crypto/       GroupKey 管理 / XChaCha20-Poly1305 AEAD / X25519 配对 / SAS / OS keyring
  sync/         WS client + 状态机 + 去重/LWW + loop guard + 重连
  model/        envelope / canonical bundle / HLC / ids / BLAKE3
  store/        SQLite/sled: device_id, seq, last_cursor, seen event_ids(LRU), config
  ui/           localhost HTTP(设置 + 配对 QR 显示/扫描) + 系统托盘(tray-icon)
  main.rs       装配 + 生命周期
clipsync-relay/  (Go) ws hub + pair + sqlite + 中间件(auth/ratelimit)
```

---

## 8. 持久化

- **OS keyring**：GroupKey、`IK_priv`。
- **本地 DB**（SQLite 或 sled）：device_id、seq 计数、last_cursor、seen event_ids(LRU 上限如 1000)、relay URL、配置。
- **绝不**把明文剪贴板内容落盘（含 temp/swap/crash dump）。

---

## 9. 验收标准（可验证成功条件）

1. mac + win 两设备经 QR+SAS 配对成功，SAS 不一致能正确中止。
2. A 复制文本 → B ≤1s 出现；B 复制 → A ≤1s 出现。
3. 无限回环不发生（B 写入不回弹给 A）。
4. A **再次**复制同一段文本 → 仍同步到 B（验证未被永久 hash 去重）。
5. 密码管理器内容（Concealed/Exclude）不同步、不落盘。
6. relay 重启 → 客户端自动重连 + cursor 续传。
7. B 断网 → A 复制 → B 恢复网络 → B catch-up 到最新。
8. 检查 relay DB/日志：只见密文 + 元数据，无明文。
9. daemon 常驻内存 < 15MB（macOS + Windows 各测）。

---

## 10. 已知开放风险（编码中持续验证）

- macOS 后台轮询 changeCount 的隐私限制（spike 先验）。
- Windows `OpenClipboard` 锁竞争（退避重试）。
- HLC 时钟回拨处理（NTP 调整 / 休眠唤醒）。
- keyring 在无 GUI/锁屏场景的可用性。
