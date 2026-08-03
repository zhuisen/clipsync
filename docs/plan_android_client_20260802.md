# Android 客户端方案（2026-08-02）

> 目标：让 Android 与现有 macOS / Windows 端互通。**relay 与协议一行不改**。
> 本文是计划，不是现状；落地后现状并入 `docs/ARCHITECTURE.md`。

## 0. 已拍板的范围（2026-08-02）

| 决定 | 选择 | 含义 |
|---|---|---|
| 行为边界 | **收自动 + 发手动** | 桌面→手机自动写入剪贴板；手机→桌面靠用户手势。**不碰输入法(IME)/无障碍服务** |
| UI 栈 | **原生 Kotlin + Compose**，Rust 核心走 UniFFI/JNI | Android 界面按 Material 重做，不照搬桌面 D2 |
| 收纳箱 | **先只做小文件/图片** | Android 端不动共享引擎的内存模型 |

## 1. 为什么这件事成本可控：引擎已经是可移植的

- `clipsync-daemon` 的依赖**全是纯 Rust**（tokio · tokio-tungstenite · rustls+ring · chacha20poly1305 · spake2 · hkdf/sha2/hmac · blake3 · rand · zeroize · image · serde），都支持 `aarch64-linux-android`。
- **唯一的平台专属依赖 `objc` 已经被 `[target.'cfg(target_os = "macos")'.dependencies]` 圈住**，Windows 后端也是 `#[cfg]` 门控 → Android 编译时两者都不参与。
- `platform/mod.rs` 就是「一个 `Clipboard` trait + 后端」。**加 Android 就是再实现一次这个 trait**。
- 因此协议、E2EE、HLC 冲突解决、SPAKE2 配对、分片传输、防回环 **全部原样复用**。

> ⚠️ 上述是**代码事实**（依赖清单已核）；「能否真的编出 .so」仍需 NDK 实测，见 §5。`ring` 的 build script 要编 C/asm，是唯一需要目标 C 工具链的依赖。

## 2. Clipboard trait 在 Android 上怎么映射（关键设计）

Android 10（API 29）起**后台应用读不到剪贴板**（`getPrimaryClip()` 返回 null，除非有焦点或是当前 IME）。这决定了 Android 后端不是「轮询」而是「手势驱动」：

| trait 成员 | Android 实现 |
|---|---|
| `change_count()` | 系统无序列号 → **自增计数器**，由「我们自己写入」和「用户手势触发的读取」bump |
| `snapshot()` | 后台/无焦点 → **`read_ok: false`**；前台或手势触发 → 真实读取 |
| `write_text` / `write_image` | `ClipboardManager.setPrimaryClip`，成功回 `WriteOutcome::Written(counter)`，无法确认回 `Failed` |
| `our_marker` | 挂在 `ClipDescription` 的 extras（`PersistableBundle`）里，喂防回环的 app-private marker |
| `concealed` | 映射 `ClipDescription.EXTRA_IS_SENSITIVE`（API 33+）→ 命中即**跳过同步**，与桌面的密码管理器豁免同语义 |
| `transient` | Android 无对应概念 → 恒 `false` |

★ **`read_ok: false` 这条是白捡的**：它本是为 Windows `OpenClipboard` 抢锁失败加的（v0.2.11），语义正是「这次读不到，引擎别推进 `last_change`、别标 unsynced、下次重试」——**正好等于 Android 后台读不到的情形，引擎侧零改动**。

## 3. Android 端形态

- **前台服务**（`foregroundServiceType=dataSync`）承载 Rust 引擎线程（JNI 起 tokio runtime），常驻通知显示同步状态。
- **手机→桌面的三个手势入口**：① 系统分享菜单（`ACTION_SEND` / `SEND_MULTIPLE`）② 快捷设置磁贴一键推送 ③ 常驻通知上的「推送剪贴板」按钮。
- **桌面→手机**：收到远端 clip 即写入剪贴板 + 发通知（点通知可再次复制）。
- **Doze**：申请电池优化豁免；断连由引擎既有的退避重连兜。
- 配置存 app 私有目录（**不是 `~/.config/clipsync/`**）→ `config.rs` 的路径解析要加 Android 分支，或由 Kotlin 侧传入路径。
- 配对：复用 `pairing_ws.rs` 的 SPAKE2 短码流程，Android 侧只是个输入框。

## 4. ★ 必须提前定死的设计点：别重演 v0.7.0 的「两端上限耦合」bug

`MAX_STASH_BYTES` 不只是「我能发多大」，**它同时是接收端校验器的依据**（入站校验 `total > MAX_STASH_BYTES / STASH_CHUNK_BYTES + 64` 即拒收）。

所以 **Android 端绝不能简单把这个常量调小**——那会让桌面发来的大件被 Android **静默拒收**，症状与 v0.7.0 的 relay 分片数上限手写旧值**一模一样**（发送端干等、接收端永远装不满、没有任何错误）。

