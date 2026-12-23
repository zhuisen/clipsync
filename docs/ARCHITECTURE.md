# Clipsync 架构

> 当前状态文档（v0.10.4）。描述运行时形态、同步/加密模型、平台抽象与部署拓扑。
> 设计/研究的历史记录见 `docs/` 下其它时点性文件（`architecture_decision_3way_*` 等）。

## 总体形态

一个 **Rust workspace（3 crate）+ 1 个 Go relay + 1 个 Android app**。桌面 GUI app **内嵌**同步引擎（同进程后台线程，不是独立 daemon 进程），引擎逻辑抽成共享 lib，relay 无状态中转、只见密文。

**Android 用的是同一个引擎**（v0.8.0）：`clipsync-jni` 把 `clipsync-daemon` 编成 `.so`，Kotlin 侧起前台服务托管它。协议、E2EE、HLC 冲突解决、SPAKE2 配对、分片传输、防回环**全部原样复用**，**relay 与桌面端一行没改**。

```
┌─ 设备 A (Clipsync.app) ──────────┐     ┌─ VPS ──────────┐     ┌─ 设备 B ──────┐
│ WebView 前端 (index/app.js/css)  │     │ clipsync-relay │     │  同结构        │
│   ↕ Tauri commands (invoke)      │     │ (Go WS hub)    │     │               │
│ Rust 后端 (clipsync-tauri)       │     │ 按 account 分房 │     │               │
│   └ 内嵌引擎线程 sync::run() ◀───┼─ws─▶│ 广播(含发送者)  │◀─ws▶│  引擎线程      │
│       ↕ Clipboard trait          │     │ 只见密文+ct_len │     │   ↕ 系统剪贴板 │
│   macOS NSPasteboard / Win32     │     └───────┬────────┘     └───────────────┘
└──────────────────────────────────┘             │
                                                 │ws  ┌─ Android 手机 ──────────┐
                                                 └───▶│ Kotlin app (前台服务)    │
                                                      │   ↕ JNI (clipsync-jni)  │
                                                      │ 同一个引擎线程 sync::run│
                                                      │   ↕ mailbox Clipboard   │
                                                      │ ClipboardManager        │
                                                      └─────────────────────────┘
```

## 组件

| 组件 | 语言/形态 | 职责 |
|---|---|---|
| `clipsync-daemon` | Rust **lib**（+ CLI bin，`src/main.rs`，mock/测试用） | 同步引擎内核，被 `clipsync-tauri` 复用 |
| `clipsync-tauri` | Rust + Tauri 2 | GUI app：内嵌引擎线程 + Tauri 命令 + 托盘 + vibrancy + 静态前端 |
| `clipsync-relay` | Go 单二进制 | content-confidential WS hub |
| `clipsync-jni` | Rust **cdylib** | Android JNI 桥：导出 `nativeStart` / `nativePushClipboard(Image)` / `nativeTakePendingWrite` / `nativeConfirmWrite` / `nativeStatus` / `nativeHistory` / `nativeStash*` / `nativePair*` 等。**单向**：Kotlin 调 Rust，引擎**从不回调 JVM**（回调要 attach 线程到 JVM，等于把 tokio worker 的生命周期绑上 JVM）|
| `clipsync-android` | Kotlin + Gradle | Android app：前台服务 + 剪贴板泵 + 分享菜单入口 + Material UI |

workspace 成员：`["clipsync-daemon", "clipsync-tauri", "clipsync-jni"]`（`clipsync-app`、`spike-0` 已 exclude）。`clipsync-android` 不是 cargo 成员，走 Gradle。

## clipsync-daemon（引擎内核）

`lib.rs` 导出：`config` · `control` · `crypto` · `model` · `platform` · `sync` · `secrets` · `history_db` · `filters`。

| 模块 | 作用 |
|---|---|
| `sync/`（v0.10 由单文件 `sync.rs` 拆成 `mod` / `transport` / `session` / `clipboard_io` / `stash` / `upload` / `history` / `watermark` / `reliable` / `rekey`） | 状态机：连 relay、`hello`、收发 event、HLC LWW 全序、防回环（**像素级 `image_fp` + `current_content_fp` 5s 窗 + `WriteOutcome` 三态**，v0.2.9）、断线重连、`Devices` 名册（relay 广播驱动，`EngineFlags.roster_fresh` 标记本会话是否已收到）、`EngineFlags.conn_status`（类型化 `Conn`：0 离线 / 1 连接中 / 2 已同步，**只由屏障处理器置 2**）|
| `crypto.rs` | GroupKey→HKDF 子密钥（`K_clip` / `K_event_id`）；XChaCha20-Poly1305 内容加密；`event_id = HMAC(K_event_id, …)`（不含明文哈希）；定长二进制 AAD 绑进 AEAD；**SPAKE2 平衡 PAKE 配对握手**（`spake2` crate，v0.3.0 起接 relay `/pair` 线，取代早期裸 ephemeral X25519） |
| `model.rs` | `Bundle`（多格式：text/plain · image/png · text/rtf）、`DeviceInfo`、WS 消息类型、HLC |
| `platform/` | `Clipboard` trait + 4 后端：`macos`(NSPasteboard/objc；读**优先 `public.png`、回落 `public.tiff` 经 `NSBitmapImageRep` 重编码**——`writeObjects([NSImage])` 只产 TIFF，v0.9.2 前这类复制被静默丢弃。★ v0.10.1：先只扫 `types`；concealed / transient / 通用剪贴板（转发关闭时）**只报标志、不读数据**——对通用剪贴板条目调 `stringForType:`/`dataForType:` 会让 macOS 立刻从另一台 Apple 设备拉取并弹出阻塞的 Connecting 窗口；数据一律从当时取到的 `NSPasteboardItem` 读（换板后旧 item 读不到东西），读前读后各复查一次 `changeCount`，变了就报 `read_ok:false` 下轮重读)、`windows`(Win32；读优先 PNG 格式，回落 `CF_DIBV5`→`CF_DIB`；写 **`CF_DIBV5`（定义 alpha 通道）+ 不透明 `CF_DIB` 兜底 + PNG**，v0.3.1 修透明图粘贴成空白)、**`android`**(**邮箱式**：引擎不直接碰剪贴板，只往 mailbox 投递「待写入」、从 mailbox 取「已观察到」，由 Kotlin 侧在有焦点时搬运，v0.8.0)、`mock`(内存，测试) |
| `config.rs` | `~/.config/clipsync/config.json` 的读写/模板 |
| `secrets.rs`（v0.10） | `SecretStore`：桌面端 token / group_key 存进系统钥匙串（macOS Keychain / Windows 凭据管理器，service `com.clipsync.app`），config.json 只留句柄 `secret_ref`；CLI 与 Android 用 `ConfigFileStore`（config.json 里的 `secrets` 表）。迁移顺序：写入 → 读回比对 → 才删明文 |
| `history_db.rs`（v0.10） | `history.db`（SQLite，0600，WAL）：差量保存、FTS5 trigram 全文索引（含图片 OCR 文本）、从 `history.json` 一次性迁移 |
| `filters.rs`（v0.10） | 忽略的应用 / 忽略的正则 / 密钥与令牌识别 |
| `platform/ocr.rs` · `platform/paste.rs`（v0.10） | 本机 OCR（macOS Vision、Windows `Windows.Media.Ocr`）；自动粘贴（macOS CGEvent ⌘V，需辅助功能权限；Windows `SendInput` Ctrl+V） |
| `control.rs` | 本地控制 socket（mock/E2E 测试驱动）|

