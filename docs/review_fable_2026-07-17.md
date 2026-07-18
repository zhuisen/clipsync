工作流全部完成并交叉核对无误。关键收获：一条**已有报告完全遗漏**且比我初判更强的重放漏洞（恶意 relay 重启后回放旧密文到**活剪贴板**），一条我和已有报告都漏掉的 **Windows 盘符路径逃逸**（`C:evil.exe` 逃出 `~/Downloads`），以及一个重要**纠偏**——对抗验证证明「HLC 时钟污染导致好钟设备被永久静默压制」这一说法（我初判与已有报告都这么写）其实是**夸大**的：因为 poison 经 `max_known_wall_ms` 传播到所有设备（含重启设备的 snapshot 回放），新 clip 靠 logical 计数器始终能赢，真实危害只剩「排序退化 + 重连窗口一条瞬时 loser（进 history 不丢）」。

下面是完整可引用的中文评审报告。

---

# clipsync 深度独立评审（Fable 路评审 · 2026-07-17）

> 方法：先读 README + ARCHITECTURE 建立整体认识，独立通读全部源码（daemon `crypto/pairing/pairing_ws/model/config/sync/platform`、tauri `main.rs` + 前端 `app.js/index/capabilities/tauri.conf.json`、relay `main.go`），形成自己的发现；再以 8 维度 finder + 每条发现一个对抗 refuter 的工作流（35 agent、约 209 万 token）做对抗验证；最后读 `docs/review_2026-07-17.md` 做对照裁决。只读评审，未运行构建/测试；网络可达性（9099 是否公网）无法在只读约束下确认。

## 总评

密码学与防回环内核确实是这个项目的高水位：AAD 定长二进制绑全路由字段、`event_id=HMAC` 不含明文（relay 无猜测 oracle）、HKDF 子密钥分离、XChaCha20 192-bit OsRng nonce、**SPAKE2（Ed25519）平衡 PAKE 且已完整接进 GUI**、`image_fp` 像素级指纹 + `WriteOutcome` 三态 + `current_content_fp` 有界窗、`write_secure` 原子 0600、Windows Win32 句柄纪律（失败 `GlobalFree`、`GlobalSize` 上界 NUL 扫描）、`MAX_IMAGE_PIXELS` 解压炸弹防护、`safe_name/safe_mime` 防穿越与 `data:` 属性注入——这些都有测试钉死，注释质量也高。

但三条系统性缺口把实际安全水位拉低到与内核不匹配：

1. **一条 XSS 链可击穿 E2EE**（远端设备名未转义 + `csp:null` + `withGlobalTauri`）——**唯一真正的 Blocker**；
2. **E2EE 完整性有两处「新鲜性」缺口**：恶意 relay 重启后可把旧密文回放进**活剪贴板**（durable anti-replay 缺失，**已有报告遗漏**）；
3. **relay 工程健壮性远落后于密码学**：零聚合配额 + `/ws` 零读超时 + 单一全局明文 token（默认 `testtoken`）。

---

## ① 我的独立发现列表

严重级：🔴 Blocker / 🟡 Should Fix / 🟢 Nit / 💡 Suggestion。括号内标注对抗验证结论（confirmed / plausible）。

### A. 安全

