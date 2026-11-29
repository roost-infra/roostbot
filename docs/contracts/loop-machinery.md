# Loop 周边六件事：Codex 怎么做，我们怎么落

> 范围：压缩、运行时上下文、工具面冻结、记忆、子代理编排、沙箱工具。
> 每节都是「Codex 的做法（带 file:line）→ 我们的现状 → 抄什么/不抄什么」。

---

## 1. 压缩（compaction）

### Codex 的做法

`codex-rs/core/src/` 下压缩相关有 **7 个文件**：`compact.rs`、`compact_token_budget.rs`、
`compact_remote{,_request,_v2,_v2_attempt}.rs`、`compact_model_fallback.rs`。

两种压缩，**刻意分开**：

| 类型 | 做什么 | 落点 |
|---|---|---|
| **预算压缩**（token-budget） | **跳过摘要**，直接装一个全新的上下文窗口 | `compact_token_budget.rs` |
| **摘要压缩** | 让模型把历史总结成一段，替换原文 | `compact.rs` + 远程 v1/v2 |

源码注释写得很明确：

> Token-budget compaction skips model/server summarization and installs a fresh context window
> instead. It is still modeled as compaction so compact hooks and `ContextCompaction` turn items
> observe the same lifecycle.

关键设计点：

1. **压缩是一个"生命周期"，不是一次函数调用**：会发 `TurnStarted`、产生 `ContextCompaction` item，
   钩子能观察、前端能显示"正在压缩"。我们 dsalpha 的压缩对用户是完全不可见的。
2. **压缩在回合内触发**（`turn.rs:342`）：`should_roll_over = needs_follow_up && (新窗口请求 || token 到顶)`，
   压缩完继续同一个回合，不打断用户。
3. **有模型降级**（`compact_model_fallback.rs`）：压缩用的模型可以比主模型便宜。
4. **配置变更会重算**（`comp_hash_changed` `:838`）：模型/窗口一变，旧摘要作废。
5. 上限常量：`COMPACT_USER_MESSAGE_MAX_TOKENS = 20_000`（压缩后的摘要不能超过这个量级）。

### 我们的现状

`roostbot-compaction` 是骨架：`TokenBudget` 有 `keep_recent` / `warn_permille` 的算法与测试，
`Compactor` trait 未实现。中间件 `before_model` 留了钩子，但没有真实 token 计数。

### 抄什么

- **预算压缩与摘要压缩分开**：预算压缩便宜且不动语义，应该作为默认的"兜底"；摘要压缩只在需要保留语义时用。
- **压缩是可见事件**：我们已有 `ItemKind`，加一个 `compaction` item 即可，成本极低。
- **回合内触发**：否则长任务必然在回合中途撞墙。

不抄：远程压缩 v2 那套双阶段协商（我们还没到那一步）。

---

## 2. 运行时上下文（runtime context）

### Codex 的做法

`core/src/context/` 下约 **35 个 fragment 文件**，每个都是"一段注入给模型的环境信息"：

```
environment_context.rs   user_instructions.rs     current_time_reminder.rs
permissions_instructions.rs   token_budget_context.rs   rollout_budget.rs
multi_agent_mode_instructions.rs   model_switch_instructions.rs
available_skills_instructions.rs   plugin_instructions.rs   ...
```

两个机制值得抄：

**① 上下文片段 = 带标签的用户消息**

`ContextualUserFragment`（crate `codex-context-fragments`）：所有环境信息都伪装成 **user 角色**的
带标签消息注入，而不是塞进 system prompt。好处：模型对 user 消息的注意力更强，且天然可被压缩/裁剪。

**② 世界状态用「分节 + merge patch 增量更新」**

`core/src/context/world_state/mod.rs`：

```rust
struct WorldState { sections: IndexMap<&'static str, Box<dyn ErasedWorldStateSection>> }
struct WorldStateSnapshot { sections: BTreeMap<String, Value> }
fn merge_patch_from(&self, previous) -> Option<Value>   // RFC 7386
```

