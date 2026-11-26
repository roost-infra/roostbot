# 插件 / 市场 / 页面插件 / 内容台 / 计费转发（批次 12b）

> 范围：16 条路由（plugins 10、marketplace 1、page-plugins 2、content-desk 2、billing 1）。
> 迁移 [`0018_plugins.sql`](../../crates/roostbot-db/migrations/0018_plugins.sql)。
> 行为以本文为准；批次 9a 的 `docs/contracts/integrations.md` §7 把这些列为"本批不做"，
> 本批按 12b 的范围落地，其余（微信 / OAuth / 连接应用 / 日历）仍属于兄弟批次。

---

## 1. 插件清单（manifest）严格 schema

```jsonc
{
  "name": "market-brief",              // 必填，^[a-z0-9-]{1,64}$（与库里的 check 同一份）
  "version": "1.2.0",                  // 必填，1–64 位字母/数字/.+-
  "description": "每日行情简报",        // 可选，≤ 2000 字符
  "tools": [{                          // 必填；单插件 ≤ 32 条，工具名不得重复
    "name": "fetch_quote",             // 必填，1–64 位小写字母/数字/_/-
    "description": "读一条行情",        // 必填，≤ 2000 字符
    "parameters": {"type": "object"}   // 必填，JSON Schema 对象；有 type 就必须是 object
  }],
  "commands": ["daily-brief"],         // 可选，≤ 64 条，[a-z0-9-]{1,64}，不得重复
  "permissions": ["fs:read"]           // 可选，≤ 32 条，[a-z0-9:_-]{1,64}，不得重复
}
```

校验顺序（`roostbot_store::PluginManifest::parse_bytes`）：

1. **字节数** ≤ 256 KiB（超限直接 400，不先解析 JSON）；
2. 必须是**合法 JSON 对象**；
3. **未知字段一律拒绝**（`premissions` 这种拼写错误不能被静默忽略）；
4. `name` → `version` → `description` → `tools[]` → `commands[]` → `permissions[]`。

所有写路径（`POST /plugins`、`POST /plugins/upload`、`POST /plugins/{name}/update`、
`.../update/upload`）都**先全量校验再落库**：不存在"落了一半"的插件
（与 `routes/mcp.rs` 的 import 同一做法）。

失败一律 **400 `invalid_manifest`**，`detail` 是对象并给**字段路径**：

```jsonc
{"detail": {"code": "invalid_manifest", "field": "tools[2].name", "reason": "…"}}
```

---

## 2. 插件（10 条）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/plugins` | 列表（`?limit=`，默认 50 / 上限 200） |
| `POST` | `/api/v1/plugins` | 请求体**就是清单**，201 + `Content-Location` |
| `GET` | `/api/v1/plugins/{name}` | 单个 |
| `DELETE` | `/api/v1/plugins/{name}` | 卸载，204 |
| `PATCH` | `/api/v1/plugins/{name}/enabled` | `{"enabled": bool}` |
| `GET` | `/api/v1/plugins/{name}/export` | 导出**可直接再导入的清单**（附件下载） |
| `POST` | `/api/v1/plugins/{name}/update` | 换清单（名字必须与路径一致） |
| `POST` | `/api/v1/plugins/{name}/update/upload` | 同上，走 base64 信封 |
| `POST` | `/api/v1/plugins/upload` | base64 信封安装，201 |
| `POST` | `/api/v1/plugins/{name}/sse-upgrades` | 升级流：**v1 未实现 → 501** |

列表与单个的形状：

```jsonc
// GET /api/v1/plugins
{"plugins": [ /* PluginView */ ], "next_cursor": null}

// PluginView
{
  "name": "market-brief",
  "version": "1.2.0",
  "description": "每日行情简报",
  "enabled": true,
  "requires_approval": false,          // 清单声明了高危权限 → true
  "tools": [{
    "name": "fetch_quote",
    "description": "读一条行情",
    "parameters": {"type": "object"},
    "tool_name": "plugin__market-brief__fetch_quote"   // 注入工具面后的名字
  }],
  "commands": [],
  "permissions": ["fs:read"],
  "installed_at": "…", "updated_at": "…"
}
```

- 插件是**用户级**：路径里没有工作区段；`plugins.workspace_id` 列预留（v1 恒 `null`）。
- 同一用户同名 → 409 `plugin_exists`；单用户上限 64（软上限）→ 409 `too_many_plugins`。
- `PATCH …/enabled` 缺 `enabled` → 400 `invalid_enabled`。
- `update` 的清单 `name` 与路径不一致 → 400 `name_mismatch`（先判 404 再判 mismatch）。
- `export` 的响应体**就是** `PluginManifest::to_value()`，因此"导出 → 再导入"
  是结构性的 round-trip（有契约测试），响应头带
  `Content-Disposition: attachment; filename="<name>-<version>.json"`。

### 2.1 上传信封（v1 不做 multipart）

```jsonc
POST /api/v1/plugins/upload
{"filename": "market-brief.json", "content_base64": "eyJuYW1lIjoi…"}
```

