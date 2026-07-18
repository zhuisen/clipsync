# Clipsync 深度独立评审

结论：**Architectural Status = BLOCK；Recommendation = REQUEST CHANGES。**

密码学原语与 SPAKE2 核心实现整体扎实，但端到端系统仍存在可执行 XSS、事件静默丢失、relay 跨账户鉴权失效及无界资源占用。以当前状态，不建议继续发布或把它描述为稳定可用。

证据均来自实际代码读取；影响场景属于基于代码路径的静态推论。按约束未修改文件，未运行 build/test。

## ① 独立发现列表

| # | 严重级别 | 发现与依据 | 置信度 |
|---|---|---|---|
| I-01 | 🔴 Blocker | **远端设备名可形成 Tauri WebView XSS。** relay 不限制 `label/device_id`，同 ID 重连还能覆盖 label（[main.go:320](/Users/doushutangmu/Projects/active/clipsync/clipsync-relay/main.go:320)）；Tauri 原样解析为设备名（[main.rs:342](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:342)）；前端两处把 `who` 未转义拼入 `innerHTML`（[app.js:109](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/frontend/app.js:109)、[app.js:690](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/frontend/app.js:690)），同时 `csp:null`（[tauri.conf.json:27](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/tauri.conf.json:27)）。注入脚本能调用 `generate_pair_code`、`add_stash_path`、`set_config`、`restart_app`，从 UI 注入升级为密钥/文件/配置权限。 | 高 |
| I-02 | 🔴 Blocker | **本地剪贴板事件在 relay ACK 前就被视为“已同步”，网络窄窗会永久丢事件。** `make_event` 在发网前推进 `last_applied/seen`（[sync.rs:691](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:691)）；poll 随即清除 `clipboard_local_unsynced`、登记 history/current（[sync.rs:810](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:810)）；之后才入 writer 队列（[sync.rs:570](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:570)）。ACK 只更新 cursor（[sync.rs:842](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:842)），没有 pending/outbox/resend。enqueue 成功但 socket 写入或 ACK 前断线时，该 clip 不会重新 poll，也不会补发。 | 高 |
| I-03 | 🔴 Blocker | **接收端在 AEAD 验证前提交 cursor 和 dedup 状态。** `handle_server` 先推进 `last_cursor` 再 `apply_event`（[sync.rs:845](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:845)）；`apply_event` 又先 `mark_seen`（[sync.rs:1073](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:1073)），之后才解密认证（[sync.rs:1079](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:1079)）。篡改包、损坏包或恶意 relay 可先毒化 cursor/event ID，使后续合法原包被丢弃；状态不变量应是“认证成功后才提交”。 | 高 |
| I-04 | 🔴 Blocker | **relay 只有一个全局共享 token，没有 account 级授权。** token 比较通过后，客户端可任意声明 `account`（[main.go:285](/Users/doushutangmu/Projects/active/clipsync/clipsync-relay/main.go:285)、[main.go:290](/Users/doushutangmu/Projects/active/clipsync/clipsync-relay/main.go:290)），并按该字符串自动建房（[main.go:224](/Users/doushutangmu/Projects/active/clipsync/clipsync-relay/main.go:224)）。因此任何 token 持有者都能进入任意账户、伪造设备身份、读取路由元数据/密文快照、注入事件或删除 stash；不需要目标账户的 `group_key`。默认值还是 `testtoken`（[main.go:751](/Users/doushutangmu/Projects/active/clipsync/clipsync-relay/main.go:751)）。 | 高 |
| I-05 | 🔴 Blocker | **relay 聚合资源无界，可远程 OOM。** `accounts` 永不回收；`stash` 直接存储且无总字节/条数限制（[main.go:447](/Users/doushutangmu/Projects/active/clipsync/clipsync-relay/main.go:447)）；complete chunk set 永久保留（[main.go:190](/Users/doushutangmu/Projects/active/clipsync/clipsync-relay/main.go:190)）；`lastClip` 可长期持有接近 64 MiB；每连接又有 64 帧队列（[main.go:295](/Users/doushutangmu/Projects/active/clipsync/clipsync-relay/main.go:295)）。现有单帧、单 chunk 和 mailbox 上限只是局部上限，不构成总量配额。 | 高 |
| I-06 | 🔴 Blocker | **离线配对码会进入系统剪贴板并被自家同步。** 后端生成内容包含 `token/group_key`（[main.rs:869](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:869)）；前端直接展示并引导用户选中后按 `⌘C`（[app.js:409](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/frontend/app.js:409)）。这次复制会走普通文本同步和 history 入库（[sync.rs:773](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:773)、[sync.rs:810](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:810)），最终让根密钥出现在多台设备的明文 `history.json` 及第三方剪贴板管理器中。 | 高 |
| I-07 | 🔴 Blocker | **客户端与 relay 都缺少可靠半开检测。** 客户端每 15 秒发 Ping，但 Pong 空处理（[sync.rs:549](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:549)、[sync.rs:843](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:843)），发送 hello 后立即显示在线（[sync.rs:510](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:510)）。relay writer 写失败后只退出 goroutine，不通知 reader/关闭 `done`（[main.go:333](/Users/doushutangmu/Projects/active/clipsync/clipsync-relay/main.go:333)）。半开时 UI 可持续显示在线，发送队列最终阻塞或丢帧。 | 高 |
| I-08 | 🟡 Should Fix | **sync barrier 存在顺序竞态。** relay 先把新连接加入 `acc.conns`，解锁后才依次发送 `SyncBegin → snapshot → SyncComplete`（[main.go:298](/Users/doushutangmu/Projects/active/clipsync/clipsync-relay/main.go:298)、[main.go:351](/Users/doushutangmu/Projects/active/clipsync/clipsync-relay/main.go:351)）。并发 live event 可插入 begin/complete 之间；客户端在 `syncing=true` 时把它强制 history-only（[sync.rs:837](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:837)、[sync.rs:1119](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:1119)），该最新 clip 可能永远不落到实时剪贴板。 | 中高 |
| I-09 | 🟡 Should Fix | **HLC 可被远未来时间永久污染。** `merge` 无偏移上限，直接接受远端 `wall_ms`（[model.rs:96](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/model.rs:96)）；`last_applied/HLC` 不持久化。错误时钟或已泄露 GK 的设备可让正常事件长期成为 LWW loser。 | 高 |
| I-10 | 🟡 Should Fix | **设备身份由显示名派生，不稳定且会碰撞。** `device_id = blake3(device_label)`（[sync.rs:436](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:436)）；同名设备会把对方事件当自身事件丢弃（[sync.rs:1066](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:1066)），改名则等于创建新身份。应持久化随机 UUID，label 只作显示。 | 高 |
| I-11 | 🟡 Should Fix | **配置“原子写”不支持并发写者。** 临时文件名只含 PID（[config.rs:66](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/config.rs:66)），同进程并发写同一配置会共享同一个 temp；`merge_save` 又是无锁 read-modify-write（[config.rs:90](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/config.rs:90)）。主/设置窗口、窗口尺寸保存、配对导入、hotkey 均可能并发调用，存在 patch 丢失、互相 truncate 或 rename 失败风险。 | 中高 |
| I-12 | 🟡 Should Fix | **本地剪贴板保护仍有两个缺口。** 启动时仅记录 `change_count`，但把 `clipboard_local_unsynced` 初始化为 false（[sync.rs:460](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:460)），启动前已有内容可能被之后的 live event 覆盖；暂停模式又在检查 paused 前先推进 `last_change`（[sync.rs:742](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/sync.rs:742)），暂停期间复制的内容既不会在恢复后同步，也没有 sticky protection。 | 高 |
| I-13 | 🟡 Should Fix | **短码配对被硬编码到开发者 relay。** host/guest 都固定使用 `DEFAULT_PAIR_URL`（[main.rs:920](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:920)、[main.rs:952](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:952)），不使用用户配置的 relay。自托管用户仍依赖中心服务器，形成隐蔽的可用性和元数据边界。 | 高 |
| I-14 | 🟡 Should Fix | **UI 可能声称 E2EE 已启用，但引擎根本没启动。** `configured` 只检查字段是否 `Some`（[main.rs:1029](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:1029)）；实际 engine starter 还会因非法 GK 解析失败而返回 `None`（[main.rs:1061](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:1061)）；`has_group_key` 同样只检查非空（[main.rs:568](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:568)），前端随后显示“已启用”。安全状态应来自运行中引擎的真实状态。 | 高 |
| I-15 | 🟡 Should Fix | **客户端内存/IPC/渲染模型不适合 30 MiB 图片 × 200 条历史。** `get_state` 全量克隆 history/stash（[main.rs:333](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:333)），为所有图片生成完整 data URL（[main.rs:353](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:353)），前端同时重建 compact 与 Notes 两套 DOM（[app.js:105](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/frontend/app.js:105)、[app.js:725](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/frontend/app.js:725)）。history 只有条数 cap，没有字节 cap；入站 RTF 也无对称上限。 | 高 |
| I-16 | 🟡 Should Fix | **删除/下载语义可能造成数据复活或覆盖。** `delete_stash` 无论命令是否送达，先本地删除（[main.rs:560](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:560)）；断线时 relay 副本仍在，重连会复活。同名下载直接覆盖 `Downloads` 中已有文件（[main.rs:197](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:197)）。清空历史和删除 stash 均无确认。 | 高 |
| I-17 | 🟡 Should Fix | **发布版本已漂移。** Tauri 为 `0.3.4`（[Cargo.toml:3](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/Cargo.toml:3)），NSIS 仍为 `0.2.12`（[clipsync.nsi:8](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/installer/clipsync.nsi:8)），README 声称最新 `0.3.0`（[README.md:5](/Users/doushutangmu/Projects/active/clipsync/README.md:5)），所谓“当前状态”架构文档仍是 `v0.2.12`（[ARCHITECTURE.md:3](/Users/doushutangmu/Projects/active/clipsync/docs/ARCHITECTURE.md:3)。Windows build 脚本没有覆盖 APPVER，安装器会写错 DisplayVersion。 | 高 |
| I-18 | 🟢 Nit | history/UI 以毫秒时间戳作为唯一 key，碰撞会让复制/置顶命中错误条目（[main.rs:440](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:440)）；`open_url` 用字符串前缀代替 URL host/path 校验，可接受形似允许域名的恶意 URL（[main.rs:632](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/src/main.rs:632)）。 | 高 |
| I-19 | 💡 Suggestion | 密码学核心可保留：HKDF 子密钥分离、XChaCha20-Poly1305 AAD、SPAKE2 transcript/角色 confirm 顺序均合理（[crypto.rs:26](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/crypto.rs:26)、[pairing.rs:73](/Users/doushutangmu/Projects/active/clipsync/clipsync-daemon/src/pairing.rs:73)）。后续仍需设备级签名、GK 轮换/撤销和前向保密；`zeroize` 已依赖但未覆盖实际 key/bundle。大文件拆分应在行为测试锁定后进行。 | 高 |