**A1 🔴 XSS：远端设备名未转义注入 innerHTML → 全量 Tauri IPC（confirmed）**
`app.js:109-110` `const who = i.device …` 后 `${who}` 直接进 `list.innerHTML`，**未 `esc()`**（同函数 `i.title`、`i.image`、stash 的 `s.device`(:132) 都转义了，唯独 clip 的 `who` 漏了）；第二处同 bug 在 notesview `app.js:690/696`（大窗口主列表）。链条：`ItemDto.device = name_of(h.origin)`（`main.rs:342-373`）解析成 roster 的 `d.label`；roster 由 `ServerMsg::Devices` 整体替换本地名册（`sync.rs:833 *v = list`），`DeviceInfo.label` 是 E2EE 信封**外**的明文（`model.rs:546`），relay 从 hello 帧原样取用（`main.go:325 di.Label = hl.Label`）并广播。**关键：relay 无需 group_key** 即可对某个已有 history 的 origin 注入 `label = <img src=x onerror=...>`。叠加 `tauri.conf.json:28 "csp":null` + `:11 "withGlobalTauri":true`，注入的 JS 持有 `window.__TAURI__`，可调 `generate_pair_code`（吐 group_key）、`add_stash_path`（读任意本地文件）、`import_pair_code`（改写同步组）、`download_stash` 等。**这直接击穿「relay 不可信但内容 E2EE」的核心承诺。**
修：两处 `${esc(who)}`；配 CSP（`default-src 'self'; script-src 'self'; img-src 'self' data:`，把 `index.html` 内联 boot script 移出以摆脱 `unsafe-inline`）；顺手删 capabilities 里前端从不调用的 `set-position/set-size/set-always-on-top`（`capabilities/default.json:9-11`）。

