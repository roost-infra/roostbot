# 插件 / 市场 / 页面插件 / 内容台 / 计费转发（批次 12b + 12c）

> 范围：16 条路由（plugins 10、marketplace 1、page-plugins 2、content-desk 2、billing 1）。
> 迁移 [`0018_plugins.sql`](../../crates/roostbot-db/migrations/0018_plugins.sql) +
> [`0023_plugin_provenance.sql`](../../crates/roostbot-db/migrations/0023_plugin_provenance.sql)。
> 行为以本文为准；ADR [`0016`](../adr/0016-plugin-fan-out.md) 记录"插件是分发包装"的决策。
> 其余 12b 路由（微信 / OAuth / 连接应用 / 日历）仍属于兄弟批次。

---

## 1. 插件包格式（zip / tar.gz）

```text
plugin.json              必填
mcp.json                 可选，{"mcpServers": {name: {type, command, args, env} | {type, url, headers}}}
skills/<name>/SKILL.md   可选，可多个（一个目录一个技能）
README.md                可选
```

`plugin.json`（**宽容 schema**：未知顶层字段容忍并原样保留）：

```jsonc
{
  "name": "market-brief",     // 必填，^[a-z0-9-]{1,64}$
  "version": "1.2.0",         // 必填，1–64 位字母/数字/.+-
  "description": "每日行情简报", // 可选，≤ 2000 字符
  "author": "…",              // 可选
  "license": "MIT",           // 可选
  "keywords": ["行情"]         // 可选，字符串数组
}
```

校验顺序：归档可读 → 定位唯一的 `plugin.json`（`subdir` 先选子树）→ 清单必填字段。
失败一律 **422**，`detail` 是对象：

```jsonc
{"detail": {"code": "invalid_plugin_manifest", "field": "name", "reason": "必填"}}
{"detail": {"code": "invalid_archive", "reason": "zip 打不开: …"}}
{"detail": {"code": "multiple_plugins", "candidates": [".", "plugins/two"],
            "hint": "用 subdir 选中其中一个插件目录再上传"}}
```

- 包 ≤ **8 MiB**（`MAX_PACKAGE_BYTES`）→ 超限 **413 `upload_too_large`**；
- 解包总量 ≤ 64 MiB、文件数 ≤ 2000（防 zip bomb）；路径逃逸（`..`）直接 422；
- 没建模的顶层条目（LICENSE / 扩展目录）报 `info` 诊断，不阻断安装；
- 技能内容约定：`SKILL.md` 是正文，同目录其它文本文件按路径排序后用
  `<!-- file: <相对路径> -->` 分隔拼进同一条 `content`；二进制文件跳过并记 warning。

---

## 2. Fan-out（核心）

插件**不是第四层配置**。装好之后：

| 包里的东西 | 落到哪 | provenance |
|---|---|---|
| `skills/<name>/` | `skills` 表一行（用户级） | `skills.source_plugin = <插件名>` |
| `mcpServers.<key>` | `mcp_servers` 表一行（用户 home 工作区） | `mcp_servers.source_plugin = <插件名>` |

agent 侧只看见技能与 MCP server：`.agents/skills` 投影读 `skills`，
MCP 消费者读 `mcp_servers`——**没有任何 `plugin__` 工具前缀**。

- 技能名：1–80 字符，只允许字母 / 数字 / `.` `-` `_`（与 `/api/v1/skills` 同一规则）；
- MCP server 名：`^[a-z0-9][a-z0-9_-]{0,63}$`；
- `env` / `headers` 只保存**键名**（`env_refs` / `header_refs`），值绝不落库
  （v1 没有 secret 绑定）；报告里带 `secrets_not_bound` warning；
- 同名技能 / MCP server 已存在（用户自己建的或别的插件占着）→ 该组件 `exists`，
  **不覆盖**；整个插件重复安装 → **409 `plugin_exists`**；
- 组件级失败不拖垮整包：非法技能名 / 单条 MCP 配置坏 → 201 + `invalid` 状态。

