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

- [ ] 行情中心：`/market-data/*` 细接口（14 条已实现，前端要 25+ 形状）；WS 已落地为 `/ws/v1/market-data/{market}`（**不是**旧的 `/aggregates/{market}`），由 `features.market_ws` 门禁，见 `docs/design/market-streaming.md`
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
| **WS** | 仅行情 `/ws/v1/market-data/*` | `/ws/v1/market-data/{market}`（首帧 snapshot + tick，`features.market_ws` 门禁；未启用 503，前端轮询兜底） | 已实现，见 `docs/design/market-streaming.md` |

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

---

# 6. 依赖关系

## 6.1 前置：形状契约机制（P0.0）

```
fixture 测试（contract/fixtures + shape_contract.rs）
   └─ 阻塞所有"后端改形状"的条目（P0.3 / P0.4 / P2.x / P3.x）
      理由：没有可执行的契约，形状改完三个月又漂
```

## 6.2 依赖图

```text
P0.0 fixtures ──┬─→ P0.3 features ──┬─→ P1 对话页可用
                ├─→ P0.4 models ────┘
                ├─→ P0.2 /api/auth 别名
                └─→ P2.x 各模块形状

P0.1 鉴权模式（独立，只影响登录）

P1 对话页
  ├─ FE：projectFrame/projectHistory/transport/messages   ← 已在进行（web-adapter）
  ├─ BE：GET /turns、POST /cancel、错误体补 message        ← 可并行
  └─ 验收依赖 P0.3 + P0.4（模型/功能开关就位）

P2 列表
  ├─ P2.1 workspaces ──→ P3.1 文件面板
  ├─ P2.2 threads
  ├─ P2.3 computers
  ├─ P2.4 rooms/dm ──→ P2.5 四处小流式（复用 P1 的 projectFrame）
  └─ 验收依赖 P1（对话页壳能跑起来才知道列表对不对）

P3 面板/设置
  ├─ P3.1 文件面板 ← P2.1
  ├─ P3.2 记忆/备忘录（依赖 P2.1 工作区）
  ├─ P3.3 制品面板 ← P1（聊天里要能渲染卡片）
  └─ P3.4 插件/MCP/技能设置（依赖 P0.4 模型/密钥页）

P4 垂直
  ├─ 行情中心 ← P2.1 P2.2（导航与线程）+ 新增 market-data 形状 + 唯一需要的 WS
  └─ news/calendar/insights：缺模块，直接 flag 关（无依赖）
```

## 6.3 可以并行的组合（按文件作用域隔离）

| 并行组 | 允许同时动 | 冲突点 |
|---|---|---|
| **A（现在）** | telemetry（`conversation.rs`/`runs.rs`/`ops/`）· web-adapter（`apps/web/**`） | 无 |
| **B** | P0.0+P0.2+P0.3+P0.4+P1-BE 合成**一个** BE agent | `routes/mod.rs`、`error/mod.rs` 是热点，**同一时刻只能一个 BE agent 注册路由** |
| **C** | P2.1 / P2.2 / P2.3 / P2.4 可拆成 2 个 BE agent（不同 route 文件）| 同一模块只能一个；`routes/mod.rs` 若需新增模块则串行 |
| **D** | FE 侧（P2.5 / P3 页面适配）**一次一个** agent | `apps/web/src` 全共享，并行必冲突 |

## 6.4 关键路径

```
P0.0 → P0.3/P0.4 → P1（FE 已完成，等 BE 收口）→ P2 → P3 → P4
```

**最短"可见成果"路径**：P0.0 + P0.2 + P0.3 + P0.4 + P1-BE（约 3 天，一个 agent）
→ 前端能登录、选模型、跑通一轮对话。

**最长的支线**：P4 行情中心（含 WS，是唯一需要新增传输协议的地方），可以一直挂着 flag 关。

## 6.5 派单建议

