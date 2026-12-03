# MCP：工作区级 + 用户级配置，进程跑在用户沙箱里

> 决定（产品口径）：**MCP server 本质跑在用户的沙箱里**；配置分两层：
> **工作区级**（0007，默认）与**用户级**（0027，跨工作区）。
> 控制面不 spawn 任何 MCP 进程，只存配置、转发调用、缓存工具清单。

---

## 1. 三层职责

```text
控制面（本仓库）
  ├─ mcp_servers 表：配置（scope / transport / command / url / secret 引用 / enabled）
  ├─ 工具清单缓存（从沙箱发现来的 name/description/schema）
  └─ 鉴权、配额、审计
        │  runner 协议（ADR 0011）
        ▼
工作区容器（runner）
  ├─ 按配置 spawn MCP 进程（stdio）或连 SSE/HTTP
  ├─ 生命周期：随首次使用启动、空闲回收、崩溃重启
  └─ 把 MCP 的 tools/list 与 tools/call 翻译成 runner 端点
```

**为什么必须是沙箱里**：MCP server 会拿到工作区文件、会执行命令、带着用户的凭据。
放控制面等于把"每个用户的外部进程"塞进同一个进程空间——隔离、配额、崩溃爆炸半径全失控。

### 1.1 装插件 = 在沙箱里落地（ADR 0054）

上面那张图里"按配置 spawn"的那一步，在插件路径上被前置到了**安装时刻**。装一个带
MCP 服务的插件时，安装器在把行写进 `mcp_servers` 之后，**在同一次请求里**把带
`sandbox` 块的 server 逐台落到这个工作区的沙箱里：

```text
POST /api/v1/plugins/bundled/{pack}/install   （或 /plugins/upload 安装）
  1. 校验、解包、写插件行与文件                    控制面
  2. 对每个 server 写 mcp_servers 行               控制面（含 placement / command / url）
  3. 对带 sandbox 块的 server：                    ← 从这里开始全在沙箱里
       sync_source  → install[] → start[] → wait_health → discover（tools/list）
  4. 把发现到的工具快照写回 mcp_tool_snapshots     控制面（只写结果）
```

要点（与上面"控制面只存配置"的口径一致，不矛盾）：

- 控制面**不 spawn**；step 3 的每条命令都通过 `ExecServer`（ADR 0011）打到沙箱，
  pidfile / 日志 / 数据目录全在沙箱里（`.roostbot/plugins/<plugin>/{root,data}`）。
- `placement` 决定这行归谁执行：`host` = 控制面 probe（remote http/sse），
  `sandbox` = 沙箱里连。**stdio 永远是 `sandbox`**，没有别的可能。
- `sandbox` 块是**声明**，写在包清单 `assets/mcp/<pack>.json` 里（schema 见
  `assets/mcp/README.md` §9）。没有 `sandbox` 块的 server 是"声明式"的：安装器
  只写行、不装不放（`a-share` / `yfinance` 这类靠 sidecar 或 uvx/npx 现取的包）。
- **控制面不再为这些条目注册宿主预设**。包清单的 server 只有 `url`（沙箱内回环），
  没有 `url_env` / `default_url`，控制面那条"拨号 host preset"的路根本拿不到地址；
  stdio 那条 sidecar 路也会跳过带 `sandbox` 块的条目（`attach_sidecar_packs_with`）
  ——否则同一个 server 会有两份进程抢同一份状态。
- 安装期**不做 HTTP 探活**：`placement: "sandbox"` 或带 `sandbox` 块的条目在
  `report.probes` 里一律 `skipped`（沙箱里的回环，控制面探等于去问宿主上同端口
  的别的服务），`mcp_handshake_failed` 因此不会发生在这些条目上。
- **幂等**：`.provisioned` 记 `content_hash`；指纹没变且不带 `force` ⇒ 一步不跑，
  原样回放上次那份报告。
- **网络与工具链**：沙箱镜像里只有 python3/uv/node/git/jq/curl/build-essential。
  要 cargo / go 的包必须自己在 `install` 里装（`sh -c` 是唯一办法）。
- **端口不仲裁**：v1 由包作者写死。多台装在同一个沙箱里共用网络命名空间，作者
  必须自己保证不撞车。这是 v1 的已知缺口，见 §8。

