你是一名资深系统 + 安全架构师。下面是一个跨平台（macOS + Windows）剪贴板同步 App 的 **P0 MVP 技术规格**（纯文本同步闭环）。此前已做过一轮架构评审并锁定了决策（纯 VPS relay + 强制 E2EE 零知识 + 分阶段 GroupKey→MLS + WebSocket 控制面 + 纯 Rust daemon + eager 大文件预取），本规格是在那些决策之上写的 P0 落地规格。

请做**对抗式批判评审**，目标是在写第一行代码前找出规格里的：致命缺陷、内部不一致、单人开发者会踩的实现陷阱、P0 范围划错（过度/不足）、安全漏洞。不要恭维，直接给具体、可执行的批判。

请重点回答（务必具体，带取舍理由）：
1. **整体是否合理**：这份 P0 规格作为"可以开始写代码"的蓝本是否足够？还缺哪些必须先定的东西？
2. **配对协议（§2 GroupKey + OOB-SAS）**：密码学是否正确？SAS/transcript binding/KEK 推导/pair_secret 一次性 有无漏洞？X25519+HKDF+XChaCha20 的组合用法对不对？有没有比 HMAC(pair_secret) 更稳的 transcript binding？
3. **消息信封 + AAD（§3）**：把 header 绑进 AEAD AAD 的做法对不对？JSON canonical 化做 AAD 有无坑（字段顺序/编码不确定性）？P0 用 JSON、P1 迁 CBOR 的迁移风险？
4. **防回环/去重/LWW（§5）**：`last_written_hash` + 2-3s 抑制 + 不永久去重 的组合能否真正杜绝回环又不误杀？HLC 时钟回拨怎么处理？seen-set LRU 上限 1000 够不够？
5. **WS 状态机（§4）+ relay（§6）**：重连 cursor 续传 vs 快照回退的边界（gap 多大算"过大"）？relay 零知识但要存 last_clip/membership，元数据最小化是否到位？
6. **P0/deferred 边界（§0）**：有没有把"P0 必须做"的东西错误推迟（或反之把 P1+ 的东西误塞进 P0）？比如敏感过滤放 P0 对不对？epoch 字段 P0 预留但 rekey 最简，会不会埋坑？
7. **验收标准（§9）**：是否可验证、是否漏了关键 case？
8. **Top 5 必须在写代码前修掉的问题**，按严重度排序。
9. 最终结论：**规格 GO / GO-with-changes / RECONSIDER**，并给出**最重要的那一个修改**。

输出用清晰分节（按上面 1-9）。下面是完整规格：

---