```
第 1 单（现在）：BE-P0P1  —— fixtures + /api/auth 别名 + features/models 形状
                              + 错误体 message + /turns + /cancel
第 2 单（FE，等 web-adapter 合并）：P2.5 四处小流式 + P0 FE 侧 features 消费
第 3 单：P2.1+P2.2（workspaces + threads 形状）
第 4 单：P2.3+P2.4（computers + rooms/dm）
第 5 单：P3 面板（按页面，一次一个）
第 6 单：P4（或标记为 v1.1）
```

---

# 7. BE-P0P1 交付记录（`feat/be-compat-p0p1`）

只记后端已经落地的事；前端那半仍然待做。

| 项 | 状态 | 位置 / 备注 |
|---|---|---|
| P0.0 形状契约 | ✅ | `contract/fixtures/*.json`（手写自前端 TS）+ `apps/server/tests/shape_contract.rs`；"响应 keys ⊇ required keys"，缺字段红 |
| P0.2 `/api/auth/models` | ✅ | `routes/auth_aliases.rs`；`model_tier: 0`（本部署没有平台分级，不拿 `users.plan_tier` 冒充），`byok_providers`/`oauth_providers` 空 |
| P0.2 `/api/auth/invitations/redeem` | ⚠️ 501 | 本部署没有邀请码体系（原以为有 `/api/v1` 对应物，实际没有）；501 + `message` 比伪造"邀请码无效"诚实 |
| P0.2 `/api/auth/connected-apps/revoke-all` | ✅ | 原以为有 `/api/v1` 对应物，实际没有；新增 `service::revoke_all` 并同时注册 `/api/v1/connected-apps/revoke-all`，两个路径同一个 handler |
| P0.3 features | ✅ | 每条对象含 `key/label/description/tradeoffs/enabled/gate/min_tier/user_override`；`gate` 恒 `none`、`min_tier` 恒 `null`；orders / insights / news / calendar / claude_code(_runtime) `enabled:false` |
| P0.4 models | ✅（诚实子集） | `models` 分组 + `model_metadata`（provider/display_name/tier + 真实 available/locked）+ `system_defaults` + 由 `models.json` 生成的 `provider_catalog`/`key_candidates`（issue #241）；`compaction_profiles`/`search_providers` 空；旧扁平数组移到 `catalog`。清单见 `docs/contracts/model-catalog.md` §3 |
| P1 错误体 `message` | ✅ | `ApiError::detail_json()` 每个变体都返回对象且带 `message`（字符串变体也包一层）；`error/mod.rs` 单测穷尽 match |
| P1 `GET /threads/{id}/turns` | ✅ | items 按 `turn_id` 分组（复用 `derive_turns`）；`turn_index` 取服务端 turn.index；`edit_checkpoint_id`/`regenerate_checkpoint_id` 诚实给 `null`（没有 checkpoint 机制） |
| P1 `POST /threads/{id}/cancel` | ✅ | 有 running run → 触发 `Cancels::cancel_run` 并 200 `cancelled:true`；没有 → 200 `{cancelled:false, state:"no_active_run"}`（幂等，不 404）；指定了别的 run → `another_run_active` |
| P0.0 附带：列表别名 | ✅ | threads 响应加 `threads`（行加 `thread_id`）；workspaces 响应加 `workspaces`（行加 `workspace_id`/`is_home`）；旧 `items` 保留 |

**还没做（P2+ 的形状，fixture 的 `optional` 段已经记下来）**：

- threads 列表：`total`（需要 count 查询）、`offset` 分页、`is_pinned`/`latest_run_id`/`latest_run_seq`/`bot_id`/`fast_mode`/`archived_at`；线程详情的扁平形状（现在顶层补了 3 个必需键，`thread` 包装仍在）。
- workspaces：`config`/`resource_tier`/`dir_name`/`computer_id`/`previous_dir_names`/`root_dir` 等。
- computers / rooms / dm / memory / artifacts / plugins / mcp / skills 的形状（P2.3/P2.4/P3）。
- `models` 的 `compaction_profiles` / `search_providers` / `gateway_index`（需要真实的 compaction 与网关目录，不能编）；`provider_catalog` / `key_candidates` 已由 `models.json` 生成（issue #241）。用户 BYOK key 参与模型解析（`available` 联动、`/users/me/api-keys` 的 dsalpha 形状）仍未接。
- `/threads/{id}/retry`、`/summarize`、`/offload`、`/commands`、`/watch`、`tasks/*`（前端先隐藏或走 FE 适配）。

