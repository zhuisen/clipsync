# Clipsync 架构

> 当前状态文档（v0.7.0）。描述运行时形态、同步/加密模型、平台抽象与部署拓扑。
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
| `crypto.rs` | GroupKey→HKDF 子密钥（`K_clip` / `K_event_id`）；XChaCha20-Poly1305 内容加密；`event_id = HMAC(K_event_id, …)`（不含明文哈希）；定长二进制 AAD 绑进 AEAD；**SPAKE2 平衡 PAKE 配对握手**（`spake2` crate，v0.3.0 起接 relay `/pair` 线，取代早期裸 ephemeral X25519） |
| `model.rs` | `Bundle`（多格式：text/plain · image/png · text/rtf）、`DeviceInfo`、WS 消息类型、HLC |
| `platform/` | `Clipboard` trait + 3 后端：`macos`(NSPasteboard/objc)、`windows`(Win32；读优先 PNG 格式，回落 `CF_DIBV5`→`CF_DIB`；写 **`CF_DIBV5`（定义 alpha 通道）+ 不透明 `CF_DIB` 兜底 + PNG**，v0.3.1 修透明图粘贴成空白)、`mock`(内存，测试) |
| `config.rs` | `~/.config/clipsync/config.json` 的读写/模板 |
| `control.rs` | 本地控制 socket（mock/E2E 测试驱动）|

引擎入口（被 GUI 调用）：

```rust
sync::run(eng: EngineConfig, cb: Arc<dyn Clipboard>,
          history, stash, cmd_rx, flags, devices).await
```

## 同步模型

- **传输**：`tokio-tungstenite`，`MaybeTlsStream`（`ws://` 或 `wss://` 皆可）。TLS 走 **rustls**（`ring` provider，`rustls-tls-native-roots` + `rustls-tls-webpki-roots` 双根）——v0.4.2 从 native-tls 换过来：native-tls 在 Windows 是 SChannel、macOS 是 Secure Transport，两套栈的大写入/缓冲行为不同，Windows 上传大文件因此失败；纯 Rust 的 rustls 两平台行为一致。`ring` 是刻意选择（`aws-lc-rs` 的 C/NASM 构建会破 cargo-xwin 交叉编译），进程启动时显式 `install_crypto_provider()`。带退避重连。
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
- 配对（v0.3.0 已上线，GUI 可用）：已配置设备生成一次性短码 `nameplate-secret`（2min 有效）→ 双方经 relay **`/pair` 撮合端点**碰面 → **SPAKE2 平衡 PAKE** 用短码盲化密钥协商 → 拿到同步配置（含 GroupKey）+ 双向 key confirmation。短码本身低熵，但 PAKE 使恶意 relay 每次只能做**一次在线猜测**（不可离线爆破——这是早期裸 X25519 方案被 agy 评审否掉的原因），relay 全程只见不透明 payload。离线 base64 配对码（`clipsync1:…`）作为「高级」回退保留。

## Tauri app 层（`clipsync-tauri`）

