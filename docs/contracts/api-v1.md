# API v1 约定（接口契约）

> 状态：**契约阶段**，实现未开始。本文是前后端的唯一约定来源；
> 逐条路由的施工状态见 `contract/v1-scope.md`。
> 改动本文 = 改动契约，必须同步前端与 `crates/roostbot-protocol`。

---

## 1. 通用约定

| 项 | 约定 |
|---|---|
| 基址 | `/v1`（不带 `/api`；无网关存量约束） |
| 认证 | `Authorization: Bearer <jwt>`；401 时响应体 `{"detail": "..."}` |
| 内容类型 | 请求/响应均 `application/json; charset=utf-8` |
| 时间 | RFC 3339 带时区偏移，毫秒精度（例：`2026-11-26T21:00:00.000+08:00`） |
| ID | UUIDv7 字符串（按时间有序），前端**不要**假设长度 |
| 分页 | `?limit=`（默认 50，上限 200）+ `?after=<cursor>`；响应带 `next_cursor: string \| null` |
| 幂等 | 创建类请求接受 `Idempotency-Key` 头；同 key 重复请求返回**同一结果**（不是报错） |
| 错误体 | 固定 `{"detail": "..."}`；**detail 可能是字符串也可能是对象**（409 携带冲突详情） |
| 版本 | 破坏性变更升 `/v2`；加字段/加 item 类型属于兼容变更 |

### 状态码语义

| 码 | 含义 | 何时用 |
|---|---|---|
| 200 | 成功 | 读、更新、删除 |
| 201 | 已创建 | 建线程/建工作区 |
| 202 | 已接受 | 发起回合（异步执行，返回 turn） |
| 204 | 无内容 | 无需返回体的删除 |
| 400 | 参数错 | 字段非法、路径参数格式错 |
| 401 | 未认证 | 缺 token / token 过期 |
| 403 | 无权限 | 越权访问他人资源 |
| 404 | 不存在 | 资源不存在**或**无权查看（不区分，避免探测） |
| 409 | 冲突 | 状态冲突（已有进行中的回合）、重复资源、审批未决 |
| 410 | 已失效 | 游标过期、分享链接过期 |
| 422 | 语义错 | 参数合法但业务不允许（如工作区不是 ready 状态） |
| 429 | 限流 | 带 `Retry-After`（秒） |
| 503 | 不可用 | 依赖未就绪（沙箱未启动、数据库不可达） |

---

## 2. 对象

### 2.1 Thread

```jsonc
{
  "id": "01a2...",                 // UUIDv7
  "workspace_id": "01a2...",
  "title": "对比 AAPL 与 MSFT",     // 可为 null（尚未生成）
  "parent_thread_id": null,         // 子代理线程非 null
  "pinned": false,
  "archived_at": null,
  "share": { "token": "...", "permissions": ["read"], "shared_at": "..." },  // 未分享为 null
  "bot_id": null,                   // 由 bot 发起时非 null
  "runtime": "dsh",                 // dsh | claude-code | codex | grok-build | hermes
  "settings": {
    "model": "deepseek-chat",
    "subagents_allowed": true,
    "reasoning_effort": "medium",   // low | medium | high | null
    "fast_mode": false
  },
  "last_seen_seq": 42,              // 已读游标（替代旧 last_seen_run_seq）
  "created_at": "...",
  "updated_at": "..."
}
```

**注意**：线程**没有状态字段**。旧模型的 `conversation_threads.current_status` 是"最后一个 run 的状态"，
新模型里状态属于 **Turn**；线程是否需要"当前在跑"由 `GET /v1/threads/{id}` 的 `active_turn_id` 表达。

**运行时**：`thread.runtime` 决定这一条线程由哪个 harness 执行（dsh / claude-code / codex / grok-build / hermes）。
不同 harness 的能力不同（streaming、resume、subagents、permissions），前端据此隐藏不可用操作。
契约见 `docs/contracts/agent-runtime.md`。

### 2.2 Turn

```jsonc
{
  "id": "01a2...",
  "thread_id": "01a2...",
  "index": 3,                       // 线程内从 1 开始
  "status": "running",              // running | completed | failed | cancelled | interrupted
  "error": null,
  "retry_of": null,                 // 重试时指向被重试的 turn
  "runtime_session_id": null,       // harness 侧会话 id（resume / 排障用）
  "started_at": "...",
  "finished_at": null,
  "usage": { "input_tokens": 0, "output_tokens": 0 }
}
```

### 2.3 Item

```jsonc
{
  "id": "01a2...",
  "turn_id": "01a2...",
  "status": "completed",            // started | completed | failed
  "type": "agent_message",          // 见下表
  "text": "..."                     // 各类型的字段按 type 展开
}
```

| type | 额外字段 | 是否可流式 |
|---|---|---|
| `user_message` | `text` | 否 |
| `agent_message` | `text` | **是**（`item_delta`） |
| `reasoning` | `text` | 否（一次性快照） |
| `tool_call` | `call_id`, `name`, `args` | 否 |
| `tool_result` | `call_id`, `ok`, `preview` | 否 |
| `approval_request` | `reason`, `payload` | 否 |
| `error` | `message` | 否 |