**A2 🟡 durable anti-replay 缺失：恶意 relay 重启后可把旧密文回放进活剪贴板（confirmed，已有报告遗漏）**
`apply_event` 的重放防线只有 `seen_set.contains(&eid)`（`sync.rs:1074`，仅 1000 条内存 FIFO）+ `last_applied` LWW 高水位（`:1092`）。二者**全在内存，每次进程启动重置**（`State` init `seen_set:HashSet::new()`/`last_applied:None`/`last_cursor:0`，`sync.rs:457-459；config.rs 只持久化窗口尺寸）。clip AAD（`model.rs:293-312`）绑了 ver/type/epoch/origin/seq/hlc/event_id，但**没有任何相对接收方的新鲜性字段**——旧事件永远能解密+验签通过。威胁模型 = 不可信 relay：relay 记下某设备上周复制密码/2FA 的旧 `ClipEvent`；用户重启 clipsync（重启/自动更新/relaunch——常规操作）后 `seen_set` 空、`last_applied` None，relay 直接投递该事件 → `lww_loser=false`、`history_only=false` → **旧密文被写进活剪贴板**（`:1131/1169`）。同类问题波及 stash（`stash_aad` 无新鲜性字段，relay 可重放已删除的 StashEnvelope）。
修：持久化 per-origin 最大 HLC order_key（或 seq）水位，随 `history.json` 一起 `write_secure` 落盘；`apply_event` 对 ≤ 水位的事件只进 history、绝不写活剪贴板。

**A3 🟡（默认 token 下逼近 🔴）relay 聚合内存无界 → 远程 OOM（confirmed）**
`handleStashAdd`（`main.go:457 acc.stash[meta.Id]=itemRaw`）无条数/字节上限，单条可达 64MiB read limit；`storeChunk` 只回收**未完成** chunk set（`:194`），完成的永不过期；`h.accounts` map 从不删除（`:224-233`，断开 defer 只减 conn 不删 account，account 名是任意客户端字符串）。持 token 者（默认公开的 `testtoken`）循环 `stash_add` 换 id、或枚举 account 名，即可把共享 VPS relay 打到 OOM，拖垮所有租户。注意 chunk 单帧/单 set 已有 cap + TTL、pairing hub 有 `maxMailboxes` cap——唯独这三处聚合轴漏了，属明显不一致。
修：per-account 总字节 + 条数 cap（超则拒/淘汰最旧）；`handleStashAdd` 加单条字节 cap；account 空后从 `h.accounts` 删除；完成 chunk set 给有界保留。

**A4 🟡 `/ws` 无连接/设备上限、无读超时 → slowloris/连接耗尽（confirmed）**
`acc.conns[c]=true`（`:299`）无 per-account/全局上限，每连接一个 writer goroutine + 64 槽 channel；`acc.devices[hl.DeviceID]`（`:320`）以客户端 device_id 为键、断开不删；`serve()` 只设 `SetReadLimit`（`:278`）**无 `SetReadDeadline`/PongHandler**（对比 `servePair` `:634` 有 2min deadline）。**未鉴权即可 slowloris**：升级 WS 后在 token 检查（`:290`）之前的第一帧 hello 读（`:281`）就无 deadline，攻击者连上不发帧即永久占 goroutine。半开连接靠 OS TCP 超时（分钟级）才断。
修：per-account/全局连接 cap；`SetReadDeadline`/`SetPongHandler` 兜底；device_id 数量 cap + 淘汰离线。

**A5 🟡 单一全局 token + account 名非鉴权边界（token 强度层面 confirmed；跨租户层面 plausible/nit）**
`if h.token != "" && hl.Token != h.token`（`:290`）——**非常量时间**（Go `!=` 逐字节短路）+ 默认源码可见的 `testtoken`（`:753`，空 token 接受任意客户端）。token 不绑 account，房间纯由客户端 `hl.Account` 决定，account 名是可猜的人类字符串（默认 `me`）。在**多租户共享一个 token** 的部署下，token 持有者可进任意 account 房间读元数据、注入（会被 AEAD 挡下不落地）、并 `stash_del` 删他人 stash。但内容仍 content-confidential（无 group_key 读不到明文），且单一信任域模型下 token 持有者本就在域内——所以跨租户危害被对抗验证从 should-fix 降为 nit。
修：`crypto/subtle.ConstantTimeCompare`；空/默认 token 拒启或告警；中期 per-account token。

**A6 🟡 Windows 盘符相对文件名逃出 `~/Downloads`（confirmed，我与已有报告都漏了）**
`save_to_downloads`（`main.rs:187`）与 `safe_name`（`sync.rs:1021`）都只 `rsplit(['/','\\'])` 取 basename，**不剥 Windows 盘符前缀**。stash 名是攻击者可控（半信任 peer 造 `StashPlain.name`）。名为 `C:evil.exe`（无斜杠）原样通过；Windows 上 `PathBuf::join("C:evil.exe")` 是「有盘符无根」路径 → **替换掉 Downloads 基路径**，`fs::write` 落到进程 CWD 的 C: 盘——逃出 Downloads，违反函数自称的「never traverse out of Downloads」契约。用户点「下载」即触发。Unix 不受影响。
修：basename 后再剥 `<letter>:` 前缀、把 `:` 等替换成 `_`，或用 `Path::new(base).file_name()` 校验组件非 Prefix/RootDir。

**A7 🟡 macOS 登录项 plist 未 XML 转义 + 忽略 launchctl 状态 → 开关静默说谎（confirmed）**
`set_login_item`（`main.rs:210-223`）把 `current_exe()` 原样插进 plist XML（`&`/`<` 在 macOS 路径合法，如 `/Users/me/My Apps & Tools/…`），且丢弃 `launchctl load` 退出码。`fs::write` 成功 → 函数返回 `Ok(())` → `set_config`（`:741-744`）持久化 `launch_at_login=true`、UI 显示「开」，但 launchd 解析不了 plist、开机根本不启动——正是 Windows 分支（`:244-254` 捕获 reg.exe 退出码）专门重写去避免的「静默说谎」bug，macOS 分支反而没修。
修：XML 转义 exe 或用 plist 序列化库；捕获 `.status()`，失败返回 `Err` 与 Windows 对齐。

**A8 🟢 stash `ts` 在 AAD 之外 → relay 可伪造显示时间/排序（confirmed）**
`stash_aad`（`model.rs:319`）只认 ver/type/origin/id 34 字节，`StashEnvelope.ts`（`:335`）是信封外明文，`decrypt_stash` 原样采信（`sync.rs:1051`）。relay 改不了内容但能改单发 JSON stash 的 `ts`，篡改显示时间与收纳箱排序（把陈旧项顶到最前）。仅元数据/UX 完整性；v2 二进制 chunk 路径已把 `created_ms` 放进密文，不受影响。
修：把权威时间移进加密 `StashPlain`（对齐 chunk 路径）或把 `ts` 纳入 `stash_aad`。

**A9 🟢 `stash_del` 无 origin/上传者校验（confirmed）** — `main.go:559`：任意同房成员可删他人 stash。单信任域内属 nit，但配合 A5 的跨房问题会放大。

**A10 🟢 `/pair` 无 per-IP 限速，全局 4096 mailbox 上限 → 配对可用性 DoS（confirmed）** — `main.go:694`：无凭证者刷 `pair_open` 或占空闲连接 2min 即可填满 mailbox 池，让正常 host 收到「relay pairing busy」。仅可用性，PAKE 仍护机密性，2min TTL 自愈。
修：per-IP 连接/限速 + 未 `pair_open` 前用更短 idle deadline（如 10s）。

### B. 可靠性 / 并发 / 正确性

**B1 🟡 半开连接无活性检测（Pong 空丢 + 无读超时/keepalive）→ 静默失同步（confirmed）**
`sync.rs:843 ServerMsg::Pong{..}=>{}` 空分支（`t` 未用、无 `last_pong_at`）；每 15s 发 ping（`:549`）但 select loop（`:556`）**无任何读超时臂**。Wi-Fi 掉/VPN 切/Clash TUN 抖/NAT rebind 时 TCP 半开无 RST，`read.next()` 永久阻塞、15s ping 小帧被内核缓冲成功、`conn_status` 恒为 2「已同步」，其间双向复制全部静默丢失，直到 OS TCP 重传定时器（分钟级，最坏 ~tcp_retries2 ≈15min）才断线重连。ping/pong 是应用层 JSON（`model.rs:511/526`），应用完全自持活性却没用起来。
修：记录最近收到任意帧/Pong 的时间，select 加 deadline 臂，`now - last_recv > 2~3× ping` 即断线重连；可叠加 TCP keepalive。

**B2 💡 HLC merge 无未来时钟钳制（confirmed 为硬化点；但「永久压制」影响被证伪——见 ③ 纠偏）**
`HlcState::merge`（`model.rs:97-116`）`wall = max(last, remote, phys, max_known)`，对 `remote.wall_ms` **无上限**。一个坏钟/恶意 peer（持 group_key）发一条 `wall≈now+years` 的事件，所有设备 `max_known_wall_ms` 被永久抬高。**但**对抗验证证明这**不会**造成「好钟设备被永久静默压制」：因 `tick()` 用 `phys=now_ms().max(max_known)`，污染后每台设备（含重启后经 snapshot 回放再次污染的设备）自身新 clip 也打 `W_future` 且 logical 递增，(W_future, k≥1) 恒 > (W_future, 0)，新 clip 始终 LWW 赢；且 history 显示时间用的是 `push_history` 的 `now_ms()`（`sync.rs:1123`）而非 HLC wall，显示不受影响。真实残留：排序在真实时间追上 W_future 前完全依赖 logical 计数器；重连窗口内可能有一条瞬时 loser（但进 history 不丢）。
修（硬化，非 P0）：`apply_event`/`merge` 把 `remote.wall_ms` 钳到 `now + MAX_SKEW`（如几分钟）。

**B3 🟡 lossy clip fanout 会永久丢中间 clip（confirmed）**
`handleEvent` 用 `deliverLossy` 广播（`main.go:442`），慢消费者 64 槽满即丢帧；relay 只存单条 `lastClip`（`:430`）、重连仅当 `lastCursor > hl.LastCursor` 才回放（`:353`），客户端 `last_cursor` 只取 max 无缺口检测（`sync.rs:845`）。故一台设备 WS 写阻塞时的连续快速复制，中间 clip 对它永久丢失（不进它的剪贴板也不进 history），注释「cursor-recoverable」名不副实。
修：relay 存按 cursor 的有界 ring + 重连按区间回放（客户端缺口检测），或 clip fanout 改有界阻塞 deliver。

**B4 🟡 `device_id = blake3(label)[..16]` → 同 hostname 设备互相忽略、改名即换身份（我读 `model.rs:136-138` + `sync.rs:1067` 确认；已有报告已列）**
两台 hostname 都叫 "MacBook-Pro" 的机器 `origin==self` 静默丢对方事件。修：首启生成随机 UUID 持久化，label 只作显示名，配对码携带 device_id。

**B5 🟢 macOS 写路径 changeCount CAS 与 clearContents 非原子（confirmed，平台固有）** — `macos.rs:250-255` 两条 msg_send 之间无剪贴板锁，理论上用户复制可插入其间被覆盖且不再被检测；Windows 路径靠 `OpenClipboard` 全局锁做到真原子。NSPasteboard 无原子 CAS，窗口亚微秒，属固有残留。

**B6 🟢 `dib_pixel_offset` 漏 `BI_ALPHABITFIELDS`(压缩 6) 的 16 字节掩码（plausible，实际几乎不可达）** — `dib.rs:37` 只处理 `BI_BITFIELDS`(3, 12 字节)；该变体基本只见于 Windows CE，桌面 GDI 不产出，且只走本地剪贴板路径（非网络字节），无内存安全影响。

### C. 性能

**C1 🟡 `get_state` 每次变更全量 base64 重编码整个图片 history（confirmed）**
`data_url`（`main.rs:159`）无缓存；`get_state`（`:353-404`）遍历全 history + stash 对每张 PNG 重跑 `STANDARD.encode`。前端 `tick`（300ms）虽用廉价 `get_revision` 门控，但任一 revision 变化（新 clip / stash 状态翻转 / conn 变化）即触发一次全量重编码 + IPC 传输，代价随「history 总图片字节」而非「变化的那一条」增长，几十张图时单次复制就重编码并传几十 MB。
修：入库时对每张图 encode 一次并缓存于 `HistoryItem`/`StashEntry`；或改惰性 `get_image(key)` 只取可见行；中期缩略图管线。

**C2 💡 Windows `write_image` 同时持 RGBA + 两张全分辨率 DIB（~768MB 瞬时，confirmed）** — `dib.rs:82`：`MAX_IMAGE_PIXELS`(64MP=256MB RGBA) 只限像素、`MAX_IMAGE_BYTES`(30MB) 只限压缩流，半信任 peer 造几 KB 却解压成 64MP 的 PNG，接收侧 `rgba`(256MB) 存活期间又建两个 256MB DIB。修：逐张 build+SetClipboardData，编码前 drop `rgba`；或收侧对超大解码尺寸设门。

**C3 🟢 `poll_clipboard` 在 async select loop 上跑阻塞剪贴板 I/O（plausible→nit）** — `sync.rs:570`：Windows `open_with_backoff` 竞争下 `thread::sleep` 累计最多 210ms + `dib_to_png` 解码都在 reactor 任务上，阻塞该连接的 `read.next()`。但有 change_count 门控（仅真变化才 snapshot）、多线程 runtime、无亚秒读超时，属响应性 smell。修：`spawn_blocking`。

**C4 🟢 `push_history` move-to-top 去重对图片做全字节 `Vec<u8>` 比较 O(n)/插入（`sync.rs:215-223`）** — 200 条 MB 级图片时昂贵。修：预存指纹替代 memcmp。

### D. 结构 / 一致性

- **🟢 relay nameplate 生成有模偏差（confirmed）** — `main.go:617 b % len` 无拒绝采样，而 daemon `gen_secret`（`pairing_ws.rs:31-42`）做了；两处不一致。（注：字母表实为 31 字符非 30，实际偏差 9/8≈0.6bit，比原始描述小；nameplate 只是信箱地址非 PAKE 密钥，影响极小。）修：relay 也用拒绝采样。
- **🟢 config 模板 `ws://…:9099/ws` 与配对 `wss://…/pair` 协议漂移（`config.rs:125` vs `main.rs:924`）** — 新部署会被模板误导用明文 ws。
- **🟢 sync.rs 1546 行 / main.rs 1466 行可拆分**（review 已列，状态字段已按职责分组，纯搬移成本低）。
- **🟢 死代码**：主窗口 `#sheet` 浮层路径已不可达（review 已列，我确认 `openConfigPanel` 全走独立 settings 窗）。