对外的两个口子：`POST /api/v1/plugins/{name}/provision`（`{force?: bool}`）显式重跑落地，
`GET /api/v1/plugins` 与 `GET /api/v1/plugins/{name}` 的 `provisioning` 字段读结果
（列表也带，刷新页面不必再点一次才知道装没装上）。

**两个开关，不是一个**：`ROOSTBOT_PLUGIN_SANDBOX_INSTALL=off` 只管本机制；**执行面
本身还得可用**，否则永远是 `sandbox_unavailable`——`local` provider 默认**禁用**
（宿主进程没有隔离），自托管 / 开发机要 `ROOSTBOT_ALLOW_LOCAL_EXEC=1`；docker /
daytona 走各自 provider（`ROOSTBOT_SANDBOX_PROVIDER`，daytona 还要机器起来）。

---

## 2. 数据模型

用户级不新建第二张表：`mcp_servers` 加 `scope` 判别式（迁移 `0027_user_mcp.sql`）。
这样**工作区级既有行为逐字节不变**——旧查询都带 `workspace_id = $1`，而用户级行的
`workspace_id` 是 `NULL`，永远匹配不到。

```sql
create table mcp_servers (
    workspace_id uuid references workspaces (id) on delete cascade,  -- scope=workspace 必填
    scope        text not null default 'workspace'
                 check (scope in ('workspace','user')),
    user_id      text,                    -- scope=user 必填；与 workspace_id 互斥
    name         text not null,           -- 同一作用域内唯一
    transport    text not null check (transport in ('stdio','sse','http')),
    -- stdio：
    command      text,
    args         jsonb not null default '[]'::jsonb,
    env_refs     jsonb not null default '[]'::jsonb,   -- 引用 vault 里的 secret 名，不存值
    -- sse/http：
    url          text,
    header_refs  jsonb not null default '[]'::jsonb,   -- 同样只存引用
    enabled      boolean not null default true,
    -- 只对 scope='user' 有意义：之后新建的工作区是否自动带上它
    new_workspaces boolean not null default false,
    -- 发现结果缓存（tools_synced_at 超过 10 分钟或配置变更即失效，见 §4）
    tools        jsonb not null default '[]'::jsonb,
    tools_synced_at timestamptz,
    -- 0073（#256）：执行放置与发现是否带凭据
    placement text not null default 'host' check (placement in ('host','sandbox')),
    discovery_uses_secrets boolean not null default false,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    constraint mcp_servers_scope_owner check (
        (scope = 'workspace' and workspace_id is not null and user_id is null
            and new_workspaces = false)
        or (scope = 'user' and workspace_id is null and user_id is not null)
    )
);

-- 唯一性：两条部分唯一索引（Postgres 把 NULL 当作互不相等，一条索引管不住两层）。
create unique index mcp_servers_workspace_scope_name
    on mcp_servers (workspace_id, name) where scope = 'workspace';
create unique index mcp_servers_user_scope_name
    on mcp_servers (user_id, name) where scope = 'user';

-- 迁移 0029（T1）：稳定主键 + 工具绑定设置 + 工具快照。
-- 快照独立成表：绑定是"每个工具一条"，需要库层唯一约束；
-- 且"同步过但零工具"与"从未同步"必须可区分（表里有没有行）。
alter table mcp_servers
    add column id uuid not null default gen_random_uuid() primary key,
    add column binding_preset text
        check (binding_preset is null or binding_preset = 'ptc_only'),
    add column tool_binding jsonb not null default '{}'::jsonb
        check (jsonb_typeof(tool_binding) = 'object');

create table mcp_tool_snapshots (
    server_id   uuid not null references mcp_servers (id) on delete cascade,
    tool_name   text not null,
    -- NFKC + trim + casefold（不删分隔符）；唯一键保证一个折叠名只有一条绑定
    folded_name text not null check (folded_name <> ''),
    description text not null default '',
    schema      jsonb not null default '{}'::jsonb,
    binding     text not null default 'ptc'
                check (binding in ('ptc','direct','both')),
    -- 0073（#256）：`tools/list` 的 annotations.readOnlyHint
    read_only   boolean not null default false,
    synced_at   timestamptz not null default now(),
    primary key (server_id, folded_name)
);

-- 0073（#256）：发现缓存键 = 影响 tools/list 的配置指纹；失败也留一行。
create table mcp_discovery_snapshots (
    server_id      uuid not null primary key references mcp_servers (id) on delete cascade,
    fingerprint    text not null,
    status         text not null check (status in ('ok','error')),
    error_kind     text check (error_kind is null or error_kind in
                     ('missing_dependency','credentials','network','protocol','timeout','other')),
    error_message  text not null default '',
    server_name    text not null default '',     -- initialize 的 serverInfo.name（observed）
    server_version text not null default '',     -- initialize 的 serverInfo.version（observed）
    tool_count     integer not null default 0 check (tool_count >= 0),
    discovered_at  timestamptz not null default now()
);

-- 内置服务：清单是部署配置（builtin_mcp.json），数据库只存"这个用户关了没有"。
create table mcp_builtin_enabled (
    user_id    text not null,
    name       text not null,
    enabled    boolean not null,
    updated_at timestamptz not null default now(),
    primary key (user_id, name)
);

-- 0030 起：一个用户的密钥被他的所有工作区共享。
create table user_vault_secrets (
    user_id     text not null,
    name        text not null,
    value       bytea not null,          -- SecretBox 密文（v1:<nonce>:<ct>）
    fingerprint text not null,
    description text not null default '',
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now(),
    primary key (user_id, name)          -- 上限 50 由存储层 enforce
);
```

