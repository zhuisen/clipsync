# relay 迁移方案：203.0.113.20 → 203.0.113.10（2026-08-05）

> 本文是计划，不是现状。执行完把结论并入 `CLAUDE.md` 的「VPS / 生产运维速查」与 `docs/ARCHITECTURE.md`。
> 所有事实均为 2026-08-05 实测，不是照抄旧文档（旧文档的 `-addr` 就是错的）。

## 0. 先纠正一个预期：服务器上几乎没有东西要搬

「打包整个项目迁移」听起来很大，但 clipsync 在服务器上的全部footprint 是：

| 东西 | 大小 | 说明 |
|---|---|---|
| `/usr/local/bin/clipsync-relay` | 9.5 MB | 一个 Go 静态二进制 |
| `/etc/systemd/system/clipsync-relay.service` | 12 行 | 见 §3 |
| Caddy 的一个 site block | 3 行 | 反代到 relay |

**没有数据库、没有落盘、没有配置目录。** relay 是纯内存 hub（这是架构评审拍板的结论，不是疏漏）。代码在 GitHub + 本机，不在服务器上。

所以这次迁移的难点**不在服务器**。

## 1. 真正的风险：端点 URL 焊死在每台客户端的配置里

每台设备的 `config.json` 里有一行 `relay`，当前是 `wss://clip.43-160-245-214.sslip.io/ws`。

**这个域名是从旧 IP 推导出来的**（sslip.io 把 IP 编进域名）。换机器 = 换 IP = 换域名 = **必须改每一台设备的配置**。

由此得出三条：

- ★ **服务端切换和客户端切换必须视为同一个原子操作**。只切一半 = 两个 relay 各自成群，**双方都"正常同步"但互相看不见**——这比直接断线更难发现。
- ★ **迁移期间两个 relay 都留着**，回滚就是把客户端的 `relay` 改回去，秒级生效。
- ★ 一次只动一台设备，改完立刻验证它能看到其他已迁移的设备。

## 2. ★ 这次该顺手摆脱 IP 耦合（需要你拍板）

| 方案 | 现在的成本 | 下次再迁移的成本 |
|---|---|---|
| A. `clip.43-108-32-48.sslip.io` | 0（sslip.io 自动解析，实测已指向新机） | **重来一遍：改 4 台设备配置 + 手机重新配对** |
| B. **`clip.doushutangmu.com`** | 加一条 A 记录 | **0 —— 改 DNS 即可，客户端一个字都不用动** |

实测你**已经控制 `doushutangmu.com`**，且这台机器上已经跑着 4 个子域（`ko01.edge` / `tomskill` / `mail` / `mail.xshinova.com`），Caddy 自动签证书的机制现成。`clip.doushutangmu.com` 目前**无记录**，可用。

**建议 B。** 两个方案在这次都要付"改 4 台设备"的代价，付给一个稳定名字就永远不用再付第二次；付给 IP 域名则等于把同样的痛苦预约到下一次。

> **已拍板：方案 B `clip.doushutangmu.com`**（2026-08-05）。
> DNS 托管在 **Cloudflare**（NS = `athena/denver.ns.cloudflare.com`）。现有 `ko01.edge` / `tomskill` / `mail` 三个子域都已 A 记录直指 `203.0.113.10`，照抄同一种即可。
> ★ **A 记录必须是 DNS only（灰云），不能开橙云代理**：Cloudflare 代理会终止 TLS 并对 WebSocket 有自己的超时与缓冲策略，而 relay 靠长连接吃饭；同时 Caddy 需要直连做 ACME。现有那三个子域用的什么模式，照抄。

## 3. 目标机现状（2026-08-05 实测）

| | 203.0.113.20（旧） | 203.0.113.10（新） |
|---|---|---|
| 系统 | — | Ubuntu 24.04.2 · x86_64 |
| 可用内存 | ~836 MB | **939 MB** |
| 磁盘 | — | 33 G 可用 |
| 反代 | Caddy **在 Docker 容器里**（`kiro-caddy`） | Caddy **原生** `/usr/bin/caddy` |
| relay 绑定 | `172.17.0.1:9099`（被迫走 docker0） | **可以用 `127.0.0.1:9099`** |
| 同机租户 | 13 个容器 | tomskill(:5055 python) · mail-receiver · mail-xshinova · ko01.edge |
| 防火墙 | — | ufw active，22/80/443 已放行 |
| sudo | NOPASSWD | NOPASSWD |