---

# 7. 前端适配分支（`0bfca49`）暴露的后端缺口

> 来自 `feat/web-adapter` 的实现报告。都是**加字段/加参数**，不改协议语义。
> 拟放在 **P1.5**（be-compat-p0p1 之后）一批做。

## 必须补的后端字段（按影响排序）

| # | 缺口 | 影响 | 修法 | 落点 |
|---|---|---|---|---|
| 1 | `ItemDelta` 不带 `kind` | 前端只能靠流上记住的 `item_started` 猜"思考 vs 正文"；乱序/重连后猜错 | `Notification::ItemDelta` 加 `kind: String`（additive）| `roostbot-protocol` + wire |
| 2 | `ApprovalRequest` 不带 `action`（工具名） | 前端只能从中文 `reason` 反解工具名，且判据要改 | `ItemKind::ApprovalRequest` 加 `action` | protocol + projection + wire |
| 3 | `InboxSpliced` 不带 `text` | steer 的乐观行显示不出内容 | `Notification::InboxSpliced` 加 `text`（引擎事件里已有）| wire |
| 4 | `turn_completed` 无 token 汇总 | 前端 `run_end` 映射不了 → 丢 token 统计与"停止"收敛 | `Notification::TurnCompleted` 已有 `usage`；补 `token_totals` 或让前端读 `usage`（**先确认前端缺哪个字段**）| wire / FE |
| 5 | `GET /runs/{id}` 不返回 `turn_id` | 取消要先多一次 GET 找最新 turn（有竞态）| `RunView` 加 `turn_id` | routes/threads.rs |
| 6 | `GET /threads/{id}` 的分页是 `seq`，前端用 `before_turn` | 翻旧页不生效（静默）| 支持 `before_turn=N`（turn_index → 起始 seq），或至少 400 | routes + store |

## 前端还没做（已实现部分是投影与传输）

- [ ] **虚拟化 / 长列表**（对应 `web-frontend-performance.md` 的 DOM 上限）
- [ ] **揭示策略**（typing/reveal 目前是"到达即显示"，dsalpha 的 0.45s 滞后没有照抄——需确认是否要动画）
- [ ] **steer 乐观行与作答链路**（依赖后端缺口 3；审批作答 `POST /approvals/{id}/answer` 尚未接）
- [x] **retry**：`POST /threads/{id}/retry` 按 202 + `Content-Location` 接上 events 订阅；`retry` / `turn_completed.recovery` 帧经 `projectFrame` 投影成前端 `retry` 事件（ADR 0023）
- [ ] **`finish` 分支**（`processStreamEvent` 里暂无分支，等渲染层接）
- [x] **过期断言测试**：`api.test.ts`（`/messages/replay`）与 `api.stop.test.ts`（`/cancel` → `turns/{id}/interrupt`、202+events 两段式取流）已按新端点改
- [x] **vitest 基线**：`vitest.config.ts` 双 project 已补，全量 `pnpm test` 全绿，见 `docs/test-baseline.md`

## 一个实现洞察（值得记住）

帧 id 是 `run:<uuid>#<seq>`，但前端的 `appendTextChunk` 用 `order` 判断"后一块更新"，
**字符串序会把 `#10` 排在 `#9` 之前**（字典序 `"...#10" < "...#9"`），第 10 个 chunk 起不再合并。
适配层因此把 `_eventId` 归一成**数字 seq**，游标原文另存 `_cursor`，重连走 `?after=<seq>`。

> 任何"用事件 id 排序"的地方，都要先确认 id 的**数值语义**，不能用字符串比较。

---

# 8. P1.5 交付记录（`feat/p15-protocol`）

上面 6 个缺口全部**加字段/加参数**，不动协议语义；旧帧（缺字段）仍可读，
新帧对旧客户端是"多一个不认识的键"（忽略即可）。