- **内嵌引擎**：`std::thread::spawn` 内跑 `sync::run()`；与 Tauri 命令通过 `Arc<Mutex<History/Stash/Flags/Devices>>` + `mpsc` 命令通道（`EngineCmd`）共享状态。
- **命令**（当前 28 个，`invoke_handler` 全量）：`get_state` / `get_revision`（版本号门控轮询）· `copy_item` / `copy_item_plain` / `copy_secret_text` / `get_clip_image` · `toggle_pin` · `clear_history` · `add_stash` / `add_stash_path` / **`add_stash_folder`** / `download_stash` / `delete_stash` · `get_config` / `set_config`（`merge_save` 浅合并）· `set_panel_mode` · **`open_settings`**（**必须 async**——非 async 的建窗命令会死锁 Windows 的 WebView2 消息泵）· `set_always_on_top` · `set_hotkey` / `suspend_hotkey` · `generate_pair_code` / `import_pair_code` / **`pair_host_start`** / **`pair_guest_join`**（SPAKE2 短码配对）· `app_version` · `check_update`（spawn_blocking 调本机 `gh`）· `open_url` · `restart_app`。
- **托盘/窗口**：macOS `ActivationPolicy::Accessory`（无 Dock），单色 template 托盘图标三态（idle/active/未读红点，仅远端触发），popover 失焦自动收起（置顶时抑制，拖拽进收纳箱期间由 NSEvent 全局 mouse monitor 抑制）；窗口 `transparent:true`（macOS vibrancy 需要），**Windows 画不透明背景**（`html.win`，避黑边 + 去 acrylic 修缩放卡顿）。
- **窗口装饰真值（两平台不同，改 chrome 前必看）**：
  | 窗口 | 尺寸 | macOS | Windows |
  |---|---|---|---|
  | `main` | 900×620（popover 模式 340×440） | `decorations:true` + `titleBarStyle:Overlay` + `hiddenTitle` → 交通灯浮在内容上、标题不显示 | 上述两字段是 **macOS 专属、在 Windows 静默无效** → 得到**完整原生标题栏**（图标 + Clipsync + ─□✕） |
  | `settings` | 780×640 | `decorations(false).transparent(true)` → 真无边框（否则 accessory app 里原生装饰窗吞 ⌘W） | 保留**原生标题栏**（无边框 + 透明在 Windows 渲染成**空白**） |

  因此 **Windows 不在 app 内自绘窗口控制钮、也不重复画品牌头**（原生标题栏已提供）；macOS 两者都必须有（主窗隐藏标题、设置窗无边框，没有别处显示）。前端用 `html.win` 门控这些差异，但**判断依据是「该窗口在该平台是否真无边框」而非平台本身**。
- **前端**：单页（`index.html` / `app.js` / `style.css`，静态无构建），**D2 霓虹描边**设计语言（深色玻璃面板 + 品牌蓝 `#0a84ff` 描边/辉光，v0.6.0 起取代早期 Frost 青色）。三个视图：**主窗口**（左导航栏：全部/置顶/按类型/按设备 + 列表 + 底部快捷键状态栏，状态胶囊显示「已同步 · N 台设备」）、**独立设置窗**（左侧 6 分区侧栏：同步/设备/存储/外观/配对/关于；两平台都是独立窗口，Windows 早期的就地覆盖层已废）、**菜单栏 popover**（仅 macOS，搜索优先 + ⚙︎ 快速设置）。设备名册每 2s 由 `get_config` 刷新（`get_state` 不含 devices），主窗口与 popover 也刷，否则计数会冻在启动值。

## 持久化 / 配置

- `config.json`（`~/.config/clipsync/`）：`relay` · `account` · `device`（花名册显示名）· `device_uuid`（持久化随机设备身份，首启生成）· `token` · `group_key` · `clipboard`(后端) · UI 偏好（`sync_enabled` / `image_sync` / `retention` / `autoclean_7d` / `launch_at_login` / `theme` / `hotkey` / `panel_mode`）· 窗口尺寸（`win_w` / `win_h`）· `auto_update_check` · `hidden_devices`。
- `history.json`（同目录）：剪贴板历史（含置顶），启动加载 + 退出/节流落盘。
- `watermark.json`（同目录）：durable anti-replay 水位（per-origin HLC 应用水位 + LWW 高水位 + HLC 上限，绑定 account/epoch/group_key 指纹），引擎 ~4s 节流 + 断线落盘。

## relay（`clipsync-relay`，Go）

