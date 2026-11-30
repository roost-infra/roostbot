# Workflow 模块设计（#180）

> 状态：设计稿
> 关联：#175（分析流程 prompt）、#177（角色/技能）、#180（RunWorkflow）、
> #256（MCP 发现/执行）、#229–#235（计费）
> 前置：reuse `runs` / `RunHub` / subagent hub / ToolRegistry，不新造 agent 循环。

---

## 1. 目标

Workflow 是**可执行的、确定性的多子 agent 编排**，不是提示词里的步骤建议。

```
用户 / 前端 / automation
        │
        ▼
  workflow run（一个后台 run）
        │
        ▼
  QuickJS 脚本（受资源限制）
        │  agent()/parallel()/pipeline()/phase()/log()
        ▼
  现有 subagent hub
        │
        ▼
  现有 agent loop / tools / sandbox
```

它要解决：

- 多子 agent fan-out（20 只股票、批量 filing）
- 固定阶段（collect → analyze → report）
- 并发/超时/重试有上限
- phase 进度、取消、审计
- 定时触发、可重复执行
- 可测试的确定性

**不解决**：单轮问答、简单工具调用、开放式聊天。

---

## 2. 非目标

```
✗ 运行时动态安装 workflow 市场
✗ 脚本直接访问 FS / 网络 / 进程
✗ 用 workflow 替代 agent 循环
✗ 第一版做 DAG 可视化编辑器
✗ 每个 workflow 一个独立服务
```

---

## 3. 分层

```
crates/roostbot-workflow/     新 crate：脚本契约 + QuickJS + host trait
crates/roostbot-protocol/     WorkflowFrame / 状态枚举
crates/roostbot-store/        WorkflowStore / WorkflowRunStore trait
crates/roostbot-db/           workflows / workflow_runs 表
crates/roostbot-api/          routes/workflows.rs + RunWorkflow tool 装配
apps/worker/                  workflow run 执行器
apps/web/                     Workflows 面板 + 聊天 task card
assets/workflows/<name>/      prebuilt JS
```

依赖方向：

```
workflow ──▶ agent / protocol / store（trait）
api ──────▶ workflow + store
worker ───▶ workflow + api runtime
```

`roostbot-workflow` 不依赖 `roostbot-api`，避免循环。

---

## 4. 脚本契约

### 4.1 文件

```
meta：name / description / params_schema? / max_dispatches?
default async function(args)
```

```js
export const meta = {
  name: "daily-market-brief",
  description: "持仓 + 自选 → 新闻/行情 → 摘要",
  params_schema: {
    type: "object",
    properties: { symbols: { type: "array", items: { type: "string" } } }
  }
}

export default async function (args) {
  phase("collect")
  const holdings = await agent("读取当前持仓", { label: "holdings" })
  const news = await parallel((args.symbols ?? []).map((s) => () =>
    agent(`查 ${s} 最近新闻`, { label: s, subagent_type: "research" })
  ))
  phase("report")
  return await agent(
    `结合持仓 ${holdings} 和新闻 ${JSON.stringify(news)} 写风险简报`,
    { label: "report", subagent_type: "equity-analyst" }
  )
}
```

### 4.2 脚本 ABI

| API | 语义 |
|---|---|
| `args` | run 入参，JSON |
| `agent(prompt, opts)` | 派一个子 agent，返回字符串/对象/null |
| `parallel(thunks)` | 并发执行，失败吸收为 null |
| `pipeline(items, ...stages)` | 对每个 item 串行跑 stages |
| `phase(title)` | 进度阶段 |
| `log(message)` | 运行日志 |

`opts`：

```ts
{
  label?: string
  subagent_type?: string       // 默认 general-purpose
  schema?: JSONSchema          // 要求子 agent 返回 JSON，并校验
  phase?: string
}
```

规则：

```
· agent() 返回 null = 子 agent 失败/超时（可吸收）
· TypeError / ReferenceError = 脚本 bug，终止 run
· 结果必须 JSON 可序列化
· 不提供直接 tool()/fs()/http()；脚本只能通过 agent 间接用工具
```

> 第一版不开放 `tool()`：避免脚本绕过审批/工具面；等子 agent 路径稳定后再评估。

### 4.3 编译校验

```
· 解析 meta（QuickJS 自己解析，不靠正则）
· name 规则 ^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$
· description ≤ 512
· 脚本 ≤ 256KB
· 编译缓存按 content hash
· params_schema 校验
```

PUT 保存时编译；run 时再校验一次（防止旧行绕过）。

---

## 5. 运行时

