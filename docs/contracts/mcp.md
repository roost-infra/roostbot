# MCP：工作区级配置，进程跑在用户沙箱里

> 决定（产品口径）：**MCP server 是工作区级的**，且**本质跑在用户的沙箱里**。
> 控制面不 spawn 任何 MCP 进程，只存配置、转发调用、缓存工具清单。

---

## 1. 三层职责

```text
控制面（本仓库）
  ├─ mcp_servers 表：配置（transport / command / url / secret 引用 / enabled）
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

---

## 2. 数据模型

```sql
create table mcp_servers (
    workspace_id uuid not null references workspaces (id) on delete cascade,
    name         text not null,                    -- 工作区内唯一
    transport    text not null check (transport in ('stdio','sse','http')),
    -- stdio：
    command      text,
    args         jsonb not null default '[]'::jsonb,
    env_refs     jsonb not null default '[]'::jsonb,   -- 引用 vault 里的 secret 名，不存值
    -- sse/http：
    url          text,
    header_refs  jsonb not null default '[]'::jsonb,   -- 同样只存引用
    enabled      boolean not null default true,
    -- 发现结果缓存
    tools        jsonb not null default '[]'::jsonb,
    tools_synced_at timestamptz,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    primary key (workspace_id, name)
);

create table mcp_vault_secrets (
    workspace_id uuid not null references workspaces (id) on delete cascade,
    name         text not null,
    ciphertext   bytea not null,
    fingerprint  text not null,
    created_at   timestamptz not null default now(),
    primary key (workspace_id, name)
);
```

**密钥只存引用**：`env_refs` / `header_refs` 里是 secret 名，值在 `mcp_vault_secrets`
（密文 + 指纹，永不回显）。runner 启动 MCP 时按引用取明文注入环境变量。

---

## 3. v1 的 14 条（28 条里砍 14 条）

```
GET    /v1/workspaces/{id}/mcp/servers                列
POST   /v1/workspaces/{id}/mcp/servers                建
PUT    /v1/workspaces/{id}/mcp/servers/{name}         改
DELETE /v1/workspaces/{id}/mcp/servers/{name}         删
PATCH  /v1/workspaces/{id}/mcp/servers/{name}/enabled 启停
POST   /v1/workspaces/{id}/mcp/servers/import         从 JSON 批量导入
POST   /v1/workspaces/{id}/mcp/servers/{name}/discover  触发发现（要求沙箱就绪）

GET    /v1/workspaces/{id}/mcp/servers/{name}/tools   读缓存的工具清单
GET    /v1/mcp/servers                                跨工作区汇总（当前用户）
POST   /v1/mcp/servers/probe                          试连（不落库）
GET    /v1/mcp/vault/secrets                          列（只有名字与指纹）
POST   /v1/mcp/vault/secrets                          写
PUT    /v1/mcp/vault/secrets/{name}                   改
DELETE /v1/mcp/vault/secrets/{name}                   删
```

**不做（14 条）**：`brokerages/*`（已划出范围）、`builtin-servers/*`（内置目录，等有目录再说）、
`oauth/*`（6 条，MCP 的 OAuth 流程独立工程）、`binding`、`new-workspaces`、
`vault/blueprints`、`vault/secrets/{name}/reveal`（**永不实现回显明文**）。

---

## 4. 发现（discover）的语义

`POST .../discover` 需要工作区沙箱就绪，否则 **503**：

```json
{"detail":{"code":"sandbox_not_ready","workspace_id":"…","hint":"先启动工作区"}}
```

成功时返回并缓存：

```jsonc
{
  "tools": [
    {"name":"read_csv","description":"读 CSV 并返回前 N 行",
     "input_schema":{"type":"object","properties":{...}}}
  ],
  "synced_at": "2026-11-26T23:40:00.000+08:00"
}
```

**缓存是必须的**：每回合都去问一次 MCP server 会让回合启动多几百毫秒；
缓存过期策略：`tools_synced_at` 超过 **10 分钟** 或 server 配置变更即失效。

---

## 5. MCP 工具怎么进 `ToolSurface`

- 回合开始时，控制面把该工作区**已启用且有缓存**的 MCP 工具，和平台工具一起放进
  `ToolSurface`（见 `harness.md` 的工具面冻结）；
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

批次 5 分两段：

| 段 | 内容 | 依赖 |
|---|---|---|
| **5a（现在做）** | 配置 CRUD、启停、import、vault 密钥、工具清单缓存读 | 无 |
| **5b（等容器）** | `discover` 真连、MCP 工具注入 ToolSurface、runner 的 `/mcp/call` | ADR 0011 阶段 1 |

5a 里 `discover` 可以返回 503 并明确说明"沙箱未就绪"，**不要伪造工具清单**。

---

## 8. 待定

1. `builtin-servers`（内置 MCP 目录）：要不要做、谁维护；
2. MCP OAuth（6 条）：独立工程，且需要一次性回调页面；
3. 单个工作区的 MCP server 数量上限（建议 20）；
4. MCP 工具调用的体积上限（结果太大要截断，走工具的通用截断策略即可）。