**作用域是用户级**：`/mcp/vault/secrets?workspace_id=…` 的路径沿用以兼容旧契约，
但 `workspace_id` 只影响响应的形状；值按 Bearer 的 `user_id` 落库，被该用户所有
工作区共享。0030 迁移把旧的 `mcp_vault_secrets` 按 `workspaces.user_id` 上卷
（同名取 `created_at` 最新），旧表保留只读、不再读写。

**密钥只存引用**：`env_refs` / `header_refs` 里是 secret 名，值在 `user_vault_secrets`
（密文 + 指纹，永不回显）。runner 启动 MCP 时按引用取明文写入**本 run** 的受限文件
（0600 / 目录 0700，run 结束删除），且只写该工作区启用 server 实际引用的名字。

**用户级 vault 是唯一真相**：用户级 server 的引用校验直接查 `user_vault_secrets`，
不再按"任一工作区存在"将就。

**"binding" 就是 vault 引用**：没有第二张绑定表，`PATCH .../binding` 改的就是
`env_refs` / `header_refs` 两列——一份真相。

---

## 3. 接口清单

### 3.1 工作区级（8 条，批次 5a，已实现）

```text
GET    /v1/workspaces/{id}/mcp/servers                列（工作区自有 + 继承，见 §3.5）
POST   /v1/workspaces/{id}/mcp/servers                建
PUT    /v1/workspaces/{id}/mcp/servers/{name}         改
DELETE /v1/workspaces/{id}/mcp/servers/{name}         删
PATCH  /v1/workspaces/{id}/mcp/servers/{name}/enabled 启停
POST   /v1/workspaces/{id}/mcp/servers/import         从 JSON 批量导入（原子）
POST   /v1/workspaces/{id}/mcp/servers/{name}/discover  触发发现（要求沙箱就绪）
GET    /v1/workspaces/{id}/mcp/servers/{name}/tools   读工具快照（含每工具 binding/source）
```

另有跨工作区汇总 `GET /v1/mcp/servers`（当前用户的工作区级行）与试连
`POST /v1/mcp/servers/probe`（503）。

### 3.2 用户级（9 条，批次 5b / issue #286，已实现）

用户级 server 属于账号，不绑工作区；`enabled` 是账号级开关，`new_workspaces`
决定它是否进入之后新建的工作区。

```text
POST   /v1/mcp/servers                               创建（scope=user）
PUT    /v1/mcp/servers/{name}                        整条替换
DELETE /v1/mcp/servers/{name}                        删（204）
PATCH  /v1/mcp/servers/{name}/enabled                启停（{enabled}）
PATCH  /v1/mcp/servers/{name}/binding                改 vault 引用
PATCH  /v1/mcp/servers/{name}/new-workspaces         是否自动带入新工作区
GET    /v1/mcp/servers/{name}/tools                  读工具快照（含每工具 binding/source）
POST   /v1/mcp/servers/{name}/discover               重拉 tools/list（http/sse；stdio 503）
POST   /v1/mcp/servers/import                        批量导入（原子）
```