- `filename` 必填（≤ 255 字符）；`content_base64` 必填，标准 base64，**填充可省略**；
- 解码后 ≤ **2 MiB** → 超限 **413 `upload_too_large`**（`limit_bytes`）；
- 信封/编码问题 → 400 `invalid_upload`（`field` = `filename` 或 `content_base64`）；
- 内容本身仍走 §1 的清单校验（超 256 KiB → 400 `invalid_manifest`）。
- 为了给 base64 留出空间，这两条路由的请求体上限是 4 MiB
  （`router::PLUGIN_UPLOAD_BODY_LIMIT`）。

### 2.2 升级流（`sse-upgrades`）

v1 **没有升级流水线**，所以先确认插件存在（否则 404），再回：

```jsonc
501 {"detail": {"code": "upgrade_stream_unsupported", "name": "market-brief", "hint": "…"}}
```

**不伪造进度事件**：如果回 200 + 一条 SSE 流，前端会以为升级在跑。

---

## 3. 工具面：插件工具什么时候出现

**唯一转换点**是 `roostbot_api::plugin_tools`：

1. `enabled = false` 的插件**整条跳过**——工具不注册，模型看不到、也调不到
   （不是"调了再拒绝"）；
2. 启用的插件按 `plugin__<插件名>__<工具名>` 注册（两个插件可以同名工具，不互相覆盖）；
3. 清单的 `permissions` 出现**高危权限**之一 → 该插件的**所有**工具
   `Tool::requires_approval() == true`，`ApprovalGate` 在 `before_tool` 里
   与守卫前缀**取或**后决定是否问用户：

   高危集合（`HIGH_RISK_PERMISSIONS`）：`exec`、`shell`、`fs:write`、`fs:delete`、
   `net:outbound`、`secrets:read`。

4. v1 **没有插件执行管线**（真正执行要在用户沙箱里，属批次 10/11 的能力）：
   工具被调用时回 `ToolError::Refused` 并说明原因，**不伪造执行结果**。
   先注册、再诚实拒绝，是为了让"启停 + 审批"这条链路在 v1 就能被验证。

---

## 4. 市场（1 条）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/marketplace` | 读静态清单（`ROOSTBOT_MARKETPLACE_FILE`，默认 `marketplace.json`） |

```jsonc
{"plugins": [ /* 文件里的条目，原样透传 */ ], "source": "static"}
```

- **文件不存在 → 200 + 空列表**：这是"目录为空"，不是"未配置"
  （与批次 12a 的 503 `integration_unconfigured` 语义不同）；
- 文件坏了（非 JSON / 形状不对 / 条目不是对象）→ **500 `marketplace_invalid`**：
  回空列表会把"运维贴错文件"伪装成"目录为空"；
- 接受裸数组 `[…]` 或 `{"plugins": […]}` 两种写法。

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

## 7. 计费（1 条，只转发）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/billing/roost` | 转发 `{ROOSTBOT_CONSOLE_BASE_URL}/api/v1/billing/roost` |

- 未配置 → **503 `console_unconfigured`**（不回空账单、不回 0）；
- 配了 → 把上游的**状态码与响应体原样**返回（上游 4xx/5xx 也是原样：
  那是上游对这次查询的回答，不是本服务的故障）；
- 上游不可达 / 超时（10 s）→ 502 `console_unavailable`；
- 透传的头只有 `Content-Type` 与 `Retry-After`；`Authorization` 原样带给 console
  （console 由运维配置，同一信任域），本服务**不存储**任何计费凭据；
- **不建计费表**、不缓存、不算账（计费本体在 `roost-console`）。

---

## 8. 存储（迁移 0018）

```
plugins(id, user_id, workspace_id?, name, version, description?, manifest jsonb,
        enabled, installed_at, updated_at)   unique (user_id, name)
page_plugins(id, user_id, plugin_id, enabled, config jsonb, created_at, updated_at)
        unique (user_id, plugin_id)
content_desk_state(user_id pk, payload jsonb, created_at, updated_at)
```

- `Stores` 只加**一个字段**（`plugins: Arc<dyn PluginStore>`）：三张表同属
  "插件 / 内容台"控制面，一个 trait 覆盖，避免每个批次都往 `Stores` 加字段；
- 名字格式、唯一性、单行语义都写在数据库里（`check` / `unique` / 主键），
  handler 的查重只是为了让报错更具体；
- 内存实现（无数据库模式 / 契约测试）与 Postgres 实现逐条对齐语义。

---

## 9. 明确不做 / 已知取舍

- **插件执行**：v1 只做控制面 + 工具面声明；真正执行要沙箱（批次 10/11）。
  因此插件工具的调用一律诚实拒绝，而不是在控制面进程里跑用户代码。
- **升级流水线**：`sse-upgrades` 501；升级 = `update` 换清单。
- **multipart 上传**：v1 只收 JSON + base64（≤ 2 MiB）。
- **市场写操作 / 远端商店**：只读本地静态清单，也不做缓存。
- **内容台生成**：需要模型流水线与发布通道，v1 只持久化 state。
- **计费本体**：属 `roost-console`，本服务只转发。
