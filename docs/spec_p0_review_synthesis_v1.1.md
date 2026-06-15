# P0 MVP 规格三方评审综合 → v1.1 决议

> 日期：2026-06-14 · 评审对象：`spec_p0_mvp.md` (v1)
> 三方：Claude（自审）/ Codex gpt-5.5 xhigh（带 RFC 一手引用）/ Gemini
> 原始：`~/.omc/artifacts/ask/{codex,gemini}-…p0-mvp-…2026-06-14.md`
> **一致结论：GO-with-changes。** 方向不推倒，但当前只能开 platform spike，**配对/sync core/relay persistence 必须先出 v1.1 再编码**。

---

## 🔴 P0-CRIT-1（Codex 独有，最严重）：`event_id` 是 relay 离线猜测 oracle

v1 定义 `event_id = BLAKE3(epoch ‖ origin ‖ seq ‖ bundle_hash)`，而 `bundle_hash = hash(明文)`。
→ relay 拿到 event_id 后可对常见明文（URL/OTP/命令/邮箱/短密码）离线穷举验证，**直接推翻"零知识"**。

**修正**：
- `event_id` 改为 **随机 128-bit**，或 `HMAC(K_event_id, epoch ‖ origin ‖ seq)`。
- `bundle_hash` **只存在于密文内部**，绝不上 wire。
- 从 GK 用 HKDF **派生独立子密钥**：`K_clip`（内容 AEAD）、`K_event_id`（PRF）。GK 不直接多用途使用。

---

## ✅ 两方一致的必修项（直接采纳进 v1.1）

| # | 问题 (v1) | 修正 (v1.1) | 来源 |
|---|---|---|---|
| C2 | **AAD = `canonical_json(...)`** 是开发深坑：JSON 字段序/数字精度/转义跨 serde 不稳定，差一个空格 AEAD 100% 解密失败且极难 debug | AAD 改为**严格定长二进制结构**：`ver(1B) ‖ type(1B) ‖ epoch(4B BE) ‖ origin(16B) ‖ seq(8B BE) ‖ hlc.wall(8B BE) ‖ hlc.logical(4B BE) ‖ event_id(16B)`。整数定宽 big-endian，禁 JSON 化做密码学输入 | Codex+Gemini |
| C3 | **回环防护**：单值 `last_written_hash` + 2-3s 时间窗 → OS 异步剪贴板回调抖动会误判→无限回环风暴（两方各自给出同一竞态场景） | ① `last_written_hash` 改为**最近写入哈希的小 LRU 集合(cap 5-10)**；② 写剪贴板时附 **app-private 格式 + 随机 `write_token`** + 记录平台 `changeCount`/`sequence number`；③ **只有 marker+generation+canonical hash 同时匹配才抑制**；时间仅作 marker TTL 清理，不单独抑制 | Codex+Gemini |
| C4 | **CRLF/LF 黑洞**：Win `\r\n` vs mac `\n`，写入后读出 hash 不同 → 立刻回环 / 文本横跳 | wire 强制统一 **LF**；platform 模块在读/写 OS 剪贴板时本地化转换；hash 前先规范化。**禁 Unicode normalization**（会改密码） | Codex+Gemini |
| C5 | **`epoch` + 最简 rekey 放 P0** = 半套撤销比没有更危险 | P0 **固定 `epoch=1`，删掉 rekey/撤销流转**，仅保留字段占位。撤销 = 清本地库 + 重新扫码配对 | Codex+Gemini |
| C6 | **localhost UI 无鉴权**：本地任意恶意进程可访问 daemon HTTP 拿敏感信息 | localhost HTTP 必须 **bearer token（启动生成，写仅属主可读文件，UI 读文件取 token）+ Origin 校验 + CSRF 防护**；或 P0 直接同进程原生 GUI 取代 HTTP | Codex+Gemini |
| C7 | **HLC 时钟回拨**未处理（NTP 跃变/手动改时间/休眠唤醒） | 持久化 `max_known_wall_ms`；生成 HLC 时 `wall = max(OS_time, max_known_wall_ms)`，wall 不得下降 | Codex+Gemini |
| C8 | **离线本地事件**：状态机只拉服务器 snapshot，忽略客户端离线期间本地新复制 → 丢失/覆盖失败 | 加 **durable encrypted outbox**；重连进 `FlushingLocal`：带本地未 ACK 事件 + 本地 HLC 上发，走全局 HLC LWW 决胜 | Codex+Gemini |

---

## 🤝 两方分歧 → 我的综合裁决：SAS 删，但前提是采纳 Codex 的密钥架构

- **Gemini**：删掉第 4 步 6 位 SAS 肉眼核对。理由：B 的二维码是高带宽防篡改 OOB 信道，已强认证 `IK_B_pub + pair_secret`；A 扫码后用 pair_secret 派生/验签即证明"对方就是刚被扫的人"，再手动对数字是教条主义、UX 反人类。
- **Codex**：当前配对是**未完成的自定义 AKE**——缺 ephemeral DH、完整 transcript、key confirmation、原子 membership commit；SAS 若留应从**最终 handshake hash**导出且 one-attempt；关键是 **pair_secret 必须进 key schedule**而非旁路 HMAC。

**裁决（二者其实互补，不冲突）**：**删除手动 SAS**（Gemini 对，扫码 OOB 已等价于强认证），**但必须同时采纳 Codex 的密钥架构**——正因为把 `pair_secret` 折进 key schedule 做了通道绑定，手动 SAS 才真正冗余。配对协议重写为 **Noise_NNpsk0 风格的带 PSK 认证的 ephemeral 握手**：