### 5.1 位置

```
API：CRUD / 校验 / 提交 run / SSE
worker：真正跑 QuickJS
```

不放在 API 进程：脚本 CPU/内存不可控，不能拖垮 HTTP。

### 5.2 引擎

```
crates/roostbot-workflow/src/engine.rs
  rquickjs（或 quickjs-rs Rust binding）
  每 run 一个 Runtime + Context
  独立阻塞线程 / tokio blocking pool
  interrupt handler 处理 cancel/deadline
```

资源限制：

```
memory_limit_mb   默认 128
cpu_budget_s      默认 30
run_timeout_s     默认 600
max_dispatches    默认 20
max_concurrency   默认 4
max_result_bytes  默认 256KB
```

脚本不能访问：

```
fs / net / process / env / timers / dynamic import
```

### 5.3 host bridge

```rust
#[async_trait]
pub trait WorkflowHost: Send + Sync {
    async fn agent(&self, prompt: &str, opts: AgentOpts) -> Result<AgentValue, HostError>;
    fn phase(&self, title: &str);
    fn log(&self, message: &str);
}
```

QuickJS 同步调用桥到 tokio：

```
JS agent() -> host_agent(prompt, opts)
  -> run_coroutine_threadsafe? / channel + oneshot
  -> WorkflowHost::agent
  -> 子 agent 完成
  -> 回到 JS promise
```

取消：

```
run cancel token -> QuickJS interrupt handler
child 取消 -> 现有 subagent cancel
terminal frame 仍要能写
```

### 5.4 子 agent 派发

`WorkflowHost::agent` 不直接调模型，走现有 subagent hub：

```
1. 校验 prompt / opts / subagent_type / schema
2. 检查 max_dispatches / max_concurrency
3. 创建 child run
   parent_run_id = workflow run
   label/phase
4. 复用现有: 工具面 / 审批 / 沙箱 / 计费 / 租户
5. 等 child 结束
6. schema 校验（失败最多重试一次）
7. 返回字符串/对象/null
8. 写 child frame + child record
```

并发用 semaphore；child timeout 取：

```
min(child_timeout, run_timeout - elapsed)
```

### 5.5 失败语义

| 情况 | 结果 |
|---|---|
| child 失败 | `agent()` 返回 null，run 可继续 |
| child timeout | null + child status timeout |
| schema 不合法 | 重试一次，仍失败 → null |
| 脚本 TypeError/ReferenceError | run failed |
| CPU/memory 超限 | run failed（code） |
| 用户取消 | run cancelled |
| 结果不可 JSON 序列化 | run failed |

---

## 6. 数据模型

### 6.1 `workflows`

```sql
id UUID PRIMARY KEY,
owner_id TEXT NOT NULL,
org_id UUID NULL,
name TEXT NOT NULL,
description TEXT,
source TEXT NOT NULL,          -- builtin | user
content TEXT NOT NULL,
content_hash TEXT NOT NULL,
version BIGINT NOT NULL,
enabled BOOLEAN NOT NULL DEFAULT true,
created_at, updated_at
UNIQUE (owner_id, name)
```

prebuilt 不落库：从 `assets/workflows/` 加载；用户同名覆盖 shadow。

### 6.2 `workflow_runs`

```sql
id UUID PRIMARY KEY,
workflow_id UUID NULL,          -- builtin 可空
name TEXT NOT NULL,
owner_id TEXT NOT NULL,
org_id UUID NULL,
thread_id UUID NOT NULL,
parent_run_id UUID NULL,        -- 从哪个回合启动
status TEXT NOT NULL,           -- queued|running|completed|failed|cancelled
params JSONB,
result_ref TEXT,                -- workspace file
error TEXT,
tokens JSONB,                   -- input/output/cache
started_at, ended_at
```

run 复用现有 `runs` 语义/租约/取消；`workflow_runs` 存 workflow 特有元数据。

### 6.3 产物

```
<data_dir>/workspaces/<...>/workflows/<run_id>/
  result.json
  error.json
  children/001.json
  log.jsonl
```

不把大结果塞进 context/DB；summary 进 run result。

---

## 7. 帧协议

`roostbot-protocol` 新增封闭枚举/字段：

```
workflow.started   { run_id, name, description, source }
workflow.phase     { run_id, title }
workflow.log       { run_id, message }
workflow.child.started { run_id, seq, label, subagent_type, phase }
workflow.child.done    { run_id, seq, status, duration_s, tokens, error? }
workflow.completed { run_id, result_preview, result_ref? }
workflow.failed    { run_id, code, message }
workflow.cancelled { run_id }
```