引擎入口（被 GUI 调用）：

```rust
sync::run(eng: EngineConfig, cb: Arc<dyn Clipboard>,
          history, stash, cmd_rx, flags, devices).await
```

## 同步模型

- **传输**：`tokio-tungstenite`，`MaybeTlsStream`（`ws://` 或 `wss://` 皆可）。TLS 走 **rustls**（`ring` provider，`rustls-tls-native-roots` + `rustls-tls-webpki-roots` 双根）——v0.4.2 从 native-tls 换过来：native-tls 在 Windows 是 SChannel、macOS 是 Secure Transport，两套栈的大写入/缓冲行为不同，Windows 上传大文件因此失败；纯 Rust 的 rustls 两平台行为一致。`ring` 是刻意选择（`aws-lc-rs` 的 C/NASM 构建会破 cargo-xwin 交叉编译），进程启动时显式 `install_crypto_provider()`。带退避重连。
- **消息**（节选）：上行 `hello` / `event`（带 cursor）/ stash 增删 / `ping`；下行 `Devices` / `Event` / `Ack` / `SyncBegin` / `SyncComplete` / `StashItem` / `StashSnapshot` / `StashRemoved` / `Pong` / `Error`。
- ★ **可靠投递（v0.10，协议 2）**：relay 给每个账号保留一个**有界事件环**（256 条 / 32MiB / 24h，最新一条无论多大都保留），取代原来只存一条的 `lastClip`。游标从 `UnixMilli<<10` 起算，relay 重启后仍单调递增（修掉了「重启后游标归零、客户端游标反而更大、最新一条被静默跳过」）。客户端把游标持久化在 `watermark.json`，hello 带 `proto:2` + `last_cursor`，join 时 relay 补发环里更新的事件。会话中客户端维护 `rx_high`：游标跳号，或 `pong.head > rx_high`，就发 `fetch{after}`（5s 内最多一次）；已滚出环的范围 relay 回 `error{gap}`。★ **epoch 不匹配被拒的事件也算已消费**（推进 `rx_high`），否则轮换密钥后会无限 fetch；AEAD 解密失败同理不会卡住缺口检测。重放在独立 goroutine 里跑，relay 先开始读上行再重放。proto 0/1 客户端的时序与 v0.9.6 完全一致（只拿最新一条）。
- **大图分片 `clip_chunk`（v0.10）**：超过 256KiB 的剪贴板图片走二进制帧 version 3（AAD 类型 0x04），引用事件 `image/png-ref` **排在自己全部分片之后**才交给写队列（v0.10.3；断线重连的补发也守这个顺序），所以 relay 收到引用时已存好全部分片。入队后立即发首批，与 250ms tick 共用一份额度（`clip_budget`，v0.10.4），不会超过 relay 的二进制帧速率上限。relay 把分片存在 `clipSets`（每账号 8 组 / 48MiB / 闲置 24h），**join 时绝不推送**，只在收到 `clip_fetch{id}` 时可靠补发；接收端收到引用后，分片静默 5s（链路慢时取这张图分片间隔的 3 倍，二者取大）就 `clip_fetch`；有新分片就重置补发次数，连续 2 次补发都没进展才丢弃并告警；引用到达 30s 内收到 `clip_gone` 视为发送端（v0.10.2 及更早，先发引用）还没传完，继续等。v0.10.2 前是固定 30s 静默，一片丢失就让图片晚到 30–60s（2026-11-27 用户报告）。只有名册里所有设备都是 proto ≥ 2 时才走分片，否则退回单帧（混跑期间仍互通）。
- **冲突解决**：HLC（混合逻辑时钟，抗时钟回拨）+ LWW 全序 `(wall, logical, origin)`。
- **防回环**（v0.2.9 重构，取代旧 write-token+3s LRU）：
  - ★ 图片的回环判断必须排在 `queue_clip_chunks` 之前，否则被判回环的图照样上传分片（15 天 63 组、42MB）。闸 `bounced_image_queues_no_chunks`。
  - **像素级指纹 `image_fp`**：图片按解码后 RGB 像素（忽略 α）哈希，对 PNG↔CF_DIB 重编码不变——旧的原始 PNG 字节哈希在 Windows round-trip 后必失配，是图片无限回环的根因。
  - **`current_content_fp`（5s 窗）**：一份"剪贴板当前逻辑内容"的指纹+时间戳；新观测内容若在窗内等于它即判为 bounce-back 不再广播；单值非集合故 X→Y→X 仍广播，时间窗非永久故过窗再复制同内容仍同步（spec 要求）。在 apply 时无条件登记（不管写成败），覆盖同机第二实例。
  - **`WriteOutcome` 三态**（`Written(seq)` / `Abandoned` / `Failed`）：写剪贴板返回真实成败 + 写后序列号（持锁期读，收紧 TOCTOU）；写成或被抢先（`Abandoned`）都登记 `current_content_fp`（覆盖同机第二实例），`Failed` 不登记、绝不谎报 current。
  - app-private write-token marker 保留为快路提示；远端事件落地仍有 **3s 本地复制 grace**，避免覆盖用户刚复制的内容。
