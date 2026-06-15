# clipsync P0 MVP 技术规格 v1.1（code-ready）

> 日期：2026-06-14 · 取代 `spec_p0_mvp.md`(v1)，折入 `spec_p0_review_synthesis_v1.1.md` 全部决议。
> 目标：两台设备（macOS + Windows）纯文本剪贴板 E2EE 同步闭环。**本文件是编码蓝本**；sync core/crypto/relay 须按此实现。

---

## 0. 范围与威胁模型

### 0.1 P0 范围
- **In**：`text/plain` UTF-8 双向同步；设备配对（Noise_NNpsk0 风格 + 扫码）；E2EE（content-confidential relay）；WS 控制面（cursor/ACK/outbox/sync-barrier/heartbeat）；防回环/去重/HLC-LWW；敏感跳过（best-effort）；Pause/Resume + 锁屏自动暂停；localhost UI 鉴权。
- **Out（后续阶段）**：图片(P1)、大文件+blob(P2)、version-vector 因果(P1)、OpenMLS(P3)、打包签名(P4)、虚拟文件(P5)、多账号、>2 设备。
- **固定**：`epoch=1`，**P0 无 rekey/撤销流转**（撤销 = 清本地库 + 重新扫码）。`epoch` 字段保留占位。

### 0.2 威胁模型（先写清，编码依此）
| 攻击者 | 防到什么程度 |
|---|---|
| **恶意/被攻破 relay** | 看不到任何明文剪贴板内容（content-confidential）。**仍能**见 IP/设备连接关系/时间/大小/频率/HLC/cursor，且能 DoS/延迟/隐藏/重放/分叉——这是边界，不声称防住。relay 不能伪造合法事件（AEAD+AAD 绑定），不能注入未配对设备（无 GK）。 |
| **被攻陷的已配对设备** | 可读当前内容并发合法事件；P0 无法补救（无 PCS）。只能靠 P3 OpenMLS 的撤销+新 epoch 阻止未来访问。 |
| **同机恶意进程** | localhost 控制面有 bearer token + Origin/CSRF；密钥在 OS keyring；不主动持久化明文。**不**防 root/同用户内存读取（OS 边界）。 |

> "零知识"统一表述为 **content-confidential relay**，不写"零知识"。

---

## 1. 术语与标识
| 术语 | 含义 |
|---|---|
| `device_id` | 16B random，首启生成，本地持久 |
| `IK` | 设备长期 X25519 身份密钥对（`IK_priv` 存 keyring） |
| `EK` | 配对时一次性 ephemeral X25519 密钥对 |
| `GK` | 账号级 32B 对称根密钥，存 keyring；**不直接加密内容** |
| `K_clip` | `HKDF-SHA256(GK, info="clipsync/clip/v1")` → 内容 AEAD 密钥 |
| `K_event_id` | `HKDF-SHA256(GK, info="clipsync/eventid/v1")` → event_id PRF 密钥 |
| `epoch` | GK 版本（P0 恒为 1） |
| `HLC` | `(wall_ms:u64, logical:u32)` 混合逻辑时钟 |
| `origin` | 产生事件的 `device_id` |
| `seq` | 每设备持久单调 u64 |
| `event_id` | 16B：`HMAC-SHA256(K_event_id, epoch‖origin‖seq)[..16]`（**不含明文哈希**） |
| `cursor` | relay 分配的连续单调 u64，仅传输恢复用（非安全/LWW 排序） |
| `write_token` | 写 OS 剪贴板时附带的 16B 随机 marker，用于自写识别 |

---

## 2. 密钥架构
- GK 32B CSPRNG（首设备生成）。**所有内容用 `K_clip` 加密，event_id 用 `K_event_id`**——GK 仅作 HKDF 根，禁多用途直用。
- 存储：`GK`、`IK_priv` → OS keyring（macOS Keychain / Windows Credential Manager）。`device_token` → keyring。
- 内容 AEAD：**XChaCha20-Poly1305**，每条独立 24B 随机 nonce（OS CSPRNG）。

---

## 3. 配对协议（Noise_NNpsk0 风格 + 扫码 OOB）

P0 = A（首设备，持 GK）+ B（新设备）。**无手动 SAS**——扫码即高带宽强认证 OOB，`pair_secret` 进 key schedule 完成通道绑定。

### 3.1 流程
1. **B 生成**：`EK_B`(ephemeral) + `device_id_B` + 一次性 `pair_secret`(32B CSPRNG)，显示 QR：
   `{ ver:1, suite:"X25519-HKDFSHA256-XChaCha20", pair_id(16B), pair_secret, EK_B_pub, device_id_B, expires_at(≤120s) }`
