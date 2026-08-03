# iOS 客户端方案（2026-08-03）

> 目标：让 iPhone / iPad 加入现有同步组。**relay 与协议一行不改**（这条比 Android 那次更需要守，见 §4）。
> 本文是计划，不是现状。落地后现状并入 `docs/ARCHITECTURE.md`。
> ⚠️ 本文的 iOS API 结论基于 2026-05 前的知识，且**未能在线核实**（写作时搜索不可用）。苹果这两块规则逐版收紧，**动手前先按 §5 复核**。

## 0. 先说结论：能做，但产品形态明显弱于 Android 版

| | Android（v0.8.0 已发） | iOS（本方案） |
|---|---|---|
| 后台常驻 | 前台服务，WS 长连 | **无等价物**。进后台数秒被挂起；后台模式是白名单，没有一条允许长连接 |
| 收（自动写剪贴板） | ✅ 真·自动 | ❌ **仅 app 在前台时**。写剪贴板本身不受限，但进程得活着 |
| 发（读剪贴板） | 分享菜单绕开限制 | 更紧：iOS 16 起程序化读通用剪贴板**弹「允许粘贴？」**，除非走系统粘贴控件或内容是本 app 写的 |
| 自动同步截图 | ✅（MediaStore 回调） | ❌ 照片库变更通知同样要 app 在跑 |

**所以 iOS 版 ≈ Android 上「后台运行=关」那一档，而且是唯一档。**「桌面复制完、手机上直接能粘」这个 Android 版最有价值的行为，在 iOS 上做不到。

**这不是可以靠努力绕过去的**，是平台的进程模型决定的。任何声称能做到的方案都要么在骗自己（静默推送，见 §4），要么在滥用某个后台模式（会被审核拒，也会被系统杀）。

## 0.1 待用户拍板（做之前必须定）

| 决定 | 选项 | 影响 |
|---|---|---|
| **有没有真机** | iPhone / iPad / 都没有 | 没有真机 = 只能在模拟器验，而模拟器**测不出**本方案最关键的几件事（粘贴提示的真实表现、后台挂起时机、与 Universal Clipboard 的相互影响）。按本项目「真实验收 > 测试绿」的口径，无真机不应发版 |
| **分发方式** | 免费个人签名 / $99 开发者账号 | 免费签名 **7 天过期**，每周要插线重签；$99/年才有 TestFlight（构建 90 天）或 ad-hoc（100 台/年） |
| **是否接受「打开才同步」** | 接受 / 不接受 | 不接受则本方案不成立，应直接放弃 iOS 版 |

## 0.2 先确认这件事值不值得做

**Universal Clipboard 已经免费做掉了 iPhone ↔ Mac 的剪贴板同步**（同 Apple ID + 蓝牙/Wi-Fi，系统级、后台可用，比本方案能做到的任何形态都好）。

所以 Clipsync iOS 版的**真正增量只有两条**：
1. iPhone ↔ **Windows**
2. iPhone ↔ **Android**

如果你的实际需求只是 iPhone ↔ Mac，**不该做这个**。

## 1. 引擎移植：和 Android 一样，不是难点

- 依赖全是纯 Rust，`aarch64-apple-ios` / `aarch64-apple-ios-sim` 都是 Rust 一等目标。
- `ring` 要用 iOS SDK 编 C/asm —— 这是唯一需要目标 C 工具链的依赖，**因此必须装完整 Xcode**（Command Line Tools 不带 iOS SDK）。
- ★ 注意一个 Android 那次没有的坑：`objc` 依赖当前被 `[target.'cfg(target_os = "macos")'.dependencies]` 圈住，而 **iOS 也是 Apple 平台但 `target_os = "ios"`**——它不会自动继承 macOS 分支。而且 **`UIPasteboard` ≠ `NSPasteboard`**（不同框架、不同 API、没有 `changeCount` 之外的共同点），所以 `platform/macos.rs` **不能复用**，要新写 `platform/ios.rs`。

协议、E2EE、HLC 冲突解决、SPAKE2 配对、分片传输、防回环全部原样复用。

## 2. Clipboard trait 在 iOS 上怎么映射

沿用 Android 那套**邮箱式后端**（`platform/android.rs` 的结构可直接照搬）：引擎不碰任何平台 API，只在 mailbox 收发，由 Swift 侧搬运。

| trait 成员 | iOS 实现 |
|---|---|
| `change_count()` | `UIPasteboard.general.changeCount`（**iOS 原生就有**，比 Android 强：不用自造计数器） |
| `snapshot()` | 前台且用户已授权 → 真实读取；否则 **`read_ok: false`**（复用 Windows 抢锁失败那条语义，引擎零改动） |
| `write_text` / `write_image` | `UIPasteboard.general.string / .image`，**不弹提示**（写是自由的） |
| `our_marker` | iOS 无 clip extras 概念 → 退回**内容指纹**判回环（引擎已有 `image_fp` / `current_content_fp`，够用） |
| `concealed` | `UIPasteboard.setItems(_:options:)` 的 `.localOnly` + `.expirationDate`；读侧无对等标记，密码管理器豁免只能靠 `detectPatterns` 猜 → **能力弱于桌面与 Android，要在 UI 讲清楚** |
| `transient` | 用 `.localOnly` 表达 |

