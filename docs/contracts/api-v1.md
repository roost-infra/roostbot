# API v1 约定（接口契约）

> 状态：**契约阶段**，按批次实现中（批次 1 的 workspaces/files 已落地，见 §5.1）。本文是前后端的唯一约定来源；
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
| 429 | 限流 | 带 `Retry-After`（秒）；在飞回合 / SSE 连接共享预算（`ROOSTBOT_MAX_INFLIGHT_TURNS`，默认 8），超额立刻拒绝、不排队。回合槽有租约（`ROOSTBOT_TURN_LEASE_SECS`，默认 3600s）：到期未归还则强制回收并告警，避免 worker 崩溃后槽位永久锁死 |
| 500 | 内部错误 | 未捕获异常（panic）等；`detail` 为对象 `{"code": "internal", "message": "服务内部错误"}`。panic 内容与 backtrace **只进日志**，不出网 |
| 503 | 不可用 | 依赖未就绪（沙箱未启动、数据库不可达） |

**`detail` 的机器可读码**：`turn_in_progress`（409，见 §4 并发约定）、`internal`（500）。其余 `detail` 是字符串。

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

**执行器**：所有线程由同一个 harness（我们的 loop）执行，没有"选 runtime"这回事。
外部 CLI（Claude Code / Codex 等）是 loop 调用的工具，不是并列 runtime。见 `docs/contracts/harness.md`。

### 2.2 Turn