## ② 对既有 4 条 🔴 的判定

| 既有结论 | 判定 | 理由 |
|---|---|---|
| 设备名未转义 + `csp:null` | **属实** | 两处未转义位置准确，攻击链成立。报告还略低估了入口：攻击者不一定是“同组设备”，持有全局 relay token 后即可冒充历史中已有的 `device_id` 并覆盖其 label，不需要 `group_key`。严格 CSP 落地前还需把 [index.html:7](/Users/doushutangmu/Projects/active/clipsync/clipsync-tauri/frontend/index.html:7) 的内联启动脚本移到外部文件，否则 CSP 会先破坏正常启动。 |
| Pong 丢弃、半开连接无活性检测 | **属实** | 代码确实没有 `last_rx/last_pong`、read deadline 或 watchdog，且 UI 在 hello 发出后即显示在线。报告应同时纳入 relay writer 写失败不通知 reader 的对称问题。 |
| relay 内存/存储无界可远程 OOM | **属实** | 总量确实无界，且可由持 token 的远端触发。“完全无界”字面略绝对：代码已有单帧、单 chunk、chunk 总数、pair mailbox 上限；但 accounts、每账户总字节、complete stash、设备记录、队列字节均无总配额，因此 Blocker 结论不变。 |
| 离线配对码复制导致 GK 回流 history | **属实** | `clipsync1:` 是普通可同步文本；本机先入 history，再广播给已有设备。若它仍是 relay 的 lastClip，新配对设备首次同步也可能收到。高级区虽有“含明文密钥”警告，但不能抵消持久化和第三方剪贴板暴露。 |

