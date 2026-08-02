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

## 5. 必须在真机 spike 验证的未知项（不要当既定事实用）

本文的 Android API 结论基于 2026-05 前的知识，且 Android 每版都在收紧剪贴板。**编码前先做 spike**：

1. **后台写剪贴板**是否仍被允许？写入时系统是否弹提示/限制？（决定「收自动」能不能成立）
2. **快捷设置磁贴 / 透明 Activity 抢焦点读剪贴板**是否仍可行？（决定「发手动」的入口形态）
3. ~~`cargo-ndk` 交叉编译 `ring`~~ → **✅ 已验证通过（2026-08-02，见 §4.5）**，连同整条引擎链路一并跑通。
4. **Doze 下前台服务 + WS 的存活时长**，以及 `dataSync` 服务类型的声明要求。
5. `EXTRA_IS_SENSITIVE` 在主流键盘/密码管理器上是否真的被置位。

## 6. 分期

- **P0 Stage A**（✅ 2026-08-02 完成，见 §4.5）：NDK → cargo-ndk 编出 Android 可执行文件 → adb push 上机 → 与 Mac 双向同步跑通。**全程零行 Kotlin**——因为 `clipsync-daemon` 本来就有 CLI bin target，可直接在 `/data/local/tmp` 运行。
- **P0 Stage B**（下一步，需 JDK+Gradle）：最小 Kotlin 探针 app，测 §5 剩下的 4 项——它们都是按 **app 身份**判定的策略，用 `adb shell`（shell 用户权限不同）探会得到误导性结论，必须有真实 app。
- **P1 MVP**：UniFFI 绑定 + 前台服务 + 三个推送入口 + 通知 + SPAKE2 配对 UI + 收纳箱只读列表（小文件可下载，走 SAF 保存）。
- **P2 打磨**：设备列表、设置页、图片剪贴板双向、历史列表。

## 7. 明确不做

- ❌ 自定义输入法 / 无障碍服务换取「发自动」——用户要换键盘或授高危权限，商店基本过不去。
- ❌ 照搬桌面 D2 界面到手机。
- ❌ 为 Android 改共享引擎的内存模型（见 §4）。
- ❌ 改 relay 或协议。
