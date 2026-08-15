# 三方评审：出站静默事故与两处修复（2026-08-15）
> grok-4.6 (xhigh) / kimi / codex 三家独立评审，材料见 `scratch/review/`（gitignored）。
> 本文只留**经我核实过**的结论与由此产生的改动。

## grok-4.6 xhigh 原文摘录

```
先读相关技能和源码，再对照你的硬约束、修改 2 和防回环闩单独核对。硬约束和防回环都要从源码对上，先把 relay 读循环、客户端 select、以及 `poll_clipboard` 相关路径读全。推论的关键漏洞在于「WS 保活」和「select tick / `poll_clipboard`」是不是同一条路径。接着把两边的 ping/pong、读循环和防回环闩读完。relay 自己每 30s 发 WS ping，这会拆掉「连着 ⇒ 250ms tick 一定在跑」这条链。接着核对 tungstenite 是否把 Ping 交给应用层，以及 `last_rx` / 防回环闩的写入点。判断先说：**硬约束的最后一跳过满了；修改 2 方向对，但你给的安全网不是真安全网，而且会引入一个窄回归；修改 1 在出事的那台 Tauri app 上基本是空操作。** 事故本身仍然没有结案。

---

## Root cause

还没有。被破坏的不变量可以写成两句，但你现在只钉住了第二句：

1. **本机用户复制必须变成一条到达 relay 的 `event`（或留下可见的本地拒绝理由）。**
2. **入站存活时钟只能由对端的入站帧推动，不能由本端 send 成功推动。**

修改 2 保护的是 2。事故破坏的是 1。两者形状相似（online、零出站），不是同一个洞。

---

## 1. 硬约束：最后一跳不成立

**成立的部分：**

- `disconnect` 在无条件 defer 里，重连后没有第二条 disconnect，relay 的 `ReadMessage` 循环还在。
- 保活不是客户端 JSON `ping`。relay writer **自己每 30s 发 WS Ping**（`pingPeriod`），`pongWait=75s`，只靠 `PongHandler` 续期。
- tungstenite 0.24 读到 Ping 会排队自动 Pong，并且 **yield `Message::Ping`**。客户端 `read.next()` 分支在 match 之前就写 `last_rx`，`Some(Ok(_))` 把 Ping 吃掉。所以「没断」⇒ **客户端的 `read.next()` 至少每 75s 被 poll 一次**。Caddy 升级后是 byte-copy，不是 WS 终结器；灰云 Cloudflare 也不是。Pong 来自客户端进程，不是代理代答。

**不成立的部分：从「读循环活着」推不出「`poll_clipboard` 被调用了约 1600 次、每次返回 None」。**

你漏了三层。

### 洞 A：relay 日志证明不了出站应用帧

`case "ping"` 不打日志。重连之后你只知道 **控制帧（WS pong）还在**。JSON ping、clip event 有没有离开那台机器，relay 侧对前者是盲的。  
「1600 次 None」把「没有 `event` 日志」直接等同于「生产者返回了 None」。中间至少还有：`poll` 产出了帧 → `try_send` 进了 16 槽队列 → writer `feed`/`flush` 成功（只证明交给了内核 / Clash）→ 对端 `handleEvent`。  
出站文本 clip 很小，整段吞掉的概率低，但 **这不是证明，是偏好**。

### 洞 B：同一条 `select` 只保证「任务没卡死超过 75s」

Ping 和 `poll.tick()` 确实在同一个 `tokio::select!` 里。任务若卡在某个分支 >75s，pong 会停、连接会断。所以任务在回 select 顶部。  
回了顶部，250ms timer 按理会响。**「约 1600 次」是上限估计，不是推导出来的计数。** 若 `handle_server` 在处理对端大图（decode + `write_image`）上每次吃掉几百毫秒，tick 次数会少一截。方向对，精度不对。

### 洞 C（你自己在 `memory.md` 里写过，但没套回这条时间线）

01:50:10 那条 `connect` **只证明 `device_id=38cca12d` 的一条 WS 活着**。

- relay **允许同一 `device_id` 多条 conn**（`joinDevice` 只是 `conns++`，不踢旧连接）。
- connect 日志不打 IP、不打 label、`base_cursor` 是房间 cursor 不是客户端 `hello.last_cursor`。
- 01:49:37 → 01:50:10 隔了 **33s**。健康重连是 session 活过 5s 后 sleep **800ms**。33s 更像 `connect_retry` 的 8s 超时在叠，或 **另一个进程顶着同一个 uuid 上来了**。

探针复制整份 `config.json`（甚至 `watermark.json`）会原样占用这个身份，mock / 空剪贴板的 `changeCount` 冻结，名册照样 online，真机复制在 OS 层完全正常。这能完整复制事故形状，而且 **`poll_clipboard` 连那台 Macbook 的 pasteboard 都没在看**。  
这不是抬杠：这是你已经登记过的方法论坑。没有客户端 IP/label/进程证据之前，不能把 01:50:10 之后的静默自动记在 Macbook 的 `poll_clipboard` 头上。

所以第四种解释不只在 `poll` 内部。在进 (a)(b)(c) 之前，先排除「online 的那条连接不是用户正在复制的那个进程」。

---

## 2. 修改 2：方向对，理由错，有窄回归

**不要靠 `WRITER_QUEUE_RESERVE` 给这条改动背书。**

`last_rx` 在补丁之后的合法写入点只剩：session 开始，以及 `read.next()` 收到任意一帧（含 `Message::Ping`）。relay 每 30s 的 WS Ping 已经是入站帧，30 < 40。上传期间 relay→该客户端的 writer 几乎空闲，Ping 插得进去。  
**大件上传不再误触发 liveness 的真正原因是这条入站 Ping，不是 reserve，也不是 JSON pong。**

你依赖的那条链有三处不成立：

| 你的假设 | 实际 |
|---|---|
| reserve 保证 ping 出得去 | pump 在 `capacity() <= 6` 时停。同一条 select 上的 **resend 可以一次抽干那 6 个空位**（outbox 最多 32）。reserve 不是 ping 专属。 |
| JSON pong 会回来刷新 `last_rx` | `case "ping"` 走 **`deliverLossy`**，队列满就丢。而且根本不需要它：WS Ping 已经在刷新。 |
| 上传时入站不会静默超过 40s | 上传路径上对。**收大图时不对。** |

回归在收，不在发。

`read.next()` 要等整帧到齐才 yield。30MB 图在线上约 54MB。relay `writeWait=30s`，`pingPeriod=30s`，`LIVENESS_TIMEOUT=40s`。最坏情况：上一帧 Ping 已过去 ~29s，对端开始推一张大图，relay writer 被这次 `WriteMessage` 占住、插不进 Ping；客户端卡在读这帧，`last_rx` 不更新。watchdog 是另一个 select 分支，**读还没完成也能开火**。slack 只有 ~10s，和 `writeWait=30s` 对不上。

旧逻辑用 writer drain 刷新 `last_rx`，碰巧盖住了这个洞（上传/JSON ping 仍在走 writer）。你拆掉它是对的——半开 + Clash TUN 本地 ACK 会把「我们在发」洗成「对端还在」。但拆完之后，**40s 对 30s+30s 不够**。

上传期间入站真静默 >40s 的场景：relay 到客户端的路径已经死了（含 Ping）。这时重连是对的。JSON ping 饿死本身几乎不会单独造成这件事。

**建议：留下修改 2，把 `LIVENESS_TIMEOUT_MS` 抬到 ≥ `pingPeriod + writeWait`（70s，或直接对齐 relay 的 75s `pongWait`）。** 不抬的话，慢链路上收一张大截图会误重连，journal rewind，正好是你以为不会复发的「上传被重连切死」——只是触发器从「发送大件」换成了「接收大件」。

测试 `outbound_progress_alone_does_not_keep_liveness_alive` 只测了纯函数，**没有锁住 `last_rx` 的写入点**。注释里的 I-half-open 比测试真的保证的要多。`last_rx` 字段注释和 poll 分支里「drain 即刷新 liveness」的注释还是旧的，`ARCHITECTURE.md` 收纳箱那一段也还是旧的，下一读者会按旧语义改回去。

---

## 3. (a)(b)(c) 哪个像，怎么一次切开

先把范围说完整。`poll` 返回 None 不止你列的三条：

- cheap gate（你的 b）
- `paused`（a）
- concealed / transient（已有 `debug!`，你没算进去）
- 空/超长文本、无可同步内容（c）
- `is_own_write`（已有 `debug!`，见第 5 节）
- 超大图 / 非正规文本（已有 `warn!`）
- `make_event` 失败（现在 `error!`）

**在「用户确实在 general pasteboard 上产生了新世代」这个前提下，(b) 最像。**  
(a) 能解释全部症状，但那台机器刚正常广播了 2 小时 43 条，`paused` 只来自 UI 的 `sync_enabled`。要成立，必须在 01:47:45 之后有人把开关扳掉。没有这个观测就别把它当主假设。  
(c) 吃不下「复制 + 截图」：文本走 utf8，图走 `public.png`。两种同时全空，除非 `image_sync` 关了且文本也没有——那是设置问题，不是格式问题。concealed 能吃密码管理器，吃不了普通截图。

(b) 在这台进程模型上有具体机制：引擎跑在 **tokio 多线程 runtime，不是 AppKit 主线程**。`change_count()` / `snapshot()` 每次 `generalPasteboard`。这条路径已经工作了两个小时，重连不会换线程，所以「为什么正好在 01:50 冻住」没有因果。它仍然是**唯一能让多次互不相同的复制/截图全部变成廉价闸命中的内部解释**。

一次性区分，不要等心跳（见第 4 节，心跳在 Tauri 里看不见）：

1. **先看那台机器自己的历史面板。**  
   `push_history` 只在 `poll` 成功构造 frame 之后。有新的「自己」条目、relay 没有 → 生产者活着，帧死在 writer/Clash/半开出站（硬约束的洞 A）。没有新条目 → 变化在 `poll` 里被吃掉，或 online 的根本不是这个进程（洞 C）。
2. **看设置里同步开关。** 关着就是 (a)，当场结案。
3. **复制两段不同的 ASCII（`PROBE-1` / `PROBE-2`），间隔 >5s。** 两段都不进历史 → 不是 5s 指纹窗。再在这台机器上用一段独立的 `changeCount` 读取（Python `AppKit` 或小 CLI，**别复用 clipsync 的后台线程**）对着同一轮复制看 OS 计数。OS 动、app 历史不动 → (b)。OS 动且你能证明引擎线程也看到了新计数 → 才是 (c)/concealed/own_write。

不要用「再复制一次看 relay」当实验，那个结果你已经有了。

---

## 4. 两个修改自己的 bug

### 修改 1 是空操作（对这次事故的目标进程）

`clipsync-tauri` **没有 `tracing_subscriber`，也没有 `tauri-plugin-log`**。CLI daemon 才 `fmt().with_env_filter(RUST_LOG || "info")`。  
出事的是菜单栏 app。引擎里所有 `debug!` / `info!` / `error!` 在那个进程里没有 subscriber，全部扔掉。

即便以后补上 subscriber，默认也是 info：你新加的 3 条静默路径和 60s 心跳全是 `debug!`。`is_own_write` / concealed 本来就是 `debug!`。下一台 Macbook 复现时你还是两眼一抹黑。

这不是风格问题。这是修改 1 的验收条件（「下次几秒内定案」）没满足。

另外两处诊断写错了：

- 「无可同步内容」里的 `had_text = snap.text.is_some()` **恒为 false**——你已经在 `else if let Some(text) = snap.text` 失败之后。`if let (true, Some(png)) = (allow_image, snap.image)` 还会把 `snap.image` 先 move 掉，连 `has_image` 都 log 不了。真正该在分支前抓的是 `image_sync`、有没有图、有没有 TIFF-only。现在这行日志区分不了「TIFF 截图」和「空剪贴板」。
- 心跳没打 `os_change == last_change` 这个布尔。两个整数对人眼对 60s 采样不够。

`make_ev
```

## kimi 原文摘录

```
• This is a code review task. The user wants me to review their incident analysis and two patches. I need to read the actual source code: sync.rs (~3000 lines), macos.rs, main.go relay. This is substantial — I should delegate deep reads to subagents, but I also need to verify key claims myself. Let me think about what to check:

  1. Relay: verify `main.go:1070-1072` PongHandler is the only SetReadDeadline refresh; disconnect log at :1064 in unconditional defer; app-level ping at :1110 doesn't refresh.
  2. sync.rs: poll_clipboard gate logic, note_writer_progress, liveness_expired, WRITER_QUEUE_RESERVE, ping sending, is_own_write / current_content_fp 5s window / set_current / image_fp / clipboard_local_unsynced (the uncovered dimension #5).
  3. macos.rs: changeCount / snapshot semantics.

  The hard-constraint inference: no second disconnect ⟹ TCP alive ⟹ read loop alive ⟹ select loop running ⟹ poll_clipboard called ~1600 times returning None. Potential holes:
  - PongHandler refreshes read deadline, but does the client's read loop actually poll? tungstenite auto-pong happens inside read. If the client read loop were stuck, pongs wouldn't be sent, server would time out and disconnect (log). Correct.
  - But wait — tungstenite auto-pong: actually in tokio-tungstenite, pong replies happen when the stream is polled. But there could be a scenario where... Actually another possibility: the client's read task is alive but the *clipboard polling* happens in the same select loop — if poll_clipboard is called but blocks? It returns None anyway.
  - Fourth possibilities: 
    - poll_clipboard is called but the frame IS produced and dropped between poll and send — e.g., try_send Full (dropped?), or make_event succeeded but the frame never leaves. Actually the patch notes try_send on out_tx. If queue full... but then writer would drain and relay would see something? No—try_send Full drops the frame. But that requires the queue to be full continuously for 7 minutes, which means writer not draining, which would... hmm, writer stall detection → reconnect. But note: their patch changed note_writer_progress — before the patch, writer progress refreshed last_rx. Anyway.
    - Another: the event is sent but relay drops it silently (e.g., oversized frame rejected, or account mismatch). Relay only sees ciphertext; maybe relay rejects due to quota or size and logs nothing at that level. The user says relay logs showed zero events. But did relay log dropped frames? Need to check main.go for silent drop paths.
    - The clipboard watch could be on a different code path — maybe on macOS they use a separate watcher thread rather than polling in the select loop? Need to check macos.rs: does change_count() read NSPasteboard directly each call (cheap gate)? If change_count() reads the pasteboard fresh each call, hypothesis (b) "changeCount frozen in-process" — NSPasteboard changeCount is per-process cached? Actually changeCount is a property read from the system; there's a known issue where it can be stale? Not typically.
    - Another fourth possibility: poll_clipboard is called, detects the change, but `st.is_own_write(marker, fp)` misfires — that's dimension 5 (latch). Or step 9 make_event silent `?`. Also `concealed/transient` — if the clipboard content has transient/concealed types persistently (e.g., user copying from a password manager, or screenshot tool sets transient types). But user copies were normal.
    - Also: select loop might not run poll_clipboard if a different branch is starved... 250ms tick.
    - Big one: tungstenite auto-pong doesn't require the app read loop to be polled? Actually in tokio-tungstenite, pongs are sent when the stream is flushed/polled. If the app never reads, pongs queue but flush happens on poll of the stream. Hmm, but there's also the possibility that the relay's PongHandler refreshes deadline even if pongs are automated... both sides need polling. The user's inference seems broadly right, but there's a subtlety: tokio-tungstenite responds to pings automatically when the WebSocketStream is polled for reading. If the client's read branch is being polled (select loop alive), pongs flow. OK.

    - Alternative fourth explanation: the events were sent but the relay attributed them... no, relay shows zero events from that device.
    - Another: `paused` flag — hypothesis (a).
    - Another: macOS pasteboard changeCount monotonic per process? There's a real known macOS behavior: `NSPasteboard.changeCount` can fail to update if the process holds a stale pasteboard reference? Not common. But screenshots: screenshots go to clipboard only if user copies them; screenshot saves to file by default... user said "复制和截图" — screenshots with Cmd+Ctrl+Shift+4 copy to clipboard.
    - Another candidate: the app had two clipboard instances or the clipboard object became stale after sleep/wake. The device disconnected at 01:49:37 and reconnected at 01:50:10 — maybe machine slept/waked, and after wake the NSPasteboard handle is stale? Interesting: disconnect reason unknown. If machine went to sleep, on wake poll_clipboard resumes; cheap gate compares change_count() == last_change. If change_count() works fine, copies would register. Unless hypothesis (b).
    - Actually a strong fourth possibility: **the frame was produced and try_send succeeded, but the writer task was dead/stuck while its queue had capacity** — writer stall timeout should catch that... unless queue drains slowly. Hmm, but the patch's own invariant: writer_fed count frozen → liveness still fires after LIVENESS_TIMEOUT (40s) → reconnect. No reconnect happened, so either inbound pongs kept last_rx fresh (peer alive — relay indeed alive) — so liveness wouldn't fire anyway since relay sends pings/pongs. Wait — liveness is about inbound from relay; relay was alive, so liveness_expired never fires regardless. Half-open detection here is client→relay direction. If client's writer was stuck but inbound pongs fine, session stays. Does an
```
