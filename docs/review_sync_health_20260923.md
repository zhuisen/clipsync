# 同步健康诊断：9-22 至 9-23 的重连风暴、断连、回声与名册

> 2026-09-23 · 时点记录（只读调查：本机客户端日志 + 已脱敏 relay journal + 代码；未 ssh、未启动 app/relay/daemon）
> 起因：用户说「看看目前的匹配同步信息，我总觉得有点问题」
> 时区：客户端日志用 UTC（Z），relay 用 CST(+8)，SGT 同 +8。下文都注明时区。
> 设备：`fdd4e694` = 本机身份（★ 9-22 迁移前在旧 Mac mini 上，迁移后在 Mac Studio 上，见 §0）· `38cca12d` Macbook · `21737ae8` ainuoke-PC(Windows) · `f3604e33` Pixel

---

## 0. 先纠正一个口径：日志里的「本机」其实是两台机器

**这条改变了下面所有数字的归属，所以放在最前面。**

- 9-22 晚上（SGT 22:37–23:10）做过一次 Migration Assistant 迁移，旧 Mac mini 迁到了 Mac Studio（`hw.model=Mac17,14`，`IOPlatformUUID` 以 `95F04353` 开头）。依据：pmset 里 Setup Assistant 挂着「macOS Migration」断言；`~/Library/Preferences/ByHost/` 下只有旧硬件 UUID `474EA353…` 的 useractivityd plist；`clipsync.log.2026-09-20/21`、`config.uuid.lock` 的 ctime 都是 `Sep 22 23:19:14`（迁移时拷过来的），birth 保留了原机时间。
- `clipsync.log.2026-09-22` 的 birth 是 `Sep 22 08:36:12 SGT`，**比迁移早**。这一天在 Studio 上的第一条 `clipsync starting` 出现在 **14:44:38Z**，Mac mini 时期的最后一行是 10:44:06Z 的 broadcast，relay 记到迁移前 fdd4 最后一次 disconnect 是 22:34:38 CST（=14:34:38Z）。
- 结论：**9-22 00:36–14:37Z 的日志属于旧 Mac mini，之后属于 Studio。** 9-22 04:06–08:21Z 那场收纳箱风暴发生在 Mac mini 上，不在用户现在用的 Studio 上。
- `device_uuid fdd4e694` 随 config.json 一起被迁移过来，两台机器顶的是同一个身份。前期调查有一条结论说「Mac mini 一直是这台 Studio 的错误标签」，已被推翻（§5 R10）。

按机器拆分 relay 记到的 350 次 fdd4 connect（窗口：9-22 00:36:15Z 至 9-23 05:12:37Z，我重算过，能对上）：

| 来源 | connect | 主要断连原因 |
|---|---|---|
| 旧 Mac mini（14:37Z 前） | **285** | stuck 补片 281 · close_notify 2 · reset 2 |
| Mac Studio（14:37Z 后，截至 05:12Z） | **61** | close_notify 27 · stuck 18 · reset 5 · no-inbound 4；另有约 7 次是进程被杀后重启，不打 disconnect |
| 同身份的第二个端点（9-23 00:18–00:51 CST） | **4** | 见问题 7 |

---

## 1. 一句话结论

一共 **7 个独立问题 + 2 个低优先级问题**，最重的是**问题 1：客户端收纳箱的「幽灵累加器」自激循环**。每个补片额度只挂在一个累加器实例上，每轮都会被清零，结果是只要账号里有一个大件，就可能连续几小时每约 23s 断线一次、每轮重下约 130MB。9-22 在 Mac mini 上发作了 4.25h（281 次断连，全天完整重组约 11.8GB），**今天在 Studio 上也还在以小件形式触发**（05:23–05:28Z）。其余问题里，放大最明显的是问题 2（relay 每次重连都全量重放，并且重放期间不读上行）；Studio 今天的断连主要来自问题 3（到 relay 的链路劣化，推断和 Surge 的 Home 出口有关）。

---

## 2. 用户可见影响

| # | 现象 | 用户会看到什么 | 严重度 | 状态 |
|---|---|---|---|---|
| 1 | 幽灵累加器补片循环 | 本机反复断线重连（每约 23s 一次，三次一组，接一个长会话），一直在重下同样的大件；持续到循环偶然被打断 | **严重** | confirmed |
| 2 | 重连时全量重放 + 重放期间不读上行 | 本机复制的内容晚几十秒到约 43 分钟才到别的设备；流量被放大（9-22 约 11.8GB，下限值） | 高 | confirmed |
| 3 | Studio 到 relay 的链路劣化（9-23） | 9-23 02:51–03:24Z 每 30–60s 断一次（close_notify），重放永远跑不完；下行只有 KB/s 级 | 高 | close_notify 由 relay 发起：confirmed；链路慢的原因：unverified |
| 4 | 大 lastClip 单帧 + 慢链路 → 80s 半开循环 | 05:06–05:11Z 期间每 80s 重连一次，入站收不到 | 中 | 机制 confirmed（已知残差的一个实例）；「慢」还是「停滞」：unverified |
| 5 | 名册失真 | 本机面板显示「已同步」，但所有设备（包括「这台」）都显示离线；循环期间其他设备眼里本机几乎一直离线，偶尔闪一下在线 | 中 | confirmed（带修正） |
| 6 | 外部剪贴板桥造成双发和改写 | 同一次复制在网上出现 2–3 份，其中一份被改写过（图片重采样、差 1px；文本被加上 RTF）；历史里有重复 | 中 | 写入者不是 Clipsync：confirmed；桥是哪个工具：unverified |
| 7 | 同身份第二端点 | 9-23 00:18–00:51 CST 有另一台机器顶着 fdd4e694 在线：Mac↔Mac 之间的 Clipsync 事件被静默丢弃，名册只显示一行，改名可能被旧名覆盖回去 | 中 | 存在第二端点：confirmed；它是 Mac mini：推断 |
| 8 | 登录时成对启动 | 登录时多出一个存活 3–8s 的进程，面板会弹一次，还白读一遍约 40MB 的 history | 低 | 两个启动源：confirmed；0 字节 tmp 的归属：contested |
| 9 | 改名 / 设备映射 | 历史来源整体改显示为新名；改名入口藏在配对页里 | 低 | 见 §3.9 |

---

## 3. 逐个问题

### 3.1 问题 1（最重）：收纳箱「幽灵累加器」自激补片循环