```jsonc
{
  "id": "01a2...",
  "thread_id": "01a2...",
  "index": 3,                       // 线程内从 1 开始
  "status": "running",              // running | completed | failed | cancelled | interrupted
  "error": null,
  "retry_of": null,                 // 重试时指向被重试的 turn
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

### 2.3b Computer（用户的机器）

工作区（Workspace）是**目录**，Computer 是**跑这些目录的那台机器**。
一个用户可有多台（docker 本地 / daytona / e2b / ssh 自带机），其中恰好一台 `is_primary`。

```jsonc
{
  "id": "01a2...",
  "owner_id": "user-...",
  "kind": "docker",                  // docker | daytona | e2b | ssh | local（provider 层见 sandbox-providers）
  "name": "我的机器",
  "is_primary": true,
  "status": "running",               // creating | running | stopped | archived | error | deleted
  "resource_tier": "standard",       // free | standard | pro（决定 CPU/内存/是否 always-on）
  "is_always_on": false,
  "root_dir": "/home/agent",         // 机器内的根；工作区是它下面的子目录
  "last_activity_at": "...",         // 空闲回收依据
  "created_at": "...",
  "updated_at": "..."
}
```

**不暴露的字段**（内部）：`provider_ref`（供应商沙箱 id）、`provider_config`（含凭据引用）、
`platform_secret_version` / `mcp_config_version` / `layout_version`（迁移与同步用）。

约束（照 dsalpha `migrations/versions/046_computers.py`）：

- `unique (kind, provider_ref) where provider_ref is not null and status <> 'deleted'`
  —— 一个供应商沙箱只能绑一台；
- `unique (user_id) where is_primary and status <> 'deleted'` —— 每人恰好一台主机器；
- `resource_tier` 与 `is_always_on` 一起决定配额；`always-on` 按人计数（有索引）。

### 2.4 Workspace

```jsonc
{
  "id": "01a2...",
  "owner_id": "user-...",           // 归属（数据库 user_id）
  "computer_id": "01a2...",         // 文件在哪台机器上（见 §2.3b）；null = 控制面本地（自托管）
  "dir_name": "research",           // 机器内的目录名；实际路径 = <computer.root_dir>/<dir_name>
  "name": "研究",
  "description": "对比两只票的估值",  // 可为 null
  "root_path": "/home/agent/research", // 服务端决定，客户端只读（= computer.root_dir + dir_name；computer_id 为 null 时是控制面路径）
  "status": "ready",                // starting | ready | stopped | error
  "access": "workspace_write",      // read_only | workspace_write | full（内部 SandboxPolicy 的简化，见 layering.md）
  "quota": {                        // v1 固定值，接计费前不统计
    "storage_bytes": 5368709120,
    "used_bytes": 0
  },
  "created_at": "...",
  "updated_at": "..."
}
```

**为什么没有 `idle` / `is_pinned`**：没有沙箱容器就没有"空闲运行态"，数据库 `check`
也不允许 `idle`（`crates/roostbot-db/migrations/0004_workspaces.sql`）；`starting/stopped/error`
留给接容器的批次（ADR 0011），当前恒为 `ready`。置顶与排序属于批次 2 的 `workspaces/reorder`，
字段到时候再加（加字段是兼容变更）。

`root_path` 由服务端按 `ROOSTBOT_DATA_DIR/workspaces/<id>` 生成，**请求体里没有这个字段**：
让客户端决定根目录等于让它决定要读写宿主机哪个目录。
### 2.5 User
```jsonc
{
  "id": "user-...",                 // 来自 JWT sub（v1 由 token 派生）
  "display_name": null,
  "avatar_url": null,               // 头像上传（对象存储）未落地，先只回显 URL
  "plan_tier": 0,                   // 0 = 免费；GET /v1/models 的 locked 由它现算
  "created_at": "...",
  "updated_at": "..."
}
```
`PUT /v1/users/me` 是**部分更新**：省略或 `null` 表示该字段不动。用户首次访问
`GET /v1/users/me` 时自动建行（幂等，tier 0）。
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
| 事件类型 | `turn_started`、`heartbeat`、`item_started`、`item_delta`、`item_updated`、`item_completed`、`inbox_spliced`、`retry`、`turn_completed` |
| 可重试失败 | `retry` 帧（`auto_retry` / `retry_count` / `max_retries` / `recovery: "retry"`）发在 `turn_completed{status=failed}` **之前**；`turn_completed.recovery="retry"` 指向 `POST /threads/{id}/retry`（ADR 0023）。不可重试的失败没有 `recovery` 字段 |
| 连接保活 | 每 **15s** 一条注释帧 `: keepalive`（不占 seq，不进历史） |
| 内容心跳 | 模型/工具静默 ≥ `ROOSTBOT_SSE_HEARTBEAT_SECS`（默认 10s；`0`/`off` 关闭）时发 `heartbeat{turn_id, ts}`；客户端按未知类型忽略。**后端差异**：内存后端走瞬时帧（复用当前 `seq`、不进回放缓冲/保留额度）；Redis / NATS 暂回落到普通帧（`emit_transient` 默认实现，占 `seq` 与回放，见 ADR 0031）。反代 idle timeout 必须大于该间隔（ADR 0031） |
| 游标 | 单调递增；跨线程不连续 |
| 重连 | `?after=<seq>` 或 `Last-Event-ID: run:<id>#<seq>`，两选一（query 优先）；服务端**回放**该 run 已发出的帧再转实时 |
| 保留窗口 | 回合结束后帧保留 **300 秒**（内存环形缓冲，最多 10 000 帧）；超出后才 404，前端改为 `GET /v1/threads/{id}` 全量重取 |
| 结束 | 收到 `turn_completed` 后连接由服务端主动关闭；客户端断线重连可用上面的游标续 |
| 多线程 | 每个线程一条流；子代理是独立线程，独立流 |
| 压缩 | **禁止**（`Content-Encoding` 不得为 gzip） |

---

## 4. 会话接口（替代 dsalpha 的 14 条）

| 方法 | 路径 | 请求 | 响应 | 说明 |
|---|---|---|---|---|
| POST | `/v1/threads` | `{workspace_id, title?, first_message?}` | 201 Thread | `first_message` 存在时等价于随后立即发一个 turn |
| GET | `/v1/threads/{id}` | — | `{thread, turns, items}` | 历史即 items（按 `position` 升序）；替代旧 replay/turns 两个接口 |
| POST | `/v1/threads/{id}/turns` | `{message, attachments?, settings?, retry_of?}` | 202 Turn | 回合异步执行；`Idempotency-Key` 去重 |
| POST | `/v1/threads/{id}/retry` | `{run_id?}`（P0 实现，ADR 0023） | 202 `{run_id, turn_id, retry_of}` | 新 turn 从失败 turn 的历史继续跑；只允许线程最新的 `failed` run，重复重试 409 `retry_already_started` |
| POST | `/v1/threads/{id}/turns/{turn_id}/interrupt` | — | 202 | 打断正在跑的回合；已结束则 409 |
| POST | `/v1/threads/{id}/turns/{turn_id}/answer` | `{approval_id, decision, reason?}` | 202 | 回答 `approval_request` |
| POST | `/v1/threads/{id}/compact` | `{target_tokens?}` | 202 | 合并旧 summarize + offload |
| GET | `/v1/threads/{id}/events` | — | SSE | 见 §3 |

