# clipsync

跨平台（macOS + Windows）剪贴板同步 App。**纯 VPS relay + 强制 E2EE（content-confidential relay）+ 文本/图片/大文件**。常驻低内存、低延迟、原生体验。

状态：**P0 MVP（文本同步）已编码 + 测试通过 + 本机真机验证。** 见 `DELIVERY.md`。
（架构 + 规格三方评审通过；P1–P5 图片/大文件/OpenMLS/打包/虚拟文件已规划未实现。）

## 架构一句话
纯 Rust 常驻 daemon（剪贴板+加密+同步，目标 <15MB）+ 按需 localhost UI；relay = Go 单二进制（WS 控制面 + 嵌入 tusd blob + SQLite + Caddy TLS）；小负载走 WS，大文件走 tus 分块；内容端到端加密，relay 只见密文。

## 文档（按阅读顺序）
| 文档 | 内容 |
|---|---|
| `docs/research_clipboard_sync_2026-06-14.md` | 市场/架构 deep-research（含引用） |
| `docs/architecture_decision_3way_2026-06-14.md` | 架构三方评审 + ADR（4 决策定稿） |
| `docs/spec_p0_mvp.md` | P0 规格 v1（历史） |
| `docs/spec_p0_review_synthesis_v1.1.md` | P0 规格三方评审 → v1.1 决议 |
| **`docs/spec_p0_mvp_v1.1.md`** | **P0 编码蓝本（现行）** |
| `spike-0/README.md` | 平台剪贴板层可行性验证（macOS ✅ / Windows ⏳） |

## 阶段路线
Spike-0（平台层，macOS✅）→ P0 文本同步 → P1 图片+卫生 → P2 大文件 eager 预取 → P3 E2EE 硬化(OpenMLS) → P4 打包(notarize/codesign) → P5 虚拟文件。

## 关键已定决策
- 传输：WebSocket 控制面 + tus blob；加密：MVP GroupKey+epoch（P0 恒 1）+ Noise_NNpsk0 风格扫码配对 → P3 迁 OpenMLS。
- 大文件：eager 全量预取+校验+原子 rename 后写剪贴板（不做懒下载/虚拟文件，留 P5）。
- relay：content-confidential（不写"零知识"——relay 仍见元数据）。

## VPS
relay 部署目标：`203.0.113.20`（SSH key `~/Documents/old-relay.pem`）。
