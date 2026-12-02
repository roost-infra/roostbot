# Workflow 模块设计（#180）

> 状态：设计稿 v2（native-first）
> 关联：#175（分析流程 prompt）、#177（角色/技能）、#180（RunWorkflow）、
> #256（MCP 发现/执行）、#229–#235（计费）
>
> **结论：第一版不引入 JS/QuickJS，用原生 Rust 定义 + 现有 worker 编排。**
> JS 只作为未来“用户/agent 自己写脚本”的可选层。

---

## 1. 目标

Workflow 是**可执行、确定性的多子 agent 编排**，不是提示词里的步骤建议。

```
用户 / 前端 / automation
        │
        ▼
  workflow_run（后台 job）
        │
        ▼
  原生 workflow 引擎（Rust）
   sequence / parallel / map / agent step
        │
        ▼
  现有 subagent hub → agent loop → tools / sandbox
```

解决：

- 多子 agent fan-out（20 只股票、批量 filing）
- 固定阶段（collect → analyze → report）
- 并发/超时/重试有上限
- phase 进度、取消、审计
- 定时触发、可重复
- 可测试的确定性

**不解决**：单轮问答、简单工具调用、开放式聊天。

---

## 2. 为什么第一版不用 JS

dsalpha 用 QuickJS，是因为它的 workflow 允许 **agent 现场写 JS 脚本**。我们当前需求不同：

```
· 产品 workflow 是预置/有限的
· 没有“用户在 UI 里写任意 JS”的需求
· 脚本会带来 QuickJS 依赖、沙箱边界、资源限制、调试成本
· 我们的 worker 已经有 job 队列/automation，不需要再引入脚本运行时
```

第一版用原生定义：

```
· 类型安全，编译期检查
· 无 eval/脚本注入面
· 测试就是普通 Rust 测试
· 直接复用 subagent hub / 工具面 / 审批 / 计费
```

什么时候再加 JS：

```
· 用户需要在线编辑任意编排逻辑
· agent 需要运行时生成新 workflow
· 需要复杂循环/数据变换，声明式表达不了
```

那时再加 `roostbot-workflow-js` 作为可选 crate，不改变原生步骤协议。

---

## 3. 分层

```
crates/roostbot-workflow/      新 crate：定义、解析、校验、执行引擎
crates/roostbot-protocol/      WorkflowFrame / 状态
crates/roostbot-store/         WorkflowStore / WorkflowRunStore trait
crates/roostbot-db/            workflows / workflow_runs / workflow_run_steps
crates/roostbot-api/           routes/workflows.rs + RunWorkflow tool
apps/worker/                   workflow_run job kind
assets/workflows/*.json        prebuilt 定义（ticker-briefs / filing-risk-sweep）
apps/web/                      Workflows 面板 + 聊天卡片
```

依赖：

```
workflow ──▶ agent / protocol / store
api ──────▶ workflow + store
worker ───▶ workflow + runtime
```

不依赖 `roostbot-api`，避免循环。

---

## 4. Workflow 定义

### 4.1 格式

```json
{
  "name": "daily-market-brief",
  "version": 1,
  "description": "持仓 + 自选 → 新闻/行情 → 摘要",
  "params_schema": {
    "type": "object",
    "properties": {
      "symbols": { "type": "array", "items": { "type": "string" } }
    }
  },
  "steps": [
    {
      "id": "holdings",
      "type": "agent",
      "subagent": "general-purpose",
      "prompt": "读取当前用户持仓，输出 JSON",
      "output": "json"
    },
    {
      "id": "news",
      "type": "map",
      "over": "params.symbols",
      "max_concurrency": 4,
      "step": {
        "type": "agent",
        "subagent": "research",
        "prompt": "查 {{item}} 最近新闻，返回 3 条带来源"
      }
    },
    {
      "id": "report",
      "type": "agent",
      "subagent": "equity-analyst",
      "prompt": "结合 {{steps.holdings}} 和 {{steps.news}} 写风险简报",
      "depends_on": ["holdings", "news"]
    }
  ]
}
```

### 4.2 步骤类型

第一版支持五种：

| type | 语义 |
|---|---|
| `agent` | 派一个子 agent，返回文本/JSON |
| `map` | 对数组每项跑一个子步骤，有并发上限 |
| `pipeline` | 对数组每项依次跑多个 stage；项与项之间**无阶段屏障** |
| `parallel` | 多个子步骤并发，显式声明 |
| `pass` | 占位/常量，主要用于参数映射 |

`pipeline` 是 dsalpa `pipeline(items, ...stages)` 的原生等价物：item A 可以
在 stage 2，而 item B 还在 stage 1，整次 run 的成本是最慢的一条链。
每个 stage 用 `{{prev}}` 取上一段输出；stage 失败默认把该 item 置 `null`
并跳过剩余 stage，`required` / `fail_fast` 仍可把失败升级为整次 run 失败。

后续可加：

