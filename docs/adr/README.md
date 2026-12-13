# ADR 索引与编号规则

ADR 是「一行结论 + 代价 + 何时重估」的决策记录。放在 `docs/adr/`，文件名 `NNNN-kebab-title.md`。

## 编号规则

1. **按占号时间递增，不按合并时间重排。** 谁先在 PR 里把这个号写进下面的「占号表」，号就归谁。
2. **开新 ADR 之前必须做两件事**：
   - `git ls-tree --name-only origin/main docs/adr/ | sort | tail -3` 看主分支最大号；
   - 在这个文件的「占号表」里加一行（连同 PR 一起提交），并核对表里没有别人占着同一个号。
   只看 main 的最大号不够：并行分支上可能已经有人占了下一个号，这正是 0019 / 0021 撞号的原因。
3. **撞号时后来者改号**，不重排已合入的号。占号表就是用来在开 PR 时发现撞号的。
   （唯一的一次追溯清理见下方「2026-11-29 撞号清理」；之后不再重排。）
4. **号不复用、不回收。** 被否决/被取代的 ADR 保留号，只改状态（`否决` / `superseded by 00NN`）。
5. 补充说明不改号：想补充一个已合入的 ADR，就在那份文件里加一节，或新开一个带 `supersedes` 的号。

## 占号表

合入后把「状态」改成 `已合入`；这一列只是提示，权威仍是 `origin/main` 的文件列表。

| 号 | 标题 | 分支 / PR | 状态 |
|---|---|---|---|
| 0019 | A 股看盘 P0 的跨端契约（#104） | `docs/p0-cross-team-contract` / #112 | 已合入 |
| 0020 | 知识库 Vault P0 的跨端契约（#107） | `docs/p0-cross-team-contract` / #112 | 已合入 |
| 0021 | PTC 控制面 RPC 走主 HTTP 路由回连（#105） | `feat/ptc-remote-rpc-callback` / #119 | 已合入 |
| 0022 | 父 run park 在子 run 终态（#81） | `feat/81-park-parent-run` | 已合入 |
| 0023 | thread retry：新回合续跑 + retry 帧（#122） | `feat/122-thread-retry` | 已合入 |
| 0024 | 网关是授权与密钥的权威，不进数据面（#126） | `feat/126-gateway` | 已合入 |
| 0025 | 回合账本的失败语义（intent / effect / outcome）（#106） | — / #106 | 已合入（原 0019） |
| 0026 | 运行中的机器现场读磁盘，桌面状态跟 computeruse 走（#100） | — / #100 | 已合入（原 0019） |
| 0027 | 平台技能物化到工作区，清单记在 `.roostbot/skills-manifest.json`（#91） | — / #108 | 已合入（原 0019） |
| 0028 | 在 `Model` trait 边界录制 transcript 做确定性回放（#80） | — / #125 | 已合入（原 0021） |
| 0029 | harness 与 domain pack 的边界（先拆契约，不拆进程） | `docs/adr-harness-domain` | 待合入 |
| 0030 | A 股 P1-A：push2ex 池子 / 盘口异动 / 情绪指标（#173） | `agent/market-limit-pools-c4d04bd476ef` / #197 | 待合入 |
| 0031 | SSE 内容心跳复用 run 租约 ticker（#196） | `agent/remote-196-mx1x1izk` | 待合入 |
| 0032 | 按 workspace 裁剪工具面（工具/MCP 启停 + 暴露模式）（#193） | `agent/tool-surface-f8c94989d4e0` / #193 | 待合入 |
| 0034 | 沙箱镜像装 Office 工具链，交付技能随二进制发布（#184） | `agent/deliverables-chain-1e9dcb9d93fb` / #184 | 待合入 |
| 0035 | 订单只读账本 / 券商目录开关 / SEC 文档代理（#201） | `agent/remote-201-mx1xgdxi` / #201 | 待合入 |
| 0036 | 每日市场洞察按用户缓存 + 数据库幂等键（#202） | `agent/remote-202-mx1xgg7h` | 待合入 |
| 0037 | 对话分叉 / 回溯（fork / rewind）（#195） | `agent/remote-195-mx1xgdtg` | 待合入 |
| 0038 | bot 编辑审计（`bot_versions`）与 system bot 只读（#240） | `agent/bots-edit-audit-4811b07303e7` | 待合入 |
| 0039 | artifact 评论目标（destinations）与立即发送（#239） | `agent/artifact-destinations-b4f3b3c4ba27` | 待合入 |
| 0040 | 启动模型角色 background / compaction / fetch / fallback（#244） | `agent/remote-244-mx33jv4f` | 待合入 |
| 0041 | 计费的持久化意图（关闭事实 + 回合结算）（#294） | `agent/fix-billing-findings-5e6e62d907e3` | 待合入 |
| 0042 | MCP 放置（host / sandbox）与工具发现缓存、exposure（#256） | `agent/mcp-p3-discovery-c8a2c5af2ead` | 待合入 |
| 0043 | 沙箱资产/技能同步缓存（签名 + TTL）（#215） | `agent/remote-215-mx39rme7` | 待合入 |
| 0044 | verify 中间件：编辑后跑 scoped check 并回灌 tool result（#214） | `agent/remote-214-mx39rk2r` | 待合入 |
| 0045 | GitHub 连接器 + coding agent（#181） | `agent/remote-181-mx39rq6u` | 待合入 |
| 0046 | provider 不透明内容（thinking 签名）随消息回放（#233） | `agent/remote-233-mx39rh8d` | 待合入 |
| 0047 | 子代理实时卡片走父 run SSE 转发（#306） | `agent/subagent-live-cards-3d7d1ec14839` | 待合入 |
| 0048 | 子代理按 dsalpa 语义执行（硬工具面 / 后台无提问 / workflow 必需步骤）（#309） | `agent/remote-309-mx3xsthe` | 待合入 |
| 0049 | 插件 URL 安装支持 forge tree URL（archive + subdir）（#312） | `agent/remote-312-mx3y6iw2` / #312 | 待合入 |
| 0050 | 技能工具门控（S3，gated/switched tools）（#93） | `agent/remote-93-mx3yb9ub` | 待合入 |
| 0055 | assistant 的 `reasoning_content` 只在带工具调用时随消息回放（#372） | `fix/reasoning-coalesce` / #372 | 待合入 |
| 0056 | cron 接受范围与月末 `L`，价格命中补执行记录后起回合 | `cursor/fix-automation-cron-price-5a4b` | 待合入 |



### 2026-11-29 撞号清理

- `0019` 曾有四份 ADR 同时占号（`ashare-dashboard-p0` / `turn-ledger-failure-semantics` /
  `computer-disk-and-desktop` / `platform-skill-materialization`）。按**合入先后保留最早**：
  `ashare-dashboard-p0`（#112，01:25）留在 0019，其余三份按合入顺序改为 0025 / 0026 / 0027。
- `0021` 曾有两份（`ptc-remote-rpc` / `transcript-replay`）：保留先合入的 `ptc-remote-rpc`，
  `transcript-replay` 改为 0028。
- 本次只清理重复号，不重排单一号段；正文互引与标题一并改到新号。

历史遗留：`0014`、`0016` 各有两个（`0014-command-handoff` / `0014-computers-are-first-class`、
`0016-plugin-fan-out` / `0016-subagent-runtime`），发生在本规则之前，**不追溯改号**，
引用时写全文件名消歧。