用户级 `discover` 与工作区级共用同一套发现缓存 / 失败语义（§4）；只是没有
单一工作区上下文，stdio 行返回 503 `sandbox_not_ready`。Composio app connector
（`name=composio`、`transport=http`、`placement=sandbox`）在 `/apps` 完成 OAuth
后用它刷新工具面。

响应比工作区级多两个字段：`source: "user"`、`new_workspaces`。
`PATCH .../new-workspaces` 接受 `{"enabled": bool}`（dsalpha 前端形状）或
`{"new_workspaces": bool}`，回 `{name, new_workspaces, enabled_in_new_workspaces}`。
`PATCH .../binding` 接受 `{"env_refs": [...], "header_refs": [...]}`（可只给一组；
两组都不给 → 400 `binding_required`）；引用的 secret 不存在 → 400 `secret_not_found`。

`POST .../import` 与工作区级同一条原子规则：先整批校验（名字 / transport /
必填 / 引用 / 批次内重名），任何一条非法返回第一个错误位置且**一条都不落库**。
存储层同样在一个事务里写入（单用户上限 20）。

### 3.2.1 用户级 vault（5 条）

```text
GET    /v1/mcp/vault/secrets[?workspace_id=…]          列（形状见下；永不回显明文）
POST   /v1/mcp/vault/secrets[?workspace_id=…]          建（409 secret_exists / too_many_secrets）
PUT    /v1/mcp/vault/secrets/{name}[?workspace_id=…]   覆写
DELETE /v1/mcp/vault/secrets/{name}[?workspace_id=…]   删（204）
GET    /v1/mcp/vault/blueprints                        "建议配置但尚未配置"的元数据列表
```

`workspace_id` **可选**：vault 从 0030 起是用户级，参数只为旧契约的形状兼容
（带了就回显，不带就不回显）。缺参数不再 400——前端的 4 条 vault 调用都不带它。

`GET …/secrets` 的形状与前端的 `UserVaultSecretList` 对齐：

```jsonc
{ "secrets": [ {
    "user_vault_secret_id": "GITHUB_TOKEN",   // vault 主键是 (user_id, name)
    "name": "GITHUB_TOKEN", "description": "" ,
    "masked_value": "sha256:0123456789abcdef", // 指纹，不是明文；"换没换值"可判断
    "created_at": "...", "updated_at": "..."
  } ], "remaining_slots": 49 }
```

`masked_value` 是 `sha256:` + 16 hex 的**指纹**：服务端没有明文可遮（也不该有）。
`remaining_slots = MAX_SECRETS_PER_USER - secrets.len()`。

`/blueprints` 只从内置清单的 `vault_blueprints` 与已启用插件的
`mcpServers.*.env` / `.headers` **键名**收集；没有声明 → `200 []`。形状：
`{name, label?, description?, regex?, docs_url?, used_by: [server…], configured}`；
`configured` 来自当前用户已有的 secret 名，不建第二张表。
`GET /v1/mcp/vault/secrets/{name}/reveal` **永不做**（明文不出控制面）。

### 3.3 内置目录（3 条，批次 5b，已实现）

内置服务清单是**部署配置**，不是数据库行：与 `models.json` 同级的
`builtin_mcp.json`（可用 `ROOSTBOT_BUILTIN_MCP_PATH` 覆盖）。
文件不存在 → `GET /v1/mcp/builtin-servers` 返回 **200 空列表**（不是错误）。
`enabled` 是**每用户状态**，存在 `mcp_builtin_enabled`；没有行 = 启用。

```text
GET    /v1/mcp/builtin-servers                        名字 / 描述 / transport / enabled
PATCH  /v1/mcp/builtin-servers/{name}/enabled         幂等开关（未知名字 → 404）
GET    /v1/mcp/builtin-servers/{name}/tools           工具清单
```

`.../tools` 需要执行面（runner 真连上才可能有清单）。本批次没有那条链路，
所以**一律 503 `sandbox_not_ready`**，不返回空数组冒充"查过了"。未知名字 → 404
`builtin_not_found`。

### 3.3.1 预设目录（1 条，issue #34，已实现）

```text
GET    /v1/mcp/presets     磁盘预设（assets/mcp/*.json）+ 迁移包清单，带 enabled / requires / disabled_reason
```