**MVP 定案**：Android **保持校验上限不变**（照收 chunk 元数据），但**超过本地内存预算（暂定 10MB）的条目只在列表里显示元信息**（名字 / 大小 / 来源设备），不落内存、不下载，UI 明确提示「文件较大，请在桌面端下载」。这样：
- 不动共享引擎的任何常量 → 桌面双端零回归；
- Android 不会 OOM；
- **不产生静默拒收**——用户看得见东西在那儿，只是这台设备不取。

将来真要在 Android 上收大文件，正解是把 `StashEntry.bytes: Vec<u8>` 改成流式落盘（三端共同受益），而不是调小上限。

## 4.5 Stage A 结果：**引擎在 Android 上已跑通**（2026-08-02 实测）

环境：**Pixel 10a · Android 17 · SDK 37 · arm64-v8a**（安全补丁 2026-07-05）· NDK **r29**（SHA-1 与 Google 官方清单核对一致）· 交叉编译 41.9s 出 **6.2MB ARM64 PIE** 可执行文件（rustls/ring 符号 1896 处，TLS 真链入）。

复现脚本 `scratch/android_spike_a2.py`（独立随机 account + group_key，不碰真账号；结束自动删除手机上的二进制与配置——配置里带 relay token）：

| # | 验证项 | 结果 |
|---|---|---|
| 1 | 二进制在手机上执行 + **rustls TLS 连上 relay** | ✅ `connected + hello sent` |
| 2 | **手机 → Mac** 剪贴板同步 | ✅ |
| 3 | **Mac → 手机** 剪贴板同步 | ✅ |
| 4 | 设备名册双方可见 | ✅ `spike-pixel|online ; spike-mac|online` |

**结论：协议、E2EE、名册、双向同步在 Android 上原样可用，relay 与桌面端零改动。** §5 的未知项 #3 就此关闭。

★ 一个被证伪的"假 bug"：初次跑 Mac→手机失败，看着像 Android 侧收不到；加 6s 间隔后立刻通过——真因是**引擎的 3s 本地复制保护窗**（远端 clip 不许覆盖用户刚复制的内容），是设计行为不是缺陷。**测双向同步时两个方向之间必须留 >3s，否则测的是保护窗不是同步路径。**

### 这轮踩的工具坑（下次直接绕开，省 4 次失败重跑）
- **`adb shell "... &"` 永不返回**：adb 会一直等后台进程继承的 stdout/stderr 流关闭，脚本会静默挂死。正解＝用 `subprocess.Popen([adb, "shell", ...])` 长驻托管，结束时 terminate。
- **`pgrep -f clipsyncd` 会匹配它自己** → 误判"有残留进程"。用 `ps -A -o PID,ARGS | grep` 交叉确认。
- **macOS 自带 BSD `nc` 探控制端口收不到回包**（stdin EOF 即关双向）→ 误判"端口不通"。用 Python socket 探。
- `adb push` 的结果写在 **stderr** 不是 stdout → 只读 stdout 会误判"push 失败"。
- 手机侧日志：去掉 `| tee` 后就只剩本地 Popen 捕获的那份，别再去 `adb shell cat` 设备上的文件。

## 4.9 P1/P2 结果：**完整客户端已上机**（2026-08-03 实测）

Pixel 10a / Android 17 上跑通并逐项真机验收（不是"单测绿"）：

| 能力 | 实测证据 |
|---|---|
| SPAKE2 短码配对 | 桌面对话框的短码直接可用；配对后 `restart()` 换账号 |
| 桌面 → 手机（文本 / 图片） | `applied remote` + `write ok=true` |
| 手机 → 桌面（分享菜单文本 / 图片） | 系统分享面板选 Clipsync → Mac 剪贴板取回 **321×247 / (200,40,90) 逐像素一致** |
| 后台运行开关 | 关 → `ServiceRecord` 2→1、无常驻通知；开 → 恢复。重启 app 后设置保持 |
| 自动写入剪贴板开关 | 关 → 只有 `applied remote`、**无** `write ok=`（进列表不进剪贴板）；点条目 → `write ok=true` |

**与本计划的偏差（以实现为准）**：
- §0 写的 **Compose 改成了普通 View + 程序化 drawable**。这个 app 的价值在系统集成，UI 只是四个列表和一排开关；引入 Compose 工具链换不来对应收益。视觉走桌面 D2 配色、**结构走 Material**（底部导航 + 激活指示药丸 + FAB + 原生 `Switch`）。
- §3 写的「申请电池优化豁免」**没做**，换成用户可见的**后台运行**开关（默认开）。理由：耗电是用户自己的取舍，不该由 app 单方面向系统要豁免；关掉后不起前台服务、不常驻，只在 app 打开时同步。
- 另加**自动写入剪贴板**开关（默认开）。关掉后远端内容只进历史列表，点一下才落剪贴板——给不愿意让别的设备随时改本机剪贴板的用户一个出口。

### 这两个开关暴露的两个真 bug（都已修）