## ③ 既有报告遗漏或只轻描淡写的内容

完全遗漏：

- I-03：cursor/seen 在 AEAD 成功前提交。
- I-08：新连接加入房间与 sync barrier 发送之间的并发排序竞态。
- I-11：固定 PID temp 文件 + 无锁 merge 的配置并发写冲突。
- I-12：启动前已有剪贴板、暂停期间复制内容不受 sticky protection。
- I-13/I-14：短码配对硬编码中心 relay；“E2EE 已启用”可能与实际引擎状态不符。
- I-17：`0.3.4 / 0.3.0 / 0.2.12` 发布版本漂移。
- I-18：毫秒 key 碰撞和 `open_url` 前缀校验。

提到但优先级或根因描述不足：

- I-02 被描述成“writer 死亡窄窗”和中期 outbox，但实际不变量是**任何事件都在 ACK 前提交本地同步状态**，不只是 writer 恰好死亡。
- I-04 提到了 single token 和“中期 per-account token”，但没有明确指出：任何 token 持有者当前都能声明任意 account；这是 XSS、stash 删除和资源攻击的共同前置条件。
- “relay clip fanout cursor-recoverable”与实际仅保留一个 `lastClip` 矛盾；队列丢帧且连接不断开时甚至不会触发补偿。

## ④ 优先级异议与最终行动顺序