`assets/mcp/<name>.json` 里**有顶层 `transport`** 的是单 server 预设，由控制面
注册（只接受 http/sse，stdio 直接拒绝）。迁移自 dsalpha 的 5 个包清单
（`assets/mcp/a-share.json` 等，一个文件挂多个 stdio server）**没有顶层
`transport`**，由 `include_str!` 编进二进制：它们**不进工具面**，只在本接口里
可见（见 `docs/design/mcp-connectors.md` §11）。

- `enabled: false` 的预设（5 个迁移包全部如此）**不注册、不拨号**；
  `disabled_reason` 必须写（缺失 → 解析错误 `DisabledWithoutReason`，不允许静默禁用）；
- `requires` 是声明性清单（`uv` / `FMP_API_KEY` / `npx`…），服务端**不做自动求值**；
- 响应里 `servers[].env_keys` **只回 key 名**，永不回 value（value 将来可能带 key）。

### 3.4 OAuth（契约 6 条，已全部实现）

```text
POST   /v1/mcp/servers/{name}/oauth/start        返回 {authorize_url, state, expires_in, redirect_uri}
POST   /v1/mcp/oauth/start-pending               返回 {authorize_url, state, redirect_uri, expires_in, server, kind}
POST   /v1/mcp/oauth/start-pending/upload        上传自定义客户端配置（secret 加密）后发起授权
GET    /v1/mcp/oauth/callback                    授权服务器回跳：单次 state 认领 + token 交换
DELETE /v1/mcp/servers/{name}/oauth              解绑：删 token 引用 + 清快照/绑定策略
POST   /v1/mcp/servers/{name}/oauth/refresh-schemas 重新 tools/list + 重写快照 + 刷新 overlay
```

**state 与 PKCE**：`start-pending*` 生成 32 字节 URL-safe `state` 与 PKCE verifier，
`state` 连同过期时间（600s）落 `mcp_oauth_pending`；callback 用一条原子 UPDATE
单次认领（过期 / 未知 / 重放 → 400 `oauth_state_invalid`）。

**token 存哪**：授权码换来的 access/refresh token 与用户上传的 client_secret 都由
`SecretBox`（AES-256-GCM，`v1:<nonce>:<ct>`）封装后存进
`mcp_servers.provider_config.oauth`。响应视图没有这个字段，日志不打印请求/响应体，
错误体不转述上游错误（AS 可能回显 token）。

**错误码**（前端据此区分"去登录"和"配置错"）：`oauth_not_configured`（400/404：
没有客户端配置或没有连接）、`oauth_state_invalid`（400：state 不可用）、
`oauth_exchange_failed`（400/409：token 端点拒绝/不可达）、`mcp_server_not_found`
（404：不存在或不属于当前用户）。

**refresh-schemas** 用已连接的 access token 走 JSON-RPC `initialize` → `tools/list`，
整批替换 `mcp_tool_snapshots`，再对用户的工作区逐个触发 `mcp_overlay::refresh_best_effort`；
返回 `{server_name, status, error, tool_count, discovered_at}`。

### 3.5 可见性：工作区列表是并集

`GET /v1/workspaces/{id}/mcp/servers` = 工作区自有 + 用户级且
`new_workspaces = true` 的行（后者标 `source: "user"`，`workspace_id` 填被查询的
工作区）。同名时**工作区自有胜出**（更具体的作用域），不会出现两条同名行。
`new_workspaces = false` 的用户级 server 不进入任何工作区列表。

### 3.6 券商目录（issue #201）

| 路由 | 处理 |
|---|---|
| `GET /mcp/brokerages` | `200 {brokerages: [...]}`：编进二进制的注册表（`crate::brokerages`），每行带 `enabled`（用户级 `mcp_servers` 行不存在时为 `false`） |
| `PATCH /mcp/brokerages/{name}/enabled` | 幂等：首次为该用户创建用户级 server 行（地址 / transport 来自注册表），之后只改 `enabled`；未知名字 404 |
| `GET /mcp/brokerages/{name}/icon` | 按名字生成的 SVG，`Cache-Control: public, max-age=86400, immutable` + `ETag`；**不要求 Bearer**（`<img>` 不会带），未知名字 404 |
| `GET /mcp/vault/secrets/{name}/reveal` | **永不做**：密钥永不回显 |

契约清单（`contract/v1-scope.md`）里 OAuth 的 5 条已从"暂缓"恢复为"保留"。

---

## 4. 发现（discover）的语义

