# 连接应用（connected apps）：Composio 上游与能力开关

> 决定（issue #37）：`features.connected_apps` **不再硬编码 `false`**。默认值由
> 这台部署有没有配 `ROOSTBOT_CONNECTED_APPS_BASE_URL` 算出：
>
> ```text
> enabled = PUT 覆盖 ?? (connected_apps.base_url.is_some())
> ```
>
> 没配上游 → `false`（前端给诚实的"未配置上游"空态）；配了 → `true`
> （`/apps` 的「托管应用」分区可用）。`PUT /api/v1/features/connected_apps`
> 的进程内覆盖仍然双向优先，方便调试时在未配置的部署上先打开入口。

实现位置：

| 位置 | 职责 |
|---|---|
| `crates/roostbot-api/src/routes/features.rs` | `default_enabled()` 按配置算默认值；`features()` 先应用覆盖再与能力位取与 |
| `crates/roostbot-api/src/integrations/connected_apps.rs` | 上游调用、凭据存取、账号生命周期 |
| `crates/roostbot-api/src/routes/connected_apps.rs` | 5 条 HTTP 路由（只解包请求体） |
| `apps/web/src/pages/Apps/AppsList.tsx` | 开关关闭时渲染 `FeatureOff` + 指向上游变量的文案 |

**它不是 `Capability`。** `market` / `news` / `research` / `brokerages` 用的是能力位
硬门禁：上游没配时用户覆盖也打不开。`connected_apps` 的配置只决定**默认值**，
覆盖仍然优先——所以"打开入口"与"上游真的可用"是两件事：没配上游时强行打开，
页面仍会从 `GET /connected-apps` 拿到 503，不会假装成功。

---

## 1. 部署配置

全部来自环境变量，启动时一次性读取（`crates/roostbot-core/src/settings.rs`）。

| 变量 | 必填 | 说明 |
|---|---|---|
| `ROOSTBOT_CONNECTED_APPS_BASE_URL` | 是 | Composio 风格上游的根地址（如 `https://backend.composio.dev/api/v3`）。必须是 `http(s)://` 绝对地址；尾部 `/` 会被去掉。**空字符串等于没配**（compose 常用空值占位）。 |
| `ROOSTBOT_CONNECTED_APPS_CLIENT_ID` | 否 | 作为 `X-Client-Id` 发给上游，不是凭据，可以出现在请求头 / 日志。 |
| `ROOSTBOT_CONNECTED_APPS_SECRET` | 否 | **部署级** project key。作为 `Authorization: Bearer` 发给上游，永不回显、不落日志。 |

只有 `BASE_URL` 是开关的判定依据。没有它 → 5 条 `/api/v1/connected-apps/*` 路由
一律 `503 integration_unconfigured`；前端也因此默认隐藏这一分区。

## 2. 两条 key 路径

同一个上游 key 有两种来源，解析顺序是**用户 key 优先，部署 key 兜底**
（`integrations/connected_apps.rs::active_key`）：

| 路径 | 谁配置 | 存在哪里 | 前端表现 |
|---|---|---|---|
| 部署级 secret | 运维 / 部署 | 进程环境（`ROOSTBOT_CONNECTED_APPS_SECRET`） | 列表顶部显示「正在使用部署配置的 Composio Key」；`using_deployment_key: true` |
| 用户 PUT key | 用户在 `/apps` 填 | `integration_accounts` 行（密文 + 指纹），`PUT /api/v1/connected-apps/key` | 只回显"已配置"，永不回显 key；可以「更换 Key」 |

- `GET /api/v1/connected-apps` 的 `configured` 表示"**当前用户**有没有可用 key"
  （用户自己的或部署的）；`BASE_URL` 在但两把 key 都没有时回
  `{"configured": false, "apps": [], "error": null}`，是诚实空目录，不是假成功；
  连接 / 断开 / 撤销仍会 503。
- 用户 key 的存取走 `SecretBox`（`state.secrets`）；密文永远不会进响应。
- `PUT /key` / `DELETE /key` / `POST /revoke-all` 的响应形状与 `GET` 相同，
  前端一次刷新即可。

## 3. 行为矩阵

| `BASE_URL` | 可用 key | 无覆盖时 `features.connected_apps` | `GET /connected-apps` | `/apps`「托管应用」 |
|---|---|---|---|---|
| 未配置 | — | `false` | `503 integration_unconfigured` | `FeatureOff`："当前部署未配置 Composio 上游（ROOSTBOT_CONNECTED_APPS_BASE_URL）" |
| 已配置 | 都没有 | `true` | `200`，`configured: false` | 显示粘贴 project key 的表单 |
| 已配置 | 部署级 `_SECRET` | `true` | `200`，`configured: true`，`using_deployment_key: true` | 应用目录 |
| 已配置 | 用户 PUT key | `true` | `200`，`configured: true`，用户 key 优先 | 应用目录 +「更换 Key」 |

覆盖（`PUT /api/v1/features/connected_apps`，值是进程内存、重启即失效）：