- ★ **本机内容保护有时限（v0.10.1，定稿 2026-11-02）**：本机看见但没广播出去的内容（启动时的剪贴板、密码、被过滤的、不支持的格式）置 `clipboard_local_unsynced`，期间远端剪贴只进历史；这个保护 **60 秒后自动解除**（`LOCAL_UNSYNCED_PROTECT_MS`），剪贴板读不到时 20 秒；**暂停期间复制的内容一直保护**直到下一次本机复制。之前是粘性的，实测把远端剪贴挡了 44 分钟。启动时剪贴板里的内容先存进历史（密码和被过滤的不存）。concealed / transient / 通用剪贴板条目只有标志没有数据，启动保护同样按「有内容」处理。
- ★ **重连补写最新一条（v0.10.1，定稿 2026-11-02）**：屏障内的快照事件仍然先只进历史；`SyncComplete` 时，只因屏障而没落剪贴板的最新一条会补写进剪贴板，前提是：它仍是 LWW 胜者（本机自己的广播也参与比较）、剪贴板自上次看过后没变、没有受保护的本机内容、不在 3 秒保护窗、没暂停。否则留在历史——「快照劫持剪贴板」防的正是这些情况。
- **设备名册**：relay **权威**。relay 在 `Devices` 消息里广播某 account 的设备在线状态，客户端**整体替换**本地名册；离线设备保留（带 `last_seen`）直到 relay 进程重启。
  - ★ **join 时名册最先发**（v0.9.4）：`devices → sync_begin → lastClip → sync_complete → 收纳箱/分片重放 → replay_complete`。之前名册排在重放之后且走 lossy 投递，大件重放期间本机名册为空、其它设备看本机一直离线。
  - ★ **名册定期补发**（v0.9.5，relay 侧）：名册广播走可丢队列，丢了以前永不补发，于是出现「A 看得到 B、B 看不到 A」。现在账号名册带版本号，每个连接的 writer 每 5s 核对自己写出的版本，落后就绕过队列直接补发最新名册。
  - ★ **我们断线 ≠ 别的设备离线**（v0.9.4）：离开 `Conn::Synced` 即 `roster_fresh=false`（结构性地在 `set_conn` 里完成），保留上次状态；`get_config` / JNI / mock `DEVS` 在过期期间一律屏蔽 `online`，桌面端显示「状态未知」且不给「移除」。
- **连接状态「已同步」= 会话真正可用**（v0.9.4）：`sync_complete` 在收纳箱/分片重放**之前**到达，而重放期间 relay 不读上行（实测可达数分钟）。新 relay 在 `sync_complete` 上带 `replay_follows:true`，重放结束发 `replay_complete`，客户端收到它才置已同步；老 relay 不带该字段，客户端退回在 `sync_complete` 置位。老客户端连新 relay 会对 `replay_complete` 打一条无害的 warn。

## 加密（E2EE）

- 预共享 **GroupKey**（32B hex，配对码携带）→ HKDF 派生 `K_clip` / `K_event_id`。
- 内容用 **XChaCha20-Poly1305** 加密；`event_id` 用 HMAC 派生，**不含明文哈希**（relay 无猜测 oracle）。
- relay 是 **content-confidential**：只见密文 + `ct_len` + 路由元数据，从不解密。
- ★ **移除设备（v0.10，定稿 2026-10-24）**：移除 D = 本机生成随机新 group key、epoch+1，先落盘（钥匙串 + config epoch，`secrets::set_group_key_epoch`，epoch 写失败则写回旧密钥），再切换。新密钥**不分发**：其余每台设备都用本机的短码重新配对（SPAKE2），确认框会点名列出它们。收到更新 epoch 的事件时，设备置 `needs_repair`，设置页和状态胶囊提示「需要重新配对」（更旧 epoch 的事件不提示：那是还没重新配对的设备）。被移除的设备仍有旧密钥和全局 token，能连上 relay，只能看到元数据和密文长度，读不到新内容。持 token 者可以伪造一条更高 epoch 的事件让设备误报「需要重新配对」，只影响提示，不影响密钥。弃案：自动分发新密钥（客户端规则裁决冲突；relay 排序轮换）——四轮四方评审每轮都找到被移除设备保住或拿回密钥、或让设备分裂的办法，根因是持 token + 旧密钥的设备与错过轮换的设备无法区分。
- 配对（v0.3.0 已上线，GUI 可用）：已配置设备生成一次性短码 `nameplate-secret`（2min 有效）→ 双方经 relay **`/pair` 撮合端点**碰面 → **SPAKE2 平衡 PAKE** 用短码盲化密钥协商 → 拿到同步配置（含 GroupKey）+ 双向 key confirmation。短码本身低熵，但 PAKE 使恶意 relay 每次只能做**一次在线猜测**（不可离线爆破——这是早期裸 X25519 方案被 agy 评审否掉的原因），relay 全程只见不透明 payload。离线 base64 配对码（`clipsync1:…`）作为「高级」回退保留。