### 做得好、值得保留
crypto 全链（AAD 绑全字段 + tamper 测试、`event_id` 无明文 oracle、HKDF 分离、192-bit OsRng nonce）；**SPAKE2 已完整接线且一次在线猜测**（`pairing_ws.rs:118 spake.take()` 消费状态、`:131-133` 坏 confirm 即中止、guest `:229` 先 `peer_ok` 再收 config、host 先验 guest confirm 再 seal）；防回环三件套（像素级 `image_fp`、`WriteOutcome` 三态持锁读 seq、5s 有界窗）；`write_secure` 原子 0600 + 每启动 `restrict_perms`；`safe_name`/`safe_mime`/`MAX_IMAGE_PIXELS` 防护；Windows Win32 句柄纪律；chunk 单帧/单 set cap + inactivity TTL；relay content-confidential 纪律（只记 `ct_len`）与「永不 close(send)」背压范式。

---

## ② 对已有 4 条 🔴 的判定

| 已有报告 🔴 | 判定 | 理由（基于我实读代码 + 对抗验证） |
|---|---|---|
| **1. 前端设备名未转义注入 innerHTML（app.js:109/696 + csp:null）** | **属实（我唯一同意的 Blocker）** | 逐字核对无误：`app.js:110` `${who}` 与 `:696` `${who}` 均未 `esc()`，同函数邻近字段全转义（排除「整体不转义」误判，是遗漏）。链条 `name_of→d.label←relay Devices 广播` 成立，**relay 无需 group_key** 即可对已有 origin 注入 label；`csp:null`+`withGlobalTauri` 使注入 JS 全量 IPC。两处是独立 sink，只修 :110 仍留 :696。=我的 A1。 |
| **2. 引擎收 Pong 直接丢弃、半开连接无活性检测（sync.rs:843）** | **属实，但严重级夸大（我评 🟡 而非 🔴）** | 机制完全属实（`:843` 空分支、select loop 无读超时、`out_tx` 满则整 loop 阻塞）。但它**自愈**：OS TCP 超时（分钟级）后 writer 出错 → 重连；无数据丢失（除 outage 窗口内的复制，且用户重新复制即恢复）、无崩溃、无安全后果。属可靠性 should-fix，不应与 XSS/OOM 并列为「本周 P0 blocker」。=我的 B1。 |
| **3. relay 内存/存储无界可远程 OOM（handleStashAdd 等）** | **属实（默认 token 下逼近 Blocker，威胁模型下 🟡）** | `handleStashAdd:457` 零校验直写、`accounts` map 与完整 chunk set 永不回收——全部确认。严重级取决于部署：默认公开 `testtoken` 时「任何人」可打，逼近 🔴；换随机 token 后需持 token 的恶意/失控客户端，属可用性 should-fix。报告的 🔴 在默认 token 前提下可辩护。报告里「64 帧 × 54MB = 3.4GB/连接」是 `deliver`(阻塞) + 无写超时路径的最坏理论值，broadcast 走 `deliverLossy`(满即丢) 已缓解——数字略高估但结论成立。=我的 A3+A4。 |
| **4. 配对码 ⌘C 复制 → group_key 回流进所有设备明文 history（app.js:422-428）** | **属实，严重级偏高（我评 🟡）** | 机制属实：`app.js:423-428` 引导「按 ⌘C」，`generate_pair_code`（`main.rs:882-887`）产出含全量 `group_key`+`token` 的 `clipsync1:base64(...)`；⌘C 后被引擎 poll 捕获 → 广播 → 落进各机 `history.json` + 本机第三方剪贴板管理器。但：(a) 它在**折叠的「高级：离线配对码（含明文密钥，勿外传）」`<details>`**（`index.html:201`）里，需刻意展开+选中+⌘C；(b) 默认走 SPAKE2 路径（其显示的 `nameplate-secret` 非 group_key，复制无害）；(c) group_key 本就在接收设备的 config.json 里，**增量**暴露主要是「进所有设备 history.json + 剪贴板管理器」。真实且值得修，但属 gated 高级路径，评 🟡 更合适，非 P0 blocker。 |

