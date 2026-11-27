# 分享链接与轻量集成（批次 9a）

> 范围：**不需要外部账号**的那部分批次 9 集成。微信 / 插件 / OAuth / connected-apps /
> 日历 / marketplace / page-plugins / content-desk / 计费 / claude-code / computers /
> `ws/v1/*` **本批不做**（需要三方账号、容器或属于 `roost-console`）。
>
> 契约形状以本文为准；逐条路由的实现状态见 `contract/v1-scope.md` 与
> `contract/implemented-routes.json`（后者由 `--dump-routes` 生成）。

---

## 1. 分享链接（share_links）

### 1.1 数据模型

`crates/roostbot-db/migrations/0014_share_links.sql`：

```sql
share_links (
    code         text primary key,       -- 分享码（8 位 base32，40 bit 随机源）
    workspace_id uuid not null references workspaces (id) on delete cascade,
    thread_id    uuid references threads (id) on delete cascade,  -- 分享某个对话时非空
    created_by   text not null,
    title        text,
    permissions  text not null default 'read' check (permissions = 'read'),
    shared_at    timestamptz not null default now(),
    revoked_at   timestamptz,           -- 非空 = 已撤销
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now()
)
```

分享码**复用批次 4** 的 `roostbot-api::artifacts::share`（`generate_share_code` /
`is_share_code`）：字符集去掉 `0/O/1/I`，无取模偏置，从序号猜不到别人的码。
这批只决定"什么时候生成"，不重新发明编码。

### 1.2 管理面（需 Bearer，只能动自己的工作区）

| 方法 | 路径 | 说明 |
|---|---|---|
| `POST` | `/api/v1/workspaces/{workspace_id}/share-links` | 建链接，201 + `Content-Location` |
| `GET` | `/api/v1/workspaces/{workspace_id}/share-links` | 列链接（含已撤销） |
| `PATCH` | `/api/v1/workspaces/{workspace_id}/share-links/{code}` | 改标题 / 撤销 / 恢复 |
| `GET` | `/api/v1/share-links/{code}` | 单条查询 |

```jsonc
// 管理面响应（内部 id 可以出现：请求方是工作区属主）
{
  "code": "AB12CD34",
  "url": "/api/v1/public/shared/AB12CD34",
  "workspace_id": "01a2…",
  "thread_id": "01a2…",           // workspace 级分享为 null
  "title": "对比 AAPL 与 MSFT",
  "permissions": ["read"],
  "shared_at": "2026-11-27T00:00:00.000+08:00",
  "revoked": false,
  "revoked_at": null,
  "created_at": "…",
  "updated_at": "…"
}
```

`POST` 请求体：`{"thread_id"?: string, "title"?: string, "permissions"?: ["read"]}`。
`permissions` 只接受 `["read"]`（写权限没有写入路径）；传了 `thread_id` 就必须是
自己工作区里的线程。`PATCH` 请求体：`{"title"?: string, "revoked"?: bool}`
（`title: ""` = 清空；`revoked: true` = 撤销，`false` = 恢复）。

### 1.3 撤销语义

**撤销 = 一条 `update … set revoked_at = now()`**。公开访问每次都读库判定
（`ShareLink::is_active`），所以撤销后的**下一次请求就是 404**，不依赖任何缓存过期；
公开响应另带 `Cache-Control: no-store`，中间层也不会拿旧内容服务。

`revoked` 的链接仍留在列表里（前端要展示"已撤销"）。

---

## 2. 匿名公开面（`/api/v1/public/shared/{share_token}`）