## Tauri app 层（`clipsync-tauri`）

- **内嵌引擎**：`std::thread::spawn` 内跑 `sync::run()`；与 Tauri 命令通过 `Arc<Mutex<History/Stash/Flags/Devices>>` + `mpsc` 命令通道（`EngineCmd`）共享状态。
- **命令**（v0.10 新增 `paste_item` / `search_history` / `remove_device` / `download_update`；其余如下，`invoke_handler` 全量）：`get_state` / `get_revision`（版本号门控刷新：引擎经 `sync::ui_changed()` 触发 `state-changed` 事件，2s 轮询只兜底，v0.10.4）· `copy_item` / `copy_item_plain` / `copy_secret_text` / `get_clip_image` · `toggle_pin` · `clear_history` · `add_stash`（系统文件选择框；返回 `{added, too_big}`，两者都为 0 = 用户取消；大小先按磁盘元数据判断，超限不读入内存）/ `add_stash_path` / **`add_stash_folder`** / `download_stash` / `delete_stash` · `get_config` / `set_config`（`merge_save` 浅合并）· `set_panel_mode` · **`open_settings`**（**必须 async**——非 async 的建窗命令会死锁 Windows 的 WebView2 消息泵）· `set_always_on_top` · `set_hotkey` / `suspend_hotkey` · `generate_pair_code` / `import_pair_code` / **`pair_host_start`** / **`pair_guest_join`**（SPAKE2 短码配对）· `app_version` · `check_update`（spawn_blocking 调本机 `gh`）· `open_url` · `restart_app`。
- **托盘/窗口**：macOS `ActivationPolicy::Accessory`（无 Dock），单色 template 托盘图标三态（idle/active/未读红点，仅远端触发），popover 失焦自动收起（置顶时抑制，拖拽进收纳箱期间由 NSEvent 全局 mouse monitor 抑制）；窗口 `transparent:true`（macOS vibrancy 需要），**Windows 画不透明背景**（`html.win`，避黑边 + 去 acrylic 修缩放卡顿）。
- **窗口装饰真值（两平台不同，改 chrome 前必看）**：
  | 窗口 | 尺寸 | macOS | Windows |
  |---|---|---|---|
  | `main` | 900×620（popover 模式 340×440） | `decorations:true` + `titleBarStyle:Overlay` + `hiddenTitle` → 交通灯浮在内容上、标题不显示 | 上述两字段是 **macOS 专属、在 Windows 静默无效** → 得到**完整原生标题栏**（图标 + Clipsync + ─□✕） |
  | `settings` | 780×640 | `decorations(false).transparent(true)` → 真无边框（否则 accessory app 里原生装饰窗吞 ⌘W） | 保留**原生标题栏**（无边框 + 透明在 Windows 渲染成**空白**） |

  因此 **Windows 不在 app 内自绘窗口控制钮、也不重复画品牌头**（原生标题栏已提供）；macOS 两者都必须有（主窗隐藏标题、设置窗无边框，没有别处显示）。前端用 `html.win` 门控这些差异，但**判断依据是「该窗口在该平台是否真无边框」而非平台本身**。
- **前端**：单页（`index.html` / `app.js` / `style.css`，静态无构建），**D2 霓虹描边**设计语言（深色玻璃面板 + 品牌蓝 `#0a84ff` 描边/辉光，v0.6.0 起取代早期 Frost 青色）。三个视图：**主窗口**（左导航栏：全部/置顶/按类型/按设备 + 列表 + 底部快捷键状态栏，状态胶囊显示「已同步 · N 台设备」）、**独立设置窗**（左侧 6 分区侧栏：同步/设备/存储/外观/配对/关于；两平台都是独立窗口，Windows 早期的就地覆盖层已废）、**菜单栏 popover**（仅 macOS，搜索优先 + ⚙︎ 快速设置）。设备名册每 2s 由 `get_config` 刷新（`get_state` 不含 devices），主窗口与 popover 也刷，否则计数会冻在启动值。
  - **列表增量更新**（v0.10.4）：`app.js` `syncRows` 按条目键只增删改变化的行，200 行列表新增一条由 8–12ms 降到 1–2ms；闸 `tests/frontend_rows.py`（结果必须等于整页重建）。
  - **120Hz**（v0.10.4，macOS）：WKWebView 默认把渲染限制在约 60fps，`lift_webview_fps_cap` 用 WebKit 私有开关解除；每一步先探测，开关不存在就保持 60fps，日志记 `webview 60 fps cap … lifted=`。

## Android app 层（`clipsync-android` + `clipsync-jni`）

### 为什么是「收自动 + 发手动」

Android 10（API 29）起**后台应用读不到剪贴板**：`getPrimaryClip()` 直接返回 null，除非应用有窗口焦点或本身是当前输入法。所以「手机复制什么都自动同步出去」在不做自定义 IME / 无障碍服务的前提下**根本做不到**——那两条路都要用户换键盘或授高危权限，商店也基本过不去。