**机制（代码）**
- 补片额度 `repairs` 挂在 `ChunkAccum` 实例上：`clipsync-daemon/src/sync.rs:278-280`。`take_chunk_repair` 只对当前这个实例累加，上限 `MAX_CHUNK_REPAIRS=3`（`sync.rs:1943,1948-1962`）。
- `buffer_chunk` 入口**不检查这个 id 是否已经完成或已在 stash 里**，一律 `entry().or_insert_with()` 新建一个 `repairs:0` 的实例（`sync.rs:1966-1995`）。集齐时 `remove`（`sync.rs:1997`）。去重在 `put_stash` 里做（`sync.rs:413-420`），但那时整件字节已经下载完了。
- relay 每次 join 都把 24h 内所有 chunk set（包括已完成的）按 seq 0..N-1 全量重放（`clipsync-relay/main.go:945-954` 做快照，`1027-1043` 发送）。hello 里没有「我已经有哪些」这一项（`main.go:257-265`）。
- `State.incoming_chunks` 跨重连存活（State 在外层重连循环之外构造，`sync.rs:1174` 起）。
- 推出来的不动点：累加器手里拿着后缀 {k+1..N-1}，重放发到 seq k 时补齐并删除实例，同一轮重放随后到达的 k+1..N-1 又长出同一个后缀，而且 `repairs=0`。20s 没进展就由 watchdog（10s tick，`sync.rs:1306,1438-1441`）触发重连。3 次用完后下一个会话不再被打断，跑完整轮重放、再补齐一次、再长出新的幽灵。**周期 = 3 次约 20s 的补片重连 + 1 个长会话（50–230s，下载约 130MB）。**
- 补充：有 N 个 set 同时卡住时，每轮上限是 3×N。两个累加器轮流触发，会话会缩到约 10s（见下面 9-23 的证据）。

**证据**
- 9-22（Mac mini）：`stuck at` 共 281 条，其中 `cec8f41d… stuck at 3/233` 230 条；9-20、9-21 为 0。cec8 重组 84 次，e3957 重组 81 次；relay 上两者各**只上传过一次**（`stash_chunk_bin` 分别 233 行和 261 行，`stash_ack` 各 1 条，9-22 12:02 CST）。
- 3/233 的相邻间隔（全量统计 n=232）：中位 22.89s，20–30s 有 150 个，80–90s 有 33 个。
- 一轮的实例：`04:24:08Z` 用掉 1 次额度 → `04:24:34Z` 在会话内补齐 → `04:25:01/24/47Z` 用新的额度再触发 3 次。又如 `04:07:57.832Z stash reassembled id=cec8… chunks=233` → `04:08:21.904Z stuck at 3/233`（`disconnected after 80002ms`）。
- 计数闭合：Mac mini 时期 281 次 stuck 里，有 199 次在 0–12s 内能配上 relay 的 `chunk replay INCOMPLETE`；配不上的 82 次正好是每轮的第一次触发（这时重放已跑完，relay 没帧可丢）。另一位验证者独立数出「82 段 3/233 连发里有 82 段之前 20–31s 内刚发生过 cec8 重组」，两者一致。
- 9-23（Studio）的自然实验支持「只有后缀才是不动点」：`01:20:37–01:21:24Z stuck at 232/233` 3 次 → `01:21:55Z` 重组 → `01:22:57Z` 起出现 `227/233` 5 次（233-6=227，推断缺的是 seq5）→ `01:26:41Z` 被 e3957 的补片打断，尾巴被截成 44 片（不是后缀）→ `01:31:13Z` 重组后循环按预期终止。
- **Studio 上现在还在发生（小件）**：`05:23:43–05:24:49Z` 期间 `0e7e0b88… stuck at 4/5` 和 `b505ed62… stuck at 1/5` 交替出现，每次间隔约 13s，66s 内 6 次；`05:28:29Z 3/5`、`05:28:42Z 1/5` 又出现。这些小件大约要到 9-24 13:05 CST 才会过 relay 的 24h TTL（`main.go:118`）。

**验证状态**：**confirmed**（代码路径 + 计数闭合 + 自然实验）。「9-22 那 230 次是 seq 230–232」属于强推断，因为没有 seq 级日志（debug 行在 `sync.rs:2032`，默认级别不输出）。

**替代解释**
- 3 片是被截断的重放开头（seq 0–2）：9-23 `03:02:00/23/46Z` 的 3 次 3/233 确实是这种情况，它们之前 1.5h 没有 cec8 重组，紧跟在 TLS close_notify 断线之后，3 次用完就停了。所以 233 次里至少有 3 次不是不动点。9-22 那 230 次不符合这个解释：它们总是紧跟在一次重组之后出现。
- Go map 迭代顺序随机：只影响触发时间点，不会清零额度。

**修复方向**
1. `buffer_chunk` 入口：id 已经以 Synced 状态在 stash 里，或者在一个「最近完成 id」集合里（生命周期 ≥ relay 完成件 TTL 24h）时，直接丢弃分片。
2. 补片额度改为按 id 记在单独的 map 里，生命周期不随累加器删除而结束。
3. 回归测试：累加器持有 {k+1..N-1} → 喂 0..N-1 → 断言不产生新累加器、不触发 repair。不变量测试：同一个 id 终身 repair 次数 ≤ MAX。现有 `chunk_repair_reconnects_are_bounded`（`sync.rs:3638`）只覆盖单个实例，所以漏掉了这个问题。

**是否在所有假设下都成立**：**成立。** 不管尾巴是后缀还是被截断的开头，也不管链路快慢，丢弃已完成 id 的重复分片都能切断「完成 → 重新累积」这条路，还顺带把每次重连约 130MB 的重复组装省掉。

---

### 3.2 问题 2：relay 每次重连全量重放，并且重放期间不读上行（放大器）

**机制（代码）**
- 重放在 serve goroutine 里同步执行，用阻塞的 `deliverBin`（每帧最多等 `deliverWait=15s`，`main.go:441,451-453,1034`）。`connect` 日志要等重放结束才打（`main.go:1048`），`SetReadDeadline`/pong handler 在 `main.go:1066-1072`，`ReadMessage` 读循环在 `main.go:1079-1080`，这两处都在重放之后。**所以重放期间客户端发上来的 event 没人读。**
- 客户端断开后 `c.done` 关闭，剩下的每一帧 enqueue 立刻返回 false（`main.go:393-394`），于是出现 `chunk replay INCOMPLETE dropped=N`。
- 快照只复制切片头（`main.go:949-951`），重放本身不会放大内存。常驻成本是存量 set（9-22 有 13 套，约 142MB）在内存里挂 24h，这一点是从代码推的，**RSS 没测**。