**关于报告的「⚠️ 条件性 Blocker：ws:// 暴露面」**：我确认模板 `ws://203.0.113.20:9099/ws`（`config.rs:125`）与配对 `wss://…/pair`（`main.rs:924`）协议漂移属实；9099 是否公网可达在只读+禁网约束下无法验证。同意报告：**先现场确认 9099**，若公网可达则升 P0（路径上任何人可进房），若 wss-only 则降为模板漂移。

---

## ③ 我的独立发现中，已有报告遗漏 / 需纠偏的

**遗漏（报告完全没提，且经对抗验证成立）：**

1. **A2 🟡 durable anti-replay 缺失（最重要遗漏）** — 恶意 relay 重启后回放旧密文进**活剪贴板**。报告的 C 章只谈「relay 无界事件 ring / outbox」是从**可靠性补发**角度，完全没触及这条**E2EE 完整性/机密性**的重放面（旧密码/2FA 被复活写进剪贴板）。这条的安全分量与 OOM 相当，应进 P0/P1 集群。
2. **A6 🟡 Windows 盘符相对路径 `C:evil.exe` 逃出 `~/Downloads`** — 报告称下载路径已 basename 化即安全，漏了 Windows 盘符前缀绕过。
3. **A7 🟡 macOS 登录项 plist 未 XML 转义 + 忽略 launchctl 状态**（报告 E 章只提「plist 手写未 XML 转义 → SMAppService」作结构建议，未指出它导致**开关静默说谎**这一功能 bug，且与 Windows 分支专门修过的不变量矛盾）。
4. **A8 🟢 stash `ts` 在 AAD 之外可被 relay 伪造**（新鲜性/元数据完整性小缺口）。
5. **A9 🟢 `stash_del` 无 origin 校验**（报告 P1 提了「限 origin/uploader」，此处补代码位 `main.go:559` 确认）。
6. **B3 🟡 lossy clip fanout 永久丢中间 clip**（报告 C 章提「relay 只回放单条 lastClip」，但未点出 `deliverLossy` 对**在线但慢**消费者的主动丢帧这条独立触发路径，注释 `cursor-recoverable` 名不副实）。
7. **B5/B6/C2/C3/C4/D nameplate 模偏差** 等平台/性能/结构 nit（报告未覆盖 macOS CAS 非原子、DIB 变体、Windows 图片内存放大、poll 阻塞 reactor、图片全字节去重、relay nameplate 模偏差）。