2. **A 扫码**：得 `EK_B_pub`/`pair_secret`/`pair_id`。A 生成 `EK_A`(ephemeral)。
3. **A 算共享**：`dh = X25519(EK_A_priv, EK_B_pub)`；**若 dh 全零 → 中止**（RFC 7748）。
   `PRK = HKDF-Extract(salt=pair_secret, ikm=dh)`；`K_pair = HKDF-Expand(PRK, info=transcript, 32B)`。
4. **transcript**（length-prefixed 定长拼接，禁裸接）：
   `LP(ver)‖LP(suite)‖LP("A")‖LP("B")‖LP(account_id)‖LP(device_id_A)‖LP(device_id_B)‖LP(pair_id)‖LP(expires_at)‖LP(epoch)‖LP(EK_A_pub)‖LP(EK_B_pub)‖LP(IK_A_pub)`
   （`LP(x)=u32_BE(len)‖x`）
5. **A 派发**：经 relay 发 `pair-deliver { EK_A_pub, ct = AEAD(K_pair, nonce, GK‖epoch‖account_meta‖IK_A_pub), confirm_A = HMAC(K_pair,"A-confirm"‖transcript) }`。
6. **B 收尾**：B 用相同步骤算 `K_pair`（含全零检查）→ 验 `confirm_A` → 解 `ct` 得 `GK`/`IK_A_pub` → 回 `confirm_B = HMAC(K_pair,"B-confirm"‖transcript)`（双向 key confirmation）。
7. **原子提交**：A 收 `confirm_B` 验过后，**单事务**写 membership（B 入组）+ 给 B 签 `device_token` + 标 `pair_id=consumed`。B 验过后存 GK/IK_A_pub/token 入 keyring。`pair_secret`/`EK_*` 立即 zeroize。
8. **pair_id 一次性**：`pair_id=consumed` 在 **A / B / relay 三方持久化**，拒绝并发或重复消费。

### 3.2 攻击面对策
| 攻击 | 对策 |
|---|---|
| 配对 MITM | 扫码 OOB 传 EK_B_pub+pair_secret(高熵)；pair_secret 进 key schedule（非旁路）→ 中间人无 pair_secret 算不出 K_pair；transcript 全量绑定 |
| 重放 | pair_id 一次性三方持久化；expires_at≤120s；ephemeral 每次新 |
| 前向安全 | ephemeral DH——IK 日后泄漏不可解旧 GK |
| 全零 DH | 显式拒绝（RFC 7748） |
| 恶意 relay | 无 pair_secret 拿不到 GK；只能 DoS |

---

## 4. 消息信封（wire format）

P0 控制帧用 **JSON over WS**（可调试）。**但 clip-event 的 AEAD AAD 用严格定长二进制结构**（禁 canonical_json——跨 serde 不稳定会致 100% 解密失败）。P1 迁 CBOR 时用独立 `wire_v`，不复用 `v:1`。

### 4.1 AAD 二进制结构（37B 定长，big-endian）
```
ver(1B) ‖ msg_type(1B=0x01 clip) ‖ epoch(4B) ‖ origin(16B) ‖ seq(8B) ‖
hlc_wall(8B) ‖ hlc_logical(4B) ‖ event_id(16B)
```
整数定宽 BE；origin/event_id 定长字节。AAD 绑进 AEAD → relay 改任一字段即解密失败。

### 4.2 clip-event（JSON 外壳，密文+nonce base64）
```jsonc
{ "v":1, "type":"clip-event",
  "epoch":1, "origin":"<hex16>", "seq":42,
  "hlc":{"wall_ms":1750000000000,"logical":0},
  "event_id":"<hex16>",                 // = HMAC(K_event_id, epoch‖origin‖seq)[..16]
  "nonce":"<b64 24B>",
  "ct":"<b64 AEAD(K_clip, nonce, plaintext_bundle, aad=§4.1)>" }
```
**明文 bundle（加密前，CBOR 或 JSON 均可，仅本端解析）**：
```jsonc
{ "formats": { "text/plain": "<LF-normalized utf8>" },
  "bundle_hash": "<blake3>",            // 只在密文内
  "created_ms": 1750000000000 }
```