于是行为边界拍板为：**收（桌面→手机）自动，发（手机→桌面）手动**。发送入口是**系统分享菜单**（`ACTION_SEND`，`text/plain` + `image/*`）——内容直接在 intent 里，完全绕开读取限制，而且能分享那些从不往剪贴板放东西的 app（照片就是典型：没有哪个 app 会去"复制"一张照片）。另有前台通知上的「推送剪贴板」按钮和 app 内 FAB，两者都在有焦点的瞬间读。

### 邮箱式 Clipboard 后端

`platform/android.rs` 实现的 `Clipboard` trait **不碰任何 Android API**——它是一个纯 Rust 的邮箱：

- 引擎要写 → `PendingWrite` 进 mailbox → Kotlin 侧 400ms 泵调 `nativeTakePendingWrite()` 取走、落到真剪贴板、再 `nativeConfirmWrite(marker)` 回执。
- Kotlin 侧读到剪贴板 → `nativePushClipboard(text, marker, read_ok)` 投进 mailbox → 引擎下次 `snapshot()` 看到。

★ **剪贴板声明了格式却不给数据（`unanswered`，v0.10.4）= 读取失败**：`last_change` 不推进，1s、3s 后各重读一次，仍没有就放弃并在面板提示。空字符串和零字节算有回答，不重读。此前这类复制被当成「没有可同步内容」静默丢掉（15 天 53 次）。

★ **macOS 侧也会返回 `read_ok: false`**（v0.9.2 起）：`generalPasteboard` 可能为 nil（pasteboard server 不响应），而 Objective-C 给 nil 发消息返回 0——旧代码于是让 `change_count()` 恒为 0 且仍报 `read_ok: true`，引擎记下 `last_change = 0` 后便宜闸永久闭合：**设备在线、零广播、零日志**。现在 nil 时 `change_count()` 返回**永不重复**的探针值（强制每 tick 真取快照），快照诚实报 `read_ok: false`，`last_change` 不被污染，server 恢复即自愈；四条写入路径同样返回 `Failed` 而不是假装写成功。

**关键复用**：`read_ok: false` 这个字段本是 v0.2.11 为 Windows `OpenClipboard` 抢锁失败加的，语义是「这次读不到，别推进 `last_change`、别标 unsynced、下次重试」——**正好等于 Android 后台读不到的情形**，引擎侧零改动。写失败时**不回执**，引擎因此不认为内容已在剪贴板上，之后会重试。

图片走**文件路径**而非字节数组：一张截图好几 MB，而这条路每次读都会走。引擎把入站图片落到 `filesDir/clipcache/`，Kotlin 通过 FileProvider 发 `content://` URI（Android 的剪贴板只收 URI，从不收字节）。

### 前台服务与两个耗电开关

前台服务（`foregroundServiceType=specialUse`）托管引擎线程。★ 不能用 `dataSync`：Android 15+（targetSdk ≥ 35）里它每 24 小时只能跑 6 小时，到点系统调 `onTimeout`，不停就让 app 崩溃，之后每次重启都在 `startForeground` 被拒再崩（v0.10.0 在 Pixel 10a 上每天 3 连崩，v0.10.1 修）。`startForeground` 只经 `goForeground()`：系统拒绝（`IllegalStateException`）时停服务、发「后台同步被系统停止」通知、返回 `START_NOT_STICKY`，打开 app 即恢复。两个开关都默认开：

- **后台运行** —— 关掉后不起前台服务、不常驻，只在 app 打开时同步。★ `startForegroundService()` 是一个**承诺**：必须 ~5s 内 `startForeground()`，否则系统抛 `ForegroundServiceDidNotStartInTimeException` 杀进程。所以前台与否只在 `SyncService.launch()` 取样一次，经 `EXTRA_FG` 传给 `startEngine`，不许在服务里再读一次开关。
- **自动写入剪贴板** —— 关掉后远端内容只进历史列表，用户点一条才写剪贴板。

### 截图自动同步：为什么它不受剪贴板限制约束

「发手动」是**剪贴板**的约束，截图不在其内——**截图是文件**。系统把它写进 MediaStore，任何持有图片权限的 app 都能收到 `ContentObserver` 通知，**不需要窗口焦点**。所以 `ScreenshotWatcher` 能做到真正的自动发送，而剪贴板做不到。

实现要点：
- **回调驱动，不轮询**：`ContentObserver` 在系统写入图片前不消耗任何东西。
- **延迟 800ms 再读**：MediaStore 在文件还没写完时就会通知，且一张截图会触发多次通知；延迟同时解决"读到半个文件"和"重复发送"。查询另加 `IS_PENDING = 0 AND SIZE > 0` 双保险。
- **按 `RELATIVE_PATH LIKE '%Screenshots%'` 过滤**，不按文件名——文件名在部分 OEM 上是本地化的。
- **起始水位取当前最新截图 id**：打开开关只发之后的新截图，不会把历史相册灌出去。
- **默认关**。把每张截图转发到所有设备是用户的隐私决定，也是本 app 唯一需要额外权限的功能。★ Android 14 起权限对话框有第三态「仅选择照片」（授予 `READ_MEDIA_VISUAL_USER_SELECTED`）：只查 `READ_MEDIA_IMAGES` 会误判为拒绝，只查"任一已授予"会误判为成功——**局部授权看不到新截图**，所以它被当作独立状态报给用户，而不是当作成功。

### 收纳箱：Android 侧收发

- **收**：`nativeStashList` 列出，`nativeStashSave` 先写 app 私有目录，再由 Kotlin 经 **MediaStore** 发布到「下载」。★ Android 11 起 app 不能按路径在公共下载目录建文件，`std::fs::write` 会**报成功但什么都没有**——这正是早期"显示已保存、实际没下载"的真因。
- **发**：`nativeStashAdd(path, name, mime)` —— 传**路径**，由 Rust 自己读盘。走 Java 字节数组等于把整个文件放上 JVM 堆（上限远低于设备内存）再原样交回 native，没有意义。
- 入口两个：app 内「添加文件」（`ACTION_OPEN_DOCUMENT`）与系统分享菜单的 `*/*` 过滤器。两者都在 **activity 存活期间**就把字节拷进 app 缓存——picked/shared URI 的读取授权随 activity 结束失效，交给 service 稍后再读必然 `has no access`。