**实现状态（items 历史）**：`POST /api/v1/threads/{id}/messages` 已读取 items 并投影成模型消息
（默认窗口：最近 **20 个 turn** 或 **100 条消息**，取先到者；只在 `user_message` 边界切，
不会把 `tool_call` 与 `tool_result` 切散）。`GET /api/v1/threads/{id}` 返回
`{thread, turns, items}`。当前 Postgres 只有 `runs` / `items` 两张相关表：`turns` 仅内存实现填充，
Postgres 下 turn 的终态由 `runs.status` 表达；补 `turns` 表之前不要依赖 PG 的 `turns` 字段。

**收件箱（T9：steering / queue / interrupt）**：`POST /api/v1/threads/{id}/messages` 增加
`mode: auto|steer|queue|interrupt`（默认 `auto`）与 `Idempotency-Key` 头。线程有 running run 时
不再 409：消息进收件箱并回 **202 `{inbox_id, disposition}`**（`steered` / `queued` / `interrupted`）；
空闲时仍直接开回合。`GET /api/v1/threads/{id}/inbox` 列出 pending，
`DELETE /api/v1/threads/{id}/inbox/{item_id}` 撤销 pending（204，已取走 404）。
`steer` 在**下一个 step** 追加进模型上下文并落 `UserMessage` item；`queue` 在**回合边界**
（一次一条）开新回合，`turn_completed.next_turn_queued=true` 通知前端。
SSE 新增 `inbox_spliced {inbox_id, kind, disposition}` 回执。语义与验收见
`docs/design/thread-inbox.md`。

**游标**：`Item` 带 `seq`（**线程内单调、无空洞**），列表与 SSE 都用它做游标；
分页形状统一为 `PageRequest { limit, after }` → `Page { items, next_cursor }`
（`roostbot_core::page`，默认 50 条、上限 200）。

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

### 5.1 用户中心（批次 2，已实现）

| 方法 | 路径 | 请求 | 响应 | 说明 |
|---|---|---|---|---|
| GET | `/v1/users/me` | — | User | 首次调用建行（幂等）；`plan_tier` 从这里读 |
| PUT | `/v1/users/me` | `{display_name?, avatar_url?, email?, timezone?, locale?, onboarding_completed?, personalization_completed?}`（`name` 是 `display_name` 别名） | User | 部分更新；`null`/省略 = 不修改；非法 email / IANA timezone / locale → 400 |
| GET | `/v1/users/me/preferences` | — | JSON 对象 | 没有行时 `{}`（不返回 404） |
| PUT | `/v1/users/me/preferences` | JSON 对象 | JSON 对象 | **整对象替换**；按用户隔离 |
| GET | `/v1/users/me/api-keys` | — | `{keys: [{provider, fingerprint, created_at}]}` | 只回指纹，**永不回显明文/密文** |
| PUT | `/v1/users/me/api-keys` | `{provider, key}`（`api_key` 是别名） | `{provider, fingerprint, created_at}` | 同一 provider 覆盖写；明文只用于封装一次 |
| DELETE | `/v1/users/me/api-keys/{provider}` | — | 204 | 不存在 → 404 |
| GET | `/v1/users/me/trading-permission` | — | `{level, updated_at}` | 默认 `level: "none"` |
| PUT | `/v1/users/me/trading-permission` | `{level}`（`none\|read\|trade`） | `{level, updated_at}` | 独立于偏好：agent 可写偏好，不能改这条 |

**密钥存储**：`user_api_keys` 只存 `ciphertext` 与 `fingerprint`。
`ciphertext` 是 `V2SecretBox` 的 AES-256-GCM 输出（`v1:<nonce>:<ct>`；旧 `v0:`
行读时兼容、下一次写入升级）；密钥来自 `ROOSTBOT_VAULT_KEY`（32 字节 base64，
非 dev 环境缺失即启动失败，dev 缺失回退固定 dev 密钥 + WARN）。`fingerprint`
是 SHA-256 前 8 字节 hex。详见 `crates/roostbot-api/src/secrets.rs`。