**证据**
- relay `chunk replay INCOMPLETE` 里 fdd4 有 251 条，其中 248 条和 disconnect 在同一秒（另一位验证者数出 246，差别来自计数口径）。dropped 中位约 323–325，最大 419，合计 68435 帧。真正由 relay 超时丢帧的只有 3 条，都不伴随断连：`9-22 16:25:38`、`9-23 09:19:59`、`11:35:14 CST`，分别对应客户端 `08:26:50Z`、`01:20:13Z`、`03:35:46Z` 的 `relay error: chunk replay incomplete`。客户端对这个 error 只打 warn，不做处理（`sync.rs:1830`）。
- 上行被扣留：relay 在 `9-23 10:42:26–11:35:14 CST` 之间没有任何 fdd4 event，而本机在 `02:51:49–03:31:52Z` 之间 broadcast 了 13 次；`11:35:14–11:35:22 CST` relay 一口气读进 cursor 9547–9559 共 13 条。最长扣留约 43 分钟。9-22 也有 `06:13:52Z` 本机 broadcast → `14:16:57 CST` relay 才收到（约 3 分钟）。
- 流量：9-22 本机完整重组合计 11.82GB（2158 次，只涉及 17 个 id），这是下限，因为被截断的会话里下载掉的字节没算进去。

**验证状态**：机制和证据 **confirmed**。原结论「20s 阈值比重放短、缺的帧排在大件后面，是风暴的根因」被 **refuted**（§5 R3）。20s 阈值只能解释那几次补片会话为什么没用，驱动循环的是问题 1。

**替代解释**：链路本身慢导致重放超时。在 Mac mini 的 9-22 上这个解释不成立（整轮重放 56–138s 就完成，约 1–2.3MB/s）；在 Studio 的 9-23 上它确实是叠加因素（见问题 3）。

**修复方向**
1. hello 里带上客户端已持有的完成 id（或每个 set 的水位），relay 跳过这些，重放代价从 O(存量) 降到 O(缺口)。
2. 读循环与重放并行（重放放到独立 goroutine，或者在重放前就启动读循环），让上行 event 和 pong 在重放期间照常处理。
3. 客户端对 `chunk replay incomplete` 做有界的定向补拉，不要只打 warn。

⚠️ **不要做**「停滞时钟从 replay_done 算起」或「重放期间有任何分片流入就算进展」：在问题 1 没修之前，这会让每次补片会话都完整重放、补齐、再生幽灵，而且 MAX 上限失效，变成无界循环（§5 R3）。以上几项都会碰到「lossy 转发 ↔ 可靠补发配对」这条 ★ 不变量，动手前需要用户拍板。

**是否在所有假设下都成立**：1、2 成立（和问题 1 正交，也减轻问题 3）。

---

### 3.3 问题 3：Studio 在 9-23 的链路劣化与 relay 主动拆连（close_notify）

**机制（代码）**
- 重放期间唯一能 teardown 的是 writer 写失败：数据帧在 `main.go:973-977`，ping 在 `983-984`，每帧 `SetWriteDeadline(writeWait=30s)`（`main.go:143,973`）。**写错误不打日志**，所以 i/o timeout、broken pipe、RST 分不开。
- 客户端事件循环没有被阻塞：`02:51:27Z` 那个会话里，客户端在 +22、+31、+33s 仍在 broadcast，relay 在 +30.3s 拆连。

**证据**
- 9-23 客户端共有 30 次 `peer closed connection without sending TLS close_notify`。其中 **26 次**（`02:52:06–03:24:43Z`）逐次配上了 relay 同秒出现的 `INCOMPLETE / connect / disconnect`，relay 先拆，客户端晚 2.3–34.8s 才读到 EOF。
- 拆连距 hello 的时间在 29.9–395.9s 之间，其中 9/26 落在 29.9–32.3s，**没有一次早于 30s**，这是 writeWait 的特征。另外 4 次：`02:51:23Z` 是一个已经建立 77 分钟的会话被 relay 断开（`10:47:54 CST`，没有重放，可能是 writeWait 也可能是 pongWait）；`05:26/05:28/05:34Z` 超出了 relay 日志的覆盖范围。
- 下行速率：Mac mini 在 9-22 是 1–2.3MB/s；Studio 在 9-23 `02:4x` 左右约 12KB/s（积压的 446KB 图片每 37.5s 到一张），`03:24–03:35Z` 约 200KB/s，`05:11:50–05:12:17Z` 约 96KB/s。
- **路由**：从 9-23 00:01:07 SGT 起由 Surge Enhanced Mode 接管 `utun6`（`~/Library/Logs/Surge/Surge-2026-09-22-235932.log`：`[SGMVirtualInterface] utun device: utun6`）。`Home-Trial.conf` 里没有 relay 域名或 IP 的规则，落到 `:66 FINAL,Home,dns-failed`；Home 组只有 Home-US / Home-JP。也就是说，Studio 到 `clip.doushutangmu.com` 的流量**是绕美国或日本家宽出口出去再回来的**。
- 时间相关性：Surge `Encrypted DNS error` 按 10 分钟分桶，10:50 SGT 那一桶有 249 条，对应 close_notify 风暴开始的 10:51 SGT；13:20–13:59 SGT 各桶为 67/14/66/102，对应 05:22–05:34Z 那几次 reset 和 close_notify。
- `01:34:02.249Z Connection reset by peer` 和 `01:34:03.056Z failed to lookup address` 分别对应 Surge `09:34:02.613 SGT Load profile` 和 `09:34:03.056 SGT utun6` 重建，**时间精确到毫秒**，是一次人为改配置，不是链路自己抖（对应 home-gurad 的「Apple 直连试点 2026-09-23」）。

**验证状态**
- 26 次 close_notify 是 relay 在重放中途拆的连接：**confirmed**。拆连原因最可能是 writeWait 30s，但写错误没有日志，这一点 unverified。
- 链路慢的原因和 Surge Home 出口有关：**unverified（相关性，只有 2–3 个窗口）**。反例：12 SGT 那一小时 Home-US 失败了 119 次，本机却没有断连，所以 Home-US 失败本身不足以导致断连。
- ⚠️ 项目 CLAUDE.md 里「上传慢先排查 Clash DIRECT 规则」那条经验，对 Studio 已经不适用了：接管 utun6 的是 Surge，不是 Clash（§5 R18）。