### 桌面微件（v0.9.0）

两个，回答不同的问题：**快速粘贴 2×2**（我刚才复制了什么 → 点一下进剪贴板）· **状态与操作 4×2**（同步正常吗 + 把这台的内容发出去）。结构照抄系统自家微件的语法：**强调色药丸压在中性色子块之上**，和 Gemini 微件同构。

- **配色走系统 token，不写死**（`values-v31/colors.xml`）。从用户主屏采到的每个颜色都精确等于一个 Material You token，所以微件跟着壁纸重新取色，和主屏其余部分同步变化——**这种"跟着变"才是 Pixel 观感的本体**，不是某个特定的绿。
- ★ **强调色在 `accent3`，不是 `accent1`**。实测某壁纸下 `accent1_800` = `#29322F`，与其身后的容器几乎同色，药丸会渲染成"一块略深的方块"；`accent3_700` = `#3C4B2F` 才是系统微件用于此处的色。**"哪一族强调色"不可互换，改之前先在真机 dump 调色板。**
- **三行写死，不用 ListView**。三条就是这个微件的全部，用 adapter 只会换来一个 API 31+ 分支和一套 template/fill-in。行必须 `wrap_content`：用 `layout_weight` 会让两条内容被撑满三条的空间，看着像半空的微件。
- **微件从不调用引擎**，只读一个小缓存文件——它必须在重启后、启动器重启时、以及服务被主动停掉时都能画出来。服务负责写缓存，且**只在真的放了微件时**每 2s 写一次，否则就是白白把整个历史序列化给没人看。

★ **剪贴板历史必须落盘**（`nativeStart` 里 `sync::load_history`，`nativeStop` / 定时 / 退到后台时 `save_history`）。Android 停引擎远比桌面频繁——「后台运行」关掉时**每次离开 app 都会停**——而 JNI 侧原来是 `Vec::new()`，从不加载也从不保存，于是历史每次都被清空。微件把它暴露出来：微件缓存落了盘、引擎历史没落盘，点一下就是 `engine has no entry for that clip`。

★ **「其他应用复制的内容自动同步」在 Android 上做不到**（2026-08-07 穷尽验证）。官方 Android 10 隐私变更页原文：*"Unless your app is the default input method editor (IME) or is the app that currently has focus, your app cannot access clipboard data on Android 10 or higher."* 只有两个豁免。真机实测排除了其余所有路径：appop `READ_CLIPBOARD` **本来就是 allow**（卡住的不是它）· `READ_CLIPBOARD_IN_BACKGROUND` 是 `signature|role` 且无 `development` 标志，`pm grant` 报 *managed by role* · `cmd clipboard` **无 shell 实现**（Shizuku 提权也无用）· 无障碍服务不在豁免内 · `OnPrimaryClipChangedListener` 对后台应用不回调。**唯一合法途径是成为默认输入法**——代价是用户得放弃自己的键盘，因此不做。截图不受此限（截图是文件、走 MediaStore），所以「自动同步截图」能做且已做。

**手动发送的三个入口，按省事程度排**：①**快捷设置磁贴**——任意应用里下拉+点一下，不切应用，最快；设置页有一键添加（`StatusBarManager.requestAddTileService`，API 33+，系统弹确认）②系统分享菜单（`ACTION_SEND`，文本/图片/文件）③app 内 FAB 与桌面微件的推送块。

★ **一切"应用外读剪贴板"的入口必须经 `PushActivity`**。Service / TileService / BroadcastReceiver **都没有窗口焦点**，Android 10+ 对三者一律返回 null。这个错误信念已经造成**四处**同样的 bug：微件推送块 · 常驻通知按钮 · 快捷设置磁贴（实测 `tile push: readOk=false`）· service 侧 `ACTION_PUSH_CLIPBOARD`（已删的死代码）。唯一允许的例外是 `SyncService.startEngine()` 里那次开机读取——它把 `readOk=false` 当作预期结果处理，而不是失败。

★ **两处"按钮看着能用、其实什么都没做"，都是量出来的**：
1. **微件点击不给窗口焦点**，而 Android 10+ 对无焦点的应用 `getPrimaryClip()` 返回 null → 推送块实测恒为 `readOk=false`。读取必须发生在一个短暂持有焦点的透明 Activity 里（`PushActivity`）。**常驻通知的推送按钮是同一个毛病**。
2. **「后台运行」关闭时，微件点击不能起普通后台服务** → 实测 `service start refused: app is in background`。官方那条微件豁免覆盖的是 `startForegroundService`，而一个关掉了后台同步的应用本就不该去起前台服务。正解是经同一个 Activity 跳板——**前台 Activity 起服务永远合法**。
3. 附带：`PendingIntent.getActivity` 只带 `NEW_TASK` 时，若任务已存在则系统只把它切到前台、**新 intent 根本不投递**（onCreate / onNewIntent 都不走），extra 被静默丢弃。需要 `SINGLE_TOP` + `onNewIntent`。

### 与桌面端的 UI 关系

**配色沿用桌面 D2、结构走 Material**：底部导航（剪贴板 / 收纳箱 / 设备 / 设置）+ FAB + 原生 `Switch` + adaptive icon。用普通 View + 程序化 drawable，没上 Compose——这个 app 的价值在系统集成，UI 只是四个列表和一排开关。