每一步执行 `record_step_world_state_if_changed`（`turn.rs:263`）：状态没变就**一条都不发**，
变了就只发 diff。分节包括 `agents_md`、`environment`、`collaboration_mode`、`plugins_instructions`…

这解决了"环境信息每轮重复注入，把上下文撑爆"的问题。

### 我们的现状

没有。`before_turn` 里只挂了 `SystemPrompt`。

### 抄什么

1. **分节**：`env` / `cwd` / `approval_policy` / `mode` / `available_tools` / `time` 各一节，稳定 section id；
2. **增量**：每轮只发变化的节（用 merge patch 或简单的"节级 diff"）；
3. **放 user 角色**而不是 system，且带明确标签（`<environment_context>…</environment_context>`）。

不做：35 个 fragment 那种细粒度。先 6 个，够用再拆。

---

## 3. 工具面冻结（tool surface freezing）

### Codex 的做法

`turn.rs:251` 有一句注释直接说明了设计：

> Capture once so context, advertised tools, and tool calls share one request view.

即：**每一步开始时捕获一次 `StepContext`**，之后：
- 提示词里的上下文、
- 广告给模型的工具列表（`built_tools` `:1228` 构造 `ToolRouter`）、
- 收到的工具调用

都基于同一个视图。工具列表在**步内不会变**，即使 MCP server 中途连上/断开。

配套：`ToolSpec.defer_loading`（延迟加载工具）、`spec_plan.rs`（按角色/模式算出该挂哪些工具）、
`tool_supports_parallel`（每个工具声明能否并行）。

### 我们的现状

**已实现**（`21f5027`）：`ToolSurface { specs, tools, parallel }` 在每步开始捕获一次，
模型请求、`before_tool`、工具执行都读同一份快照；步内注册/注销只影响下一步。
面外调用返回失败的工具结果（回合继续），不回退 registry。
`specs` 显式按名字排序，避免工具顺序抖动导致 prompt 缓存失效。

### 抄什么

- 在 `Engine` 里把 `tools.specs()` 的结果在**步开始时快照**，之后 `before_tool` 与执行都查这个快照；
- 工具注册表变更走"下一回合生效"，不允许步内热插拔；
- 每个工具显式声明 `supports_parallel`（正在做）。

---

## 4. 记忆（memory）

### Codex 的做法

`ext/memories/` 是一个**完整扩展**，不是内建在 core 里：

```
ext/memories/src/
  backend.rs  extension.rs  local.rs  metrics.rs  prompts.rs  schema.rs  tools.rs
  local/{ad_hoc_note, list, path, read, search}.rs
```

即：**文件系统 + 四个工具**，没有向量库：

| 工具 | 作用 |
|---|---|
| `search` | 在记忆目录里搜（默认 200 条上限） |
| `read` | 读某个文件（默认 20 000 token 上限） |
| `list` | 列记忆文件（默认 2 000 条上限） |
| `ad_hoc_note` | 写一条临时笔记 |

还有一个细节：`MEMORY_TOOL_DEVELOPER_INSTRUCTIONS_SUMMARY_TOKEN_LIMIT = 2_500` ——
**告诉模型"有记忆可用"的那段说明本身也有 token 预算**，不能无限制地描述自己的能力。

### 我们的现状

没有。dsalpha 的对应物是"工作区文件 + 检索"，但语义不同。

### 抄什么

- **记忆就是文件 + 工具**，不做向量库（第一版）。可检索、可 diff、用户能直接看到；
- **记忆的"说明书"有预算**（我们把它做成一个 fragment，走 §2 的分节机制）；
- 写入要有审计：谁写的、什么时候、被哪个回合用过（dsalpha 的 provenance 思路）。

---

## 5. 子代理编排（subagent orchestration）

### Codex 的做法

`core/src/agent/` 是一个子系统：