## 3. iOS 端形态

- **主 app**：前台时跑引擎（tokio runtime 在一个后台线程），进后台即断连、下次进前台重连。引擎既有的退避重连逻辑正好覆盖。
- **发（手动）三个入口**，按可靠性排序：
  1. **Share Extension**（系统分享菜单）—— 最可靠，内容直接在 extension 的 item provider 里，**完全绕开剪贴板限制**，和 Android 的分享菜单同构。★ 但 extension 是独立进程且内存上限很低（~120MB 量级），**大文件必须流式处理，不能整份进内存**。
  2. **`UIPasteControl`**（iOS 16+）—— 系统渲染的粘贴按钮，用户点一下即授权一次，**不弹 alert**。这是 app 内「发送本机剪贴板」按钮的正解，别用普通按钮 + 程序化读（那会弹提示）。
  3. **App Intents / 快捷指令** —— 用户可自建「轻点背面两下 → 发送剪贴板」。比打开 app 快得多，是 iOS 上体验最好的一键发送。★ 但**不能**用快捷指令自动化做「剪贴板变化时触发」——没有这个触发器。
- **收**：仅前台。进前台时拉取并写剪贴板。
- **配置**：App Group 容器（主 app 与 Share Extension 共享），**不是** `~/.config/clipsync/`。`config.rs` 要加 iOS 分支或由 Swift 传入路径（照 Android 的做法）。
- **配对**：复用 `pairing_ws.rs` 的 SPAKE2 短码，iOS 侧只是个输入框。

## 4. ★ 必须提前定死的设计点

1. **绝不为 iOS 给 relay 加 APNs 推送**。静默推送（`content-available`）能换几十秒后台运行，但代价是 relay 要存 device token —— **直接破坏「relay 无状态、只见密文」这条架构底线**，而且 iOS 会按电量与使用频率节流、不保证送达，结果是"有时同步有时不同步"，比明确的"打开才同步"更糟。**宁可产品弱，不要架构烂。**
2. **绝不调小 `MAX_STASH_BYTES`**（与 Android 同一条）：它同时是入站校验依据，调小 = 静默拒收桌面大件。超本地预算的条目只显示元信息。
3. **Share Extension 的内存上限是硬约束**，不是建议值。超限直接被系统 kill，且没有错误回调 —— 症状会是"分享了但什么都没发生"。大文件要么流式，要么在 extension 里只落盘、回主 app 再发。
4. **不要试图用后台模式续命**（audio / location / VoIP 那几个）。审核会拒，用户电量会炸，且随时可能被系统收回。

## 5. 必须在真机 spike 验证的未知项（不要当既定事实用）

**先核实、再编码**——本文这几条都是"决定产品能不能成立"的：

1. **iOS 16+ 程序化读剪贴板的确切行为**：什么情况弹提示、`UIPasteControl` 是否真能免提示、`detectPatterns` 能拿到什么。
2. **进后台后引擎存活多久**（预期数秒），以及从后台回前台重连要多久 —— 决定"打开才同步"体验上能不能忍。
3. **Share Extension 的实际内存上限**与超限表现。
4. **`UIPasteboard.changeCount` 在后台是否可读**（若可读，进前台时能少一次无谓拉取）。
5. **与 Universal Clipboard 的相互影响**：两套同步同时开着会不会互相打架（Handoff 写入是否会被我们再广播一次，形成跨系统回环）。★ 这条在模拟器上测不出。

## 6. 分期

- **P0 Stage A（可在无真机、无付费账号下完成）**：装 Xcode → `rustup target add aarch64-apple-ios-sim` → 编出静态库 → 最小 SwiftUI app 在**模拟器**跑通引擎 + 与 Mac 双向同步。这一步能证明"引擎能在 iOS 上跑"，但证明不了 §5 的任何一条。
- **P0 Stage B（需真机）**：把 §5 五条逐条测掉。**结论可能反过来推翻本方案**，别先写业务代码。
- **P1 MVP**：主 app（历史列表 / 设备 / 设置 / 配对）+ Share Extension + `UIPasteControl` 发送按钮。
- **P2**：App Intents 快捷指令、收纳箱只读列表。

## 7. 明确不做

- ❌ **APNs / 后台模式续命**（见 §4.1、§4.4）。
- ❌ 为 iOS 改 relay 或协议。
- ❌ 照搬桌面 D2 或 Android 的界面结构到 iPhone（走 SwiftUI 原生结构，配色沿用 D2）。
- ❌ 承诺"后台自动接收"。文案上要明确写"打开 app 即同步"，否则用户会当成 bug 报。
- ❌ 上架 App Store（当前 macOS 版都未公证；上架是独立议题，且沙箱会撞现有的 `~/.config` 与 LaunchAgent 设计）。
