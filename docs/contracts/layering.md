# 概念分层与可见性：三套设计怎么共存

> 我们同时引入来自三处的设计：**dsalpha**（资源与租户）、**Codex**（thread/turn/item、策略对象）、
> **roost-cloud**（四层运行时）。它们不冲突，因为**只有一层对前端可见**。
> 这份文档规定"哪个概念可以出现在 API 里"，是评审接口时的第一道闸。

---

## 1. 三条可见性带

```text
┌──────────────────────────────────────────────────────────┐
│ ① 前端可见（线上契约）                                     │
│    Thread · Turn · Item · Workspace · User                │
│    5 个 SSE 事件 · 9 个错误码 · capabilities               │
├──────────────────────────────────────────────────────────┤
│ ② 内部但可观测（能查到，不进契约）                          │
│    Run · Provider(docker/daytona/…) · Adapter(dsh/codex/…) │
│    SandboxPolicy · ExecPolicy · Approval · Job · Outbox    │
├──────────────────────────────────────────────────────────┤
│ ③ 完全内部（前端永远不知道）                                │
│    checkpoint · ACP 帧 · exec-server 的 UDS · 配置分层 ·   │
│    hook_outbox · advisory lock · 迁移期双写                │
└──────────────────────────────────────────────────────────┘
```

**纪律**：API 里只允许出现"用户能理解的名词"。
`ACP`、`docker`、`outbox`、`pending_writes` 这类词一旦出现在响应体里，就是泄漏。

---

## 2. 概念归属表

| 概念 | 来源 | 层 | 出现在 API？ | 以什么形式 |
|---|---|---|---|---|
| Thread / Turn / Item | Codex | ① | ✅ | 对象本体 |
| Workspace | dsalpha | ① | ✅ | 对象本体 |
| `runtime`（dsh/claude-code/codex/grok-build） | roost-cloud | ① | ✅ | `Thread.runtime` + `GET /v1/runtimes` |
| capabilities（streaming/resume/subagents/permissions） | roost-cloud | ① | ✅ | `GET /v1/runtimes` 的字段 |
| 访问级别（只读/可写/完全） | Codex 的 `SandboxPolicy` 简化 | ① | ✅ | `Workspace.access` 三值枚举 |
| Run | dsalpha | ② | ❌ | 由 Turn 表达（1:1） |
| RuntimeProvider（docker/daytona/k8s/local） | roost-cloud | ② | ❌ | 只出现在日志与运维接口 |
| SandboxPolicy 完整结构 | Codex | ② | ❌ | 简化成 `Workspace.access` |
| ExecPolicy / 命令前缀规则 | Codex | ② | ❌ | 只在拒绝时回 `detail.code` |
| Approval | Codex + roost-cloud | ①/② | 半 | 请求走 `approval_request` item；内部 broker 不可见 |
| Job / Outbox / 租约 | dsalpha | ③ | ❌ | 完全内部 |
| checkpoint / 图状态 | dsalpha | ③ | ❌ | 已废弃（ADR 0003/0008） |
| ACP 帧 / Codex app-server 通知 | roost-cloud | ③ | ❌ | 由 adapter 翻译成内部事件 |
| ConfigLayerStack | Codex | ③ | ❌ | 但可以通过 `GET /v1/config/explain` 暴露（运维用，非产品 API） |

---

## 3. 三处会撞车的地方，以及裁决

### 3.1 `run` vs `turn`

dsalpha 的 `run`（一次执行）与 Codex 的 `turn`（一问一答）在 99% 情况下 1:1。
**裁决**：对外只有 `turn`；`run` 留在内部（数据库里仍可叫 `runs`，因为它还承担"执行单元"语义，
一个 turn 未来可能重试出多个 run——那时对外仍是同一个 turn，带 `retry_of`）。

### 3.2 `workspace` vs `runtime`

dsalpha 的 workspace 是**文件与配额**；roost-cloud 的 runtime 是**跑 harness 的容器**。
**裁决**：`workspace` 是产品名词（用户看得见），`runtime` 是**部署形态**（用户看不见）。
两者通过内部的 `RuntimeSpec` 关联。前端只知道"我的工作区在哪、能不能访问"，
不知道它在 Docker 还是 Daytona 上。

### 3.3 `policy` 要不要暴露

Codex 的 `SandboxPolicy` 有三个变体、每个变体还有 `writable_roots`/`excluded`/`network_access`。
**裁决**：对外只暴露三值 `access`：

| `access` | 含义 | 对应内部 |
|---|---|---|
| `read_only` | 只能读，不能改文件 | `SandboxPolicy::ReadOnly` |
| `workspace_write` | 能改工作区，不能改系统 | `SandboxPolicy::WorkspaceWrite` |
| `full` | 完全访问（仅用户自有机器） | `SandboxPolicy::DangerFullAccess` |

`writable_roots` / `excluded` 这些细节**不进 API**——前端不需要，暴露了反而会被当成稳定契约。

---

## 4. 前端只需要知道四件事

1. **四个对象**：Thread / Turn / Item / Workspace（外加 User）。
2. **五个事件**：`turn_started` / `item_started` / `item_delta` / `item_completed` / `turn_completed`。
3. **能力声明**：`GET /v1/runtimes` 告诉你"这个 harness 能不能 resume、要不要审批卡片、有没有流式"。
4. **九个错误码**（见 `api-v1.md`）：409 靠 `detail.code` 细分。

其余 320 条是资源 CRUD，与上面三套设计都无关——它们只依赖"资源化 REST"这一条规则。

---

## 5. 引入 Codex 设计后，前端哪里变复杂了

诚实地说，有三处：

| 变复杂的地方 | 原因 | 缓解 |
|---|---|---|
| 事件消费要按 `item_id` upsert | Codex 的 item 模型 | 收益更大（乱序/重连天然幂等）；提供 `items` 全量接口兜底 |
| 要处理 `approval_request` item | 审批从"回调"变成"对象" | 卡片就是一个 item，不需要额外状态机 |
| 要按 capabilities 分支 | harness 能力不一 | 只有 4 个 flag，且集中在 `GET /v1/runtimes` 一处 |

反过来，**变简单的**：mux 三层恢复没了、replay 没了、`/tasks/*` 四条没了、PAT 流程没了。

---

## 6. 评审接口时的三条检查

1. 响应体里有没有出现协议名/提供者名/内部阶段？（有就是泄漏）
2. 新字段是不是"用户能理解的名词"？（`runtime_session_id` 这种是例外，标注为排障用）
3. 新字段是不是某套内部模型的直接序列化？（如果是，先问"前端真的要这个吗"）