`POST .../discover`（工作区级与用户级）真连一次 `initialize` → `tools/list`（issue #256）。

- **remote（http/sse）**：控制面 probe。只有 `discovery_uses_secrets=true` 时
  才把 `header_refs` 解析后的 vault 值带进发现请求。
- **stdio**：在沙箱里起一次性 sidecar（`ExecServer` 抽象，local/docker/daytona
  同一条代码路径）。没有执行面（工作区没起 / 部署没有 provider）→ **200 +
  `status: "pending"`**：如实说"这次还发现不了"，不缓存成错误，下一次工作区就绪后
  会重试。

响应形状对齐前端 `McpDiscoveryResult`（`{server: {...}}`，status ∈
`connected|error|pending`）：

```jsonc
{
  "server": {
    "server_name": "github",
    "status": "connected",        // connected | error | pending
    "error": "",                  // 失败时的可读原因（分类只进缓存/日志）
    "config_hash": "<sha256>",    // 本次发现的配置指纹（缓存键）
    "discovered_at": "2026-11-26T23:40:00.000Z",
    "tools": [
      {"name":"read_csv","description":"读 CSV 并返回前 N 行",
       "input_schema":{"type":"object","properties":{...}},
       "binding":"ptc","binding_source":"default"}
    ]
  }
}
```

**缓存是必须的**：每回合都去问一次 MCP server 会让回合启动多几百毫秒。

- 缓存键是 `mcp_discovery_snapshots.fingerprint`：
  sha256(transport, command, args, env_refs, url, header_refs,
  `discovery_uses_secrets`)——即所有会影响 `tools/list` 的配置，**不含**
  `enabled`、`placement` 与 prompt-only 列。
- 指纹相同且 `discovered_at` 在 **10 分钟**内 → 直接返回缓存，不重复握手；
  配置变更后指纹不同，下一次 discover 会重新握手。
- 发现失败也会缓存（`status=error` + 错误分类 `error_kind` 落库/进日志），并在**同一个事务**里清掉
  旧工具行。`GET .../tools` 于是只剩空清单 + `synced_at=null`：
  **不暴露半套工具**。

工具数 > 200 或 schema 总和 > 400k 字符、以及 schema/名字形状不合法的条目在写库
前被丢弃（按列表位置截断），只记 WARN。

### 4.1 工具快照与绑定（T1，已实现）

`GET .../tools`（工作区级与用户级**同一形状**）读 `mcp_tool_snapshots`，并在读时用
**唯一实现** `roostbot_store::mcp::binding::resolve_tool` 算当前 `binding` 与 `source`：

```jsonc
{
  "tools": [
    {
      "name": "read_file",
      "folded_name": "read_file",
      "description": "读文件",
      "schema": {"type": "object", "properties": {}},
      "binding": "ptc",          // ptc | direct | both
      "source": "preset"         // user | preset | group | default | policy
    }
  ],
  "synced_at": "2026-11-27T00:00:00.000Z"   // null = 从未同步过
}
```

- server 存在但**从未同步**：200 + `tools: []` + `synced_at: null`（不是 404，详情页要能打开）；
  不存在的 server 仍 404。
- 绑定优先级：用户 per-tool override > server 行预设 `ptc_only` > 组默认 > `ptc`，
  再按组 `allowed_bindings` 钳一次（被钳标 `policy`）；下单类工具永远 `direct`（v1 无券商，
  规则位在 `resolve_tool`，测试覆盖）。
- `schema` 是 server 给的 input schema；`description` 单独存一列。
- 折叠只用于**比较**（唯一键、绑定查找、后续 relay/wrapper），**不用于**改写转发给
  vendor 的原始 `tool_name`；跨语言向量见 `assets/mcp/fold_vectors.json`。

---

## 5. MCP 工具怎么进 `ToolSurface`

- 回合开始时，控制面把该工作区**已启用且有缓存**的 MCP 工具，和平台工具一起放进
  `ToolSurface`（见 `harness.md` 的工具面冻结）；
- **放置为 `sandbox` 的 remote server 不进 direct 工具面**（控制面不拨它，调用在
  沙箱/relay）；stdio 只能是 `sandbox`（issue #256）；
- MCP 工具的 `Tool::call` 是一次 **runner RPC**：`POST /internal/v1/mcp/{server}/call`，
  带 `{tool, arguments}`，超时与失败按普通工具错误处理；