**替代解释**：Caddy 或代理节点自己的超时先关了连接；VPS 出口问题；close_notify 缺失也可能是 Caddy 带着未读的上行数据关连接时发了 RST（重放期间 relay 不读上行，这是可能的）。TLS 终止者是原生 Caddy 还是 `kiro-caddy` 容器，没有核实。

**修复方向**
1. 先做问题 1、2（缩小重放量），这是根本。
2. 给 relay writer 的写失败和 ping 失败补日志：err、帧大小、帧类型（chunk / lastClip / event），可以按 conn 聚合。这是目前最大的取证缺口。
3. 在**链路劣化期间**给 Surge 加一条 `DOMAIN,clip.doushutangmu.com,DIRECT` 做 A/B。**这会改用户的网络配置，必须先征得同意**，而且要和 home-gurad 的规则设计协调（Home 组按设计禁止 DIRECT）。
4. 不要靠把 writeWait 调大来解决。

**是否在所有假设下都成立**：1、2 成立；3 是判别实验，不是修复。

---

### 3.4 问题 4：05:06–05:11Z 的 80s「半开」循环

**机制（代码）**
- 这是**已记录的残差**（`sync.rs:77-86`，memory.md「单个未分片 WS 帧…任何 liveness 常量都能被慢链路突破…死循环」）的一个实例：relay 在 sync_complete 和 ping 之前先塞 lastClip（`main.go:1005-1009`）。当时 lastClip 是 `38cca12d cursor=9628 ct_len=3104612`（3.1MB 图片，13:05:08 CST）。
- `SyncBegin` 不提交 last_cursor（`sync.rs:1793-1797`），sync_complete 又一直收不到，所以**每次重连都会再塞一次**，不需要重启来触发。
- relay 读超时 `pongWait=75s` 只认 WS pong（`main.go:140,1070-1073`），所以 relay 先断；客户端 watchdog 70s 加上 10s tick，在 80s 时触发。

**证据**
- 客户端：`05:06:17.607Z connected → 05:07:37.608Z no inbound frame for >70000ms`，4 次分别是 80001/80002/80003/80001ms。
- relay：`13:06:17→13:07:32`、`13:07:41→13:08:56`、`13:09:04→13:10:19`、`13:10:27→13:11:42 CST`，每次都**正好 75s**。
- 上行是通的：`05:11:01.664Z` 本机 broadcast，`13:11:02 CST` relay 收到 cursor 9630。lastClip 换成 176B 之后，`13:11:51` 起恢复正常。
- 每个会话前 10s 内都至少收到过一帧（80s 而不是 70s 才触发），说明链路不是一开始就死的。

**验证状态**：机制 **confirmed**。原结论「这是误判，链路是活的只是慢」被 **refuted**（§5 R8）。恢复后的第 5 个会话约 96–100KB/s，按这个速率 3.1MB 约 31s 就能收完，所以前 4 次失败必须额外假设下行在那几分钟里掉到 <41KB/s 或完全停滞。「慢」还是「停滞」，现有 info 级日志分不开。同一窗口里 Surge 在 13:04:59、13:07:21、13:09:14 SGT 各有一次 `Home-US has failed`（相关性）。

**替代解释**：代理 / TUN 下行整体停滞，只有小帧能过（PMTU 黑洞一类），在 05:11:48 左右恢复；或者更新包下载占了带宽（13:05–13:06 是安装 v0.9.3 的时间窗）。

**修复方向**
1. 已记录的结构性修复：大图走瞬时 `clip_chunk` 分片（memory.md 与 CLAUDE.md 已有记录）。分片后长帧变成一串小帧，liveness 看门狗重新有效。
2. 客户端 liveness 改成按 socket 原始字节数刷新（包一层计数 AsyncRead）：慢但有进展时不误判，真停滞时照样触发。
3. 修正 `sync.rs:64-94` 注释里「只在接近上限的一小段区间有风险」的说法：一张 3.1MB 的普通图在 <44KB/s 下就会进死循环。
4. ⚠️ **不要**把 relay 改成「任意入站帧都续期读超时」：遇到上行活、下行死的半开，relay 就永远不会断开了（§5 R9）。

**是否在所有假设下都成立**：1、2 成立。

---

### 3.5 问题 5：名册失真（「已同步」但全离线；其他设备眼里本机几乎一直离线）

**机制（代码）**
- relay 在 `main.go:955 joinDevice` 置 Online，但不广播；`broadcastDevices` 排在所有重放之后（`main.go:1049`），而且走 lossy 的 `deliverLossy`（`main.go:848-859,457`，channel 满或 `c.done` 已关就丢）。被中断的会话一定收不到这一帧；即使重放跑完，channel 容量 64 被重放占满时这一帧也可能被丢（推断，未测）。
- 客户端每次断开都调 `set_devices_offline`，把整张名册（包括自己）置为离线（`sync.rs:1519,1530-1538`），hello 刚发出就 `set_conn(2)`「已同步」（`sync.rs:1239`）。名册唯一的写入点是 `ServerMsg::Devices`（`sync.rs:1786-1791`）。
- 前端 `app.js:96` 只统计 online 且非本机的设备，N=0 时只显示「已同步」；设置侧栏的「N 台在线」（`app.js:373-374`）只在设置窗口打开时计算一次，是快照。

**证据**
- relay：fdd4 的 350 次 connect 里，251 次紧跟在 INCOMPLETE 之后，约 248 次和 disconnect 在同一秒（例：`9-22 12:43:42 CST` 连续三行 `INCOMPLETE dropped=213 / connect chunk_sets=13 / disconnect`）。≤1s 的在线闪烁共 248 次。
- 在纯 20s 循环段里（如 9-22 12:40–12:56 CST），relay 上没有其他设备进出，本机这段时间没有任何 devices 帧来源。
- 整体口径：99 个会话把重放跑完了，广播可见的在线时长合计 13.75h；短离线间隙合计约 4.0h（约 20%）。

**验证状态**：**confirmed，带修正**：
- 其他设备看到的是「几乎一直离线，只在第三方设备有进出后短暂显示在线」，而不是「每 20–30s 离线一次、N 在 2/1 之间跳」。在线和离线两帧在同一秒内到达，前端 2s 轮询几乎捕捉不到。
- relay 内部其实在断开后 1–3s 内就把本机置回在线了，所以 23s 的中位间隙是「广播可见的离线时长」，不是 relay 的状态。
- 9-23 05:06–05:11Z 那 4 个会话名册为空，是问题 4（半开）造成的，不是重放挡住了广播。

**替代解释**：会话期间其他设备进出触发的 lossy 名册帧偶尔能送达，让名册短暂正确。这只会减轻症状。