**纠偏（报告写了但影响被夸大 / 表述有误）：**

- **报告 B 章「HLC 偏移防护 🟡」的核心断言有误。** 报告称「任一对端时钟快 1h → 本端 HLC 被污染；此时任一设备重启，其新事件在所有 peer 上被判 LWW loser 静默压制 1 小时」。经对抗验证（我初判也写了这条，被推翻）：污染经 `max_known_wall_ms` **传播到所有设备（含重启设备的 snapshot 回放）**，`tick()=phys.max(max_known)` 使每台设备自身新 clip 也打 `W_future`+logical 递增，**新 clip 始终 LWW 赢**；且 history 显示时间用 `now_ms()` 非 HLC wall，显示不受影响。真实危害只剩「排序退化到依赖 logical 计数器 + 重连窗口一条瞬时 loser（进 history 不丢）」——是**硬化项（加 skew clamp）而非报告所述的可见数据丢失/静默压制**。建议报告把此条从 🟡 降为 💡 并改写影响。

**证伪的候选（对抗验证驳回，我认同不作为发现）：**
- 「seq 用墙钟种子、时钟回拨致 peer 静默丢弃新 clip」——回拨使新 seq 落在**更低**区间，与已用值不撞（低值从未用过），需复制「回拨毫秒数」条才可能撞，无现实触发（代码注释已如实标注为已知残留）。
- 「离线 base64 配对码是编码非加密 / 用户会到处贴」——UI 已折叠 + 明确标「含明文密钥勿外传」，且该码不经 relay、离线密钥转移本就=密钥本身，属带警示的设计选择而非缺陷。（注意这与上面 🔴#4 的「⌘C 回流进 history」是**不同**问题，后者成立。）

