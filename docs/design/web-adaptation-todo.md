# 前端适配 TODO（按数据流，不按页面）

> 基于逐文件读 `apps/web/src`（hooks / session / utils/api）与我们的
> `contract/implemented-routes.json`。每项标注 **谁做**（FE=前端适配层 / BE=后端）。
> 已在做：`feat/web-adapter`（对话页协议投影）。本表其余项尚未开始。

## 0. 对话页的四条数据流

| 流 | 前端现有实现 | 我们有的 | 处理 |
|---|---|---|---|
| **历史** | `GET /threads/{id}/messages/replay?limit&before_turn`（SSE） | `GET /threads/{id}`（items，SQL 分页） | FE：`projectHistory()` 合成事件序列 |
| **实时** | `GET /threads/{id}/messages/stream` 或 `/stream?contract=v2`（多路复用，游标 `run:<run_id>#<entry>`） | `GET /threads/{id}/events?run_id=&after=`（SSE，id 同格式） | FE：`/stream` 的两个入口都指向 `/events`，游标格式天然一致 |
| **发送** | `POST /threads/{id}/messages`（响应即 SSE） | 202 + `Content-Location: /runs/{id}` | FE：202 后订阅 `/events?run_id=` |
| **控制面** | `status` `cancel` `retry` `watch` `tasks/*` `commands` `summarize` `offload` | 只有 `status` `turns/{id}/interrupt` `approvals` `inbox` | 见下表：部分 BE 别名，部分 FE 隐藏 |

## 1. 端点对照（对话页）

| 前端调用 | 我们 | 处理 | 谁 | 估 |
|---|---|---|---|---|
| `GET /threads/{id}/messages/replay` | `GET /threads/{id}` | FE 用 items 合成事件 | FE | 3d |
| `POST /threads/{id}/messages`（SSE） | 202 + `/events` | FE 串两步 | FE | 1d |
| `GET /threads/{id}/messages/stream` | `/events` | FE 改路径 + 帧投影 | FE | 0.5d |
| `GET /threads/{id}/stream?contract=v2` | `/events` | 同上（游标格式已对齐 `run:<id>#<seq>`）| FE | 1d |
| `GET /threads/{id}/status` | ✅ 有 | 形状对齐（见 §3）| FE | 0.5d |
| `GET /threads/{id}/turns` | ❌ | BE 加只读路由（由 items 派生）| BE | 0.5d |
| `POST /threads/{id}/cancel` | `POST /turns/{turn_id}/interrupt` | BE 加 `/cancel` 别名（内部找 running turn）| BE | 0.5d |
| `POST /threads/{id}/retry` | ❌ | FE：用最后一条 user 消息重新 POST；`retry` 路由可选 | FE | 0.5d |
| `GET /threads/{id}/watch` | ❌（无 report-back） | FE：常量返回空事件（不连）| FE | 0.5d |
| `POST /threads/{id}/summarize` `/offload` | 有自动压缩，无手动入口 | FE：隐藏按钮（或后续加手动 compact）| FE | 0.2d |
| `POST /threads/{id}/commands` `/commands/{id}` | skills 的 `command` 字段 | 先隐藏；P3 再接 | FE | — |
| `GET/POST /threads/{id}/tasks/*` | 子代理接口形状不同 | 先隐藏子代理面板 | FE | — |
| `POST /threads/{id}/turns/{id}/interrupt` | ✅ 有 | 直接可用 | — | 0 |
| `GET /threads/{id}/approvals` | ✅ 有 | 形状对齐 | FE | 0.5d |
| `GET /threads/{id}/inbox` + DELETE | ✅ 有 | 形状对齐 | FE | 0.2d |
| `GET /threads/dispatches/liveness` | ✅ 有 | 形状对齐 | FE | 0.2d |

## 2. 页面级 TODO

### P0 启动（不做完界面出不来）

- [ ] **鉴权模式**：`VITE_SUPABASE_*` 留空 → 前端 OSS/本地模式（无 token）；
      生产接 Supabase 兼容 JWT（我们 JWKS + `aud=authenticated`）— **FE 配置 + BE 不新增**