**修复方向**
1. relay 在 joinDevice 之后、重放之前，先给新连接**可靠地**发一份 devices 快照，并广播 online。
2. 客户端：hello 后置 1（补齐中），收到 sync_complete 再置 2；断开时把名册标成「状态未知」（保留上次状态、置灰），不要直接改成 offline。
3. 回归测试：重放进行时，其他连接能收到新设备的 online 帧。

**是否在所有假设下都成立**：成立，和问题 1、2 正交。

---

### 3.6 问题 6：外部剪贴板桥造成的双发与内容改写（回声）

**机制（代码）**
- `is_own_write` 只认两种写入：marker 在 recent_writes 里，或 fp 与 `current_content_fp` 完全相等且在 5s 窗内（`sync.rs:1021-1028,1037-1041`）。接收端的 `already_current` 也只比较完全相等（`sync.rs:2203-2208`）。
- 外部进程 clearContents 之后重写剪贴板，marker 必然丢失；写进去的内容和 Clipsync 写的在规范化后也不一样，于是两条路都认不出，被当成用户复制广播出去。

**证据**
- 探针 `loop-guard miss CANDIDATE` 共 **15 条**（不是任务说的 10 条）：9-18 4 条、9-20 3 条、9-21 3 条、9-22 4 条、9-23 1 条。15/15 都是 `marker_present=false marker_known=false fp_matches_current=false`，14 条前面是来自 21737ae8 的 apply，1 条来自 38cca12d。
- **Clipsync 不可能是写入者**：
  - 文本：Windows 发来的 `ct_len=160`，按线格式算正好是一个 11 字节纯文本、不带 RTF 的 bundle。本机 `write_rich(rtf=None)` 会退回 `write_text`，只写 utf8 和 marker（`platform/macos.rs`），而 441ms 后读回来是 `had_rtf=true`，change 计数也变了。
  - 图片：回声 PNG 带 `sRGB/eXIf` 块，是 TIFF 经 NSBitmapImageRep 转出来的；Clipsync 只按原字节写 PNG（`sync.rs:2254`）。`82×32761` 那一对只有 84.5% 的像素完全相同；`945×496→945×495` 是一次重采样。
  - `9-21 02:53:55Z` 收到的是图片，0.43s 后广播的却是文本加 RTF，类型都变了。
- 另一类是「桥先到」（B 型）：relay 窗口内本机 423 条 event 里，204 条在 ≤3s 前有其他设备发过 event。按平移 ±30/60/120/300s 算巧合基线，只有 9–46 条；要求 ct_len 相等时基线只有 0–10 条，真实值 128–140 条。其中 7 条（A 型）是「先 apply 再 broadcast」，7/7 都亮了探针；约 196 条（B 型）在 broadcast 之前没有 apply，探针按设计看不见。
- 候选桥：ToDesk（ToDesk_Service / ToDesk / ToDesk_Session_Proxy）；网易 UURemote（4 个进程在跑，server 日志里有「粘贴板-清空粘贴板」「写内容」，还原样转写了 `com.clipsync.write-token`）；Universal Clipboard（Studio 新硬件 UUID 下没有 useractivityd plist，Handoff 是默认开启）。ToDesk client 在 08-30 到 09-06 的明文日志里，广播前 300ms 内出现 ToDesk 写剪贴板行的比例：回声 13/30，对照组 8/603。

**验证状态**
- 「写入者不是 Clipsync，也不是第二个 Clipsync 实例」：**confirmed**。
- 桥是哪个工具：**unverified**，ToDesk、UURemote、Universal Clipboard 三者可能分时段各占一部分。ToDesk 会话日志只覆盖 9-22 15:55Z 之后，15 条探针里有 14 条早于这个时间。
- 「B 型是本机回声、5.2% 被严重低估」：**refuted**（§5 R14）。B 型的方向判断不了：本机先发、对端跟发的反向配对也有 108 条，而且两边时差多在 1 秒以内。它和 5.2% 的防回环漏检不是同一个量。
- 第三台设备的原件被覆盖：代码层面会发生（原件先到，回声后到且 HLC 更新、fp 不同，就会覆盖）。本机作为第三方的历史日志里有 42 次跨源 apply→apply（≤3s），都在 8-19 到 9-17 之间，**9-18 之后为 0**。现窗口内没有直接观测。
- 乒乓 / 自激：**没有证据**。9-22 17:31 和 9-23 10:12 CST 两组都更符合用户在源端重复复制（§5 R16）。
- 与 memory.md 的关系：memory.md「内容相同所以 LWW 无害」被这批探针**推翻**，内容其实不同。memory.md「已排除对端收到后回声」依据的 9-17 单次实验，同样符合「当时没有桥会话」，不能作为否定证据。memory.md 里写的「5.2%」来自 Mac mini 时期，也要标上机器。

**修复方向**
1. 先补可观测性，这一步在所有假设下都成立，也不碰不变量：`poll_clipboard` 准备 broadcast 时，如果 ≤3s 内**收到过**远端 event（不论 applied 还是 history-only），打一条 warn，带上远端 origin、双方 fp 前缀、尺寸或长度。这样 B 型就能被看到。
2. 判别实验：分别关掉 ToDesk、UURemote 的剪贴板共享和 Studio 的 Handoff，每次在 ainuoke-PC 和 Macbook 上连续复制 20 条唯一短串，看回声率跟着哪一个降到 0。
3. 产品层：检测到远控进程有活动会话时，提示用户关闭其剪贴板共享。
4. 引擎层兜底只能放在**接收端**做近似去重（文本按空白归一化，图片用尺寸 ±1 加感知哈希），发送端的「刚收到远端 event」窗口对 B 型无效。这会碰「防回环三件套」这条 ★ 已拍板不变量，**必须先问用户**，而且要用三种实测形态（差 1px、换编码、加减 RTF）做反证测试。

---

### 3.7 问题 7：同一 device_uuid 的第二个端点（9-23 00:18–00:51 CST）

**机制（代码）**：relay 按 `*conn` 登记（`main.go:934`）；`joinDevice` 对同一个 id 只做 `di.conns++`，不踢旧连接（`main.go:738-764`）；event 扇出给所有 conn（`main.go:1159-1169`）；客户端遇到 `origin == st.device_id` 直接 `Skipped`（`sync.rs:2153-2154`）；`ensure_device_uuid` 读到已有 uuid 就直接用，不和硬件绑定（`clipsync-daemon/src/config.rs:164-166`）；label 是后写覆盖（`main.go:757-759`）。

