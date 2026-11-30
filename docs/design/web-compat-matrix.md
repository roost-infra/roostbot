# 前端复用：模块 × 形状差异

> 数据来源：`apps/web/src/**` 的 `api.<m><Type>(<path>)` 调用、`src/**` 的 interface 定义、
> `crates/roostbot-api/src/routes/*.rs` 的响应结构。**静态对照**（serde rename 未解析），
> 最终以真实响应为准；本表用于估工作量，不作为验收依据。

## 结论（三句话）

1. **路径基本对齐，数据结构没有对齐**——`contract/api-contract.json` 只记录了 method/path/sites，从不含响应 schema。
2. 差异是**系统性的、有规律的**：实体主键命名（`id` → `workspace_id` / `thread_id` / …）、
   列表包装键（`items` → `workspaces` / `rooms` / …）、以及每模块缺 3–10 个字段。
3. **每个 REST 页面都需要一个纯函数适配器**（≈50–150 行/模块），另有少数字段要后端补。

## 三类差异（例子）

| 类型 | 前端 | 我们 | 覆盖方式 |
|---|---|---|---|
| **主键命名** | `workspace_id` / `thread_id` / `computer_id` | `id` | 适配器 rename（**最多**的一类）|
| **列表包装** | `{workspaces: []}` / `{rooms: []}` | `{items: []}` | 适配器包一层 |
| **缺字段** | `is_home`、`dir_name`、`computer_id`、`arch`、`disk`、`max_plugins`、`bulletin`、`max_bots` | 无 | 优先后端补；补不了的前端置空 + 隐藏对应 UI |

## 逐模块

| 模块 | 判定 | 前端类型 | 我们 | 主要缺口（举例）| 适配估时 |
|---|---|---|---|---|---|
| `workspaces` | 🟡 适配 | `Workspace` / `WorkspacesResponse` | `WorkspaceView`（11 字段）| 包装 `items→workspaces`、`id→workspace_id`、`is_home`、`dir_name`、`computer_id`、`config`、`resource_tier` | 0.5 天 + 后端补 3 字段 |
| `threads` | 🟡 适配 | `Thread` / `ThreadsResponse` | 未找到统一 View | `latest_run_id`、`latest_run_seq`、`is_pinned`、`bot_id`、`fast_mode`、`archived_at` | 1 天（列表 + 详情两处）|
| `plugins` | 🟢 接近 | `PluginInfo` / `PluginListResponse` | `PluginView`（12 字段；P2 加 `content_hash`：整包规范化 sha256，0062 前旧行为空串 `""`，前端无对应字段）| `homepage`、`icon_url`、`repository`、`source_type`、`max_plugins` / `remaining_slots` | 0.5 天 |
| `mcp` | 🟡 适配 | `CatalogServer` / vault 类型 | 6 个 View（28 字段）| `binding_preset`（我们叫 `binding`）、`config_version`、`discovered_at`、`disabled_workspace_ids`、blueprints 形状 | 1 天 |
| `skills` | 🟡 适配 | `SkillInfo` / `SkillLimits` | 字段分散在 store/protocol | `command`、`confirmed`、`deletable`、`editable`、limits（`max_files` 等）、`disabled_scope` | 1 天 |
| `bots` | 🟢 接近 | `BotInfo` / `BotListResponse` | `BotView`（含 15+ 字段）| `connector_tools`、`max_bots` | 0.5 天 |
| `rooms` | 🟡 适配 | `RoomInfo` / `RoomListResponse` | `RoomView`（12 字段）| `bulletin`、`host_bot_id`、`latest_seq`、`max_bots`、`preview`、`round_*` | 1 天 |
| `dm` | 🟡 适配 | `GuestInvite*` | `ContactView` / `InviteView` | `pending_messages`、`failed_messages`、`thread_id` | 0.5 天 |
| `computers` | 🟡 适配 | `Computer`（67 字段）| `{computers: []}`（字段未在 routes 内）| `arch`、`disk`、`disk_free_bytes`、`distro`、`desktop_*`、`config`、`claude_code_blocked` | 1.5 天 + 后端补运行时字段 |
| `automations` | 🟢 接近 | 页面内联 | `items` + `automation_id` | 主要是包装键与 `next_run_at` 之类 | 0.5 天 |
| `artifacts` | 🟢 接近 | 页面内联（多）| 11 个 View（48 字段）| 需逐个端点核（`comment` / `grant` / `left_out` 齐）| 1 天 |
| `memory` | 🟡 适配 | `MemoryListResponse` / `MemoryReadResponse` | `{entries?}` 未统一 | `entries`、`key`、`tier`、`encoding`、`modified_at` | 0.5 天 |
| `users` | 🟡 适配 | `TradingPermission` 等 | `{level, keys, provider}` | `agreed_at`、`agreement_version` | 0.5 天 |
| `features` | 🟢 对齐 | `{features}` | `{features}` | — | 0 |
| `orders` | ❌ 缺口 | 多个 | **无** | 券商不做 → 用 feature flag 关掉 | 0 |
| `insights` / `news` / `calendar` | ❌ 缺口 | 多个 | 部分缺失 | 用 feature flag 关掉或补 | 1–3 天 |
| `claude-code` | ❌ 缺口 | 多个 | 契约里有 13 条未做 | 先关掉 | 0 |

## 工作量汇总

| 块 | 内容 | 估 |
|---|---|---|
| 对话页协议适配 | SSE 投影 + 历史投影 + 3 个端点 | **2 周** |
| REST 适配器 | 上面 13 个模块，每个 0.5–1.5 天 | **2–3 周** |
| 后端补字段 | workspace（dir_name/computer_id/is_home）、computer（arch/disk/desktop）、room（bulletin/host）、plugin（homepage/icon）、skill（limits）| **1 周** |
| feature flag 收口 | orders / insights / news / claude-code 关掉 | **0.5 天** |
| 其他 4 处流式 | Dashboard feed / Rooms / DM / SharedChat | **1 周** |

**合计 ≈ 7–8 周**（一个人），且第 1 项完成后产品就能"对话可用"。

## 下一步

1. **先做对话页**（它占价值的一半，且是唯一需要重写状态投影的）。
2. REST 适配器按页面推进：每完成一个页面，就在 `lib/roostbot/adapt/<module>.ts` 加一个纯函数 + 3 条单测。
3. 拿不准的模块（computers / artifacts）用**真实响应**对照，而不是继续静态读代码。