```
agent/registry.rs   角色注册表
agent/role.rs       角色定义（396 行）：instructions + 工具面 + 模型
agent/control.rs    并发控制（谁在跑、能不能再派）
agent/status.rs     子代理状态
agent/builtins/     内置角色
```

工具体现在 `core/src/tools/handlers/agent_jobs*.rs`：

- `spawn_agents_on_csv` —— 按 CSV 批量派生（每行一个子代理）；
- `report_agent_job_result` —— 子代理回报结果。

另外还有 `multi_agent_mode_instructions.rs`（告诉模型当前允不允许派子代理）与
`subagent_notification.rs` / `inter_agent_completion_message.rs`（子代理完成时如何通知父代理）。

### 我们的现状

`roostbot-agent` 有 `SubAgentHub` + `SubAgentSpawner` trait 与七个工具
（`spawn_agent` / `send_message` / `update_agent` / `resume_agent` / `wait_agent` /
`read_agent_report` / `close_agent`；前三批四个，issue #190 加了后三个）：
`update_agent` 改目标/约束（在跑 → steer 进当前回合）、`resume_agent` 从断点续跑、
`read_agent_report` 读结构化结案报告。角色预设（`role_prompt` + 工具矩阵 + 预载技能）
是配置（`assets/subagent-roles/catalog.json`），断点与报告见 ADR 0031。
没有：批量派生、完成通知（父代理靠 `wait_agent` 拿终态与报告）。

### 抄什么

1. **角色注册表**：角色 = 提示词 + 工具面的组合，用配置而不是代码；
2. **并发控制**：`control.rs` 那种"最多 N 个子代理在跑"的闸门（我们目前没有上限）；
3. **完成通知**：子代理结束时给父代理一条 `inter_agent_completion_message`，
   而不是让父代理轮询（我们现在是 `wait_agent` 轮询）。

---

## 6. 沙箱工具（sandbox tools）

### Codex 的做法

三层：

| 层 | 落点 | 作用 |
|---|---|---|
| **OS 沙箱** | `sandboxing/src/{bwrap, landlock, denial, manager, policy_transforms}.rs` | Linux bwrap/landlock、macOS seatbelt；`denial.rs` 识别"被拒绝"并触发升级审批 |
| **执行服务器** | `exec-server`（独立进程，UDS） | 唯一拆出去的进程，理由是安全边界 |
| **命令策略** | `execpolicy`（Starlark 前缀规则） | "`git status` 允许，`rm` 需审批"这类前缀规则 |

工具侧：shell/exec 工具携带 `sandbox_policy` 与 `approval_policy`，被拒绝时走 `denial.rs` 的升级路径。

### 我们的现状

`roostbot-exec` 是骨架：`LocalExecServer` 明确**拒绝执行**；`roostbot-policy` 有
`SandboxPolicy` / `ExecPolicy` / `Guardian` 的类型与契约测试，没有实现。

### 抄什么

- **denial → 升级审批**这条路径（不是"拒绝就报错"，而是"拒绝就问你"）；
- **命令前缀策略**（Starlark 太重，我们先上 TOML 前缀规则）；
- **执行必须在独立进程**（我们已决定进容器）。

不抄：现在不碰 bwrap/landlock——我们的沙箱是容器，OS 沙箱是容器内的第二道锁，优先级低。

---

## 7. 优先级建议

| 事项 | 价值 | 依赖 | 建议 |
|---|---|---|---|
| 工具面冻结（步内快照） | 中 | 无 | ✅ 已完成（`21f5027`） |
| 运行时上下文（分节 + 增量） | **高** | 无 | **接真模型前做**，否则每轮都在重复注入 |
| 压缩（预算 + 摘要分开） | **高** | 真实 token 计数 | 接真模型后立刻做 |
| 沙箱工具的 denial→审批 | 高 | 容器 | 与容器一起 |
| 记忆（文件 + 工具） | 中 | 工具层稳定后 | 第二阶段 |
| 子代理编排（角色 + 并发 + 通知） | 中 | 生产有多线程需求时 | 最后 |