**证据**
- relay 上 fdd4 同时有 2 条连接的时段：`00:18:16–00:31:18` 和 `00:32:30–00:51:43 CST`，中间有 72 秒只剩 1 条。两段都远长于 pongWait 75s，说明对面有一个活着、会回 pong 的端点。
- 本机从 `16:01:17Z` 连上后一直没断，直到 `00:37:23Z` 重启，所以这 4 次额外 connect、2 次 INCOMPLETE、2 次 disconnect 都属于对方。
- relay 在这一小时比本机净多出 **5 条**本机从没广播过的 event（cursor 9218、9221、9229、9231/9232 之一、9268/9269 之一），相邻各小时都一一对应。
- unified log 在这段时间里只有 `clipsync[3668]` 一个 PID，本机只有一个用户。本机约 10s 一次、连续 35 条的广播，第二端点只跟了 1 条，说明它读的是另一块剪贴板。

**验证状态**：存在第二端点 **confirmed**。它是迁移源 Mac mini：**推断**（迁移后原机重新开机、Clipsync 自启，时间上吻合），本地证据无法证实。

**影响（修正后）**：Mac 之间有 Universal Clipboard 兜底，「互相收不到」用户未必察觉。更实际的影响是：其他设备把 Mac mini 的剪贴板当成 Studio 发的；名册只显示一行；两台机器共享 stash 归属；**如果 Mac mini 带着旧 config（label=Mac mini）再连上来，名册会被刷回「Mac mini」**。另外，本机那段约 10s 一次的重复广播（38/52 对集中在这一小时）疑似「同身份双机 + Universal Clipboard」形成的往返，属于推断。

**修复方向**：马上要做的是请用户确认 Mac mini 上的 Clipsync 已经退出或卸载，要继续用就删掉它 config 里的 device_uuid 重新配对。结构上：(1) relay 在同一 deviceID 的 `di.conns>1` 持续超过 70s 时打 WARN；(2) 生成 device_uuid 时记下硬件指纹（IOPlatformUUID 的哈希），不一致就换新 uuid，并把旧 uuid 放进 prev_ids，这样迁移或克隆 config 会自动分叉出新身份；(3) relay 的 connect 日志加上 label（IP 已脱敏，不强求）。

---

### 3.8 问题 8（低）：登录时成对启动

**机制**
- 两个启动源：(a) loginwindow 的旧式 SharedFileList 登录项。unified log 在 `22:44:36.446 / 22:54:14.156 / 23:11:04.797 SGT` 有 `LaunchItemsInSharedFileListRef count = 4 … performAutolaunch, launching: /Applications/Clipsync.app`（另外 3 项是 snapslate / Surge / Clash Verge，推断随迁移带过来）。(b) LaunchAgent `com.clipsync.app`（`RunAtLoad`，没有 KeepAlive，指向裸二进制，`clipsync-tauri/src/main.rs:344-391` 写出），推断是落选的那个。23:57 那次开机登录时 SFL count=0，所以只由 LaunchAgent 启动了一次。
- 落选实例会被 single-instance（2.4.2，notify 成功后 `std::process::exit(0)`）拦下，不起引擎、也不连 relay（relay 在各窗口都只看到一条 connect）。但在 `main.rs:1868` 注册插件**之前**，它已经做了：打日志（`1698-1699`）、`restrict_perms`、`ensure_device_uuid`、全量 `load_history`（`1706-1719`，现在 history.json 是 39,976,414B），并启动了 saver 线程（`1832-1859`，`last_sig=(usize::MAX,..)`，首轮无条件写）。

**证据**：从 08-15 到 09-23 共 29 次 `clipsync starting`，其中 10 对间隔 0.42–5.76s。unified log 显示 pid 92944 在 `22:44:46.104` 连上 WindowServer、`22:44:49.781` 关闭连接（exit barrier 超时）。它从打出 starting 到死亡约 8.2s，超过了 saver 的 4s 首轮。

**0 字节 `.history.json.92944.0.tmp`：contested**
- 认为属于本机落选实例的依据：unified log 里本机确实有 `clipsync[92944]`，它的死亡时间和 tmp 的 birth（`22:44:49`）在同一秒；它活得够久，saver 能触发，也就能 open 这个 tmp。
- 反对的依据：tmp 的 ctime `23:19:14` 和其他迁移文件相同；「open 之后、第一次 write 之前被杀」是一个微秒级窗口；10 对成对启动只留下了 1 个 tmp。
- 目前倾向「属于本机 pid 92944」（unified log 是直接证据，ctime 只是迁移后又改过一次元数据），但没有定案。

**验证状态**：两个启动源 confirmed（哪个是落选者属于推断）；「第二实例无副作用」被推翻。「落选实例用旧快照 rename 覆盖主实例较新的 history」是推断，没有观测到。

**影响**：登录时面板弹一次（回调里调了 `show_panel`）；多一轮约 40MB 的读入；可能留下垃圾 tmp；存在丢几秒历史的竞态（推断）。另外主实例本身每次启动都会无条件重写约 40MB，每次 sig 变化还要再整份重写，写放大多大**没有量过**。

**修复方向**：把 load_history、restrict_perms、ensure_device_uuid 和 saver 全部移进 `setup()`，或者在 `main()` 一开头用 flock 做早期单实例闸；saver 的 `last_sig` 初值改为已加载历史的 sig；只保留一种自启方式（SMAppService 或 LaunchAgent 二选一），并清掉残留的 SFL 登录项；`clipsync starting` 这一行补上 pid、ppid、`XPC_SERVICE_NAME`。

---

### 3.9 问题 9（低）：改名与设备映射

- 传播机制正常：relay 名册按 device_id 一行（`main.go:739-763`），引擎在启动时读一次 label（`main.rs:1761`），`set_config` 不通知引擎（`main.rs:1336-1370`），各端渲染历史来源时用实时名册反查（`main.rs:517-529`），所以新名一到，过去来自 fdd4 的历史条目会**整体**改显示为「Mac studio」，「Mac mini」这个筛选项消失。本机 `05:06:15.315Z` 起的 hello 带 `device=Mac studio`，此前 4753 行都是 `device=Mac mini`。
- 「Mac mini 是这台 Studio 的错误标签」：**refuted**（§0，§5 R10）。
- 「UI 没有改名入口」：**refuted**。配对页的「本机名称」字段（`index.html:222/235` → `main.rs:1539-1561 / 1618-1631`）写入 config 后重启，uuid 不变，只是入口很别扭。
- 「改名已稳定传播」只在 13:06–13:12 CST 这 6.5 分钟里验证过，问题 7 的第二端点一旦重新上线就可能把名字刷回去。
- 修复方向：设置里加「本机名称」，保存时提示需要重启；`DELIVERY.md` 里「device_id=blake3(label)」的说法已经过时；memory.md 里的设备映射改写为「fdd4e694：9-22 14:37Z 前在 Mac mini，之后迁移到 Mac Studio」。