> ★ **收纳箱：Android 绝不许调小 `MAX_STASH_BYTES`**。它同时是**入站校验依据**（`total > MAX_STASH_BYTES / STASH_CHUNK_BYTES + 64` 即拒收），调小等于**静默拒收桌面发来的大件**——症状与 v0.7.0 relay 分片数上限手写旧值那个 bug 一模一样（发送端干等、接收端永远装不满、无任何错误）。正确做法是超本地内存预算的条目**只显示元信息、不落内存**。

## 持久化 / 配置

- `config.json`（`~/.config/clipsync/`）：`relay` · `account` · `device`（花名册显示名）· `device_uuid`（持久化随机设备身份，首启生成）· `device_hw`（生成该身份那台机器的硬件指纹**哈希**，v0.9.6；与本机不符 ⇒ 配置被迁移或克隆过来了，自动分叉出新身份）· `prev_device_uuids`（分叉前的旧身份，最多 2 个，经 hello 的 `prev_ids` 保住对旧收纳箱条目的删除权）· `token` · `group_key` · `clipboard`(后端) · UI 偏好（`sync_enabled` / `image_sync` / `retention` / `autoclean_7d` / `launch_at_login` / `theme` / `hotkey` / `panel_mode`）· 窗口尺寸（`win_w` / `win_h`）· `auto_update_check` · `hidden_devices`。
- v0.10 起 `config.json` 新增：`secret_ref`（钥匙串句柄；迁移后 `token` / `group_key` 不再出现在文件里）· `retention_days`（0/1/7/30/90，取代 `autoclean_7d`）· `ignore_apps` / `ignore_regex` / `detect_secrets` / `forward_universal_clipboard` · `auto_paste`。
- `history.db`（同目录，v0.10，取代 `history.json`）：SQLite **明文**、文件 0600（-wal/-shm 继承），每 4s 差量写入；首次启动导入 `history.json` 并改名为 `history.json.bak`。图片由后台单线程 OCR，结果进 FTS 索引。
- `legacy_peers.json`（同目录，v0.10）：出现过的 pre-v0.10 设备，它们全部升级前不发大图分片。
- `watermark.json`（同目录）：durable anti-replay 水位（per-origin HLC 应用水位 + LWW 高水位 + HLC 上限，绑定 account/epoch/group_key 指纹），引擎 ~4s 节流 + 断线落盘。

## relay（`clipsync-relay`，Go）

- 内存态 `account` 房间：`conns` + `stash` + `devices`（device_id → presence）。
- 收 `hello` 加入房间、广播 `Devices`；收 `event` 广播给同房间所有连接（**含发送者**）+ 回 `Ack`；维护 cursor + 事件环（v0.10，见「同步模型 · 可靠投递」；老客户端只拿最新一条）+ `clipSets`（瞬时大图分片）。
- **stash（收纳箱）**：大文件走 v2 二进制分块帧（`[ver][id][seq][total][origin][nonce][ct]`，relay 只读路由头不解密），按 `seq` 去重、集齐所有 seq 才回 `stash_ack`、进房补发已存分片。每账号有 **字节 + 条数配额**（`maxChunkBytesPerAccount` / `maxChunkSetsPerAccount`，最旧的完成件先淘汰）+ **chunk-set TTL**（未完成上传闲置淘汰、完成件 **24h** 保留）+ origin 所有权绑定（防 slot-squatting）。
- **★ 转发是 lossy、补发是可靠 —— 二者必须配对使用**（v0.10 起剪贴内容的补发由客户端发现缺口后 `fetch`，见上；以下是收纳箱分片的情形）：实时转发用 `deliverLossyBin`（**非阻塞**，一个慢设备不该拖慢所有人的上传），发送队列只有 64 帧，所以**大件必然丢帧**（100 MiB = 400 帧；实测一次 100 MiB 传输丢了 148/400）。补救是「对端 (re)connect 时按存量重放」，而重放走 `deliverBin`（**阻塞 15s 预算，可靠**）。v0.7.0 前没有任何东西触发这个重连，于是大件对**已连接**的设备永远装不满、静默卡住——接收端现在会在分片停滞 20s 后主动重连补齐（`CHUNK_REPAIR_STALL_MS`）。★ 额度**按 id** 记在 `State::chunk_repairs`，封顶的是「连续无进展」次数（`MAX_CHUNK_REPAIRS=3`），不挂在累加器实例上——挂在实例上时每轮被清零，v0.9.3 及以前据此形成「幽灵累加器」自激循环（relay 每次 join 连**已完成**的集合也重放，尾巴在补齐后立刻重新长出累加器；9-22 实测 4.25h 断线 281 次、约 11.8GB）。现由 `completed_chunk_ids`（保留 relay 完成件 TTL 24h + 1h，命中即刷新）与「本地已 Synced 即丢弃」两道守卫切断。改动其中任何一侧前先想清楚另一侧。
- **配额是按宿主内存定的，不是按客户端愿望**：stash 全在内存，relay 与其它服务共用一台 2 GB VPS，所有上限由 `clientMaxItemBytes` 派生（`stashChunkMaxTotal` 曾被手写成 50 MiB 时代的值，导致客户端提到 100 MiB 后每个分片都被静默丢弃）。`TestAccountQuotasStayHostSized` 钉住这些关系。
- 设备名册随进程生命周期累积（在线/离线都留），**relay 重启即清空**。
- 只解析路由所需字段，**从不解密内容**。

## 数据流（一次复制同步）

