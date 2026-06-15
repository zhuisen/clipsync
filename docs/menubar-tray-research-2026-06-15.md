# clipsync 菜单栏/托盘常驻 UX 研究报告（2026-06-15）

来源：deep-research workflow（104 agents / 4.1M tokens）。5 角度 → 22 源 → 108 声明 → 25 条 3 票对抗核查（24 确认 / 1 推翻）→ 综合 20 条，**全部 high 置信（3-0）**。
对标：Apple HIG（菜单栏）、Microsoft Win32 UX Guide / Shell 通知区文档、WebView2 性能文档、Maccy / Raycast / Bartender·Ice / PopClip、Tauri 2 Positioner 插件。

> 每条都按 clipsync **当前代码**标注：✅ 已做 / ❌ 缺口 / ⚠️ 需深改。轻量优先。

---

## 核心结论（summary）

Apple 与 Microsoft 在「常驻」模式上**殊途同归、且正是 clipsync 现有方向**：常驻一个单色托盘/菜单栏图标的后台、不抢焦点 agent，点击或全局热键唤出小面板，失焦自动收起。两点必须注意：
- **macOS 张力**：HIG 默认「点菜单栏图标该弹 *菜单* 不是 popover」，除非功能太复杂——可搜索的剪贴板历史（Maccy 已证明）属于"复杂度例外"，所以 clipsync 的 popover 是**正当偏离**，但应把它当例外、并补一个右键快捷菜单。
- **实现硬细节**：macOS 用**非激活 NSPanel**（不是裸 NSPopover）让控件可用又不前置 app；设 **Accessory 激活策略**（无 Dock 图标）。Windows 微软明确认可 clipsync 的「左键轻量 flyout 失焦收起 + 右键上下文菜单」，但警告托盘**绝不能当 app 启动器**。

---

## A. macOS 菜单栏 / popover

| # | 结论 | clipsync 现状 | 具体改动 |
|---|---|---|---|
| A1 | **Accessory 激活策略 = 无 Dock 图标、后台 agent、不抢焦点**（== LSUIElement）| ❌ **缺口**：当前是普通窗口 app，显示 Dock 图标 | Tauri 2 设 `app.set_activation_policy(ActivationPolicy::Accessory)`（或 tauri.conf）。剪贴板工具该做后台 agent。**高价值、改面小** |
| A2 | 菜单栏图标必须**单色 template**（黑+透明），系统自动适配深浅栏+选中态；安全区 ~22pt | ❌ **缺口**：当前用彩色 app 图标当托盘图标，菜单栏里不够 native | 出一张单色 template 图标（@1x/@2x），`TrayIconBuilder` 设 `icon_as_template(true)`。**改面小、立刻 native** |
| A3 | NSStatusItem 是常驻后台 app 暴露图标的标准机制（运行即在、非前台也在）| ✅ 已做（Tauri tray）| — |
| A4 | **别用裸 NSPopover**——交互控件会抢焦点；用**非激活 NSPanel** 让控件可用又不前置 app | ⚠️ **需深改**：clipsync popover 是 Tauri 普通窗口，show 时会抢焦点（靠 Focused(false)→hide 收起）。Tauri 改非激活 panel 较深 | 进阶项：研究 Tauri/wry 的 nonactivating 窗口 flag（macos-menubar-app 范式）。风险中，可后置 |
| A7 | 点图标应直接进**可搜索 type-to-filter 列表**（非静态菜单）——Maccy 验证 | ✅ 已做（点托盘→popover 搜索列表）| 但按 A1 建议**补右键 NSMenu**快捷项（设置/清空/退出），尊重「菜单优先」 |
| A6 | 标准唤起 = 可配全局热键（Maccy 默认 ⇧⌘C）| ✅ 已做（默认 ⌘⇧V，可配）| — |

## B. Windows 托盘 / 常驻 / 唤醒

