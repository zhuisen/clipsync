# Clipsync 架构

> 当前状态文档（v0.4.0）。描述运行时形态、同步/加密模型、平台抽象与部署拓扑。
> 设计/研究的历史记录见 `docs/` 下其它时点性文件（`architecture_decision_3way_*` 等）。

## 总体形态

一个 **Rust workspace（2 crate）+ 1 个 Go relay**。GUI app **内嵌**同步引擎（同进程后台线程，不是独立 daemon 进程），引擎逻辑抽成共享 lib，relay 无状态中转、只见密文。

```
┌─ 设备 A (Clipsync.app) ──────────┐     ┌─ VPS ──────────┐     ┌─ 设备 B ──────┐
│ WebView 前端 (index/app.js/css)  │     │ clipsync-relay │     │  同结构        │
│   ↕ Tauri commands (invoke)      │     │ (Go WS hub)    │     │               │
│ Rust 后端 (clipsync-tauri)       │     │ 按 account 分房 │     │               │
│   └ 内嵌引擎线程 sync::run() ◀───┼─ws─▶│ 广播(含发送者)  │◀─ws▶│  引擎线程      │
│       ↕ Clipboard trait          │     │ 只见密文+ct_len │     │   ↕ 系统剪贴板 │
│   macOS NSPasteboard / Win32     │     └────────────────┘     └───────────────┘
└──────────────────────────────────┘
```

## 组件

| 组件 | 语言/形态 | 职责 |
|---|---|---|
| `clipsync-daemon` | Rust **lib**（+ CLI bin，`src/main.rs`，mock/测试用） | 同步引擎内核，被 `clipsync-tauri` 复用 |
| `clipsync-tauri` | Rust + Tauri 2 | GUI app：内嵌引擎线程 + Tauri 命令 + 托盘 + vibrancy + 静态前端 |
| `clipsync-relay` | Go 单二进制 | content-confidential WS hub |

workspace 成员：`["clipsync-daemon", "clipsync-tauri"]`（`clipsync-app`、`spike-0` 已 exclude）。

## clipsync-daemon（引擎内核）

`lib.rs` 导出：`config` · `control` · `crypto` · `model` · `platform` · `sync`。

| 模块 | 作用 |
|---|---|
| `sync.rs` | 状态机：连 relay、`hello`、收发 event、HLC LWW 全序、防回环（**像素级 `image_fp` + `current_content_fp` 5s 窗 + `WriteOutcome` 三态**，v0.2.9）、断线重连、`Devices` 名册（relay 广播驱动）、`EngineFlags.conn_status`（0 离线 / 1 连接中 / 2 在线）|
| `crypto.rs` | GroupKey→HKDF 子密钥（`K_clip` / `K_event_id`）；XChaCha20-Poly1305 内容加密；`event_id = HMAC(K_event_id, …)`（不含明文哈希）；定长二进制 AAD 绑进 AEAD；X25519 配对握手 |
| `model.rs` | `Bundle`（多格式：text/plain · image/png · text/rtf）、`DeviceInfo`、WS 消息类型、HLC |
| `platform/` | `Clipboard` trait + 3 后端：`macos`(NSPasteboard/objc)、`windows`(Win32，`CF_DIB`↔PNG)、`mock`(内存，测试) |
| `config.rs` | `~/.config/clipsync/config.json` 的读写/模板 |
| `control.rs` | 本地控制 socket（mock/E2E 测试驱动）|

引擎入口（被 GUI 调用）：

```rust
sync::run(eng: EngineConfig, cb: Arc<dyn Clipboard>,
          history, stash, cmd_rx, flags, devices).await
```

## 同步模型

- **传输**：`tokio-tungstenite`，`MaybeTlsStream`（即 `ws://` 或 `wss://` 皆可，TLS 走 native-tls）。带退避重连。
- **消息**（节选）：上行 `hello` / `event`（带 cursor）/ stash 增删 / `ping`；下行 `Devices` / `Event` / `Ack` / `SyncBegin` / `SyncComplete` / `StashItem` / `StashSnapshot` / `StashRemoved` / `Pong` / `Error`。
- **冲突解决**：HLC（混合逻辑时钟，抗时钟回拨）+ LWW 全序 `(wall, logical, origin)`。
- **防回环**（v0.2.9 重构，取代旧 write-token+3s LRU）：
  - **像素级指纹 `image_fp`**：图片按解码后 RGB 像素（忽略 α）哈希，对 PNG↔CF_DIB 重编码不变——旧的原始 PNG 字节哈希在 Windows round-trip 后必失配，是图片无限回环的根因。
  - **`current_content_fp`（5s 窗）**：一份"剪贴板当前逻辑内容"的指纹+时间戳；新观测内容若在窗内等于它即判为 bounce-back 不再广播；单值非集合故 X→Y→X 仍广播，时间窗非永久故过窗再复制同内容仍同步（spec 要求）。在 apply 时无条件登记（不管写成败），覆盖同机第二实例。
  - **`WriteOutcome` 三态**（`Written(seq)` / `Abandoned` / `Failed`）：写剪贴板返回真实成败 + 写后序列号（持锁期读，收紧 TOCTOU）；写成或被抢先（`Abandoned`）都登记 `current_content_fp`（覆盖同机第二实例），`Failed` 不登记、绝不谎报 current。
  - app-private write-token marker 保留为快路提示；远端事件落地仍有 **3s 本地复制 grace**，避免覆盖用户刚复制的内容。