---

## 3. 插件（10 条）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/plugins` | 列表（`?limit=`，默认 50 / 上限 200） |
| `POST` | `/api/v1/plugins` | `{source_url}` 远程安装：v1 **501 `source_url_unsupported`** |
| `POST` | `/api/v1/plugins/upload` | **multipart**（`file` + 可选 `subdir`），201 |
| `GET` | `/api/v1/plugins/{name}` | 单个（含组件状态） |
| `DELETE` | `/api/v1/plugins/{name}` | 卸载：删两类 fan-out 行 + 插件行，204 |
| `PATCH` | `/api/v1/plugins/{name}/enabled` | 插件级启停（不删行） |
| `GET` | `/api/v1/plugins/{name}/export` | 重新打成 zip（可再次上传） |
| `POST` | `/api/v1/plugins/{name}/update` | 远程更新：v1 **501 `source_url_unsupported`** |
| `POST` | `/api/v1/plugins/{name}/update/upload` | multipart 替换（先删旧 fan-out） |
| `POST` | `/api/v1/plugins/{name}/sse-upgrades` | **501 `upgrade_stream_unsupported`**（MCP 细节，归 mcpp 批次） |

视图：

```jsonc
// GET /api/v1/plugins
{"plugins": [ /* PluginView */ ], "next_cursor": null}

// PluginView
{
  "name": "market-brief",
  "version": "1.2.0",
  "description": "每日行情简报",
  "author": "Roost", "license": "MIT", "keywords": ["行情"],
  "enabled": true,
  "readme_excerpt": "…",                 // README 前 2000 字符
  "components": [
    {"kind": "skill", "key": "review", "name": "review", "status": "enabled",
     "enabled": true, "source_plugin": "market-brief"},
    {"kind": "mcp", "key": "github", "name": "github", "status": "enabled",
     "enabled": true, "source_plugin": "market-brief"}
  ],
  "installed_at": "…", "updated_at": "…"
}
```

- 插件是**用户级**：路径里没有工作区段；`plugins.workspace_id` 列预留（v1 恒 `null`）。
- 上传 / 更新响应是 `{plugin: PluginView, report: InstallReport}`：

```jsonc
// 201 POST /plugins/upload；200 POST /plugins/{name}/update/upload
{
  "plugin": { /* PluginView */ },
  "report": {
    "components": [
      {"kind": "skill", "key": "review", "name": "review", "status": "created",
       "reason": "", "warnings": []},
      {"kind": "mcp", "key": "Bad_Name", "name": "", "status": "invalid",
       "reason": "MCP server 名必须匹配 …", "warnings": []},
      {"kind": "skill", "key": "taken", "name": "taken", "status": "exists",
       "reason": "同名技能已存在，保持原样", "warnings": []}
    ],
    "diagnostics": [
      {"level": "info", "scope": "plugin", "target": "LICENSE",
       "code": "unmodeled_file", "message": "…"}
    ],
    "servers_created": 0, "skills_created": 1
  }
}
```

- `status` ∈ `created` / `exists` / `updated` / `invalid` / `skipped`；
- `PATCH …/enabled` 缺 `enabled` → 400 `invalid_enabled`；停用后技能**不在**
  `.agents/skills` 投影里、MCP server 不启用，但**行还在**；
- `update/upload` 的包名必须与路径名一致，否则 **409 `name_mismatch`**；
- 上游 `plugin.json` 的未知字段在 export 时原样回写（round-trip）。

---

## 4. 市场（1 条）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/marketplace` | 读**编进二进制**的插件目录（`assets/plugins/<pack>/plugin.json`，issue #34） |

```jsonc
{
  "configured": true,
  "name": "dsalpha plugin packs",
  "description": "…",
  "url": "https://github.com/roost-infra/dsalpha",
  "source": "bundled",
  "vocabulary": {"assets": [], "regions": [], "data": []},
  "entries": [ /* MarketplaceEntry，见 apps/web/src/pages/ChatAgent/utils/api/marketplace.ts */ ]
}
```