```
branch / wait / approval / tool / artifact
```

### 4.3 变量

```
params.*         run 入参
steps.<id>       前序步骤输出
item/index       map 当前项
env.*            非敏感部署配置（可选）
```

模板只做简单插值；不支持任意表达式/eval。

### 4.4 校验

```
· name ^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$
· step id 唯一
· depends_on 必须存在且无环
· map 的 over 必须是数组
· prompt 非空/长度上限
· params_schema 合法
· 定义大小上限（如 256KB）
```

保存时校验；run 前再校验一次。

---

## 5. 执行引擎

### 5.1 位置

```
API：CRUD / 校验 / 创建 workflow_run
worker：执行步骤
```

不放 API：长任务会占 HTTP；worker 已有 job/租约/重试。

### 5.2 job

新增 worker job kind：

```
workflow_run
  payload: { workflow_run_id }
```

流程：

```
automation_sweep / API
  → insert workflow_runs
  → enqueue workflow_run job
  → worker claim
  → execute steps
  → frames + final result
```

复用现有：

```
job queue / lease / retry
run cancel
RunHub / SSE
subagent hub
tool registry / approval / sandbox
billing usage
```

### 5.3 调度语义

```
· 按 depends_on 拓扑执行
· 同层可并行，受 max_concurrency
· map 受 max_concurrency
· 单 step 超时 / 整 run 超时
· 失败策略：fail_fast | continue（定义里声明）
· 取消：run cancel → 取消 running child
```

### 5.4 step 执行

`agent`：

```
1. 解析 prompt 模板
2. 校验 subagent / schema
3. 创建 child run（parent_run_id = workflow run）
4. 走现有 subagent hub
5. 保存 step output
6. 发 step frame
```

`map`：

```
over = 解析数组
并发执行子步骤
结果聚合成数组
单项失败 → null（默认），可配置 fail_fast
```

### 5.5 资源上限