- `supports_parallel`：MCP 工具默认 **false**（同一个 server 的进程可能是单线程的，
  并发调用会互相阻塞；将来有 server 声明并发能力再放开）。

---

## 6. 与审批的关系

MCP 工具是**外部能力**，比平台工具更不可控。规则：

| 场景 | 处理 |
|---|---|
| MCP 工具首次调用 | 走 `ApprovalGate`，按 `server.tool` 记为 guarded（可用 `approve_always` 放行） |
| 同一 server 的工具已放行 | 不再询问 |
| MCP server 配置变更（command/url 改了） | **撤销该 server 的 `approval_rules`**（换了进程就是换了能力） |

最后一条很重要：允许 `foo` 跑某个命令，不等于允许它换一个命令跑。

---

## 7. 沙箱未落地期间怎么办（现在的状态）

| 段 | 内容 | 依赖 |
|---|---|---|
| **5a（已完成）** | 工作区级：配置 CRUD、启停、import、vault 密钥、工具清单缓存读 | 无 |
| **5b（已完成）** | 用户级 CRUD / import / binding / new-workspaces、内置目录、OAuth 6 条（含回调 / token / 刷新） | 无 |
| **5c（已完成发现/直连侧）** | `discover` 真连（P3：缓存 + 失败分类 + 沙箱 stdio）、MCP 工具注入 ToolSurface、runner 的 `/mcp/call` | ADR 0011 阶段 1 |
| **P3（#256）** | placement、发现缓存、exposure/readOnly、沙箱内 stdio 发现 | T5 的 egress relay / #286 connector |
| **ADR 0054（已做）** | 装插件时把带 `sandbox` 块的 server 落到沙箱：`sync_source` / `install` / `start` / `health` / 发现，`.provisioned` 幂等，`POST /plugins/{name}/provision` 重跑 | 沙箱执行面（ADR 0011） |

沙箱未就绪时 `discover` / `probe` / 内置 `tools` 一律 503，**不要伪造工具清单**。
插件安装同理：取不到执行面时 `provisioning.status = "sandbox_unavailable"`，行照写、
工具清单留空，不是 5xx，也不是"装好了"。

---

## 8. 待定

1. ~~`builtin-servers`（内置 MCP 目录）：要不要做、谁维护~~ → 做：部署静态清单 +
   每用户开关（本批次）。
2. ~~MCP OAuth 的完整流程（回调 / token / 刷新）~~ → 已补齐：`mcp_oauth_pending`
   （0039）+ `provider_config.oauth` 密文 + `routes/mcp_oauth.rs`。
3. 单个作用区的 MCP server 数量上限（工作区级与用户级都是 20）。
4. MCP 工具调用的体积上限（结果太大要截断，走工具的通用截断策略即可）。
5. ~~用户级 vault：现在没有~~ → 0030 起是用户级（`user_vault_secrets`），
   `workspace_id` 只为旧契约保留；reveal 与沙箱通用 `vault` 模块仍然永不做。
6. **端口分配/仲裁（ADR 0054 v1 明确不做）**：`sandbox.start` 里的端口由包作者
   写死，装进同一个沙箱的包共用网络命名空间，撞车了只能作者自己改。`quant-mcp`
   就是被这条逼着把 `causal-chain` 从 50058 挪到 50060、`kronos` 从 50059 挪到
   50061（前者的 50058 被 `global` 占着，后者的 50059 被 `news` 占着）。
   要真解需要运行期端口池 + 把真实端口回写给 `url` / `health`，那是下一版。
7. **每 server 的安装预算**：现在只有"单条 600 s + 整包 1800 s"。一个包里塞 11 台
   （含两次 torch）必然把后面的台挤成 `timeout`。缺的是 per-server 预算，或者
   `optional` / `ignore_failure` 这类"装不上也不该整包失败"的声明。
8. **`sandbox.env` 不能引用 `${SERVER_ROOT}` / `${PLUGIN_DATA}`**：只有 `install` /
   `start` 的 argv 会展开这三个变量，`env` 的值只做 `${vault:NAME}` 替换。想把
   DB/缓存路径显式钉进数据目录，现在唯一的路是靠上游仓库的"目录取 `__file__` 旁边"
   默认值（`news` / `causal-chain` / `astock` 都是这么写的），或者写进 `start` 的
   argv。