- 条目来自 `crates/roostbot-api/src/plugin_catalog.rs` 用 `include_str!` 嵌入的
  9 个 dsalpha 包；`plugin.json` 是唯一事实，分类 / `icon_url` / `source_url`
  是展示层派生（详见 `assets/plugins/README.md`）；
- 前端读 `entries`：旧的 `{"plugins": [], "source": "static"}` 形状**已废弃**；
  `ROOSTBOT_MARKETPLACE_FILE` / `marketplace.json` 不再参与响应；
- 目录坏了（资产不是合法 JSON / 含未知字段）→ **500 `marketplace_invalid`**：
  回空列表会把构建期资产损坏伪装成"目录为空"。

---

## 5. 页面插件（2 条）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/page-plugins` | `{"page_plugins": [ … ]}`（空数组是合法状态） |
| `PATCH` | `/api/v1/page-plugins/{plugin_id}` | upsert：`{"enabled"?: bool, "config"?: object}` |

```jsonc
{"plugin_id": "content-desk", "enabled": true, "config": {}, "created_at": "…", "updated_at": "…"}
```

- `plugin_id` 是**前端静态目录里的标识**（`^[a-z0-9-]{1,64}$`），不是 uuid，
  也不要求先装过同名插件；格式不对 → 400 `invalid_plugin_id`；
- `enabled` 与 `config` 省略 = 不改；两个都省略 → 400 `invalid_page_plugin_patch`；
  `config` 不是对象 → 400 `invalid_config`；新建时默认 `enabled=false`、`config={}`；
- 没有 POST / DELETE：页面插件只能被启停与配置，不需要"凭空创建"入口。

---

## 6. 内容台（2 条）

内容台是**用户自己的 JSON 文档** + 7 个服务端 op（语义对齐 dsalpha
`src/server/app/content_desk.py`）。**没有第二个 AI 入口**：AI 的生成 / 改写 /
发布走主 Chat，内容台不排队、不伪造进度。

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/content-desk/state` | **读或建**（单行 upsert，幂等）→ `{state, revision}` |
| `POST` | `/api/v1/content-desk/ops` | 乐观 `revision` + 7 个 op |

状态：`status ∈ {idea, draft, ready, published}`、`kind ∈ {note, link, quote,
topic, clip}`、默认风格 `style-default`；`revision` 从 0 起，成功写入 +1。

```jsonc
// GET state —— 首次读返回默认文档（存储层建一行），之后重复读幂等
{"state": {"version": 1, "items": [], "metrics": [], "styles": [ … ],
           "activeStyleId": "style-default"},
 "revision": 0}

// POST ops —— {"revision": 0, "ops": [{op, …}]}（也接受单个 op 对象）
200 {"state": { … }, "revision": 1}

// revision 不匹配
409 {"detail": {"code": "revision_conflict", "current": 3}}
// 未知 op
400 {"detail": {"code": "unsupported_op", "op": "generate",
                "known_ops": ["add_item","update_item","delete_item","add_style",
                              "set_active_style","add_metric","delete_metric"]}}
// state 超过 512_000 字节
413 {"detail": {"code": "state_too_large", "limit_bytes": 512000}}
```

- 7 个 op：`add_item` / `update_item` / `delete_item` / `add_style` /
  `set_active_style` / `add_metric` / `delete_metric`；
- `update_item` / `delete_item` 按 id 找不到 → 404 `content_not_found`；
- 畸形请求 → 400 `invalid_ops`（`field: "ops"`）；op 校验发生在任何写入之前。

---

## 7. 计费（1 条，只查 Console）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/billing/roost` | 调用 `{ROOSTBOT_CONSOLE_BASE_URL}/api/auth/validate`（#234 Console validate） |