**加 type 是兼容变更**（旧前端忽略未知类型）；改已有 type 的字段是破坏性变更。

### 2.4 Workspace

```jsonc
{
  "id": "01a2...",
  "owner_id": "user-...",
  "name": "研究",
  "root_path": "/home/langalpha/workspaces/01a2...",
  "status": "ready",                // idle | starting | ready | stopped | error
  "access": "workspace_write",      // read_only | workspace_write | full（内部 SandboxPolicy 的简化，见 layering.md）
  "is_pinned": false,
  "created_at": "...",
  "updated_at": "..."
}
```

---

## 3. 事件流（SSE）

```
GET /v1/threads/{thread_id}/events?after=<cursor>
Accept: text/event-stream
Last-Event-ID: run:<run_id>#<seq>     // 重连时替代 after
```

| 项 | 约定 |
|---|---|
| 帧格式 | `id: run:<run_id>#<seq>` / `event: <type>` / `data: <json>` / 空行 |
| 事件类型 | `turn_started`、`item_started`、`item_delta`、`item_completed`、`turn_completed` |
| 心跳 | 每 **15s** 一条注释帧 `: ping`（不占 seq，不进历史） |
| 游标 | 单调递增；跨线程不连续 |
| 重连 | 从 `Last-Event-ID` 的下一个 seq 续；游标早于保留窗口 → **410**，前端改为 `GET /v1/threads/{id}` 全量重取 |
| 多线程 | 每个线程一条流；子代理是独立线程，独立流 |
| 压缩 | **禁止**（`Content-Encoding` 不得为 gzip） |

---

## 4. 会话接口（替代 dsalpha 的 14 条）

| 方法 | 路径 | 请求 | 响应 | 说明 |
|---|---|---|---|---|
| POST | `/v1/threads` | `{workspace_id, runtime?, title?, first_message?}` | 201 Thread | `first_message` 存在时等价于随后立即发一个 turn；`runtime` 省略用账号默认 |
| GET | `/v1/threads/{id}` | — | Thread + `turns: Turn[]` + `items: Item[]` | 历史即 items；替代旧 replay/turns 两个接口 |
| POST | `/v1/threads/{id}/turns` | `{message, attachments?, settings?, retry_of?}` | 202 Turn | 回合异步执行；`Idempotency-Key` 去重 |
| POST | `/v1/threads/{id}/turns/{turn_id}/interrupt` | — | 202 | 打断正在跑的回合；已结束则 409 |
| POST | `/v1/threads/{id}/turns/{turn_id}/answer` | `{approval_id, decision, reason?}` | 202 | 回答 `approval_request` |
| POST | `/v1/threads/{id}/compact` | `{target_tokens?}` | 202 | 合并旧 summarize + offload |
| GET | `/v1/threads/{id}/events` | — | SSE | 见 §3 |
| GET | `/v1/runtimes` | `?workspace_id=&refresh=` | `RuntimesResponse` | capabilities 的唯一出口：选择器 + UI 能力分支；60s 缓存（见 `agent-runtime.md` §8） |

**并发约定**：同一线程同时最多一个 `running` 的 turn；第二个请求返回 **409**，
detail 为 `{"code": "turn_in_progress", "turn_id": "..."}`。前端应改为"插话"（发 `/answer` 或等当前 turn 结束）。

---

## 5. 资源接口（保留 320 条，按资源化 REST 重设计）

规则：

1. **一个资源一套 CRUD**：`GET/POST /v1/{res}`、`GET/PUT/PATCH/DELETE /v1/{res}/{id}`。
2. **子资源用嵌套路径**，不再用"动作型端点"（旧 `/workspaces/{id}/refresh` 改为 `POST /v1/workspaces/{id}/actions/refresh` 这类**统一动作入口**）。
3. **启动/停止是动作**：`POST /v1/{res}/{id}/actions/{verb}`，`verb ∈ start|stop|restart|archive|duplicate`。
4. **批量更新用 PATCH**，不再每个字段一个端点（旧 `/mcp/servers/{name}/enabled` 并入 `PATCH .../mcp/servers/{name}`）。
5. **列表必带分页**；`?limit=&after=`。

逐条映射与施工状态见 `contract/v1-scope.md`。

---

## 6. 前端必须改的行为（汇总）

1. **事件消费**：从"扁平事件 + 自己拼状态"改为"按 `item_id` upsert"；`item_delta` 追加文本。
2. **历史**：删掉 replay / turns / watch / mux 四条路径，统一 `GET /v1/threads/{id}` + SSE。
3. **打断**：`POST .../cancel` → `POST .../turns/{turn_id}/interrupt`。
4. **重试**：`POST .../retry` → `POST .../turns` 带 `retry_of`。
5. **子代理**：不再有 `/tasks/*` 四条；子代理是独立线程，事件走同一个流（按 `thread_id` 区分）。
6. **审批**：`approval_request` item 带 `approval_id`，回答走 `/answer`。
7. **状态**：线程不再有 `status`；用 turn 的状态 + `active_turn_id`。
8. **认证**：只保留 Bearer JWT；PAT / CLI token 相关流程删除。
