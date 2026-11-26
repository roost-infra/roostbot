# 迁移契约：dsalpha → roostbot

> 状态：**契约阶段**。这份文档规定"旧字段/状态/语义"到"新对象"的对应关系，
> 前端、后端、数据迁移三方都以此为准。改动即契约变更。

---

## 1. 总原则

1. **行为对齐，不追求结构对齐**。旧系统的表结构是历史演化的产物，新结构按产品建模。
2. **不迁数据**（零用户），但**必须迁语义**：每个旧字段要么有去处，要么有明确理由丢弃。
3. **状态机收敛**：旧系统同一状态散落在 `conversation_threads.current_status` 与
   `conversation_responses.status` 两处；新系统状态只属于 **Turn**。

---

## 2. 对象映射

### 2.1 `conversation_threads`（24 列）→ Thread（10 字段）

| 旧列 | 新字段 | 处置 |
|---|---|---|
| `conversation_thread_id` | `id` | 改名 |
| `workspace_id` | `workspace_id` | 保留 |
| `title` | `title` | 保留（可为 null） |
| `is_pinned` | `pinned` | 改名 |
| `archived_at` | `archived_at` | 保留 |
| `share_token` / `is_shared` / `share_permissions` / `shared_at` | `share { token, permissions, shared_at }` | **四列合一**；未分享为 null |
| `bot_id` | `bot_id` | 保留 |
| `llm_model` / `subagents_allowed` / `reasoning_effort` / `fast_mode` | `settings { ... }` | **四列合一** |
| `last_seen_run_seq` | `last_seen_seq` | 改名（游标语义改为 seq） |
| `current_status` | **删除** | 状态移到 Turn；线程级"在跑"用 `active_turn_id` 表达 |
| `thread_index` | **删除** | 排序用 `updated_at` / `pinned` |
| `msg_type` | **删除** | 旧的多租户/消息类型标记，新模型用 `source` 枚举区分（web/bot/automation） |
| `external_id` / `platform` | **删除**（v1） | 外部渠道去重键，等接微信/AG-UI 时以 `source_ref` 加回 |
| `latest_checkpoint_id` | **删除** | 不再有图状态快照，历史即 items |
| — | `runtime`（新增） | dsalpha 只有一个运行时（LangGraph）；新模型每个线程可选 dsh / claude-code / codex / grok-build（见 `agent-runtime.md`） |
| `metadata` | **删除** | jsonb 万能字段，禁止带入新模型（要什么加什么列） |
| `created_at` / `updated_at` | 保留 | |

### 2.2 `conversation_responses`（run）→ Turn

| 旧 | 新 | 说明 |
|---|---|---|
| `conversation_response_id` | `turn.id` | 一个 run = 一个 turn（1:1） |
| — | `turn.runtime_session_id`（新增） | harness 侧会话 id，用于 resume 与排障 |
| `conversation_thread_id` | `turn.thread_id` | |
| `turn_index` | `turn.index` | |
| `status` | `turn.status` | 见 §3 状态映射 |
| `attempt_no` / `retry_of_run_id` | `retry_of` | 只保留"重试哪个 turn"，不再有 attempt 计数 |
| `request_key` | `Idempotency-Key` 头 | 幂等键从列变协议头 |
| `errors` / `warnings` | `turn.error` | 只保留一条错误文本；warnings 丢弃（前端未使用） |
| `interrupt_reason` | `approval_request` item | 中断原因成为 item 内容 |
| `execution_time` | `turn.finished_at - turn.started_at` | 计算值，不存 |
| `in_flight_credits` / `billing_*` / `usage_settled_at` | **删除（v1）** | 计费是独立领域，等接 billing 时单独建模 |
| `replay_facts` | **删除** | 新模型没有"回放事实"概念 |
| `cancel_requested_at` | **删除** | 用 turn 状态 + 事件时间戳表达 |
| `run_seq` | `seq`（事件序号） | 挪到事件层 |

### 2.3 `conversation_queries` → Item(`user_message`)

旧的"用户输入单独一张表"取消，用户消息就是一条 item。

### 2.4 `workspaces`（29 列）→ Workspace（8 字段）

| 旧列 | 新字段 | 处置 |
|---|---|---|
| `workspace_id` / `user_id` | `id` / `owner_id` | 改名 |
| `name` / `description` | `name`（+ `description`） | 保留 |
| `sandbox_id` / `computer_id` | **删除** | 沙箱句柄由 `sandbox_ref` 单独维护；computer 层见 §4 |
| `status` | `status` | 收敛为 `idle/starting/ready/stopped/error` |
| `config` / `mcp_config_version` | `policy` + `settings` | jsonb 万能字段拆成有类型的结构 |
| `is_pinned` / `sort_order` | `pinned` | 丢掉 `sort_order`（用 pinned + updated_at） |
| `resource_tier` / `is_always_on` / `platform_secret_version` | **删除（v1）** | 与 computer 层绑定，见 §4 |
| `previous_dir_names` / `layout_origin` / `files_epoch` / `files_scan_mark` / `files_restore_*` / `dir_name` | **删除** | 为"工作区移动/改名/备份恢复"服务；v1 不做 move |
| `artifacts` | 独立表 | 制品本来就是独立资源 |
| `created_at` / `updated_at` / `last_activity_at` | 保留 | |

### 2.5 `computers`（38 列）→ **v1 暂不建模**

产品确实需要"租用云桌面"，但 v1 只做"一个工作区一个沙箱"，不引入机器层。
触发重新建模的条件写在这里：**要在一台机器上开多个工作区**，或**用户自带 SSH 机器**。