**两个对迁移有利的差异**：
1. 反代原生 → relay 绑 `127.0.0.1` 即可，不再暴露给同宿主的任意容器（旧机是被 docker 逼的）。
2. 可用内存 939MB > 旧机 836MB → relay 的配额常量（按宿主内存定档）**无需改动**，`TestAccountQuotasStayHostSized` 继续成立。

**不能碰的**：`tomskill.caddy` / `mail-sites.caddy` 两个 import 文件，以及 :5055、:3000、:2019。新增配置**必须走独立文件 + 一行 import**，与现有租户同构。

## 3.5 执行进度（2026-08-05 实时）

| 阶段 | 状态 |
|---|---|
| Phase 1 新机装 relay | ✅ 二进制 sha256 `c93dbe00…` 三方一致（与 CLAUDE.md 记录的 v0.7.0 部署值相符）· 绑 `127.0.0.1:9099` · Caddy 独立文件 + import · **Let's Encrypt 证书已签发** · tomskill/mail 未受影响 |
| Phase 2 隔离账号验证 | ✅ 5/5：文本双向 · 图片 · 收纳箱 3MB 分片 · 名册互见 |
| Phase 3 Mac mini | ✅ 已切，relay 日志见 `device=fdd4e694` |
| Phase 3 Pixel 10a | ✅ 已重新配对到新组，双向同步实测通过 |
| Phase 3 **Macbook** | ⬜ **待办（需在那台机器上操作）** |
| Phase 3 **ainuoke-PC** | ⬜ **待办（需在那台机器上操作）** |
| Phase 4 停旧 relay | ⬜ 等 4 台齐了再做 |

> ★ **当前处于预期中的"分裂"状态**：Mac mini + Pixel 10a 在新 relay，Macbook + ainuoke-PC 还在旧 relay，**两组互相看不见**。这不是故障，但**别在这期间依赖跨这两组的同步**。

### 剩余两台的操作

**Macbook（macOS）** —— 一行：

```
pkill -f "Clipsync.app/Contents/MacOS/clipsync"; python3 -c "import json,pathlib;p=pathlib.Path.home()/'.config/clipsync/config.json';d=json.loads(p.read_text());d['relay']='wss://clip.doushutangmu.com/ws';p.write_text(json.dumps(d,indent=2,ensure_ascii=False))" && open -a /Applications/Clipsync.app
```

**ainuoke-PC（Windows PowerShell）** —— 一行，跑完手动重新打开 Clipsync：

```
Stop-Process -Name clipsync -Force -EA 0; $p="$env:USERPROFILE\.config\clipsync\config.json"; $j=Get-Content $p -Raw | ConvertFrom-Json; $j.relay="wss://clip.doushutangmu.com/ws"; $j | ConvertTo-Json -Depth 9 | Set-Content $p -Encoding UTF8
```

改完在该机上确认设备列表能看到 Mac mini 与 Pixel 10a；看不到就是没生效，把 `relay` 改回 `wss://clip.43-160-245-214.sslip.io/ws` 回滚。

## 4. 执行步骤

### Phase 0 — 迁移前的"无损"前置（★ 唯一真正会丢的东西）

relay 的**内存态收纳箱**不会跟着迁移——重启就没了（这是既有行为，不是迁移引入的）。

- [ ] 在各设备上把收纳箱里**还需要的文件先下载/保存**。迁移后 relay 侧为空，各设备本地副本不受影响，但"别的设备还没取走的那些"会消失。
- [ ] 记下当前设备名册（4 台），迁移后用于核对。
- 剪贴板历史、配对信息、group_key 全在客户端本地，**不受影响**。

### Phase 1 — 新机装 relay（不影响任何现有用户）

- [ ] 取 token：`python3 -c "import json,pathlib;print(json.load(open(pathlib.Path.home()/'.config/clipsync/config.json'))['token'])"` —— **绝不 `cat`/`echo` 配置文件，不入日志、不进报告**。
- [ ] 把**旧机正在跑的那个二进制**原样拷过去（而不是重新编译）：`scp` 下来 → `scp` 上去 → **比对 sha256 一致**。理由：这个二进制已在线上跑了 6 天，重新编译要额外回答"编出来的是不是同一个"。
- [ ] 装到 `/usr/local/bin/clipsync-relay`，unit 照抄旧的，两处改动：
      `-addr 127.0.0.1:9099`（不再需要 docker0）· `After=network.target`（去掉 `docker.service`）。