**匿名可读、写操作永不开放。** 全部路由：

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/public/shared/{share_token}` | 分享内容（对话 / 标题 / 权限） |
| `GET` | `…/files` | 列工作区文件（`?dir=`，相对工作区根） |
| `GET` | `…/files/read?path=` | 读文本文件（非 UTF-8 → 400） |
| `GET` | `…/files/download?path=` | 以附件下载原始字节 |
| `POST` | `…/files/resolve` | 解析路径（只读：文件还是目录、多大） |
| `GET` | `…/files/serve/{path:path}` | 内联直链（按扩展名给 content-type；支持多级路径，`..`/绝对路径一律 404） |
| `GET` | `…/replay` | 把分享的回合按顺序回放成 SSE |

写方法（PUT/DELETE/PATCH）不在路由表里，一律 **405**；管理面没有 Bearer 一律 **401**。

### 2.1 响应形状（**不含内部 id**）

```jsonc
{
  "share_code": "AB12CD34",
  "title": "对比 AAPL 与 MSFT",
  "workspace": { "name": "研究" },     // 只有名字，没有 id
  "permissions": ["read"],
  "shared_at": "…",
  "thread": {                          // workspace 级分享为 null
    "title": "对比 AAPL 与 MSFT",
    "model": "deepseek-chat",
    "updated_at": "…",
    "turns": [
      {
        "index": 1,                    // 回合用序号定位，不用 turn_id
        "status": "completed",
        "items": [
          { "type": "user_message", "status": "completed", "text": "帮我对比一下" },
          { "type": "agent_message", "status": "completed", "text": "AAPL 的估值更高。" }
        ]
      }
    ]
  }
}
```

**去掉的字段**：`thread_id` / `workspace_id` / `user_id` / item id / turn id /
`created_by` / tool `call_id`。`approval_request` 整条不展示（它带工作区路径与待决动作）。
文件面用**相对路径**定位，不用任何 id。

### 2.2 限流（v1 占位）

`/api/v1/public/*` 走 `crate::ratelimit`：**进程内固定窗口计数器**，每 IP 每分钟
`ROOSTBOT_PUBLIC_RATE_LIMIT`（默认 60）次，超限 429 + `Retry-After`。

- 多副本不共享、重启清零；真实部署应在网关按 IP 限流，这里是"单实例不被打穿"的兜底；
- 客户端 IP 优先用 TCP 对端（`ConnectInfo`，不可伪造），拿不到时回退
  `X-Forwarded-For` 首跳，两者都没有归入 `unknown` 桶；
- 同一中间件顺手加 `Cache-Control: no-store`（见 §1.3），新增公开接口自动获得两条保护。

---

## 3. features（能力开关）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/features` | `{"features": {"<key>": bool}}` |
| `PUT` | `/api/v1/features/{key}` | `{"enabled": bool}` → `{"key", "enabled"}` |

**v1 是进程内静态清单**：不参与鉴权、不落库，`PUT` 的值重启即失效（真正需要持久化的
开关属于计费 / 灰度批次）。已知键才允许改，未知键 400（不凭空创建开关）。

已实现的键：`artifacts`、`artifacts.share`、`mcp`、`approvals`、`byok`、
`share_links`、`public_share`、`subagents`、`providers`。
明确不做的键（值为 `false`）：`billing`、`calendar`、`claude_code`、`computers`、
`connected_apps`、`content_desk`、`marketplace`、`oauth`、`page_plugins`、`plugins`、`wechat`。

---

## 4. providers（模型 provider，只读 `models.json`）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/providers/{provider}/models` | 该 provider 的全部可见模型 |
| `GET` | `/api/v1/providers/{provider}/available-models` | 其中当前套餐可用的子集（`available && !locked`） |
| `POST` | `/api/v1/providers/custom/models` | **v1 未实现：501** |

```jsonc
{
  "provider": "deepseek",
  "plan_tier": 0,
  "models": [{
    "key": "deepseek-v4.1-flash", "display_name": "…", "provider": "deepseek",
    "tier": 0, "context_window": 128000, "reasoning_efforts": [],
    "available": false,   // provider 的 api_key_env 没配置
    "locked": false       // 套餐不够
  }]
}
```

- 数据来源就是启动时加载的 `ModelCatalog`（`models.json`），**不建表**；
  `available` / `locked` 与 `GET /v1/models` 同一处规则现算。
- 未知 provider → 404 `{"detail": {"code": "provider_not_found", "provider": "…"}}`。
- **密钥永不出现**：响应只有公开字段，`api_key_env` 与环境变量值都不回显。
- 自定义模型为什么不做：它必须参与模型解析（线程模型校验、适配器构造），
  进程内假条目会让前端"看得见但发不出消息"；持久化位置（写回 `models.json`
  或建表）属于后续批次，所以这里诚实回 501，而不是假装成功。

---

## 5. subagents（引擎子代理）

子代理**就是另一个线程**（ADR 0006：`threads.parent_thread_id` 一列就够），
另有一张**运行登记表**（迁移 0026）只记短名字 `sa-…`、并发槽位、深度与终态。
真实 spawner 的接线见 ADR 0016。

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/subagents` | 列出 `parent_thread_id` 非空的线程（`?parent_thread_id=`、`?limit=`） |
| `GET` | `/api/v1/subagents/{name}` | 查一个子代理 |
| `GET` | `/api/v1/subagents/{name}/turns` | 该子代理的回合与 items |
| `PUT` | `/api/v1/subagents/{name}` | 编辑 `name?/description?/persona?/model?`（`fields` 嵌套或扁平）；`version` 不一致 → `409 version_conflict`。无请求体 / `{enabled:false}` 仍是旧取消语义：已结束 → `200 {status:"finished"}` |
| `DELETE` | `/api/v1/subagents/{name}` | 移除：在跑则 stop-then-delete + 断开关联（不删子线程），`204`；可选 `?version=` |

`version` 用线程的 `updated_at` 充当乐观并发令牌（v1 没有独立版本列）；PUT/DELETE
原样回传读到的值即可。`description` / `persona` 存在 `settings.metadata` 里
（无迁移，不参与模型请求）。

`{name}` 接受两种形状：spawn 返回的短名字（`sa-xxxxxxxx`）或子代理**线程 id**
（批次 9a 的旧形状）。

```jsonc
{
  "subagents": [{
    "name": "<子代理线程 id>",
    "thread_id": "…",
    "parent_thread_id": "…",
    "title": "子代理：查估值",
    "model": "echo",
    "updated_at": "…"
  }],
  "next_cursor": null
}
```

`PUT` 的回答：

```jsonc
{ "name": "sa-1a2b3c4d", "thread_id": "…", "status": "cancelled", "run_id": "…" }
// 已结束（幂等）：{ "status": "finished", "run_id": null }
// 在跑但取消 flag 不在本进程：409 {"detail":{"code":"subagent_busy"}}
```

`DELETE` 只清 `threads.parent_thread_id` 并删登记行：GET 列表里不再出现，但
`GET /threads/{子线程 id}` 仍然 200（历史是事实）。

- 归属过滤在存储层（`ThreadStore::list_children` 带 `user_id`）：跨用户列子代理等于
  泄露别人的对话，所以不能靠 handler 事后筛；
- 不是子代理 / 不是自己的 → 404 `subagent_not_found`（不区分"格式错"与"不存在"）。

---

## 6. keys（BYOK provider 列表）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/keys` | 当前用户 BYOK 的 provider 列表 |
| `POST` | `/api/v1/keys/test` | 保存前用一次轻量推理调用验证 key（dsalpha `TestResult` 形状） |

```jsonc
{
  "providers": ["anthropic", "openai"],   // 扁平，供选择器 includes 判断
  "keys": [{"provider": "anthropic", "fingerprint": "sha256:…", "created_at": "…"}]
}
```

**复用 `user_api_keys` 表与 `UserStore::list_api_keys`**（批次 2），不新建表；
只回显 provider / 指纹 / 创建时间，明文与密文都不出网（与
`GET /api/v1/users/me/api-keys` 同一份数据、同一套安全底线）。

> `POST /keys/test` 的 `api_key` 只用于这一次上游请求：不落库、不进日志、
> 上游回显的 key 会被 `[REDACTED]`；失败用 `code` 区分
> `invalid_key` / `provider_unreachable` / `provider_error`，provider 未配置 → `503`。

---

## 7. 本批明确不做

`wechat`、`plugins`、`oauth`、`connected-apps`、`calendar`、`marketplace`、
`page-plugins`、`content-desk`、`billing`、`claude-code`、`computers`、`ws/v1/*`：
它们需要三方账号、容器（claude-code / computers）或属于 `roost-console`（计费）。
`features` 里以 `false` 列出，前端据此隐藏入口。