---

## ④ 优先级异议与最终建议行动顺序

**对报告优先级的异议：**

1. **只有 XSS 是真 Blocker。** 报告把 4 条并列为「本周 P0」，但按威胁模型与后果分级，#2(半开)、#4(配对码) 是 should-fix，#3(OOM) 视部署在 should-fix↔blocker 间。把它们与 XSS 同级会稀释「唯一能被无 group_key 的 relay 远程触发、且直达任意 IPC」的最高优先级信号。
2. **补进被遗漏的 A2(durable anti-replay)**，它与 OOM 同属「relay 可主动作恶」的核心 E2EE 面，应与 relay 硬化并列，而不是散落在可靠性章。
3. **降级 HLC 条**（见 ③ 纠偏），避免把硬化项当数据丢失 bug 排进 P1 前列。
4. 报告的 C/D/E/F 各章方向我基本认同（缩略图管线、outbox/ack、拆分、测试缺口），无实质异议；仅补充测试缺口应新增：**relay `stash_add`/`accounts` 无界的配额回归测试**、**Windows 盘符路径逃逸单测**、**durable anti-replay（重启后旧事件不得写活剪贴板）不变量测试**、**半开连接 fault-injection（只收不断）**。

**最终建议行动顺序：**

- **P0（立即，本周）**
  1. **A1 XSS**：两处 `esc(who)` + 配 CSP + 删多余 window capabilities（半天，唯一真 blocker）。
  2. **确认 9099 公网可达性**；若可达，同时把 relay 换随机 token（消灭 `testtoken`：空/默认拒启）。