我不同意把 outbox/ACK 和 relay 事件重放放到 P2。它们与 XSS、relay 配额同属 P0：当前系统会把未确认事件展示成已同步，并在普通网络抖动中静默丢失，这是产品核心承诺失效。

建议顺序：

1. **立即停止发布**：先统一 `0.3.4` 版本矩阵，当前 Windows 安装器版本错误。
2. **封堵执行链**：`esc(who)`、严格 CSP、移动内联脚本；relay 对 account/device_id/label 做长度和字符校验；缩小 renderer 可调用的敏感命令面。
3. **封堵 relay 控制面**：强制 wss、移除默认 token、account-scoped 凭证、stash/账户/设备/队列字节配额、连接/写入/pong 超时、`/pair` per-IP 限额。
4. **修复同步提交协议**：本地 event 保留 pending，收到匹配 ACK 后再提交“已同步”；断线重发；relay 有界 cursor ring；接收端 AEAD 成功后再更新 `seen/last_cursor`；原子化 sync barrier。
5. **修复密钥与身份生命周期**：离线配对码使用 Rust 侧 Concealed/Transient 写入并禁止同步/history；pair URL 跟随配置；持久随机 device UUID；HLC skew clamp + watermark 持久化；设计设备撤销与 GK 轮换。
6. **修复本地状态与交互**：配置写锁/唯一 temp、启动/暂停剪贴板保护、真实 engine security status、删除/覆盖确认和失败回滚。
7. **最后做性能与结构**：图片缩略图、字节级 history cap、blob/SQLite、bounded command queue、阻塞图片处理移出 select loop；再拆 `sync.rs` 与 Tauri `main.rs`。

最终判断：既有报告的 4 条 🔴 均有代码事实支持，但它低估了 **ACK 前提交、接收状态认证顺序和全局 token 跨账户授权**。完成前四批工作前，不应宣称“可靠 E2EE 同步”或继续发布。

验证说明：本轮只运行了文件读取、`rg`、行号复核和 `git status`。未运行任何 build/test；工作区显示 3 个现有 untracked review 文档，未发现本轮产生的代码修改。由于沙箱阻止 Xcode 临时 cache 写入，`git diff --stat` 出现 `xcrun` 权限警告，未将其作为完整 clean-worktree 证明。