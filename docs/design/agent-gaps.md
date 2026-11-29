# Agent 层缺口清单（todo）

> 状态：2026-11-26。以 `roostbot-agent` 为中心，只列**agent 层**的缺口，不含 API/DB/前端。
> 勾选规则：完成一项就把 `[ ]` 改成 `[x]`，并在行尾补 `—— <commit>`。

## 0. 一句话现状

**loop 是真的，它插进去的东西几乎全是假的。**

| 接入点 | 现状 | 后果 |
|---|---|---|
| `Model` | 只有 `ScriptedModel`（背台词） | 接不了真模型 |
| `Tool` | 只有 `update_plan` + 5 个 subagent 工具 | 不会读文件、不会跑命令、不会产出制品 |
| `SubAgentSpawner` | 真实实现（有数据库时）/ `FakeSubAgentSpawner`（内存模式） | 4 个 subagent 工具接上 `turn::start_turn`（ADR 0016） |
| `ApprovalBroker` | 只有 `DenyAllBroker` | 所有审批一律拒绝 |
| `ExecServer` | `LocalExecServer` 明确拒绝执行 | 没有命令执行能力 |

## 1. P0 —— 不给这些，agent 就是个聊天机器人

- [ ] **真实模型适配**：`OpenAiCompatModel`（async-openai + 类型映射）
      —— 依赖：无。量：2–3 天。规格见 `docs/contracts/model-layer.md`
- [ ] **模型适配的五件苦活**：usage 归一化 / reasoning 统一 / `cache_control` 透传 /
      错误映射 / provider 专属字段 `extra` 透传 —— 依赖：上一个。量：含在上面
- [ ] **文件工具五件套**：`read_file` / `write_file` / `edit_file` / `grep` / `list_dir`，
      走 `SandboxPolicy` 判定（issue #153 补齐 `edit_file` / `grep`，见 `docs/design/file-tools.md`）
      —— 依赖：无。量：1–2 天
- [ ] **执行工具**：`run_command`，接 `ExecServer` + `ExecPolicy` + **denial→审批**
      —— 依赖：`roostbot-exec` 实现 + policy 的 `Escalation`。量：2 天
- [ ] **制品（artifact）**：`ItemKind::Artifact` + 产出工具（写文件并登记）
      —— 依赖：文件工具。量：1 天
- [x] **沙箱执行路径的决策**（denial→审批契约已由 `c2bb82e` 落地）（见 §4 岔路口）—— 依赖：产品决策。量：0

## 2. P1 —— 让它能长时间干活

- [ ] **token 计数**：真实 usage 入库 + 启发式预判（字符数/4）
      —— 依赖：真实模型适配。量：0.5 天
- [ ] **压缩：预算换窗口**（跳过摘要，装新窗口）—— 依赖：token 计数。量：1 天
- [ ] **压缩：摘要**（模型总结历史）—— 依赖：上一个 + 历史投影。量：1–2 天
- [ ] **压缩可见化**：`ItemKind::Compaction`，压缩时前端有反馈
      —— 依赖：压缩。量：0.5 天
- [ ] **运行时上下文（分节 + 增量）**：env / cwd / access / mode / tools / time 六节，
      每轮只发变化的部分 —— 依赖：无。量：1–2 天
- [ ] **steering（中途插话）**：输入队列，`needs_follow_up` 里合并
      —— 依赖：无。量：1–2 天

## 3. P1/P2 —— 让它能协作

- [ ] **真实 `SubAgentSpawner`**：起一个新 `Engine` 跑子回合，事件带父 `turn_id`
      —— 依赖：无。量：2 天
- [ ] **角色注册表**：角色 = 提示词 + 工具面（配置而非代码）
      —— 依赖：上一条。量：1 天
- [ ] **子代理并发上限**：每回合最多 N 个在跑 —— 量：0.5 天
- [ ] **完成通知**：子代理结束时推给父代理，替代 `wait_agent` 轮询 —— 量：1 天
- [ ] **结果聚合约定**：多个子代理结果如何合并进父上下文 —— 量：0.5 天

## 4. P1 —— 让它可控可观测

- [ ] **真实 `ApprovalBroker`**：接 API `/answer` + 持久化 + 超时
      —— 依赖：API 侧审批端点。量：2 天
- [ ] **`ApproveAlways` 的作用域**：从"本回合"提升到"会话/持久规则" —— 量：0.5 天
- [ ] **Guardian 接入 `before_tool`**：`roostbot-policy` 的 `Guardian` 还没接进循环 —— 量：1 天
- [ ] **每步计时与 token 归因**：tracing span + 每工具耗时/token —— 量：1 天

## 5. P2

- [ ] **记忆**：文件 + `search` / `read` / `list` / `ad_hoc_note` 四工具（无向量库）
      —— 依赖：文件工具。量：2 天
- [ ] **模型降级 / 多 provider 切换** —— 量：2 天

## 6. 明确不做

- code-mode（V8 沙箱执行 JS）：成本高、收益待验证
- personality（人格预设）
- 自动委派决策（"该不该派子代理"交给模型判断，不做规则引擎）

## 7. 岔路口（需要决策）

文件工具与执行工具都要过沙箱，而容器还没落地（ADR 0011 阶段 1）。三条路：

| 方案 | 优点 | 缺点 |
|---|---|---|
| **A. 进程内直跑**（仅逻辑判定） | 最快 | 本地开发时 agent 能改你的仓库 |
| **B. 等容器** | 最安全 | 要先做 runner 协议 + 镜像 |
| **C. 进程内只读 + 写操作一律审批**（倾向） | 能立刻验证工具链 | 写路径体验略慢 |

## 8. 建议顺序

```
真实模型适配
   ↓
文件工具 + 执行工具（含 denial→审批）
   ↓
token 计数 → 预算压缩
   ↓
运行时上下文 / steering（穿插）
   ↓
真实 SubAgentSpawner + 角色 + 通知
   ↓
记忆
```