- **P1（下一批，安全完整性 + 健壮性集群）**
  3. **A2 durable anti-replay**：持久化 per-origin HLC/seq 水位，旧事件只进 history（含 stash 侧 tombstone）。
  4. **A3+A4 relay 硬化**：per-account 字节/条数 cap + `handleStashAdd` 单条 cap + account GC + `SetReadDeadline`/PongHandler + 连接/设备 cap。
  5. **B1 半开活性检测**：记录 last_recv，select 加 deadline 臂，~40s 无下行即重连。
  6. **A6 Windows 下载路径**修（剥盘符 + 过滤 `:`）；**A7 macOS plist**（XML 转义 + 传播 launchctl 失败）。
  7. **🔴#4 配对码**：改由 Rust 侧写剪贴板并打 Transient+Concealed（复用现成密码管理器排除机制），或对 `clipsync1:` 前缀做同步/history 过滤。
  8. **C1 get_state 图片重编码**：缓存 data URL / 惰性取图（性能杠杆最大）。
- **P2（中期）**
  9. A5 per-account token + 常量时间比较；A8 stash ts 入密文；A9 stash_del 限 origin；A10 /pair 限速。
  10. B2 HLC skew clamp（硬化）；B3 relay cursor ring + 客户端缺口重发；B4 device UUID 身份。
  11. C2/C4 图片内存与去重优化；D 模板 wss 对齐、sync.rs/main.rs 拆分、nameplate 拒绝采样；GK 轮换 → OpenMLS。

---

**一句话结论**：内核（crypto/SPAKE2/防回环）是教科书级且我逐条验证属实；真正卡发布的是**一条 relay 就能触发、直达任意 IPC 的 XSS**（唯一 Blocker），其后是**两处 E2EE 新鲜性缺口（含报告遗漏的活剪贴板重放）+ relay 工程硬化**这一 should-fix 集群。已有报告的 4 条 🔴 全部机制属实，但除 XSS 外严重级偏高，且遗漏了 durable anti-replay 与 Windows 路径逃逸、并在 HLC 条上把硬化项误述为数据丢失——建议按上面顺序重排。