### 4.3 控制帧
```jsonc
{ "v":1,"type":"hello","device_id":"…","epoch":1,"last_cursor":1240 }      // C→R, token 在 Authorization header
{ "v":1,"type":"sync_begin","base_cursor":1240 }                          // R→C: barrier 起点
{ "v":1,"type":"event","cursor":1241,"event":{…clip-event…} }            // R→C: 所有事件(含自己的)都带 cursor
{ "v":1,"type":"sync_complete","cursor":1240 }                            // R→C: 截至 base_cursor 已补齐
{ "v":1,"type":"ack","event_id":"…","cursor":1242 }                       // R→sender: 已 SQLite committed
{ "v":1,"type":"ping","t":…}  /  {"v":1,"type":"pong","t":…}
```

---

## 5. WS 协议状态机

```
Disconnected ─connect wss(Authorization: Bearer token)→ Connecting ─send HELLO(last_cursor)→ Syncing
   ▲                                                                          │ R: sync_begin(base) → replay/snapshot 截至 base → sync_complete
   │ heartbeat 超时/网络错(backoff+jitter)                                      ▼
Reconnect ◄──────────────────────────────────────────────────────────── Synced
                                                                           │ FlushingLocal: outbox 中未 ACK 事件按 HLC 重发
                                                                           │ 本地复制→入 outbox→send event→收 durable ACK 才出 outbox
                                                                           │ 收 event(他端)→去重/LWW→eager 写剪贴板；推进连续 cursor
                                                                           │ PING/PONG 15s；缺 PONG 30s→Reconnect
```
**规则**：
- **每个事件（含发送方自己的）都带 cursor**；客户端维护**连续 cursor**（收到 cursor==last+1 才推进；缺口触发重新 sync）。**不取 max**。
- 自身事件回流：跳过"写剪贴板"，但**仍推进 cursor**。
- **ACK = relay SQLite 已提交**；同一 event 重试返回**原 cursor**（幂等）。客户端密文事件入 **durable outbox**，收 ACK 才删。
- **sync barrier**：`sync_begin(C)` → relay 排队新事件 → 回放历史或发 ≤C 的 winner snapshot → `sync_complete(C)` → 再发 C 之后事件。"gap 过大" = `last_cursor < earliest_retained_cursor - 1` → relay 改发 snapshot。
- cursor 只做传输恢复，**LWW 顺序只信 HLC**。

---

## 6. 防回环 / 去重 / LWW

### 6.1 自写识别（防回环，三重，缺一不可）
1. 写 OS 剪贴板时附 **app-private 格式**（macOS `com.clipsync.write-token` / Windows 注册格式），值 = 随机 `write_token`；**同时记录写后的平台 `changeCount`/sequence number**。
2. 维护**最近写入 `(write_token, bundle_hash, gen)` 的小 LRU（cap 8）**。
3. 监听到变化时：读 marker + canonical `bundle_hash` + changeCount，**三者匹配 LRU 任一项才判定自写 → 丢弃不广播**。时间仅作 LRU/marker TTL 清理，**不单独用时间窗抑制**（会误杀窗口内用户真复制）。
4. marker 被第三方剥离时退化：用极短(≤500ms)`bundle_hash` 抑制兜底。
- ⚠️ **不得永久按内容 hash 去重**——用户稍后再复制同一文本必须能再同步。

### 6.2 文本规范化（防跨平台回环）
- 入 wire 前：CRLF/CR → **LF**；禁嵌入 NUL（拒绝或剥离并告警）。**禁 Unicode normalization**（会改密码）。
- 写 OS 前：platform 层按系统偏好转换（Windows 视目标可转 CRLF）。
- hash 在 LF-normalized bytes 上算。

### 6.3 去重 + 重放安全
- `event_id` LRU = 缓存（去 happy-path 重复）。
- **重放安全边界 = 每 origin 持久化 `max_seq` + sliding replay bitmap**；relay 强制 `(account, origin, seq)` 唯一。（LRU 1000 ≈17min 不够，不作安全边界。）

### 6.4 LWW（HLC 全序寄存器）
- LWW **在写剪贴板之前**判定。本地事件也更新 `last_applied_order`。
- 收认证事件后 **HLC merge** 并持久化：`wall=max(local_wall, msg_wall, max_known_wall_ms)`；时钟回拨 wall 不下降。
- 并发排序键：`(hlc.wall_ms, hlc.logical, origin)` → 确定性 winner。承认离线无可信全局时钟下是"并发确定性收敛"，非真 LWW（完整 version-vector 留 P1）。

---