- **设备名册**：relay **权威**。relay 在 `Devices` 消息里广播某 account 的设备在线状态，客户端**整体替换**本地名册；离线设备保留（带 `last_seen`）直到 relay 进程重启。

## 加密（E2EE）

- 预共享 **GroupKey**（32B hex，配对码携带）→ HKDF 派生 `K_clip` / `K_event_id`。
- 内容用 **XChaCha20-Poly1305** 加密；`event_id` 用 HMAC 派生，**不含明文哈希**（relay 无猜测 oracle）。
- relay 是 **content-confidential**：只见密文 + `ct_len` + 路由元数据，从不解密。
- 配对：ephemeral X25519 + `pair_secret` 进 HKDF key schedule + 双向 key confirmation（密码学已单测；当前 GUI 用预共享 GroupKey 模式，扫码/握手接线为后续）。

## Tauri app 层（`clipsync-tauri`）

- **内嵌引擎**：`std::thread::spawn` 内跑 `sync::run()`；与 Tauri 命令通过 `Arc<Mutex<History/Stash/Flags/Devices>>` + `mpsc` 命令通道（`EngineCmd`）共享状态。
- **命令**（节选）：`get_state` · `copy_item` / `copy_item_plain` · `toggle_pin` · `clear_history` · `add_stash` / `add_stash_path` / `download_stash` / `delete_stash` · `get_config` / `set_config`（`merge_save` 浅合并）· `set_panel_mode` · `set_always_on_top` · `set_hotkey` / `suspend_hotkey` · `generate_pair_code` / `import_pair_code` · `app_version` · `check_update`（spawn_blocking 调本机 `gh`）· `open_url` · `restart_app`。
- **托盘/窗口**：macOS `ActivationPolicy::Accessory`（无 Dock），单色 template 托盘图标三态（idle/active/未读红点，仅远端触发），popover 失焦自动收起（置顶时抑制）；窗口 `transparent:true`（macOS vibrancy 需要），**Windows 画不透明背景**（`html.win`，避黑边 + 去 acrylic 修缩放卡顿）。
- **前端**：单页（`index.html` / `app.js` / `style.css`），Frost 设计语言（青色 `#42E3CE` 强调色 + 深色磨砂面板，对齐 Snapslate 视觉家族）；剪贴板列表 + 收纳箱 + 就地全幅分版块配置（同步 / 设备 / 存储 / 外观 / 配对 / 关于）。

## 持久化 / 配置

- `config.json`（`~/.config/clipsync/`）：`relay` · `account` · `device`（花名册显示名）· `device_uuid`（持久化随机设备身份，首启生成）· `token` · `group_key` · `clipboard`(后端) · UI 偏好（`sync_enabled` / `image_sync` / `retention` / `autoclean_7d` / `launch_at_login` / `theme` / `hotkey` / `panel_mode`）· 窗口尺寸（`win_w` / `win_h`）· `auto_update_check` · `hidden_devices`。
- `history.json`（同目录）：剪贴板历史（含置顶），启动加载 + 退出/节流落盘。
- `watermark.json`（同目录）：durable anti-replay 水位（per-origin HLC 应用水位 + LWW 高水位 + HLC 上限，绑定 account/epoch/group_key 指纹），引擎 ~4s 节流 + 断线落盘。

## relay（`clipsync-relay`，Go）