- 未配置 → **503 `console_unconfigured`**（不回空账单、不回 0）；
- 配了 → 把上游的**状态码与响应体原样**返回（上游 4xx/5xx 也是原样：
  那是上游对这次查询的回答，不是本服务的故障）；
- 上游不可达 / 超时（10 s）→ 502 `console_unavailable`；
- 透传的头只有 `Content-Type` 与 `Retry-After`；`Authorization` 原样带给 Console
  （Console 由运维配置，同一信任域），本服务**不存储**任何计费凭据；
- **不转发同名的 `/api/v1/billing/roost`**：Console 不提供该路径；用户 → 组织
  的 resolve 在 Console 侧完成，未登录 / 无 org 的 401/403 原样透传；
- **不建计费表/订单表**、不缓存、不算账（计费本体在 `roost-console`）。

### 7.1 套餐选择与支付（#235）

前端 `PlanPanel` 的套餐卡片、SKU（`plan_*` / `trial_*` / `credit_*`）与价格保持
与 Console 一致；下单与轮询走部署层的**同源代理**：

| 前端调用 | 去向 |
|---|---|
| `POST /console-api/v1/billing/orders` | nginx → `https://www.roostbots.com/console-api/...` |
| `GET /console-api/v1/billing/orders/{id}` | nginx → Console（轮询到 `fulfilled`） |

- nginx 透传 `Authorization`、`Content-Type` 并保留 Console 的响应头；
- **支付回调由 Console 接收**，roostbot 没有回调端点、没有订单表，也不参与定价；
- 未配置 Console（503 `console_unconfigured`）或未登录 / 无 org（401/403）时，
  `PlanPanel` 的购买按钮为 disabled，不显示可购买状态。

---

## 8. 存储（迁移 0018 + 0023）

```
plugins(id, user_id, workspace_id?, name, version, description?, manifest jsonb,
        mcp_document jsonb?, readme text?, components jsonb, source_ref text?,
        enabled, installed_at, updated_at)   unique (user_id, name)
page_plugins(id, user_id, plugin_id, enabled, config jsonb, created_at, updated_at)
        unique (user_id, plugin_id)
content_desk_state(user_id pk, payload jsonb, created_at, updated_at)

-- 0023
skills(..., source_plugin text?, enabled boolean not null default true)
mcp_servers(..., source_plugin text?)
```

- `skills` / `mcp_servers` 上的部分索引 `(user_id, source_plugin)` /
  `(workspace_id, source_plugin)` 是卸载 / 启停的定位器；
- `Stores` 仍只加**一个字段**（`plugins: Arc<dyn PluginStore>`）；fan-out 直接
  复用既有的 `skills` / `mcp` store；
- 内存实现（无数据库模式 / 契约测试）与 Postgres 实现逐条对齐语义。

---

## 9. 明确不做 / 与 dsalpha 的差距

- **远程来源**：`source_url`（git / archive）与远程更新 501。v1 只收上传包。
- **sse-upgrades**：501；legacy `sse` 条目按原样装成 `sse` server，
  探测 / 升级成 streamable HTTP 属 MCP 细节（mcpp 批次）。
- **secrets / bindings**：包里的 `env` / `headers` 值不落库、不写 vault，
  也没有 `POST /plugins/{name}/bindings`；用户需自行配置 secret 引用。
- **多文件技能归档**：`skills` 表只有一个 `content` 字段，`references/` 等按
  约定拼进正文；dsalpha 的多文件归档 / 对象存储不在 v1。
- **子代理 / 命令组件**：dsalpha 的 `agents/`、slash command 不在本批；
  报告里只会有 `skill` / `mcp` 两种 kind。
- **部分道具**：安装整体不是事务（先占名 → fan-out → 报告；失败回滚已写行），
  与 dsalpha 的取舍一致。
- **市场写操作 / 远端商店**：只读本地静态清单，也不做缓存。
- **内容台生成**：需要模型流水线与发布通道，v1 只持久化 state。
- **计费本体**：属 `roost-console`，本服务只转发。