## 7. relay（Go）设计
- 单二进制；Caddy 反代 TLS；端点 `wss://…/ws`、`POST /pair`（P2 再加 blob）。
- WS hub：按 account 房间广播；**保留近期事件供 replay**（明确 retention：按数量 N 或时长 T，`earliest_retained_cursor` 暴露给 barrier 判定）；SQLite 持久化 cursor/membership/token/(account,origin,seq)。
- 鉴权：`device_token` 随机 opaque bearer，走 `Authorization` header；**服务端只存 token hash**；速率限制 + 单 account 连接数/消息大小(≤256KiB)/SQLite 体积上限。
- **content-confidential**：只存密文 + 最小元数据；**绝不记录明文/payload**；Caddy/app access log 关闭或限定保留（含 IP/大小最小化）。
- ACK 在 SQLite 事务提交后发；重复 event 幂等返回原 cursor。

---

## 8. 客户端模块（Rust daemon）
```
clipsync-daemon/
  platform/   ClipboardAdapter: watch()/read()/write(with write_token)/sensitivity()
                macos.rs  (NSPasteboard changeCount 轮询[Spike-0 已验] + Concealed/Transient 过滤, objc2)
                windows.rs(message-only HWND + AddClipboardFormatListener + OpenClipboard 退避 + Exclude 过滤, windows crate)
  crypto/     GK/HKDF 子密钥 / XChaCha20-Poly1305 / 配对(EK X25519+Noise风格) / keyring / zeroize
  sync/       WS client + 状态机 + 连续 cursor + durable outbox + 去重/LWW + loop guard + 重连(backoff+jitter)
  model/      envelope / AAD 定长编码 / bundle / HLC / ids / BLAKE3
  store/      SQLite: device_id, seq, max_seq/replay-bitmap(per origin), last_cursor, outbox, config
  control/    localhost HTTP(bearer token 文件 + Origin/CSRF) 或同进程原生 UI；Pause/Resume + 锁屏暂停
  ui/         系统托盘(tray-icon) + 配对 QR 显示/扫描
  main.rs
clipsync-relay/  (Go) ws hub + pair + sqlite + middleware(auth/ratelimit/quota)
```

## 9. 持久化
- keyring：GK、IK_priv、device_token。
- SQLite：device_id、seq、per-origin max_seq + replay bitmap、last_cursor、durable outbox(密文事件)、config、pair_id consumed。
- **明文剪贴板内容绝不主动落盘**；尽量缩短明文生命周期 + zeroize 密钥。（**不**声称防 swap/crash dump——OS 边界，不可实现。）

## 10. 验收标准（可验证）
1. 配对：扫码即成；字段篡改/过期/重复并发消费/错误 confirm/relay 重放 均正确拒绝；全零 DH 拒绝。
2. A 复制 → B ≤1s（定义网络条件+样本+p95）；双向。
3. **再次**复制同一文本 → 仍同步（验未永久去重）。
4. 无限回环不发生；**远端写入后 100ms 内用户复制不同文本必须同步**（验 loop guard 不误杀）。
5. 密码管理器内容(Concealed/Exclude)不同步、不主动落盘。
6. relay 重启 → 客户端重连 + 连续 cursor 续传，不丢不重。
7. B 断网期间本地复制 → 恢复网络 → outbox flush 经 HLC 决胜，不丢。
8. **脑裂**：A/B 各断网复制后同时恢复 → 两端最终一致显示 HLC 更晚者。
9. 边界：CRLF/空文本/嵌入 NUL/Unicode surrogate/正好 256KiB CJK 截断不崩。
10. crash 点（seq 预留后 / send 前 / relay commit 后 ACK 前 / 写剪贴板后 cursor 持久化前）恢复正确。
11. canary 扫 relay DB/log 验无明文；localhost CSRF/token 不匹配被拒。
12. 内存：10k events 后**无持续增长**（替代硬性 <15MB）；记录 idle CPU/wakeup。
13. **Rust↔Go 交叉 test vectors**：AAD 编码 / AEAD / event_id PRF / 配对握手 全部一致。

## 11. 开放风险 / Spike 状态
- ✅ **macOS 后台 changeCount 轮询 + 读 text + 读 types**：Spike-0 在 macOS 26.5 验证通过（裸 CLI，未被隐私阻断；CJK 无损）。Concealed 检测链路成立（待真 concealed 样本回归）。
- ⏳ **Windows message-only HWND + AddClipboardFormatListener + OpenClipboard 退避**：需 Windows 机器编译验证（见 spike-0/README Windows 节）。
- ⏳ keyring 在锁屏/无 GUI 场景可用性。
- ⏳ HLC 在休眠唤醒 + NTP 跃变下的回拨表现。