| 覆盖 | 结果 |
|---|---|
| `{"enabled": false}` | `enabled: false`，即使上游已配置（隐藏入口，路由本身仍可用） |
| `{"enabled": true}` | `enabled: true`，即使上游未配置（调试用；页面会显示请求错误，**不会**把 503 变成成功） |
| 无覆盖 | 回到上表，由 `BASE_URL` 决定 |

`user_override` 字段始终如实回显写过的值，与 `enabled` 区分"用户想要什么"和
"这台部署给不给"。

## 4. 前端

`apps/web/src/pages/Apps/AppsList.tsx` 是 `/apps`「托管应用」分区的 body：

- `useFeatureEnabled('connected_apps')` 为 `false` 时，直接渲染共享的
  `FeatureOff`，不发起任何 `/connected-apps` 请求（`useConnectedApps` 的
  `enabled` 也来自同一个 flag）。文案 zh/en 都点名
  `ROOSTBOT_CONNECTED_APPS_BASE_URL`，让运维知道该配什么。
- 为 `true` 时是原来的流程：没有 key → 填 key 表单；有 key → 搜索、连接、
  断开账号、刷新。
- 开关只影响这个分区；同页的「连接器（MCP servers）」分区不受影响。

## 5. 路由清单（已实现）

`/api/v1/connected-apps/*` 共 5 条，另有 2 条 `revoke-all` 别名：

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/connected-apps` | 应用目录 + 本地账号状态；未配置上游 503 |
| `POST` | `/api/v1/connected-apps/{slug}/connect` | 取上游授权 URL；上游成功才落本地 `pending` 行 |
| `DELETE` | `/api/v1/connected-apps/accounts/{id}` | 断开一个账号（本地为准） |
| `PUT` | `/api/v1/connected-apps/key` | 保存用户 project key（密文） |
| `DELETE` | `/api/v1/connected-apps/key` | 清除用户 key，回落到部署 key |
| `POST` | `/api/auth/connected-apps/revoke-all`、`/api/v1/connected-apps/revoke-all`（别名） | 幂等撤销全部账号 |

上游调用统一经 `integrations::call`：10s 超时、幂等 GET 重试一次、429 按
`Retry-After` 进退避窗口；凭据只以 `Authorization: Bearer` 发出。

## 5.1 桥接到沙箱 HTTP MCP（issue #286）

连接成功（OAuth 链接已返回且上游给了 `account_id`）后，服务把 Composio 的
MCP 端点注册成一条**用户级** `mcp_servers` 行：

```text
name=composio, scope=user, transport=http, placement=sandbox
new_workspaces=true, enabled=true, discovery_uses_secrets=true
header_refs=[x-api-key] 或 [Authorization]
```

- 端点来源：上游 connect 响应的 `mcp_url` / `mcp.url` / `tool_router.url`，
  其次是部署配置 `ROOSTBOT_CONNECTED_APPS_MCP_URL`，都没有时登记
  `base_url/mcp` 占位（**不触发发现**，避免把 key 发给未声明的端点）。
- 直接模式：vault secret `x-api-key` = project key（用户 key 优先，部署 key 兜底）。
  沙箱里的 MCP client 用 `${vault:x-api-key}` 调 Composio。
- 托管模式：上游额外返回 `managed_mcp_url` + `connector_token` 时，vault secret
  `Authorization` = `Bearer <proxy token>`；project key 留在控制面/部署，不落沙箱。
- 控制面只做一次 `tools/list` 发现并写 `mcp_tool_snapshots`，**不装配 host-side
  callTool**；`placement=sandbox` 让工具调用发生在沙箱。
- 用户级 `POST /api/v1/mcp/servers/composio/discover` 可在 OAuth 完成后重拉工具。
- 断连最后一个账号：删除 `composio` 行与两个 connector vault secret，工具立即
  从 overlay / 工具面消失；还有账号时按上游当前状态重新发现。
- 响应里的 connector 视图只有 `server/transport/placement/secret_refs/tools`，
  没有 key 或 token 明文。

## 6. 测试

- `crates/roostbot-api/src/routes/features.rs::connected_apps_defaults_to_whether_the_upstream_is_configured`
  —— 未配 `false`、配了 `true`、覆盖可强制开 / 关、`user_override` 如实回显。
- `apps/web/src/pages/Apps/__tests__/Apps.test.tsx`
  —— 开关关闭时显示带变量名的空态且不渲染目录；开关打开时原有流程不变。
- `apps/server/tests/integrations.rs`
  —— 未配置 503、上游 stub 上的完整账号生命周期、用户 key 往返。

## 7. 何时重估

- 需要跨进程 / 重启持久化的开关时：把 `OVERRIDES` 换成表（响应形状不变），
  `default_enabled` 的判定仍然成立。
- 需要"部署级开、用户级也开"的灰度模型时：才值得引入 `gate` / `min_tier`，
  当前明确不编造。
- 上游契约改动（app 目录 / 授权 URL 形状）时，以 `apps/web/src/pages/Apps/api.ts`
  与 `contract/api-contract.json` 为准，先改契约再改实现。