- [ ] Caddy：新建 `/etc/caddy/clipsync.caddy`，在 Caddyfile 末尾加**一行** `import /etc/caddy/clipsync.caddy`。
      站点 `clip.doushutangmu.com`（方案 B）→ `reverse_proxy 127.0.0.1:9099`。
- [ ] 方案 B 需先加 A 记录 `clip.doushutangmu.com → 203.0.113.10`，等解析生效再 `caddy reload`（否则 ACME 签证书会失败）。
- [ ] `caddy validate` 后再 reload，**绝不 restart**（restart 会中断 tomskill 和 mail）。

### Phase 2 — 用隔离账号验证新端点（不碰真实同步组）

- [ ] 起两个 mock daemon，**独立随机 account + 独立随机 group_key**，指向新端点，跑通：文本双向 · 图片 · 收纳箱分片大件。
      复用既有套路：`scratch/stash_throughput_probe.py` 的账号隔离写法。
- [ ] 只有这一步全绿才继续。**此时线上用户零感知，随时可以放弃。**

### Phase 3 — 客户端切换（一次一台，可随时回滚）

顺序有讲究：**先切一台桌面端，它随后要充当手机重新配对的 host。**

1. [ ] **Mac mini**：改 `config.json` 的 `relay` → 新 URL，重启 app。确认能连上（状态胶囊）。
2. [ ] **Macbook**：同上。确认两台 Mac 能互相同步 → 证明新 relay 真的在工作。
3. [ ] **ainuoke-PC**：同上。
4. [ ] **Google Pixel 10a**：★ 手机端 **UI 里没有编辑 relay 地址的入口**，正解是**重新配对**——在已迁移的桌面端「生成配对码」，手机输入即可，配对会把新的 `relay` + 同一个 account/group_key 一起写进去，**同步组不变、本地历史不丢**。
   - 备用通道：`adb shell am start -n com.clipsync.android/.MainActivity -e pair "<短码>"`。
5. [ ] 每切一台都确认：设备列表里能看到已迁移的其他设备。**看不到就说明分裂了，立刻回滚这一台。**

### Phase 3.9 — ★ 先发 v0.9.1 再停旧 relay（迁移方案初版漏掉的一步）

配对的会合点 `/pair` **写死在代码里**（`clipsync-jni` 的 `PAIR_URL`、`clipsync-tauri` 的 `DEFAULT_PAIR_URL`），**不读 `config.json`**。所以改客户端配置只搬走了"同步"，没搬走"配对"。

后果：旧 relay 一停，**两端的配对功能同时失效**——而且是在其它一切看起来都已迁移完成之后才暴露。已在 v0.9.1 改指新域名。

- [ ] 四台设备都升级到 **v0.9.1 及以上**，否则它们的配对仍拨向旧机。
- [ ] 升完再执行 Phase 4。

### Phase 4 — 收尾

- [ ] 4 台设备全在新 relay 上、互相可见、双向同步实测通过。
- [ ] 旧机：`systemctl stop clipsync-relay && systemctl disable clipsync-relay`。**先停不删**，观察 3–7 天。
- [ ] 观察期过后再删旧机的二进制 + unit + Caddy 里的 clipsync 段，并清理 **95MB 的 12 个 `.bak-*` 备份**。
- [ ] 更新 `CLAUDE.md`（IP / 域名 / ssh key / 绑定地址 / 同机租户）+ `docs/ARCHITECTURE.md` 部署表 + `README.md` relay 段。
- [ ] 刷新 `memory.md`。

## 5. 回滚

任何一步出问题：把该设备 `config.json` 的 `relay` 改回 `wss://clip.43-160-245-214.sslip.io/ws`，重启 app。**旧 relay 在 Phase 4 之前一直原样运行**，所以回滚是秒级且无副作用的。

手机若已重新配对到新组，回滚同样靠"用旧配置的桌面端重新配对一次"。

## 6. 明确不做

- ❌ **不趁机换 token**。换 token 会让"URL 改了"和"token 改了"两个变量同时动，出问题时无法定位。想轮换请在迁移稳定后单独做一次。
- ❌ **不趁机升级 relay 版本**。搬的是同一个二进制，行为完全一致；升级是另一件事。
- ❌ **不 restart 新机的 Caddy**（会中断 tomskill / mail），只 `validate` + `reload`。
- ❌ 不改 relay 的配额常量：新机内存 939MB ≥ 旧机 836MB，现有档位继续成立。
- ❌ 不碰新机上 tomskill / mail 的任何配置文件与端口。