- 内存态 `account` 房间：`conns` + `stash` + `devices`（device_id → presence）。
- 收 `hello` 加入房间、广播 `Devices`；收 `event` 广播给同房间所有连接（**含发送者**）+ 回 `Ack`；维护 cursor + last-clip 快照（新设备进来补发）。
- **stash（收纳箱）**：大文件走 v2 二进制分块帧（`[ver][id][seq][total][origin][nonce][ct]`，relay 只读路由头不解密），按 `seq` 去重、集齐所有 seq 才回 `stash_ack`、进房补发已存分片。每账号有 **字节 + 条数配额**（`maxChunkBytesPerAccount` / `maxChunkSetsPerAccount`，最旧的完成件先淘汰）+ **chunk-set TTL**（未完成上传闲置淘汰、完成件 **24h** 保留）+ origin 所有权绑定（防 slot-squatting）。
- **★ 转发是 lossy、补发是可靠 —— 二者必须配对使用**：实时转发用 `deliverLossyBin`（**非阻塞**，一个慢设备不该拖慢所有人的上传），发送队列只有 64 帧，所以**大件必然丢帧**（100 MiB = 400 帧；实测一次 100 MiB 传输丢了 148/400）。补救是「对端 (re)connect 时按存量重放」，而重放走 `deliverBin`（**阻塞 15s 预算，可靠**）。v0.7.0 前没有任何东西触发这个重连，于是大件对**已连接**的设备永远装不满、静默卡住——接收端现在会在分片停滞 20s 后主动重连补齐（`CHUNK_REPAIR_STALL_MS`，每套上限 3 次）。改动其中任何一侧前先想清楚另一侧。
- **配额是按宿主内存定的，不是按客户端愿望**：stash 全在内存，relay 与其它服务共用一台 2 GB VPS，所有上限由 `clientMaxItemBytes` 派生（`stashChunkMaxTotal` 曾被手写成 50 MiB 时代的值，导致客户端提到 100 MiB 后每个分片都被静默丢弃）。`TestAccountQuotasStayHostSized` 钉住这些关系。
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

**收纳箱上传（客户端，可断点续传）**：`AddStash` 登记进 `State.uploads` journal（非一次性 detached 任务），由 select-loop 内的**协作式 pump** 分块下发——每 tick 限量 + 预留写队列空位（`WRITER_QUEUE_RESERVE`），确保上传期间 ping/pong/clip 永不被大文件饿死（否则会误触 30s writer-stall / 40s liveness watchdog 而中途重连、把上传切成半截）。writer 每 feed 一帧 bump 计数，drain 进度即刻刷新 liveness + 清 stall 标（满而在 drain 的队列=健康背压，不是死链）。每次(重)连把每个上传 **rewind 到 seq 0 幂等重发**（relay 按 seq 去重），`stash_ack` 退休 journal 条目；超 `MAX_UPLOAD_ATTEMPTS` 次重连、或 **`UPLOAD_IDLE_DEADLINE` 内毫无进展**（不是"未 ack"）才标 Failed。**一次 relay 重连不再摧毁进行中的上传**。

> **死线按「最后一次进展」计时，不是按墙钟**（v0.7.0）。进展 = 一个分片被交给 writer，或一次重连 rewind。旧版从上传开始计墙钟，等于一道**隐藏的带宽门槛**：100 MiB 的件要求持续 >341 KB/s，否则**正常传着却被判 Failed**——单件上限一提就暴露。慢而有进展的上传现在能一直传完；真卡住的（分片发完了 relay 始终不 ack）照样会失败，因为卡住的定义就是不再有进展。与 relay 自己的 chunk-set TTL 同范式（按 INACTIVITY 淘汰）。
>
> **单件上限 = `MAX_STASH_BYTES` 100 MiB**（v0.7.0，原 50 MiB）。这是**内存预算**不是政策数字：一个条目会被三处整份持有——每台设备的 `StashEntry.bytes`、发送端 journal（每个在传条目一份）、以及 relay 直到分片集过期。因此 `MAX_PENDING_UPLOADS` 同步 4→2，让 journal 最坏内存维持在 ~200 MiB 而不是翻倍到 400 MiB；`upload_journal_worst_case_memory_stays_bounded` 钉住这个乘积，谁再提上限就得自己降并发或显式抬预算。