---

## 4. 因果链（只画有证据支撑的边；虚线是推断）

```
[问题1 幽灵累加器, 客户端]  ──(confirmed: 计数闭合 281 = 199 配 INCOMPLETE + 82 首触发)──►  补片重连风暴 (Mac mini 9-22; Studio 9-23 小件)
        │                                                                          │
        │                                                                          ▼
[问题2 relay 全量重放 + 重放期间不读上行]  ──(confirmed)──►  每轮重下约 130MB; INCOMPLETE 248/251 是断连后的计数
        │                                                                          │
        ├──(confirmed)──► 本机外发 event 被扣留（约 3 分钟 / 约 43 分钟）
        └──(confirmed)──► 名册只在重放后以 lossy 方式广播一次 ──► [问题5 名册失真]

[问题3 Studio 链路劣化] ─ ─(推断: Surge FINAL,Home 绕行 + DNS 错误爆发时间吻合)─ ─► writer 30s 超时 ──(confirmed)──► close_notify ×26（都在重放中途）
        ▲                                                                          │
        └──────────── 问题2 让发送缓冲一直满，放大了任何一次下行停顿（confirmed：9-22 同样的重放没有一次 relay 主动拆连）

[已知残差：单个大 lastClip 帧] + 下行 <41KB/s 或停滞 ──(confirmed)──► [问题4 80s 循环]；relay pongWait 75s 先断
[问题3] ─ ─(推断: 13:04–13:09 SGT Home-US failed ×3)─ ─► [问题4]

[外部剪贴板桥] ──(confirmed: 写入者不是 Clipsync)──► [问题6 双发/改写]     (与重连计数无关)
[迁移复制 config] ─ ─(推断: 源机 Mac mini 重新上线)─ ─► [问题7 同身份双端点] ──(confirmed 代码)──► 事件被 Skipped、名册合并、label 被覆盖的风险
[迁移后的 SFL 登录项 + LaunchAgent] ──(confirmed)──► [问题8 成对启动]      (与重连计数无关)
```

**不成立的边**：
- 成对启动 → 重连风暴：没有这条边，relay 上每个窗口都只有一条连接。
- 回声 → 重连：没有直接的边。重复的图片 event 会给 lossy 队列加压，但没有观测到造成断连。
- 风暴 → 远端剪贴丢失：被推翻（§5 R4）。

---

## 5. 被推翻 / 修正的结论（负面结论也要留）

| # | 原结论 | 判定 | 依据 |
|---|---|---|---|
| R1 | 9-22 风暴是 relay 24h TTL 清掉大件后才结束 | refuted | 循环断在 `16:25:38 CST` 那次真实的重放丢帧（dropped=2，客户端 `08:26:50Z relay error`）；cec8 在 9-22 15:57、16:02Z 和 9-23 多次仍被重组 |
| R2 | 233 次 `3/233` 全部是尾巴不动点 | 部分 refuted | 9-23 `03:02Z` 那 3 次是被截断的重放开头，之前 1.5h 没有重组 |
| R3 | 根因是「20s 阈值比重放短，缺的帧排在大件后面」；修法是停滞时钟从 replay_done 算起 | refuted | cec8 在每轮长会话里都已完整重组（84 次），被判 stuck 的是新长出来的幽灵；按 replay_done 修会让循环失去上界 |
| R4 | 风暴期间远端剪贴 0/33 到不了本机剪贴板，原因是 lossy 扇出被重放挤掉 | refuted | 29/33 的内容在 0–2s 内已经由外部桥送到本机（文本 ct_len 完全相同）；风暴结束后同样模式 86/96，只有 5 次 applied；history 里有风暴期实时到达的远端行 |
| R5 | 发作前后 applied 比例约 80% | refuted | 风暴后 08:21Z–当天结束 96 条里只有 5 条 applied |
| R6 | 一个根因同时解释 stuck、close_notify、half-open | refuted | half-open 发生在大件过期之后、重放瞬间完成、读循环在跑；9-22 同样的重放下 0 次 relay 主动拆连 |
| R7 | 重放 130MB 固定要 11 分钟 | refuted | Mac mini 9-22 是 56–138s；11 分钟只出现在 Studio 9-23 劣化期 |
| R8 | 05:07–05:11 是误判、链路是活的；缓冲积压会让入站静默没有上界 | refuted | 恢复后约 100KB/s，前 4 次失败必须有路径退化；每个完整帧都刷新 `last_rx`（`sync.rs:1315`），静默上界是单个最大帧 |
| R9 | relay 收到任意入站帧就续期读超时，在所有假设下都安全 | refuted | 下行死、上行活时 relay 永远不会断开 |
| R10 | 「Mac mini」是这台 Studio 的错误标签，不存在另一台 Mac mini | refuted | 迁移证据（§0）；第二端点（问题 7） |
| R11 | UI 没有改名入口 | refuted | 配对页的「本机名称」字段 |
| R12 | 本机 Handoff 关着，可以排除 Universal Clipboard | refuted（对 Studio） | 那个 plist 属于旧硬件 UUID 474EA353 |
| R13 | /Applications 里只有 ToDesk 这一个远控 | refuted | UURemote 在运行，且会重写 pasteboard |
| R14 | B 型说明回声 5.2% 被严重低估，197 次都是本机回声 | refuted | 两者是不同机制；方向判断不了（反向配对 108 条） |
| R15 | Macbook↔Windows 160 个相邻对完全不经过本机 | refuted | 只有 63–64 个在 ±3–4s 内没有本机事件 |
| R16 | 9-23 10:12 CST 的 6 轮是 A/B 乒乓自激 | refuted | 本机 0 次 apply，history 按 fp 去重后只剩 1 行，两边内容相同 |
| R17 | 01:34Z 的 reset 和 DNS 失败说明链路自己在抖 | refuted | 和 Surge 重载 profile、utun6 重建精确到毫秒 |
| R18 | 本机到 relay 走 Clash TUN 的 MATCH,Proxy | refuted（对 9-23 00:01 SGT 之后） | 接管 utun6 的是 Surge，规则落到 `FINAL,Home` |
| R19 | 9-22 那 6 个 74–77s 的 relay 会话是 pongWait 断连的证据 | refuted | 其中 5 个是客户端 stuck 先断；relay 的 connect 在重放之后才打 |
| R20 | memory.md「内容相同所以 LWW 无害」 | refuted | 探针显示内容被改写（fp 不同、RTF、像素） |