要求：

```
· 字段白名单（live/replay 同源）
· error 先 sanitize 再截断
· phase/log 有 emit 上限
· terminal frame 在取消后仍能落
· 复用 RunHub/SSE/items，不新造流
```

---

## 8. HTTP API

```
GET    /api/v1/workflows
GET    /api/v1/workflows/{name}
PUT    /api/v1/workflows/{name}       body: {content}
DELETE /api/v1/workflows/{name}
POST   /api/v1/workflows/{name}/run   body: {params, thread_id?}
GET    /api/v1/workflows/runs/{id}
POST   /api/v1/workflows/runs/{id}/cancel
GET    /api/v1/workflows/runs/{id}/events  (SSE)
```

鉴权：

```
· 用户只能读自己的 user workflow
· builtin 所有人可读/运行
· org 级共享后续再加
· run 必须属于当前用户/org
```

错误码：

```
400 invalid_workflow   编译/name/schema
404 not_found
409 conflict           同名并发保存
429 workflow_quota     并发/频率
503 unconfigured       未启用 workflow
```

---

## 9. `RunWorkflow` 工具

注册到 ToolRegistry：

```
name: RunWorkflow
args:
  workflow?: string
  script?: string          # 第一版可先不做 inline
  params?: object
  description?: string
```

行为：

```
1. 解析 workflow（user shadow → builtin）
2. 校验 params
3. 提交 workflow_run（异步）
4. 返回 run_id + task card artifact
5. 父回合不阻塞；完成通过帧/通知
```

权限：

```
· skill `run-workflow` 解锁工具（对齐 dsalpa）
· tool surface / bot allowlist 仍生效
· inline script 默认关闭
```

---

## 10. 前端

```
Workflows 面板：
  列表 builtin/user
  查看/编辑脚本
  保存前编译校验
  Run（params 表单）
  运行历史

运行卡片：
  phase 时间线
  child 列表（状态/耗时/token）
  result preview
  cancel
```

第一版可以只做列表 + Run + 进度，不做在线编辑。

---

## 11. 调度

```
automation / cron
  -> POST /workflows/{name}/run
```

不把 scheduler 塞进 workflow engine；workflow 只暴露可运行 API。

事件触发后续：

```
price_alert / news / ci_complete
  -> 同一 run API + params
```

---

## 12. 安全

```
· QuickJS 无 FS/网络/进程
· 只暴露 host 函数
· 脚本大小/内存/CPU/结果大小上限
· 子 agent 工具面/审批/沙箱沿用现有
· 脚本不能跨用户/workspace
· error sanitize；不把 token/路径带进帧
· inline script 默认关闭
· workflow run 计入租户并发/计费
```

---

## 13. 观测

```
metrics:
  workflow_runs_total{status}
  workflow_run_duration_s
  workflow_child_total{status}
  workflow_dispatch_total
  workflow_script_errors_total
  workflow_tokens_total

logs:
  run_id/workflow/phase/child/seq
  sanitized error

debug:
  log.jsonl + children/*.json
  replay frames
```

---

## 14. 实施阶段

### P0 契约与存储

```
roostbot-workflow crate
WorkflowSpec / compile / meta / name / limits
workflows 表 + store trait
API CRUD + 编译校验
prebuilt 加载
单测
```

### P1 引擎

```
QuickJS runtime
phase/log
资源限制/取消
WorkflowHost trait
fake host 测试
```

### P2 子 agent

```
host.agent -> subagent hub
child frames/records
schema 校验
并发/超时/预算
```

### P3 产品接入

```
RunWorkflow tool
workflow_runs / SSE
聊天 task card
前端列表/Run/进度
```

### P4 预置与调度

```
prebuilt workflows（股票分析/研究）
automation 触发
```

### P5 进阶

```
resume/checkpoint
inline script
workflow 市场
DAG UI
```

---

## 15. 验收

```
· 保存非法脚本 400，不落库
· run 能跑通 prebuilt 示例
· parallel 20 个 child 有并发上限
· child 失败不拖垮 run，脚本可处理 null
· cancel 能中断 JS 和 child
· phase/child/token 帧可 replay
· 未授权用户不能读/跑别人的 workflow
· inline 未启用时拒绝
· 全链路本地 e2e
```

---

## 16. 与 #175/#177 的边界

```
#175 prompt 流程：告诉模型怎么分析
#177 角色/技能：定义谁来做、入口
#180 engine：保证流程真的按脚本跑
```

skill 不替代 engine；skill 只负责发现、门控和说明。