**文件夹上传（v0.5.0）**：`add_stash_folder` 在内存把目录打成 zip（`zip` crate **仅 deflate**——`bzip2`/`zstd` 等 feature 会拉 C 依赖破 cargo-xwin 交叉编译；只收常规文件、跳 symlink/FIFO、保留空目录），当成**一个** stash 条目走既有分块传输，mime 打标 `application/x-clipsync-folder+zip` → **零协议改动**；接收端 `download_stash` 见此 mime 自动解压还原目录树（**zip-slip 防护用 `enclosed_name()`**、解到临时目录再 rename 原子就位、总字节上限）。

**下载落盘语义（v0.5.1–v0.5.4）**：`save_to_dir` → **原子写**（临时文件 + `rename`，崩溃/磁盘满不留半个文件、不撕裂覆盖）；同名文件**不覆盖**，在扩展名前插序号（`报告 (2).pdf`）；同名且**内容逐字节相同**则跳过写入并回 `already_present=true`（UI 提示「已在下载文件夹（内容相同，未重复保存）」——否则重复点击零反馈会被误判成失败）；自动保存失败（权限/TCC）回退**原生保存面板**（powerbox 授权）；成功后 `reveal_in_file_manager`（macOS `open -R` / Windows `explorer /select,`）让结果**可见**。

## 构建 / 部署拓扑

| 目标 | 方式 |
|---|---|
| macOS `.app` + `.dmg` | `build_macos_app.sh`（系统工具链 sips/iconutil/hdiutil，**稳定自签**「Clipsync Self-Signed」若存在否则 ad-hoc，`LSUIElement=true`）；一次性 `setup-signing.sh` 建证书使权限授权跨重建保留 |
| Windows `.exe` | `build_windows_installer.sh`（**cargo-xwin** 交叉编译 MSVC + `crt-static` + **makensis** NSIS per-user，`$LOCALAPPDATA\Programs\Clipsync`）；`build_windows.sh` 另出免安装 zip（自包含，不需 WebView2Loader.dll / VC++ 运行时，仅需目标机 WebView2 Runtime）|
| relay | `go build` → VPS systemd 常驻；默认 `-addr 127.0.0.1:9099`（不对公网监听）、`-token` **必填**（旧编译期默认 `testtoken` 会被显式拒绝启动），由 **Caddy 反代 + 域名出 `wss://`**；更新只做同盘**原子换二进制**（避 `Text file busy`）+ `systemctl restart`，不碰 unit/token |
| 发布 | GitHub 私库 `zhuisen/clipsync` Release，三件产物：`Clipsync-X.Y.Z-macos.dmg` + `-windows-setup.exe` + `-windows-portable.zip` |

版本号三处需一致：`clipsync-tauri/tauri.conf.json` · `clipsync-tauri/Cargo.toml` · `clipsync-tauri/installer/clipsync.nsi`（`APPVER`）。`app_version` 命令读 `CARGO_PKG_VERSION`。

## 已知边界 / 未做

macOS 公证（notarization；本地稳定自签已做，见构建表）· Windows 签名 / SmartScreen · **relay 自身不终止 TLS**（`wss` 靠反代；生产已是 `wss`，故 hello 帧里的 relay token 在传输中受 TLS 保护——但若有人把 relay 直接暴露成 `ws://`，token 就是明文上行）· config.json/history.json 落盘（Unix 创建即 0600 原子写；history.json 仍明文，静态加密未做）· 通用文件/虚拟文件剪贴板（stash 已按 256KB chunk 分块传输，普通文件粘贴未做）· stash 配额/TTL 已上（chunk 上传每账号字节+条数上限 + chunk-set TTL，见 relay 节；legacy whole-item stash 路径的更细粒度淘汰待完善）· OpenMLS 硬化（当前预共享 GroupKey）· 扫码 QR 配对（当前短码文本）· 设备移除为本地隐藏（非 relay 级 forget）· 引擎宿主 API（无 stop/reconfigure，状态靠轮询；抽成 Snapslate helper 的前置）· 早期 `docs/` 提到的 tusd / SQLite / Caddy 是规划项，当前 relay 是单一内存 WS hub。