1. ★ **`startForegroundService()` 是一个承诺**：调用方必须在 ~5s 内 `startForeground()`，否则系统抛 `ForegroundServiceDidNotStartInTimeException` 杀进程。后台运行=关时我们故意不调 `startForeground` → **启动方式必须同时改成 `startService`**。现由 `SyncService.launch()` 统一按同一个 flag 决策，两处决定不许分开写。
2. ★ **分享 intent 的 URI 授权随 activity 结束就失效**：`ShareReceiverActivity` 把 URI 转交给 service 再读，必然 `has no access`。正解是**趁 activity 还活着就把字节读进缓存**，下游一律只传路径。

### 图标：没有 adaptive icon = 白圈（2026-08-03）

★ 只放传统 PNG mipmap，Android 8+ 会把它当 **legacy icon**：启动器缩小它、垫在一个**系统生成的白色圆底**上。那个白圈不是我们的图标，是平台在说「这个 app 没声明自适应图标」。正解是 `mipmap-anydpi-v26/ic_launcher.xml` 三层（background / foreground / monochrome）。

几何是这件事的全部难点：圆形遮罩只保证 108dp 画布中心 **72dp（半径 36）**可见，而圆角矩形最宽在中部，**约束点是它的四角**——板子横跨 x 36..72 时纵向最多到 y≈78，我第一版写到 87 就被切掉了上下两头（大尺寸下肉眼可见）。现版全部收在半径 32 内，留出可见余量。

单色层（主题化图标）**在设备上没法直接触发**（要启动器开主题化图标），验证办法是临时把 `<foreground>` 指向单色 drawable 构建一次、截图、再改回来——`evenOdd` 挖空写错的话它会渲染成一坨黑块。

常驻通知的小图标同批从系统自带的 `ic_menu_share` 换成 `ic_notification`（同一个 clip 字形）。注意它与 `ic_clipboard` 是两个文件：后者给导航栏用、烘了白色 tint，而状态栏只取 alpha 自己上色。

> 测试口径提醒：`adb shell am start --grant-read-uri-permission` **伪造不出真实 share 授权**（shell 不是授权源），推到 `/sdcard/Android/data/<pkg>/files/` 的文件也因 FUSE 属主是 `shell` 而 EACCES。要验分享路径**只能走真实系统分享面板**（不带 `-n` 让系统弹选择器，再点 Clipsync）。

## 5. 必须在真机 spike 验证的未知项（不要当既定事实用）

本文的 Android API 结论基于 2026-05 前的知识，且 Android 每版都在收紧剪贴板。**编码前先做 spike**：

1. ~~**后台写剪贴板**是否仍被允许？~~ → **✅ 允许**（Android 17 实测 `write ok=true`），「收自动」成立。
2. ~~**快捷设置磁贴 / 透明 Activity 抢焦点读剪贴板**~~ → **✅ 可行**：透明 `ShareReceiverActivity` 走系统分享面板是最可靠入口（内容直接在 intent 里，完全绕开读取限制）。
3. ~~`cargo-ndk` 交叉编译 `ring`~~ → **✅ 已验证通过（2026-08-02，见 §4.5）**，连同整条引擎链路一并跑通。
4. **Doze 下前台服务 + WS 的存活时长**，以及 `dataSync` 服务类型的声明要求。
5. `EXTRA_IS_SENSITIVE` 在主流键盘/密码管理器上是否真的被置位。

## 6. 分期

- **P0 Stage A**（✅ 2026-08-02 完成，见 §4.5）：NDK → cargo-ndk 编出 Android 可执行文件 → adb push 上机 → 与 Mac 双向同步跑通。**全程零行 Kotlin**——因为 `clipsync-daemon` 本来就有 CLI bin target，可直接在 `/data/local/tmp` 运行。
- **P0 Stage B**（下一步，需 JDK+Gradle）：最小 Kotlin 探针 app，测 §5 剩下的 4 项——它们都是按 **app 身份**判定的策略，用 `adb shell`（shell 用户权限不同）探会得到误导性结论，必须有真实 app。
- **P1 MVP**（✅ 2026-08-03 完成，见 §4.9）：JNI 绑定 + 前台服务 + 三个推送入口 + 通知 + SPAKE2 配对 UI + 收纳箱只读列表（小文件可下载，走 SAF 保存）。
- **P2 打磨**（✅ 2026-08-03 完成）：设备列表（含离线设备隐藏）、设置页、图片剪贴板双向、历史列表（缩略图 / 置顶 / 按来源设备署名）、Material 化 UI、后台运行与自动写入两个开关。

## 7. 明确不做

- ❌ 自定义输入法 / 无障碍服务换取「发自动」——用户要换键盘或授高危权限，商店基本过不去。
- ❌ 照搬桌面 D2 **界面结构**到手机（配色沿用，结构走 Material —— 见 §4.9）。
- ❌ 为 Android 改共享引擎的内存模型（见 §4）。
- ❌ 改 relay 或协议。
