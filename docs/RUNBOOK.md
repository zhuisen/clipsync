# Clipsync RUNBOOK

> 2026-11-12 · 对应版本 v0.10.3。规则与禁止项的正本是 `CLAUDE.md`；本文只给操作步骤。
> 两个运行单元：桌面 app（本机，macOS / Windows / Android）和 relay（VPS，Go 单二进制，纯内存）。

## 1. 启动与停止

### 桌面 app（macOS）
- 安装位置：`/Applications/Clipsync.app`（二进制 `Contents/MacOS/clipsync`）。
- 手动启动：`open -a /Applications/Clipsync.app`。
- 登录时启动：app 设置 → 同步 → 登录时启动，写入 `~/Library/LaunchAgents/com.clipsync.app.plist`（launchd label `com.clipsync.app`，`RunAtLoad`，无 `KeepAlive`）。
- 停止：从菜单栏图标退出。要让 launchd 不再自启，在设置里关掉「登录时启动」，不要手改 plist。
- 看 launchd 状态：`launchctl list | grep clipsync`。
- app 用 single-instance 守卫：旧进程卡死时，新的 `open` 会被静默挡掉（见第 6 节）。
- `bash build_macos_app.sh` 会结束旧进程、覆盖安装并重启 app。只在要换新二进制时运行。

### 桌面 app（Windows）
- 安装器 `Clipsync-X.Y.Z-windows-setup.exe`（per-user）。登录时启动写 `HKCU\...\Run`。便携 zip 解压后 `config.json` 与 exe 同目录。
- 本机（macOS）无法验证 Windows 流程。Windows 真机验收项记在 `memory.md`。

### relay（VPS）
- 机器：`ubuntu@203.0.113.10`，本机 SSH 别名 `tomskill-prod`（密钥在 `~/.ssh/config` 里配）。同机还跑 tomskill、mail 等服务，动手前先看 `docker ps` 和 `systemctl list-units`。
- 登录：`ssh tomskill-prod`。
- 状态：`sudo systemctl status clipsync-relay`。
- 重启：`sudo systemctl restart clipsync-relay`。重启会清空内存里的收纳箱 stash 和设备名册。各设备本地副本不受影响。
- 二进制：`/usr/local/bin/clipsync-relay`，监听 `127.0.0.1:9099`，`-token` 必填。不要改 systemd unit、`-addr`、`-token`。
- 对外入口：原生 Caddy 反代，`wss://clip.doushutangmu.com/{ws,pair}`。配置独占 `/etc/caddy/clipsync.caddy`。改 Caddy 只用 `caddy validate` + `systemctl reload caddy`，不要 `restart`。

## 2. 健康检查

- 桌面端：主窗口底部状态胶囊显示「已同步 · N 台设备」。显示「状态未知」表示本机断线，不代表对端离线。
- 桌面端日志有近期的 `applied remote ... clip` 或 `broadcast local clip` 行，表示收发都在跑：见第 3 节日志路径。
- relay：`sudo systemctl is-active clipsync-relay`，应输出 `active`。
- relay 日志里设备重连：`sudo journalctl -u clipsync-relay --since '10 min ago' | sed -E 's/-token [^ ]+/-token <redacted>/'`。
- 端到端：在一台设备复制一段文本，另一台应在数秒内收到。测完再看第 3 节日志，不要只信单测。
- 本地测试闸：`cargo test --workspace`（要在已登录的 macOS 桌面会话里跑）、`go -C clipsync-relay test ./...`、`bash tests/e2e_local.sh`、`bash tests/e2e_reliable.sh`。

## 3. 日志位置