逐条映射与施工状态见 `contract/v1-scope.md`。

---

## 5.1 工作区与文件接口（批次 1，已实现 12 条）

> 文件**不建表**：列目录/读/写/删都作用在 `root_path` 下的真实目录，复用
> `roostbot-tools` 的 `LocalFs`（同一套路径越界防护 + 写策略）。
> 上传只有**单次**形状；分片（`files/uploads/*`）、`files/download-url`、
> `files/backup*`、`resolve`、`file-grant`、`move`、`duplicate`、`refresh`、
> `sandbox/*` 属于批次 2 及以后（见 `docs/batches/README.md`）。

| 方法 | 路径 | 请求 | 响应 | 说明 |
|---|---|---|---|---|
| GET | `/v1/workspaces` | `?limit=`（默认 50，上限 200） | `{items: [Workspace], next_cursor: null}` | 只返回自己的；按 `updated_at` 倒序 |
| POST | `/v1/workspaces` | `{name, description?, access?}` | 201 Workspace + `Content-Location` | `access` 默认 `workspace_write`；`root_path` 服务端决定 |
| GET | `/v1/workspaces/{id}` | — | Workspace | 不存在或非本人 → 404（不区分） |
| PUT | `/v1/workspaces/{id}` | `{name, description?, access?}` | Workspace | 整份替换元数据；`root_path` 不可改 |
| DELETE | `/v1/workspaces/{id}` | — | 204 | 只删元数据，**不删文件** |
| GET | `/v1/workspaces/home` | — | Workspace | 幂等：没有就建；一人一间（部分唯一索引） |
| GET | `/v1/workspaces/quota` | — | dsalpha `WorkspaceQuotaResponse`：`{performance, max, xlarge, always_on, computers}`，每项 `{used, limit}` 或 `null` | **每能力计数配额**（不是存储用量）；v1 只有 `always_on` 有真实来源，其余 `null` |
| GET | `/v1/workspaces/{id}/files` | `?path=&depth=` | `{path, entries: [{path, kind, size}], truncated}` | `kind ∈ file\|dir`；`depth` 默认 1、上限 5 |
| GET | `/v1/workspaces/{id}/files/read` | `?path=&offset=&limit=` | `{path, content, truncated, total_lines}` | `offset` 从 1 开始；单次最多 2000 行 / 256 KiB |
| PUT | `/v1/workspaces/{id}/files/write` | `{path, content, create_dirs?}` | `{path, size_bytes}` | 原子写（临时文件 + rename）；内容上限 1 MiB |
| DELETE | `/v1/workspaces/{id}/files` | `?path=` | 204 | 文件或**空**目录；非空 409；删根目录 400 |
| POST | `/v1/workspaces/{id}/files/upload` | `{path, content_base64, create_dirs?}` | 201 `{path, size_bytes}` | **单次**上传（base64 JSON）；v1 不做分片/断点续传 |

**上传为什么选 base64 JSON**：v1 只做单次上传，`multipart/form-data` 需要额外解析器与
临时文件；base64 JSON 与写接口共用同一套路径校验、大小上限和错误映射，代价是体积 +33%
（1 MiB 上限内可接受）。分片接口落地时再引入真正的流式上传。

**`access` → `SandboxPolicy`**（见 `docs/contracts/layering.md`）：

| access | SandboxPolicy | 文件接口的表现 |
|---|---|---|
| `read_only` | `ReadOnly { network_access: false }` | 读/列目录可用；写/删/上传 → 403 |
| `workspace_write`（默认） | `WorkspaceWrite { writable_roots: [root_path] }` | 根目录内可写；越界仍被 `LocalFs` 拒绝 |
| `full` | `DangerFullAccess` | 不做写限制（路径仍限制在根目录内） |

**错误体**（沿用 `{"detail": ...}`，路径类与 409 是对象 form）：

