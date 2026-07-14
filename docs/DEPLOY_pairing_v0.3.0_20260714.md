# Clipsync 设备配对 v0.3.0 · 部署报告

> 2026-07-14 · Phase 2 短码配对（SPAKE2）· relay + 客户端

## 1. 目标

让"其他电脑/同事设备"能**快捷安全**地加入同一同步组：新设备（guest）输入一段短码
`nameplate-secret` 即可从已配置设备（host）拿到同步配置（relay / account / group_key /
token / epoch），无需手动拷贝 64-hex 密钥或 base64 配置串。

## 2. 交付形态

| 层 | 变更 | 文件 |
|---|---|---|
| relay | 新增 `/pair` 预授权信箱（按 nameplate 转发不透明 payload，永不见 secret/config） | `clipsync-relay/main.go` |
| 握手核心 | **SPAKE2（Ed25519）平衡 PAKE** + 双向 key-confirm + AEAD 封装配置 | `clipsync-daemon/src/pairing.rs` |
| WS 传输 | host/guest 驱动，短码生成（rejection sampling） | `clipsync-daemon/src/pairing_ws.rs` |
| 客户端命令 | `pair_host_start` / `pair_guest_join`（Tauri） | `clipsync-tauri/src/main.rs` |
| UI | 「链接新设备」出码 + 「输入配对码」加入；旧离线 base64 流收进「高级」 | `frontend/index.html` · `app.js` |
| e2e | 对真实 relay 的全链测试 | `clipsync-daemon/tests/pairing_e2e.rs` |

## 3. Relay 部署（生产）

- **方式**：原子换二进制（backup → cp → `mv` 原子替换 → restart）。
  **未触碰** systemd unit、`-addr`/`-token` flag、token 值 —— 旧 `ExecStart` 与新二进制完全兼容
  （只新增 `http.HandleFunc("/pair", …)`，flag 不变）。
- **验证**：
  - relay `active`，`/ws` 同步存活（两台 Mac 掉线重连、无 panic）。
  - `strings` 确认 `/pair` + `pair_opened`/`pair_joined`/`pair_closed` 已在运行二进制内。
  - 备份留存：`clipsync-relay.bak-20260714`。

### 3.1 网络拓扑（关键坑，已修）

生产 relay 只在容器内 `*:9099` 监听，**`:9099` 外部被防火墙挡**；外部访问一律经
`kiro-caddy`（Caddy on :443）的 vhost：

```
clip.43-160-245-214.sslip.io {
    encode gzip zstd
    reverse_proxy 172.17.0.1:9099   # catch-all → /ws 与 /pair 都被反代到 relay
}
```

初版客户端把配对端点写成直连 `ws://…:9099/pair`，SYN 被墙 → 5s 超时 →
`WebSocket protocol error: Handshake not finished`。修复：配对改走同一 Caddy vhost 的
**`wss://clip.43-160-245-214.sslip.io/pair`**（顺带获得 TLS 撮合层，防御纵深）。**无需改 Caddy**。

## 4. 安全评审与整改（agy 对抗式评审）

初版握手为「裸 X25519 + 短码当 HKDF salt」。评审给出 **Critical**：

- **F1（Critical）**：**非 PAKE**。恶意/被攻陷 relay 可做 active-MITM 替换双方公钥，自己握有 DH
  共享密钥，对单条 confirm_tag **离线穷举 ~30-bit 短码**（GPU 数秒）→ 推出 key → 解出配置里的
  group_key/token，**E2EE 被击穿**。

**整改：升级为 SPAKE2 平衡 PAKE（与 magic-wormhole 同款设计）。** 短码作为 password 直接*盲化*密钥
协商：active-MITM 退化为**每次一次在线猜测（2⁻²⁹/次）**，配合一次性信箱 + 2min TTL 即不可行。

一并消解的评审项：

| 项 | 处理 |
|---|---|
| F2 `ct_eq` 可能被编译器优化 | 换 `subtle::ConstantTimeEq` |
| F3 X25519 Ephemeral 无 zeroize | 直接移除该套原语（SPAKE2 crate 自管其状态） |
| F4 短码非 memory-hard KDF | **被 SPAKE2 消解**（短码不再是可离线爆破的 salt，无需 Argon2） |
| N1 短码 modular bias | `gen_secret` 改 rejection sampling，字符均匀 |
| 错码 UX | guest 早于握手的传输层断开 → 映射为友好中文「配对码无效、已过期或已被占用」 |

**残留（已评估，低风险，未阻塞）**：
- N2 relay 对无效 nameplate 的错误消息区分「无效/已占用」，轻微信箱状态泄漏 —— 信箱为 2min 一次性，
  泄漏价值极低；需再次 relay 重部署才能改，列为 follow-up。
- N3 `confirm_tag` 的 label/transcript 拼接无长度前缀 —— 两 label 等长、攻击者不可控，**当前不可利用**。

## 5. 验证结果

| 项 | 结果 |
|---|---|
| daemon 单测（含 SPAKE2 握手 roundtrip + 错码拒绝 + transcript 绑定） | **24 passed** |
| e2e 完整 SPAKE2 全链 **over 生产 relay**（wss，host→配置→guest 逐字节一致） | **passed（~1s）** |
| 错码探针 | 返回友好中文提示（非裸 reset） |
| macOS `cargo check` / Windows `cargo xwin check` | **均绿** |
| macOS `.app` + `.dmg` 构建 | 见 §6 |

## 6. 发布

- 版本：`v0.2.12 → v0.3.0`（配对为新 feature，Y+1）。
- 产物：`dist/Clipsync.app` + `dist/clipsync-macos.dmg`；Windows NSIS 安装器。
- 版本号已更新：`tauri.conf.json`、`clipsync-tauri/Cargo.toml`。

## 7. 回滚 / 运维

- **relay 回滚**：`mv clipsync-relay.bak-20260714 clipsync-relay && systemctl restart`（token/unit 不动）。
- **客户端回滚**：重装上一 Release 的 `.dmg`/`.exe`。
- **secret 安全**：真实 token / group_key 只存在于 relay 的 systemd env 与各设备 `~/.config/clipsync/config.json`
  （gitignored）；代码与本报告均**不含**明文密钥；配对时经 SPAKE2 派生 key 的 AEAD 通道传输，relay 全程不可见。

## 8. 附：配对时序（SPAKE2）

```
host                         relay(/pair)                    guest
 │── pair_open ─────────────▶│
 │◀─ pair_opened{nameplate} ─│      （host 生成 secret，显示 nameplate-secret）
 │                           │◀──────────── pair_join{nameplate} ─────│
 │◀─ pair_joined ────────────┼──────────── pair_joined ──────────────▶│
 │── pake(msg_host) ────────▶│──────────── pake(msg_host) ───────────▶│
 │◀────────── pake(msg_guest)┼◀──────────── pake(msg_guest) ──────────│
 │  finish→k, confirm_host   │           finish→k, confirm_guest      │
 │── confirm ───────────────▶│──────────── confirm ──────────────────▶│  (双向 verify_peer)
 │◀────────────── confirm ───┼◀──────────── confirm ──────────────────│
 │── config{nonce,ct=AEAD_k(bundle)} ────────────────────────────────▶│  open_bundle→落地
 │◀──────────────────────────┼◀──────────── done ─────────────────────│
```

relay 只见 `nameplate` 与不透明 `pair_msg` payload；secret、SPAKE2 明文密钥、配置明文均不出两端。