---

## 3. 状态映射

旧值（`conversation_responses.status`）：

| 旧 | 新 TurnStatus | 说明 |
|---|---|---|
| `in_progress` | `running` | 改名 |
| `completed` | `completed` | |
| `interrupted` | `interrupted` | 等审批/用户输入 |
| `cancelled` | `cancelled` | |
| `error` | `failed` | 改名（error 是名词，failed 是状态） |

非法迁移由数据库 CHECK + 应用层 CAS 双重保证；**不再依赖触发器**（旧系统靠
`conversation_responses_lifecycle_guard`，新系统把它变成 CHECK 约束，更容易测试）。

---

## 4. 错误契约

旧系统 714 处抛出、17 种状态码。新契约保留 9 个（见 `api-v1.md` §1）：

| 旧 | 新 | 处置 |
|---|---|---|
| 400 / 422 | 400 / 422 | 保留，**422 只用于业务语义错**（不再混用 FastAPI 的校验 422） |
| 401 / 403 / 404 | 保留 | |
| **409**（旧系统 108 处、语义极杂） | 409 | **拆成 `detail.code`**：`turn_in_progress` / `already_exists` / `approval_pending` / `workspace_not_ready` |
| 410 | 410 | 只用于游标过期与分享过期 |
| 413 / 415 | 413 / 415 | 保留（上传与二进制） |
| 429 | 429 | 新增 `Retry-After` |
| 501 / 503 / 504 | 503 | 合并：能力不支持与上游超时都归 503（`detail.code` 区分 `unsupported` / `upstream_timeout`） |
| 499 / 507 | **删除** | 客户端断开不需要暴露；磁盘不足归 503 `disk_full` |

**兼容要求**：`detail` 保持"字符串或对象"，因为前端历史上两种都处理过。

---

## 5. 鉴权映射

| 旧 | 新 | 说明 |
|---|---|---|
| Supabase JWT（233 路由） | Bearer JWT | 校验方式不变（JWKS/RS256），时长与 leeway 按 ADR 0004 |
| `get_principal` + scopes（126 路由） | **沿用 scope 概念**，但 scope 名重新定义（见下） | |
| PAT `la_pat_` / `lac1.` / `lfs1.` | **删除** | CLI 不做；livefs 若恢复再用独立 token |
| 内部服务令牌（`X-Dispatch: background`） | 保留，改为 `X-Service-Token` + HMAC 时间戳 | 防止重放 |
| mount token / relay JWT | 保留（沙箱通道） | 格式随 livefs/egress 实现确定 |

新 scope 集合（初版）：

```
threads:read  threads:write  workspaces:read  workspaces:write
artifacts:read artifacts:write  mcp:admin  billing:read
```

---

## 6. ID 与游标

| 旧 | 新 |
|---|---|
| UUIDv4（随机） | **UUIDv7**（按时间有序，索引友好） |
| 事件游标 `run:<run_id>#<entry_id>`（Redis Stream entry id） | `run:<run_id>#<seq>`（**自增整数**，不再依赖 Redis） |
| `last_seen_run_seq` | `last_seen_seq` |

---

## 7. 明确丢弃的能力（附理由）

| 能力 | 旧位置 | 丢弃理由 |
|---|---|---|
| LangGraph checkpoint / 回放投影 | 6 张表 + `services/history/` | 事件日志即真相，回放=查 items（ADR 0003/0008） |
| mux v2 三层恢复 | `thread_stream_mux_v2.py` | item id 让"乱序/重连"变成幂等 upsert |
| 子代理 v1 流双写 | `subagent:stream:{thread}:{task_id}` | 子代理即线程，只有一条流 |
| `replay_facts` | `conversation_responses` | 同一个概念的旧实现 |
| CLI 相关（`lac1.`、`computer_cli_calls`、`CliCallRecorder`） | 多处 | CLI 不做 |
| 工作区移动 / 备份恢复 | `workspace_moves`、`files_*` | 依赖机器层，v1 不做 |
| 触发器式生命周期守卫 | `*_lifecycle_guard` | 改为 CHECK + 应用层 CAS（可测） |

---

## 8. 前端改造清单（按改动量排序）

1. **事件消费改造**（最大）：`item_id` upsert、`item_delta` 追加、`turn_completed` 收尾。
2. **历史加载**：从 4 条路径（replay / turns / watch / mux）收敛成 1 条（`GET /v1/threads/{id}`）。
3. **取消/重试**：路径与语义变化（interrupt / retry_of）。
4. **子代理 UI**：从 `/tasks/*` 改为"独立线程 + 同一事件流按 thread_id 分流"。
5. **审批 UI**：`approval_request` item + `/answer` 接口。
6. **认证**：去掉 PAT / CLI 流程。
7. **错误处理**：按 `detail.code` 分支（409 的四种语义）。

---

## 9. 未决问题

1. **子代理的 UI 归属**：作为独立线程在侧栏出现，还是嵌套在父 turn 里？影响 `Thread.parent_thread_id` 的展示方式。
2. **历史分页**：`GET /v1/threads/{id}` 一次返回多少 turn？超长线程需要分页策略（按 turn 游标）。
3. **多租户 scope**：`workspaces:read` 是否需要按 workspace 粒度授权（现在是用户级）。
4. **计费**：`usage` 挂在 turn 上，但计费需要"预留-结算"两阶段（旧系统在 `conversation_responses` 上），v1 是否先只记录不结算。