| 状态码 | `detail` | 何时 |
|---|---|---|
| 400 | `{"code": "path_invalid", "reason": "..."}` | 路径越界（`..`、绝对路径、符号链接逃逸）、路径为空、删根目录 |
| 403 | `{"code": "write_denied"}` | `access=read_only` 下的写/删/上传；`workspace_write` 写到根目录外 |
| 403 | `{"code": "memory_scope_denied", "scope": "user"}` | **agent 面**写 bot 未被授权（`bots.memory_scopes`）的记忆层；用户面（HTTP）不受 bot scopes 限制 |
| 404 | `"..."` | 工作区不存在/非本人、文件或目录不存在 |
| 409 | `{"code": "directory_not_empty"}` | 删除非空目录（递归删除不在此接口） |

## 5.2 工作区工具面（issue #193，已实现 2 条）

设计见 ADR 0032。一条工作区一份配置，存在 `workspace_tool_settings`（jsonb，主键
`workspace_id`，`on delete cascade`）；**没有行 = 不裁剪 + `detailed`**（= 今天的行为）。

| 方法 | 路径 | 请求 | 响应 | 说明 |
|---|---|---|---|---|
| GET | `/v1/workspaces/{id}/tool-surface` | — | `{workspace_id, enabled_tools, disabled_tools, enabled_mcp_servers, tool_exposure_mode}` | 没配过就回默认值；非本人 → 404 |
| PUT | `/v1/workspaces/{id}/tool-surface` | 同上（除 `workspace_id`），字段全可选 | 写入后的同一形状 | **整份覆盖**；未知名/冲突 → 400；**下一回合生效** |

```jsonc
{
  "workspace_id": "01a2...",
  "enabled_tools": [],            // 白名单：非空时只剩这些（空 = 不限制）
  "disabled_tools": ["execute_code"], // 黑名单：命中即下线，永远赢
  "enabled_mcp_servers": [],      // MCP server 白名单：非空时只留这些 server 的工具
  "tool_exposure_mode": "compact" // detailed（默认，原样）| compact（描述压成一行）
}
```

<!-- coderabbit-ai-generated:v1 -->

<!-- coderabbit-ai-generated-section:v1:956b1173fdc47a7b2fb564454579dadf1b7f8637970e041be23047b2e1c08061 -->

名字口径：内置工具用 registry 里的真名（`execute_code` / `read_file` …）；具体 MCP
工具用 registry 公布的名字（例如 `gh__create_issue`）。`enabled_tools` 也接受整台
server 的配置原名（例如 `gh`）。含 `__` 的条目按具体工具名解析；server 原名含 `__` 时请用
`enabled_mcp_servers`。该字段只接受配置原名。工具名中的截断
或规范化前缀不是 server 别名；之前按规范化前缀保存的整台 server 条目应改写为原名。
`disabled_tools` 只接受具体工具名。server 快照已同步（即使工具列表为空）时，具体工具名
必须逐字命中快照。未同步时，可用无歧义的规范化 server 前缀提前配置具体工具。

<!-- /coderabbit-ai-generated:v1 -->

<!-- coderabbit-ai-generated:v1 -->

<!-- coderabbit-ai-generated-section:v1:500eedcb3a9f9230a15704fe0d0aa2b6f9d6c448c71e2af330c3e642bae1e1e9 -->

| 状态码 | `detail` | 何时 |
|---|---|---|
| 400 | `{"code": "unknown_tool", "name": "..."}` | 白/黑名单里有工作区看不到的工具名 |
| 400 | `{"code": "unknown_mcp_server", "name": "..."}` | `enabled_mcp_servers` 里有看不到的 server |
| 400 | `{"code": "tool_conflict", "name": "..."}` | 同一个名字同时在 `enabled_tools` 与 `disabled_tools` |
| 400 | `{"code": "unknown_exposure_mode", "value": "..."}` | `tool_exposure_mode` 不是 `detailed` / `compact` |
| 400 | `{"code": "invalid_body"}` | 请求体不是合法 JSON / `Content-Type` 不对 / 有未知字段 / 字段类型不对 |
| 400 | `{"code": "name_too_long"}` / `{"code": "too_many_names"}` | 单个名字 > 128 字符、每个名单 > 200 项 |
| 404 | `{"message": "工作区不存在"}` | 不存在或不是本人 |

<!-- /coderabbit-ai-generated:v1 -->

