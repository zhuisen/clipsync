你是资深 Rust + Tauri 2 + 前端安全工程师。下面是 clipsync 的前端重构代码：把 UI 从 egui 换成 **Tauri 2 webview（液态玻璃 HTML/CSS/JS）**，Rust 引擎(clipsync-daemon)不变作后端，新增配置面板 + 收纳箱 + 引擎可调 flags。

请**对抗式找 bug**——重点是我无法 runtime 验证的 Tauri 命令桥接、前端 invoke 调用、引擎 flags 并发、relay stash。逐条给：文件:行为、为什么是 bug、怎么修。不要泛泛夸。

特别关注：
1. **Tauri 2 API 用法是否正确**：generate_handler/State/async command(add_stash 用 State<'_> 跨 await)/tray(on_tray_icon_event)/window close-to-tray(prevent_close)/window-vibrancy/withGlobalTauri。有没有会 panic 或命令调不通的？
2. **前端 ↔ 后端契约**：app.js 用 `window.__TAURI__.core.invoke` 调命令，参数名(key/id/on/patch/path)与 Rust 命令签名是否对得上？drag-drop 事件名 `tauri://drag-drop` 与 payload.paths 是否正确？get_state 轮询(800ms)发大 base64 图片有无性能/内存问题？
3. **引擎 flags 并发**：sync.rs 里 paused/image_sync/history_cap 用 AtomicBool/Usize，poll_clipboard/apply_event 读取；config 面板 set_config 写。有无竞态/逻辑错(如 image_sync 关闭时 image+text 混合的处理、paused 时 last_change 已更新导致恢复后漏同步)？
4. **收纳箱**：relay 内存保留 stash(无上限/无 TTL)会不会内存爆？stash 加解密(stash_aad bind id+origin)安全吗？UI 删除与 relay 广播一致性？
5. **资源/安全**：clipboard 两个 backend 实例(engine + UI)同时操作系统剪贴板有无冲突？base64 data URL 注入 innerHTML 有无 XSS(esc 是否覆盖图片 src)？config.json 明文存 token/group_key？
6. 关窗口=隐藏(prevent_close)后引擎线程继续；退出只经托盘——有没有进程无法退出/僵尸？

输出按文件分组列 bug（高/中/低）。下面是代码：

---