- 桌面端运行日志：`~/.config/clipsync/logs/clipsync.log.YYYY-MM-DD`（按天滚动，v0.9.2 起）。Windows：`%USERPROFILE%\.config\clipsync\logs\`。
- 桌面端配置与数据：`~/.config/clipsync/config.json`、`history.db`、`watermark.json`。
- 真实 `token` / `group_key`：桌面端在系统钥匙串（service `com.clipsync.app`）。CLI、Android、未迁移的旧配置在 `config.json`。读取只用 `python3 json.load`，不要 `cat` 或 `echo`。
- relay 日志：VPS 上 `sudo journalctl -u clipsync-relay`。日志会打 `-token`，贴出来前必须脱敏（见第 2 节 `sed`）。

## 4. 发布步骤

完整铁律（10 步）在 `CLAUDE.md`「版本与发版铁律」。摘要：

1. 查版本号占用：`git tag -l`、`git ls-remote --tags origin`、`gh release view vX.Y.Z`。
2. 对齐四处版本号：`clipsync-tauri/Cargo.toml`、`clipsync-tauri/tauri.conf.json`、`clipsync-tauri/installer/clipsync.nsi`（`APPVER`）、`clipsync-android/app/build.gradle.kts`（`versionName`，`versionCode` 加 1）。再改 README 状态行、`docs/ARCHITECTURE.md` 头部版本行、`DELIVERY.md` 版本表。
3. 跑测试闸（第 2 节最后一条的四项）。
4. 做真实验收，再重建四平台产物：`build_macos_app.sh`、`build_windows_installer.sh`、`build_windows.sh`、`clipsync-android/build.sh`（需 `ANDROID_NDK_HOME`）。按 `CLAUDE.md` 的对照表改名，核对大小量级。
5. 显式路径 `git add`，提交，打 tag，`gh release create` 挂四个产物。
6. 协议或 relay 有改动：先部署 relay，再发客户端（见下节）。
7. 刷新 `memory.md`。

### 部署 relay（原子换二进制）
1. 交叉编译：`GOOS=linux GOARCH=amd64 go -C clipsync-relay build -trimpath -o ../dist/clipsync-relay-linux-amd64 .`
2. `scp` 到 VPS 的 `/tmp`。
3. 备份现役二进制：`sudo cp /usr/local/bin/clipsync-relay /usr/local/bin/clipsync-relay.bak-YYYYMMDD`。
4. 同盘原子替换：`sudo mv /usr/local/bin/<新文件> /usr/local/bin/clipsync-relay`（避免 `Text file busy`）。
5. `sudo systemctl restart clipsync-relay`。
6. 核对 sha256 与 `journalctl` 里设备重连。

## 5. 回滚

- relay：把 `/usr/local/bin/clipsync-relay.bak-YYYYMMDD` 用同样的 `mv` 原子替换回去，再 `restart`。备份已累积多份，清理前先问用户。
- 桌面端：重装上一版 GitHub Release 的安装包。
- Android：APK 必须用同一把签名密钥覆盖安装。当前用 debug keystore `~/.android/debug.keystore`，备份在 `~/archive/clipsync/android-keystore-20260803/`。丢了只能先卸载，配对信息会一起丢。
- 旧 relay 主机 `203.0.113.20` 已登不上，不是回滚路径。旧主机部署快照在 `~/archive/clipsync/relay-old-host-20260805/`。

## 6. 常见故障（症状 → 先查什么）

- 「0 设备」或不同步，且刚重装过 → 先查有没有卡死的旧进程：`launchctl list | grep clipsync`，用活动监视器看 `clipsync` 的启动时间。退出旧进程后 `open -a /Applications/Clipsync.app`。
- 改了前端但界面没变 → 前端是编译期内嵌的。比较二进制 mtime 是否新于 `clipsync-tauri/frontend/*`。不要用 `grep` 二进制判断。
- `build_macos_app.sh` 跑完行为没变 → cargo 失败会在结束旧进程之前中止，旧进程还在跑旧码。先看构建输出，再看进程启动时间。
- 上传大文件慢 → 先查 Clash 规则：`IP-CIDR,...,no-resolve` 不匹配域名请求，会走代理限速。直连实测约 894KB/s，瓶颈是家宽上行。不要改客户端节流。
- 客户端连不上 relay → 用 `wss://clip.doushutangmu.com/ws`，不要直连 `ws://…:9099`（只绑回环）。再查 DNS 记录是否仍是 DNS only（灰云）。再查 VPS 上 `systemctl is-active clipsync-relay` 与 Caddy。
- 设备名册显示「状态未知」→ 本机断线。读本机 `clipsync.log` 的 connect / disconnect 行。
- Windows 不同步或不弹窗 → 本机无法复现。读 Windows 机上的 `%USERPROFILE%\.config\clipsync\logs\`。
- Android 后台被系统停止 → 通知会提示，打开 app 即恢复。见 `CLAUDE.md`「Android 前台服务类型」条。
- macOS 点托盘左键面板出不来 → 见 `CLAUDE.md`「macOS 27 上托盘菜单」条。
- Mac 提示「Pasting from … Connecting…」→ 通用剪贴板转发开关与读取规则，见 `CLAUDE.md`「被过滤的复制」条。
- 钥匙串反复弹授权 → 构建没用稳定自签证书。先跑一次 `setup-signing.sh`（只建证书），再重建。`build_macos_app.sh` 缺证书会直接失败，`ALLOW_ADHOC=1` 才放行。