| # | 缺口 | 状态 | 线上字段 / 语义 | 落点 |
|---|---|---|---|---|
| 1 | `ItemDelta` 不带 `kind` | ✅ | `item_delta.kind`：item 类型名（`agent_message` / `reasoning`），与 `ItemKind::type_name()` 同源；缺省空串 = 未知 | `roostbot-protocol` 的 `Notification::ItemDelta`；`roostbot-wire` 的 `WireMapper`（`open_text` 记住类型名）|
| 2 | `ApprovalRequest` 不带 `action` | ✅ | `action`：**工具名**（`AgentEvent::ApprovalRequested.action` 原值），不是中文 `reason`；非工具审批（打断）空串；旧帧空串 | `ItemKind::ApprovalRequest`；wire 的请求/作答两帧共用同一份原件（`open_approvals` 存 reason+action+payload）|
| 3 | `InboxSpliced` 不带 `text` | ✅ | `inbox_spliced.text`：steer 的正文；回合边界的 `queued` 取走是空串（正文由新回合自己的 user item 落）；旧帧空串 | `Notification::InboxSpliced`；wire 原样转发引擎事件的 `text` |
| 4 | `turn_completed` 无 token 汇总 | ✅ | `token_totals: {input_tokens, output_tokens}`，**从 `usage` 派生**（不新增计数）；`usage` 保持完整形状（含缓存读/写）；未知时字段不出现 | `Notification::TurnCompleted` + `TokenTotals::from_usage`；wire 在 `RunFinished` 填 |
| 5 | `GET /runs/{id}` 不返回 `turn_id` | ✅ | `turn_id`：`runs.turn_id` 列（迁移 `0019`）原样透出；准入后、`TurnStarted` 落库前是 `null`（**不需要**从 items 反查）| `routes/threads.rs` 的 `run_view`；`roostbot-db::repo::runs::Run` 补读到这一列；client `RunView.turn_id` |
| 6 | 分页只认 `seq`，前端用 `before_turn` | ✅ | `GET /threads/{id}?before_turn=N&limit=K`：`turn_index < N` 的**最后 K 条**（升序）。实现：`turn_index`（1 起、按回合首条 item 的 seq）= 存储层 `turn_start_seqs`（PG 一条 `group by turn_id` + `min(seq)`）→ 第 N 个回合的首 seq 作 `before` 上界 → 走现有 `load_page` | `routes/threads.rs`（`HistoryQuery.before_turn` / `turn_anchor`）；`ThreadStore::turn_start_seqs`（内存 + PG）；`ItemRepo::turn_start_seqs` |

`before_turn` 的边界（都有测试）：

- 与 `before` **或** `after` 同时给 → **400 `cursor_conflict`**（以前被静默忽略，前端翻旧页"成功但没动"）；
- 第 1 个回合之前 / `before_turn=0` / 超出末回合 → **200 空页**（拿不到锚点时不猜"整条线程都算之前"）；
- 线程不存在仍然是 404（空页不等于"线程可以不存在"）。

**前端跟进（下一批）**：

- `projectFrame` 的 `item_delta` 分支改读 `frame.kind`（不再依赖 `FrameHint`；hint 留作旧帧兜底）；
- `approvalInterrupt` 用 `item.action` 判卡片分支，删掉从中文 `reason` 反解的 `toolNameFromReason`；
- `inbox_spliced` 的 `steering_delivered.messages[]` 用 `frame.text` 填（现在发的是空投递）；
- `projectFrame` 的 `turn_completed` 分支把 `token_totals`/`usage` 一起投影成 `run_end`（前端 `run_end` 只读 `token_totals`）；
- 翻旧页带 `before_turn`（`GET /threads/{id}`），冲突时按 `detail.code = cursor_conflict` 处理。

> **口径提醒**：dsalpha 的 `run_end.token_totals` 是**线程累计**；我们给的是**本回合**
> `usage` 的同源值（`turn_completed` 一直是回合级）。适配层要么按回合求和，
> 要么保持读 `usage`——两种都行，但不能把"回合量"直接当"线程量"显示。