1. 用 **ephemeral X25519**（非长期 IK 直接 DH，避免 IK 泄漏可解旧 GK）。
2. `PRK = HKDF-Extract(salt=pair_secret, ikm=ephemeral_DH_shared)`；明确 **HKDF-SHA256 + key length + info 串**；**拒绝 X25519 全零 shared secret**（RFC 7748）。
3. **完整 transcript**（length-prefixed/定长，覆盖 `ver, suite, roles, account_id, device_ids, pair_id, expiry, epoch, 双方 ephemeral+static pub, relay origin, ciphertext hash`），不要裸拼接。
4. **双向 key confirmation** + **原子 membership/token commit**。
5. `pair_id=consumed` 在 **B/A/relay 三方持久化**（防并发重放）；pair_secret 一次性 + ≤120s 过期。

> 即：UX 走 Gemini（扫码即成，无手动对码），密码学走 Codex（Noise-PSK 握手）。

---

## ✅ Codex 额外必修（采纳进 v1.1）

| # | 问题 | 修正 |
|---|---|---|
| X1 | **cursor 协议断裂**：relay→接收方的 EVENT 没带 cursor，接收方无法推进 `last_cursor`；ACK 取 max 会跳过未处理的小 cursor | **所有客户端（含发送方）都收 `{type:event, cursor, event}`**；客户端维护**连续 cursor**（非 max）；自身事件只跳过"写剪贴板"但仍推进 cursor |
| X2 | **无同步原子 barrier**：replay/snapshot 与新事件可能丢/重 | relay 同步 barrier：①固定 `base_cursor=C` 并开始排队 → ②replay 历史或发 ≤C 的 winner snapshot → ③`SYNC_COMPLETE(C)` → ④发 C 之后事件。"gap 过大" = `last_cursor < earliest_retained_cursor - 1`（非经验阈值） |
| X3 | **ACK 语义 + outbox 持久性**未定义 | ACK 表示 **relay SQLite 已提交**；同一 event 重试返回**原 cursor**（幂等）；客户端密文事件入 outbox，收 durable ACK 才删 |
| X4 | **replay 边界**：LRU 1000 ≈ 17 分钟，不能当安全边界 | 每 origin **持久化 `max_seq` + sliding replay bitmap**；relay 强制 `(account, origin, seq)` 唯一。LRU 仅做缓存 |
| X5 | **token** | 随机 opaque bearer，服务端只存 hash，客户端存 keyring；Caddy/app access log 明确关闭或限定保留 |
| X6 | **"绝不进 swap/crash dump"不可实现** | 改为承诺：应用不主动持久化明文 + 缩短明文生命周期 + 尽量 zeroize key |
| X7 | **`<15MB` 武断** | 改为验收"**稳定无增长 + idle CPU/wakeup 指标**"（10k events 后内存无持续增长） |
| X8 | 缺 **protocol test vectors** | 提供 **Rust↔Go 交叉 test vectors**（canonical AAD 编码、AEAD、event_id PRF、配对握手） |

---

## 📋 验收标准补强（§9 增加）

- 配对：每字段篡改 / 过期 / 重复并发消费 / 错误 confirm / relay 重放 都正确拒绝。
- **脑裂测试**：A 断网复制 `Text_A`，B 断网复制 `Text_B`，同时恢复 → 两端最终一致显示 HLC 更晚者，不得 A 显 `Text_B`/B 显 `Text_A`。
- 远端写入后 100ms 内用户复制不同文本，必须同步（验回环防护不误杀）。
- 边界：CRLF / 空文本 / 嵌入 NUL / Unicode surrogate / 正好 256KiB 多字节（CJK）截断不崩。
- crash 点：seq 预留后、send 前、relay commit 后 ACK 前、写剪贴板后 cursor 持久化前。
- snapshot/replay 期间产新事件不丢不重；>1000 旧事件 replay；HLC 回拨；休眠唤醒。
- canary 扫 DB/log/output 验无明文（不声称验 swap）；localhost CSRF/token 不匹配/撤销后 WS 必须断开。

---

## P0 范围最终校准
- **加**：快速 Pause/Resume + 锁屏自动暂停；durable outbox + 幂等；localhost UI 鉴权；stable bundle ID + 开发签名；token 存 keyring；文本 canonicalization + test vectors。
- **删/降**：epoch rekey/撤销（固定 epoch=1）；"绝不进 swap"承诺；硬性 <15MB。
- **威胁模型先写清**：恶意 relay / 被攻陷设备 / 同机恶意进程 各防到什么程度；"零知识"统一表述为 **content-confidential relay**（relay 仍见 IP/设备关系/时间/大小/频率/HLC）。

---

## 结论
- 两方均 **GO-with-changes**；无人要求推倒架构。
- **可立刻并行启动 Spike-0**（macOS/Windows platform 层），与 spec v1.1 改写并行不冲突。
- **sync core / crypto / relay persistence 编码前必须先落 v1.1**（尤其 CRIT-1 event_id、配对握手、cursor/outbox/barrier）。
- 单项最重要修改（两方各有侧重，均纳入）：Codex=**event_id 去明文化**（安全）；Gemini=**重构回环防护为 LRU+marker+规范化**（存活）。