- [ ] **`/api/auth/*` 三个别名**：`models` / `invitations/redeem` / `connected-apps/revoke-all` — **BE**
- [ ] **features**：`GET /v1/features` 形状对齐 + 关掉 orders/claude-code/insights/news — **BE + FE**
- [ ] **模型选择**：`/v1/models` `/v1/providers/*` 形状对齐 — **BE**

### P1 对话页（`feat/web-adapter` 正在做）

- [x] `projectFrame` / `projectHistory` / `transport` / `messages`
- [ ] `/turns` 只读路由（P1 里 BE 补）
- [ ] `/cancel` 别名（BE 补）
- [ ] 错误契约：每个 detail 都带 `message`（见 §3）
- [ ] SSE 重连：`Last-Event-ID` 原样回传（帧 id 格式已一致）

### P2 左栏与列表

- [ ] `GET /workspaces` 形状：`items`→`workspaces`、`id`→`workspace_id`、补 `is_home`/`dir_name`/`computer_id` — **BE**
- [ ] `GET /threads` 列表形状：补 `latest_run_id`/`latest_run_seq`/`is_pinned`/`bot_id`/`fast_mode` — **BE**
- [ ] `GET /computers` 形状：补 `arch`/`disk`/`disk_free_bytes`/`distro`/`desktop_*`（运行时数据）— **BE + FE**
- [ ] `GET /rooms` `GET /dm/*` 形状：补 `bulletin`/`host_bot_id`/`latest_seq`/`max_bots`/`pending_messages` — **BE**
- [ ] Rooms / DM / Dashboard 的 4 处小流式 → 统一走 `/events` 投影 — **FE**

### P3 面板与设置

- [ ] 文件面板：`GET /workspaces/{id}/files` 形状（列表/树/预览 URL）
- [ ] 记忆 / 备忘录：`/memory/*` `/memo/*` 形状（`entries/key/tier`）
- [ ] 制品面板：`/artifacts/*`（11 个 View 逐个核）
- [ ] 插件/MCP/技能设置页：`/plugins` `/mcp/*` `/skills/*`（含 vault blueprints）
- [ ] 键盘/斜杠命令：`/commands` 先隐藏

### P4 垂直（先 flag 关掉）

- [ ] 行情中心：`/market-data/*` 细接口（14 条已实现，前端要 25+ 形状）+ `/ws/v1/market-data/aggregates`（我们**没有 WS**）
- [ ] news / calendar / insights：缺模块，flag 关

## 3. 契约差异（小但会到处踩）

| 项 | 前端期望 | 我们 | 修法 |
|---|---|---|---|
| **错误体** | `{detail: {message, type?, link?}}` | `{detail: {code, …}}`，部分没有 `message` | BE：每个 detail 必带 `message`（保留 code）|
| **429** | 读 `Retry-After` | ✅ 已带 | — |
| **分页** | `offset` / `limit` | `after` / `before` 游标 | FE 适配参数；BE 可选支持 `offset` |
| **ID 命名** | `workspace_id` / `thread_id` … | `id` | BE rename（见 compat matrix）|
| **时间** | ISO 字符串 | ✅ ISO | — |
| **409 code** | `turn_in_progress` / `model_immutable` | ✅ 同名 | — |
| **WS** | 仅行情 `/ws/v1/market-data/*` | 无 WS | P4：要么加 WS，要么前端轮询 |

## 4. 状态映射（事件 → 前端状态）

| 前端状态字段 | 来源 |
|---|---|
| `contentSegments[].text` | `item_started/delta/completed(agent_message)` |
| `reasoningProcesses` | `reasoning_signal` + `reasoning_content` |
| `toolCallProcesses` | `tool_calls` + `tool_call_chunks`(合成) + `tool_call_result` |
| `interrupts[]` | `interrupt`（来自 `approval_request` item）|
| `tokenUsage` / `contextWindow` | `finish`（我们 `turn_completed.usage`）|
| `subagentTasks` | `SubAgentResult`（P2 再接）|
| 历史边界 | `Summary` item → 合成一条 `message_chunk`（"更早对话的摘要"）|

## 5. 验收（每阶段）

```
P0：能登录进入、模型选择器有选项、左栏能列出工作区与线程
P1：发消息→逐字显示→工具卡片→审批→断线续传→刷新重建历史
P2：工作区/线程/房间/电脑列表不再 undefined
P3：文件/记忆/制品/插件页能用
P4：行情中心（或 flag 关掉）
```