```
max_steps_per_run       默认 50
max_dispatches_per_run  默认 20
max_concurrency         默认 4
step_timeout_s          默认 300
run_timeout_s           默认 1800
max_output_bytes        默认 256KB
```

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
definition JSONB NOT NULL,
definition_hash TEXT NOT NULL,
version BIGINT NOT NULL,
enabled BOOLEAN NOT NULL DEFAULT true,
created_at, updated_at
UNIQUE (owner_id, name)
```

prebuilt 不落库：从 `assets/workflows/*.json` 加载；用户同名覆盖 shadow。

### 6.2 `workflow_runs`

```sql
id UUID PRIMARY KEY,
workflow_id UUID NULL,
name TEXT NOT NULL,
owner_id TEXT NOT NULL,
org_id UUID NULL,
thread_id UUID NOT NULL,
parent_run_id UUID NULL,
status TEXT NOT NULL,          -- queued|running|completed|failed|cancelled
params JSONB,
result_ref TEXT,
error TEXT,
tokens JSONB,
current_step TEXT,
started_at, ended_at
```

### 6.3 `workflow_run_steps`

```sql
run_id UUID,
step_id TEXT,
status TEXT,
attempt INT,
output_ref TEXT,
error TEXT,
started_at, ended_at,
PRIMARY KEY (run_id, step_id, attempt)
```

### 6.4 产物

```
<data_dir>/workspaces/<...>/workflows/<run_id>/
  result.json
  error.json
  steps/<step_id>/<attempt>/output.json
  log.jsonl
```

不把大结果塞 context/DB；summary 进 run result。

---

## 7. 帧协议

`roostbot-protocol` 新增：

```
workflow.started     { run_id, name }
workflow.step.started{ run_id, step_id, kind, label }
workflow.step.done   { run_id, step_id, status, duration_ms, tokens }
workflow.log         { run_id, message }
workflow.completed   { run_id, result_preview, result_ref? }
workflow.failed      { run_id, code, message }
workflow.cancelled   { run_id }
```

要求：

```
· 字段白名单，live/replay 同源
· error sanitize 后截断
· phase/log 有 emit 上限
· terminal frame 取消后仍落
· 复用 RunHub/SSE/items
```

---

## 8. HTTP API

```
GET    /api/v1/workflows
GET    /api/v1/workflows/{name}
PUT    /api/v1/workflows/{name}       body: {definition}
DELETE /api/v1/workflows/{name}
POST   /api/v1/workflows/{name}/run   body: {params, thread_id?}
GET    /api/v1/workflows/runs/{id}
POST   /api/v1/workflows/runs/{id}/cancel
GET    /api/v1/workflows/runs/{id}/events
```

鉴权：

```
用户只能读自己的 user workflow；builtin 所有人可读/运行
run 必须属于当前 user/org
```

---

## 9. Agent tools

Workflow 不只是面板/API，也要让 agent 能把一套流程保存成可复用模板。

### 9.1 `ListWorkflows`

```
args: {}
返回: [{ name, description, source, valid }]
```

内置 + 当前用户的 workflow；不返回别人的。

### 9.2 `CreateWorkflow`

```
args:
  name: string
  description?: string
  definition: WorkflowDefinition
```

行为：

```
1. 校验 definition（schema / DAG / step id / depends_on / 无环）
2. 校验 name 规则与冲突（同名 user workflow → 409 或要求 update）
3. 落库 user tier，记录 created_by（agent / user）
4. 返回 { name, version, valid }
```

不执行、不启动 run。执行是 `RunWorkflow`。

### 9.3 `UpdateWorkflow`

```
args:
  name: string
  definition: WorkflowDefinition
  expected_version?: number
```

用于修改已有 user workflow；`expected_version` 防并发覆盖。builtin 只能 shadow，不能原地改。

### 9.4 `DeleteWorkflow`

```
args: { name: string }
```

只删除 user tier；删除后同名 builtin 重新可见。

### 9.5 `RunWorkflow`

```
args:
  workflow: string
  params?: object
  description?: string
```

行为：

```
1. 解析 user shadow → builtin
2. 校验 params
3. 创建 workflow_run + job
4. 返回 run_id + task card artifact
5. 父回合不阻塞；完成通过帧/通知
```

### 9.6 工具权限与边界

```
· List/Get/Run 默认可用；Create/Update/Delete 由 skill `workflow-authoring` 解锁
· 只允许主 agent 创建/修改；subagent 默认只读/运行
· bot 的 toolsAllow/toolsDeny 仍生效
· agent 不应静默创建：用户明确要求“保存这套流程”时才写
· 创建 workflow 不执行、不消耗模型；Run 才计入配额
· 名称/定义大小上限；每个用户 workflow 数量上限
· 定义仍是 JSON DAG，不允许 inline JS/表达式注入
```

### 9.7 为什么需要 CreateWorkflow

```
用户：把刚才这套持仓分析流程保存下来，每天跑
agent：ListWorkflows → CreateWorkflow → RunWorkflow(schedule 由 automation 做)
```

没有创建工具，agent 只能每次重新编排；有了它，分析流程才能沉淀成模板。

## 10. 前端

```
Workflows 面板：
  列表 builtin/user
  查看定义
  保存前校验
  Run（params 表单）
  运行历史

运行卡片：
  step 时间线
  每个 step 状态/耗时/token
  result preview
  cancel
```

第一版不做在线编辑器，只做查看 + Run + 进度。

---

## 11. 调度

```
automation / cron
  → POST /workflows/{name}/run
  → workflow_run job
```

不把 scheduler 塞进 workflow engine；workflow 只暴露可运行 API。
后续事件触发（价格/新闻/CI）复用同一入口。

---

## 12. 安全

```
· 定义是数据，不是代码；无 eval
· 模板只做简单插值，不支持任意表达式
· step prompt/definition 大小上限
· 子 agent 工具面/审批/沙箱沿用现有
· 不能跨 user/workspace
· run 计入租户并发/计费
```

---

## 13. 观测

```
metrics:
  workflow_runs_total{status}
  workflow_run_duration_s
  workflow_step_total{status,kind}
  workflow_dispatch_total
  workflow_tokens_total

logs:
  run_id/workflow/step/child
  sanitized error

debug:
  log.jsonl + steps/*/output.json
  replay frames
```

---

## 14. 实施阶段

### P0 契约与存储

```
roostbot-workflow crate
WorkflowDefinition / StepSpec / validation
workflows 表 + store trait
API CRUD
prebuilt 加载
单测
```

### P1 引擎（无子 agent）

```
DAG 拓扑执行
agent step 用 fake host 测试
map/parallel
超时/取消
```

### P2 子 agent

```
host.agent -> subagent hub
child run / frames
schema 校验
并发/预算
```

### P3 产品接入

```
workflow_run job
RunWorkflow tool
workflow_runs/SSE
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
branch/wait/approval step
resume/checkpoint
可选 JS 层（仅当需要用户脚本）
```

---

## 15. 验收

```
· 非法定义 400，不落库
· prebuilt 示例可跑
· map 20 项有并发上限
· 单 step 失败不拖垮 run（默认）
· cancel 中断 running child
· step/token 帧可 replay
· 非授权用户不能读/跑
· automation 能定时触发
· 全链路本地 e2e
```

---

## 16. 与 #175/#177 的边界

```
#175 prompt 流程：告诉模型怎么分析
#177 角色/技能：定义谁来做、入口
#180 engine：保证流程按定义执行
```

skill 不替代 engine；skill 只负责发现、门控和说明。

---

## 17. 什么情况下再加 JS

```
1. UI 需要用户在线编辑任意编排逻辑
2. agent 需要运行时生成新 workflow
3. 声明式 DAG 表达不了（复杂循环/数据变换）
4. 需要 dsalpa workflow 脚本兼容
```

满足任意两条再引入 `roostbot-workflow-js`；否则保持原生。