**为什么在写入时报错而不是回合时静默跳过**：写错了却表现成"工具面里少了几个
工具"，没人能定位。回合装配遇到**当时**不存在的名字（server 后来被删）只记 WARN
并跳过，不拦回合。

---

## 5.3 Coding 写闭环（issue #340，已实现 7 条）

设计、请求字段与安全边界见 `docs/design/coding-write-loop.md`；路由清单见
`contract/implemented-routes.json`。全部挂在
`/v1/workspaces/{id}/coding/repos/{owner}/{repo}` 下，工作区是授权边界。

| 方法 | 路径 | 请求 | 响应 | 说明 |
|---|---|---|---|---|
| POST | `/clone` | — | 201 `{repo, path, relative_path, branch}` + `Content-Location: .../status` | 目标已存在（含空目录）→ 409 |
| POST | `/worktrees` | `{task_id, base_ref?, branch?}` | `{repo, path, relative_path, branch, base_ref}` | 任务级 worktree + `roostbot/` 分支 |
| DELETE | `/worktrees` | `{worktree}` | `{repo, worktree, worktree_removed, branch_deleted}` | 只删本地 worktree/分支；可重试收敛 |
| POST | `/commit` | `{worktree, message, paths?}` | `{repo, worktree, commit, branch}` | 显式 `paths` 只提交这些路径，保留其他暂存改动；省略才提交全部 |
| POST | `/push` | `{worktree}` | `{repo, worktree, branch, remote}` | 推送目标由 Git 基地址 + URL 仓库标识构造；不读取本地 remote；禁止 main/master、不 force push、不自动推标签 |
| POST | `/pull-requests` | `{title, body?, base?, head?, worktree?}` | 201 `{repo, number, url, title, base, head}` + `Content-Location: .../coding/github/repos/{owner}/{repo}/pull-requests/{number}` | `head` 缺省从 worktree 推导 |
| GET | `/status` | — | `{repo, cloned, repo_path?, branch?, worktrees[]}` | 普通目录不算已 clone |
| DELETE 说明 | `/worktrees` | — | — | worktree / 所有权记录 / 本地分支都不存在 → 200 且两个标志为 false；仅本地分支还在但缺记录 → 400 |

请求体校验（实现见 `crates/roostbot-coding/src/git.rs` / `github.rs`）：

| 字段 | 规则 |
|---|---|
| `task_id` | 1..=64，只允许 `A-Za-z0-9._-`；生成的分支名还要通过分支规则（`build..docs` → 400） |
| `branch` / `base_ref` / `base` / `head` | 合法 git ref；agent 分支必须 `roostbot/` 前缀；push / PR 的 head 不能是 main/master；`base != head` |
| `message` | trim 后非空，≤ 10,000 字符 |
| `paths[]` | 相对路径，无绝对路径 / `..` / `\` / `-` 前缀；显式 paths 只提交这些路径 |
| PR `title` | trim 后非空，≤ 256 字符 |
| PR `body` | ≤ 30,000 字符 |
| `worktree` | 必须在 `<repo>/.roostbot/worktrees/` 下，且属于 URL 指定的仓库 |

错误码（`detail` 对象 form 带 `code`）：

| 状态码 | `detail.code` | 何时 |
|---|---|---|
| 400 | （字符串） | 分支 / task_id / path / HEAD / PR 字段非法；空提交；`http://` 上游；仓库本地配置含不允许的执行/传输键；cleanup 时本地分支仍存在但缺所有权记录（三者都不存在则 200 幂等） |
| 401 | （字符串） | GitHub token 无效或过期 |
| 403 | `github_forbidden` | token 权限不足 |
| 409 | `coding_conflict` | 目标已存在（重复 clone / worktree 已存在） |
| 409 | `github_not_connected` | 工作区未连接 GitHub（固定文案「这个工作区还没有连接 GitHub」） |
| 429 | （字符串 + `Retry-After`） | 主限流 / 二级限流 / 反滥用 |
| 502 | `github_unavailable` | 真正的 GitHub 上游故障 |
| 502 | `github_invalid_response` | 上游回包无法解析 |
| 503 | （字符串） | 本地集成账号存储不可用（不是上游故障） |
| 500 | （字符串） | 本地凭据解封失败（不是上游故障） |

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