---

## 6. 建议的修复顺序与验证实验

| 步骤 | 做什么 | 是否碰 ★ 不变量 | 验证实验（能变红的闸） |
|---|---|---|---|
| 0 | **马上（不改代码）**：请用户确认旧 Mac mini 上的 Clipsync 已经退出或卸载 | 否 | relay 之后不再出现 fdd4 两条连接并存 |
| 1 | 问题 1：`buffer_chunk` 丢弃已完成 id 的分片；repair 额度按 id 计 | 否（只在客户端收端） | 单测：持有 {k+1..N-1} → 喂 0..N-1 → 不产生新累加器、repair=0；不变量测：同一 id 终身 repair ≤ MAX；**变异验证**：去掉守卫后单测必须变红。线上：开 debug（`sync.rs:2032`），确认 `stuck at` 在大件存在期间不再成组出现，每个 id 每进程只重组 1 次 |
| 2 | relay writer 写失败 / ping 失败补日志（err、帧大小、帧类型）；客户端 `ServerMsg::Devices` 加 debug | 否 | 下一次 close_notify 能定性为 timeout 还是 EPIPE/RST |
| 3 | 问题 5：join 后先可靠地发 devices 快照；客户端断开时标为「未知」，收到 sync_complete 才置「已同步」 | 否 | 回归测试：重放进行时其他连接能收到 online；新连接能收到名册 |
| 4 | 问题 2：hello 带已持有 id 或水位，relay 跳过；读循环和重放并行 | **是**（lossy ↔ 可靠补发配对），先问用户 | 已持有完整 set 的设备重连 N 次，重组次数为 0；重放期间复制，relay 立即记到 event |
| 5 | 问题 3 判别：劣化期给 Surge 加 relay 域名 DIRECT 做 A/B | 改用户网络配置，**先征得同意**；并和 home-gurad 规则协调 | DIRECT 下 close_notify 和 ≥30s 停滞是否消失 |
| 6 | 问题 4：大图走 `clip_chunk` 分片（已记录的结构修复）；liveness 按原始字节刷新；修 `sync.rs:64-94` 注释 | 分片涉及协议，先问用户 | 限速 <40KB/s 加 3MB lastClip，重连不再进 80s 循环 |
| 7 | 问题 6：先加「broadcast 前 ≤3s 内收到过远端 event」的 warn；再做关桥判别实验 | 可观测性不碰；近似去重碰「防回环三件套」，**必须先问** | 分别关 ToDesk / UURemote / Handoff，看回声率跟着哪一个降到 0 |
| 8 | 问题 8：副作用移进 `setup()` 或加 flock 早期闸；只保留一种自启；启动日志带 pid/ppid | 否 | 登录后只有 1 条 starting；不再产生 `.history.json.<pid>.0.tmp` |
| 9 | 问题 7 结构修复：device_uuid 绑定硬件指纹；relay 对同 id 多连接打 WARN | 否（身份生成逻辑要问用户） | 拷一份 config 到另一台机器，启动后自动分叉出新 uuid |

---

## 7. 仍未解决的问题

1. 那 3 个 / 227 个尾巴具体是哪些 seq，需要 debug 日志（`sync.rs:2032`）才能直接证实。
2. 大件（cec8/e3957，约 130MB）是谁上传的：relay 的 `stash_chunk_bin` 不记发送端，本机也不落盘 stash origin，需要在 relay `main.go:1308` 附近把 sender deviceID 打进日志。
3. Studio 下行只有 KB/s 级的原因（Surge Home 出口 / 代理节点 / Caddy / VPS），需要写错误日志 + DIRECT A/B 才能分开。TLS 终止者是原生 Caddy 还是 `kiro-caddy` 也没核实。
4. 05:06–05:11Z 是「慢」还是「大块停滞、小帧能过」：需要在客户端记录每个会话收到的原始字节数。
5. 第二端点是否就是 Mac mini：需要 Mac mini 本机在 16:18–16:51Z 的日志，或 relay 未脱敏的来源 IP。
6. 回声用的桥是哪一个（ToDesk / UURemote / Universal Clipboard）；第三台设备上回声实际被 apply 了几次，需要 Macbook / PC / Pixel 自己的日志。
7. 21737ae8（Windows）9-22 有 7 个会话正好 75s 结束（pongWait），还有 10 次 connect 先于上一条连接的 disconnect，说明 relay→客户端单向不通或 pongWait 误杀并不只发生在本机，没人查过。
8. `config_redacted.json` 里 4 个 hidden_devices uuid（`206f1e21/8e7ca010/04dfa92b/d5b57708`）来自哪里：relay 日志、客户端日志、仓库里都没有命中，也不是 `blake3(label)`。
9. relay 进程（PID 98247）从什么时候开始运行、RSS 多少、24h 驻留约 142MB chunk set 占多少内存、出口流量多少：都只有代码推断，没测。
10. history.json（39,976,414B）整份重写的写放大（每次 sig 变化都重写约 40MB）没有量过。
11. 落选实例是否在其余 9 对成对启动里完整 rename 覆盖过 history.json，现有日志分不开；0 字节 tmp 的归属仍是 contested。
12. 9-18 到 9-22 在 Mac mini 上打出探针时版本号报的是 0.9.2，但探针提交 `763f49c` 随 v0.9.3 才发版，说明当时跑的是本地构建。9-23 的 00:37 / 01:16 / 05:06Z 三次重启都是开发期重新构建安装，每次都会触发一轮全量重放并清空累加器。数字对比时要考虑这一点。

---

### 附：本报告与项目既有记录的关系
- memory.md「本机回声 5.2%」一节：数据来自 Mac mini，应该标注机器；「内容相同所以 LWW 无害」被推翻；「已排除对端收到后回声」的依据不足以排除外部桥。
- memory.md 与 `sync.rs:77-86` 已记录的「单个未分片帧 → liveness 死循环」残差，在 9-23 05:06Z 以一张普通的 3.1MB 图片实际触发了，说明暴露面比注释估计的大。
- CLAUDE.md「上传慢先排查 Clash」：在 Studio 上现在接管流量的是 Surge，排查对象要换。
- 以上几处需要改的记录，本次调查按只读规则**没有动**，由后续会话按 `$docs-sync` 处理。