- 内存态 `account` 房间：`conns` + `stash` + `devices`（device_id → presence）。
- 收 `hello` 加入房间、广播 `Devices`；收 `event` 广播给同房间所有连接（**含发送者**）+ 回 `Ack`；维护 cursor + last-clip 快照（新设备进来补发）。
- **stash（收纳箱）**：大文件走 v2 二进制分块帧（`[ver][id][seq][total][origin][nonce][ct]`，relay 只读路由头不解密），按 `seq` 去重、集齐所有 seq 才回 `stash_ack`、新设备进房补发部分重放；转发用 `deliverLossy`（慢消费者不拖慢上传）。每账号有 **字节 + 条数配额**（`maxChunkBytesPerAccount` / `maxChunkSetsPerAccount`，最旧的完成件先淘汰）+ **chunk-set TTL**（未完成上传闲置淘汰、完成件 7 天保留）+ origin 所有权绑定（防 slot-squatting）。
- 设备名册随进程生命周期累积（在线/离线都留），**relay 重启即清空**。
- 只解析路由所需字段，**从不解密内容**。

## 数据流（一次复制同步）

```
复制 → poll_clipboard(change_count 闸) → Bundle(text/png/rtf)
   → 加密(XChaCha20) + HLC 时间戳 + event_id → WS 上行 relay
   → relay 广播同 account 其它设备（含发送者，relay 不解密）
   → 对端 apply_event: LWW 比较（输家进 history 不写剪贴板）→ write_rich 写本地剪贴板
      ↳ current_content_fp + image_fp 防回环；3s grace 保护本机刚复制内容；WriteOutcome 三态
```

> **Bundle plaintext**：`image/png` 内容走**二进制打包**（`BUNDLE_BIN_V1`，非 base64-in-JSON），wire 体积从 ~1.78x 降到 ~1.33x；文本仍 JSON，读取端按首字节嗅探兼容旧 JSON。

**收纳箱上传（客户端，可断点续传）**：`AddStash` 登记进 `State.uploads` journal（非一次性 detached 任务），由 select-loop 内的**协作式 pump** 分块下发——每 tick 限量 + 预留写队列空位（`WRITER_QUEUE_RESERVE`），确保上传期间 ping/pong/clip 永不被大文件饿死（否则会误触 30s writer-stall / 40s liveness watchdog 而中途重连、把上传切成半截）。writer 每 feed 一帧 bump 计数，drain 进度即刻刷新 liveness + 清 stall 标（满而在 drain 的队列=健康背压，不是死链）。每次(重)连把每个上传 **rewind 到 seq 0 幂等重发**（relay 按 seq 去重），`stash_ack` 退休 journal 条目；超 `MAX_UPLOAD_ATTEMPTS` 次重连或 `UPLOAD_DEADLINE` 未 ack 才标 Failed。**一次 relay 重连不再摧毁进行中的上传**。

## 构建 / 部署拓扑

| 目标 | 方式 |
|---|---|
| macOS `.app` + `.dmg` | `build_macos_app.sh`（系统工具链 sips/iconutil/hdiutil，**稳定自签**「Clipsync Self-Signed」若存在否则 ad-hoc，`LSUIElement=true`）；一次性 `setup-signing.sh` 建证书使权限授权跨重建保留 |
| Windows `.exe` | `build_windows_installer.sh`（**cargo-xwin** 交叉编译 MSVC + **makensis** NSIS per-user，`$LOCALAPPDATA\Programs\Clipsync`）|
| relay | `go build` → VPS systemd 常驻，`ws://…:9099` |
| 发布 | GitHub 私库 `zhuisen/clipsync` Release（dmg + setup.exe，版本号文件名）|

版本号三处需一致：`clipsync-tauri/tauri.conf.json` · `clipsync-tauri/Cargo.toml` · `clipsync-tauri/installer/clipsync.nsi`（`APPVER`）。`app_version` 命令读 `CARGO_PKG_VERSION`。

## 已知边界 / 未做

macOS 公证（notarization；本地稳定自签已做，见构建表）· Windows 签名 / SmartScreen · relay TLS(wss)（当前 ws；**hello 帧含 relay token 明文上行**，内容 E2EE 但 token/完整性/元数据未保护）· relay token 硬编码默认 `testtoken`（部署应换随机值）· config.json/history.json 落盘（Unix 创建即 0600 原子写；history.json 仍明文，静态加密未做）· 通用文件/虚拟文件剪贴板（stash 已按 256KB chunk 分块传输，普通文件粘贴未做）· stash 配额/TTL 已上（chunk 上传每账号字节+条数上限 + chunk-set TTL，见 relay 节；legacy whole-item stash 路径的更细粒度淘汰待完善）· OpenMLS 硬化（当前预共享 GroupKey）· 扫码 QR 配对（当前短码文本）· 设备移除为本地隐藏（非 relay 级 forget）· 引擎宿主 API（无 stop/reconfigure，状态靠轮询；抽成 Snapslate helper 的前置）· 早期 `docs/` 提到的 tusd / SQLite / Caddy 是规划项，当前 relay 是单一内存 WS hub。