| # | 结论 | clipsync 现状 | 具体改动 |
|---|---|---|---|
| B9 | 通知区**绝不能当 app 启动器**（那是开始菜单/任务栏的活）——微软权威反模式 | ✅ 合规（托盘只做常驻 + 唤面板）| 守住，别加"启动其它程序"类入口 |
| B10 | **左键单击 → 轻量 flyout 贴托盘弹出 + 失焦 light-dismiss** ——微软明确认可 | ✅ 已做（左键 toggle popover + Focused(false)→hide）| — |
| B11 | **右键 → 标准上下文菜单**；左键 = 面板 | ✅ 已做（`show_menu_on_left_click(false)`，右键出 show/quit）| — |
| B12 | flyout 定位贴通知区/点击坐标，用 `CalculatePopupWindowPosition` 保证不出屏 | ⚠️ 当前手算 `x/y`（仅按 tray position 偏移），未防出屏 | 用 Positioner 插件（见 C17）替代手算，自动处理屏幕边缘/多屏 |
| B13 | 通知/toast 只用于异步、非关键、可忽略信息；即时结果留在 app 内；托盘模型给"无自有 UI 的后台进程" | ✅ 合规（用 app 内 toast，不滥发系统通知）| — |
| B14 | **WebView2 是 Chromium 多进程**（browser+renderer+GPU），多实例吃内存——必须避免重量级常驻窗口、最少化 WebView 实例 | ⚠️ clipsync 单 WebView、hide 不 destroy（好），但隐藏时仍占内存 | 见 B15/B16 |
| B15 | 隐藏的 popover 设 `CoreWebView2.MemoryUsageTargetLevel = Low` 释放内存，激活时恢复 Normal | ❌ **缺口（轻量机会）** | 需经 wry 拿到 CoreWebView2 控制器调用——Tauri 抽象层下较绕，作为轻量优化项 |
| B16 | 隐藏时 `CoreWebView2.TrySuspendAsync()` 挂起渲染器（停脚本/计时器、释放内存），恢复时 Resume——**最强隐藏态省内存杠杆** | ❌ **缺口（轻量机会）** | 同上，需 wry 级访问；best-effort。**Windows 轻量化首选** |

## C. 跨平台 + 轻量原则

| # | 结论 | clipsync 现状 | 具体改动 |
|---|---|---|---|
| C17 | Tauri 2 官方 **Positioner 插件**（`tauri-plugin-positioner`）有 `TrayBottomRight`/`TrayCenter` 等托盘相对位，省掉手算锚点 | ❌ 当前 macOS/Windows 都手算 | 接入 Positioner 插件（替代 main.rs on_tray_icon_event 里的 `position.x - 190*scale`），两端通用、更稳。**中等、收益高** |
| C18 | Positioner 需在 `TrayIconBuilder.on_tray_icon_event` 里调 `tauri_plugin_positioner::on_tray_event(...)` 缓存托盘位（+ tray-icon feature）| — | 接入时按此接线 |
| C19 | macOS 设 Accessory 策略（同 A1）后台 agent 无 Dock | ❌ 缺口 | 同 A1 |
| C20 | **跨平台默认用 tray-popover，普通窗口只留给偶发的设置/全历史查看**；保持单 WebView、hide-not-destroy、隐藏时释放内存 | 🟡 clipsync 有双模式但**默认是 window**（panel_mode 默认 "window"）| 产品决策：是否把 popover 设为默认常驻形态、window 仅作"全历史/设置"。可选 |

## 被推翻（勿采用）
- 「Windows 通知区标准模型是：右键菜单 + 悬停 tooltip + **双击激活主窗体**」——3 票核查 **1-2 否决**。别依赖双击；**左键=面板** 才是当前推荐。

## 关键 caveats
- 微软 Win32 UX Guide（winenv-notification / mess-notif）标注「为 Win7 写、未更新」——微软自己说「原则上仍适用」，且 WinUI light-dismiss Flyout + Win11 原生 flyout 印证了**定位与 light-dismiss 原则**，但**具体视觉呈现已旧**。Shell 通知区页 + NotifyIcon API 页是 2025 现行。
- macOS 24pt 菜单栏高是 HIG 名义值；刘海屏/缩放下实际 27-43pt，**图标按 ~22pt 安全区设计**，别死磕 24pt。
- 「About Status Bars」是 archive 文档，早于 NSStatusItem.button（10.10+）——能力仍成立但首选 API 已演进。

## 来源（多为一手厂商/规范）
- https://developer.apple.com/design/human-interface-guidelines/the-menu-bar
- https://bjango.com/articles/designingmenubarextras
- https://developer.apple.com/documentation/appkit/nspanel
- https://github.com/p0deje/Maccy
- https://learn.microsoft.com/en-us/windows/win32/shell/notification-area
- https://learn.microsoft.com/en-us/windows/win32/uxguide/winenv-notification
- https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/performance
- https://learn.microsoft.com/en-us/dotnet/api/microsoft.web.webview2.core.corewebview2.trysuspendasync
- https://v2.tauri.app/plugin/positioner/
- https://github.com/ahkohd/tauri-macos-menubar-app-example

## 建议落地顺序（轻量优先）
1. **A1/C19 Accessory 激活策略**（无 Dock、后台 agent、不抢焦点）—— 改面最小、最 native。
2. **A2 单色 template 托盘图标** —— 立刻菜单栏 native。
3. **C17/C18 Positioner 插件** —— 替手算定位，两端更稳、防出屏。
4. **B15/B16 WebView2 隐藏态挂起/低内存** —— Windows 轻量化（需 wry 级访问，较绕）。
5. **A4 非激活 NSPanel** / **C20 popover 设为默认** —— 进阶/产品决策，后置。