```
复制 → poll_begin(change_count 闸，macOS 每 50ms 一次 → 新变化静置 50ms) → 读取(只读引擎会用的格式；macOS 在独立线程，最多 3 个，只认最新一次) → poll_finish → Bundle(text/png/rtf)
   → 加密(XChaCha20) + HLC 时间戳 + event_id → WS 上行 relay
   → relay 广播同 account 其它设备（含发送者，relay 不解密）
   → 对端 apply_event: LWW 比较（输家进 history 不写剪贴板）→ write_rich 写本地剪贴板
      ↳ current_content_fp + image_fp 防回环；3s grace 保护本机刚复制内容；60s 保护没同步出去的本机内容；WriteOutcome 三态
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
| relay | `go build` → VPS systemd 常驻；**`-addr 127.0.0.1:9099`**（不对公网、也不对同机其它服务开放）、`-token` **必填**（旧编译期默认 `testtoken` 会被显式拒绝启动），由 **Caddy 反代 + 域名出 `wss://`**；更新只做同盘**原子换二进制**（避 `Text file busy`）+ `systemctl restart`，不碰 unit/token |
| Android `.apk` | `clipsync-android/build.sh`（**cargo-ndk** 交叉编译 `clipsync-jni` → `arm64-v8a` `.so` → 拷进 `jniLibs` → `gradle assembleRelease`）；需 `ANDROID_NDK_HOME`。minSdk 29 / targetSdk 36 |
| 发布 | GitHub 私库 `zhuisen/clipsync` Release，四件产物：`Clipsync-X.Y.Z-macos.dmg` + `-windows-setup.exe` + `-windows-portable.zip` + `-android.apk` |

★ **relay 所在主机（2026-08-05 起 `203.0.113.10`，key `relay.pem`）的 Caddy 是原生进程，不是容器**，所以 relay 绑 `127.0.0.1` 即可。旧主机 `203.0.113.20` 曾被迫绑 `172.17.0.1`（docker0），因为那里的反代跑在容器里、容器内的 `127.0.0.1` 不是宿主机——那是历史包袱，不要照抄。

★ **端点域名与 IP 解耦**：`clip.doushutangmu.com`（Cloudflare，**必须 DNS only 灰云**——橙云代理会终止 TLS 并对 WebSocket 施加自己的超时与缓冲，而 relay 全靠长连接）。此前用 `clip.<ip-dashed>.sslip.io`，域名里编着 IP，导致换机器必须改**每一台设备**的 `config.json`；现在换机器只改 DNS 记录。

★ **同机租户**：tomskill(:5055) · mail-receiver · mail-xshinova · ko01.edge。clipsync 的 Caddy 配置独占 `/etc/caddy/clipsync.caddy` + Caddyfile 一行 `import`，**只 `reload` 不 `restart`**（restart 会打断上述服务）。

版本号**四处**需一致：`clipsync-tauri/tauri.conf.json` · `clipsync-tauri/Cargo.toml` · `clipsync-tauri/installer/clipsync.nsi`（`APPVER`）· `clipsync-android/app/build.gradle.kts`（`versionName`，另有单调递增的 `versionCode`）。`app_version` 命令读 `CARGO_PKG_VERSION`。

## 可观测性

★ **桌面端在 v0.9.2 之前不产生任何日志**：`clipsync-tauri` 既没有 `tracing-subscriber` 依赖也从不初始化 subscriber，而 `tracing` 没有 subscriber 就是彻底的 no-op。所以引擎里所有 `info!/warn!/error!` 在**用户实际运行的那个构建**上从来没输出过一个字节——2026-08-14 那次"设备在线却零广播"事故拿不到任何客户端证据，不是没找到，是不存在。

现在写到 **`<config 目录>/logs/clipsync.log`**（按天滚动，默认 `info`，`RUST_LOG` 可覆盖）。不走 stderr：Finder 启动的 GUI 没有地方接收。诊断同步问题第一步就是读这个文件。

`poll_clipboard` 里每一条「消费了剪贴板变化却不广播」的路径都有日志（paused / 空或超长文本 / 无可同步内容 / 事件构造失败），外加每 60s 一条生产者心跳打 `os_change / last_change / paused / unsynced`——**这一个数字足以区分"没东西可同步"与"读不到剪贴板"**。读、写、整次轮询 ≥100ms 记 `slow clipboard read|write|poll`（只有毫秒、字节数、来源 app），用来给「复制粘贴卡顿」定因（v0.10.3）。

## 已知边界 / 未做

macOS 公证（notarization；本地稳定自签已做，见构建表）· Windows 签名 / SmartScreen · **relay 自身不终止 TLS**（`wss` 靠反代；生产已是 `wss`，故 hello 帧里的 relay token 在传输中受 TLS 保护——但若有人把 relay 直接暴露成 `ws://`，token 就是明文上行）· config.json/history.db 落盘（创建即 0600；history.db 明文，静态加密未做——用户拍板）· 通用文件/虚拟文件剪贴板（stash 已按 256KB chunk 分块传输，普通文件粘贴未做）· stash 配额/TTL 已上（chunk 上传每账号字节+条数上限 + chunk-set TTL，见 relay 节；legacy whole-item stash 路径的更细粒度淘汰待完善）· OpenMLS 硬化（当前预共享 GroupKey）· 扫码 QR 配对（当前短码文本）· 移除设备轮换密钥，但 relay 仍凭全局 token 接受被移除的设备（只能看密文）· 局域网直连（不做，用户拍板）· 引擎宿主 API（无 stop/reconfigure，状态靠轮询；抽成 Snapslate helper 的前置）· relay 是单一内存 WS hub（无落盘）。

**Android 特有**：手机→桌面无自动发送（设计取舍，见 Android 节）· 收纳箱只做小件 · APK 未走 Play 商店分发 · 只出 `arm64-v8a`（没有 x86_64 模拟器产物）· 未测 Doze 长时存活的实际上限。
