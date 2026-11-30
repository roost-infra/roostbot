# MCP 与连接器：dsalpha 的完整实现 vs 我们

> 读的是 `/Users/hjx/dsalpha` 的代码。目的：**在动手补之前，把"跑通"需要的每一层列清楚**，
> 避免只做了控制面、沙箱里却没东西可调。
>
> 一句话结论：**在 dsalpha 里，一切工具源都是 MCP server**（自带连接器、用户 server、
> 插件、Composio 连接应用）；每个 server 的每个工具再按**绑定**决定走"沙箱 wrapper"还是
> "直接 JSON 工具"；两者都合规的走 `both`。

---

## 1. 分层图

```text
来源                     所有 MCP server（统一落到一张表）
 ├ 自带连接器（shipped）   mcp_catalog / mcp_descriptions / mcp_icons
 ├ 用户自建               POST /mcp/servers（stdio / sse / http）
 ├ 插件（Agent Plugins）  plugin.json + mcp.json → fan-out 成 user_mcp_servers
 └ Composio 连接应用      connected_apps → 生成一个普通 server 名 "composio"
        │
        ▼
探测与快照               probe / tools/list → 缓存工具清单（schema）
        │
        ▼
工具绑定（binding）      每个工具：ptc（沙箱 wrapper）| direct（JSON 工具）| both
        │
        ├── direct ──→ 模型工具面（JSON schema），调用时走审批
        │
        └── ptc ────→ 沙箱内 wrapper（Python 模块），代码里 import
                        │
                        └ OAuth/出网 server → 控制面 egress relay（per-session grant）
```

---

## 2. 来源层

### 2.1 自带连接器

`src/server/app/mcp_catalog.py:26`：catalog 里有 "the shipped connectors" 与 `mcp_icons`
（server 自己声明的图标）。它们不是"内置工具"，而是**预置的 MCP server 定义**——
装成用户行之后与用户自建的没有任何区别。

### 2.2 用户自建

表 `user_mcp_servers`（`migrations/versions/012_add_mcp_servers.py:30-47`）：

```sql
user_mcp_server_id, user_id, name, transport('stdio'|'sse'|'http'),
command, args, url, env jsonb, headers jsonb,
description, instruction,
tool_exposure_mode ('summary' …), discovery_uses_secrets,
UNIQUE(user_id, name)
```

注意三个容易被忽略的列：

- `description` / `instruction`：**注入 prompt 的说明**（告诉模型这个 server 能做什么），
  不是给人看的注释；
- `tool_exposure_mode`：工具暴露形态（`summary` = 只给摘要，还是给完整 schema）；
- `discovery_uses_secrets`：探测 `tools/list` 时要不要带密钥（有些 server 不给密钥就不列工具）。

### 2.3 插件 = 分发包装

`services/plugins/__init__.py:1-8`：

> The plugin is a **wrapper, never a fourth config tier**: components fan into
> `user_mcp_servers` / `user_skills` stamped with provenance.

即 `mcp.json` 的每个 `mcpServers` 条目变成一行 `user_mcp_servers`。

本仓插件安装器 P2（ADR [`0039`](../adr/0039-plugin-installer-p2.md)）的**错误码与
组件契约以** [`docs/contracts/plugins.md`](../contracts/plugins.md) **§1 / §3 为准**：
422 有 `plugin_secrets_required`（detail `secrets[]`）与 `mcp_handshake_failed`
（detail `component` / `reason`）；组件 `kind` 增加 `subagent`（`agents/<name>.md`），
组件带 `renamed` 字段（落库名被归一化时为 `true`）。URL 安装入口
`POST /api/v1/plugins`（`{source_url}`）也走同一套契约：201 + `Content-Location` +
`{plugin, report}`，新增 400 `invalid_source_url` / 502 `fetch_failed`，413 / 409 /
422 沿用上传（详见 §3.1）。此处只做指针，不复制码表。

### 2.4 Composio = 一个 MCP server

`services/connected_apps/composio.py:1-10`：

> One Composio project key … creates a **Tool Router session** per account. The session exposes a
> **hosted MCP endpoint**; dsalpha turns that endpoint into an **ordinary user MCP server named
> `composio`**, with its `x-api-key` header pointing at the vault secret. **The tools therefore ride
> the connector path that already exists** … instead of a second tool transport.

**这是"连接器本质上也是 MCP"的原文依据。** OAuth 由 Composio 完成，
`revoke_on_delete=true`；provider token 从不经过 dsalpha。

---

## 3. 绑定层（最容易被漏掉的一层）

`services/tool_binding.py:1-5`：

> Which path a granted MCP tool takes to the model: **sandbox wrapper, JSON tool, or both**.

优先级（高 → 低）：

```
用户对该工具的 override
  > 该行的 ptc_only 预设
    > 组（group）默认
      > ptc
```

然后**再按组的 `allowed_bindings` 钳一次**：不在允许集合里的取值被替换成组的默认，
并标记来源为 `policy`。

两条额外的硬规则：

| 规则 | 原因 |
|---|---|
| **下单类工具永远 `direct`**（所有 vendor、所有模式） | "one order has to be one interceptable event rather than a line inside an `execute_code` that can place any number" |
| 在我们策划（curate）过的 vendor 上，**没被任何组点名的工具留在沙箱** | 新工具仍可达，但不会被绑到策略没读过它的路径上 |

**这层是产品决策，不是技术细节**：改数据的、要审计的 → direct；查数据的、结果大的 → ptc。

---

## 4. 沙箱层：两级 overlay

`ptc_agent/core/sandbox/tool_overlay.py:1-16`：

```text
_internal/tools/                    ← 机器级：所有工作区启用过的 server 的 wrapper 并集
                                     + 合成客户端 _internal/src/mcp_client.py
                                     agent 够不到（不在 sys.path）

<ws>/.agents/tools/                 ← 工作区级：agent 能拿到的那一层
  tools/                             ← 相对符号链接，指向本工作区启用的 wrapper
  <server>/docs/                     ← 该 server 的文档树
  mcp_client_config.json             ← 本工作区的启用集合
```

三条不变量：

1. **禁用的 server 没有符号链接、没有文档、没有配置条目**——agent 读不到"本工作区没有的能力"；
2. 两级目录的**所有变更都在沙箱内一次 `flock` 里完成**（claim ledger 是多个工作区共享的
   读-改-写文件，宿主侧合并会丢掉后落地的那个工作区的声明）；
3. 配置里戳的版本号也在锁内写入（不能在锁外先猜）。

---

## 5. 调用路径

### 5.1 沙箱内（ptc 绑定）

`mcp_client_runtime.py` 上传为 `.agents/tools/mcp_client.py`：

- **stdio** server：沙箱内起进程；
- **http/sse**：沙箱内直接请求（若允许出网）；
- **OAuth 连接的 server**：强制走控制面 **egress relay**：

```python
# mcp_client_runtime.py:518-544
"""_resolve_relay(cfg): (url, headers) for an OAuth-connected server: always the egress relay.
The grant id comes ONLY from the credential file the host re-mints per session —
a baked-in copy would outlive the grant it names."""
base + "/v1/egress/" + grant_id, {"Authorization": "Bearer " + token}
```

- 每次 `execute_code` 是**新解释器**，`_require_enabled` 在**调用时**再校验一次
  （工作区没启用的 server，即使拿到 wrapper 也会被拒绝）；
- 子代理的收窄用 `PTC_ALLOWED_SERVERS`，也在调用时校验。

### 5.2 直接（direct 绑定）

工具 schema 直接进模型的工具面；调用走审批（审批是**独立轴**，按 `order_approval_map`
与用户交易权限决定，不是绑定的一档）。

### 5.3 relay 的双重职责

1. 出网代理（沙箱不直连 vendor）；
2. **拒绝**把 `direct`-only 的工具调给沙箱调用者——`tool_binding.py:15`：
   "the grant sync when it records **what the relay must refuse to a sandbox caller**"。

---

## 6. 生命周期

| 动作 | 实现 |
|---|---|
| 保存 / 应用 | `mcp_saves.py`、`mcp_apply.py`（行 → 各工作区 overlay） |
| 失效 | `vault_invalidation.py`（密钥变 → 清工具缓存/重建 overlay） |
| 探测 | `mcp_probe.py`、`mcp_discovery.py`、`mcp_command_check.py`（stdio 命令白名单） |
| 导入 | `mcp_import.py`（原子） |
| 身份/命名 | `mcp_identity.py`、`mcp_sanitize.py`（工具名折叠 `fold_tool_name`，relay 与 wrapper 用同一套折叠，防大小写绕过） |
| 工具拆分 | `mcp_tool_split.py`（按 binding 分成 sandbox_tools / direct_tools） |

---

## 7. 我们现在的实现（逐项对照）

| 层 | dsalpha | 我们 | 差距 |
|---|---|---|---|
| 来源：自带连接器 | catalog + 图标 + 描述 | 无（`builtin_mcp.json` 缺失=空列表） | 内容层，后补 |
| 来源：用户 server | `user_mcp_servers` 全列 | `mcp_servers`（scope=user/workspace），**无 description/instruction/tool_exposure_mode/discovery_uses_secrets** | 缺 4 列，影响 prompt 与探测 |
| 来源：插件 | fan-out 到 user_mcp_servers | ✅ 12c 已对齐（fan-out 到 mcp_servers + skills） | 已通 |
| 来源：Composio | → 普通 server `composio` | ❌ 12a 只做了 connected-apps 的 CRUD，**没有桥接到 MCP** | 缺桥 |
| 快照/工具清单 | 独立快照表 + 失效 | 缓存在 `mcp_servers.tools` + `tools_synced_at` | 无版本/无失效链 |
| **绑定（ptc/direct/both）** | 完整策略 + clamp | ❌ **完全没有** | 核心缺口 |
| 沙箱 overlay | 两级 + 符号链接 + flock | ❌ 没有 | **最大缺口** |
| 沙箱 MCP 客户端 | 上传 `mcp_client.py` | ❌ 没有（PTC 的 MCP 是 `TODO(ptc-mcp)`） | 最大缺口 |
| 直接工具面 | schema 进模型 | ❌ MCP 工具没有进 ToolSurface | 核心缺口 |
| egress relay | `/v1/egress/{grant}` + per-session token | ❌ 没有 | 缺 |
| 密钥 | vault + 引用解析 | ✅ 有 vault（密文+指纹），但**只在控制面**解析 | 沙箱侧解析缺 |
| 名称折叠 | `fold_tool_name` 全场一致 | ❌ 没有 | 安全细节 |
| 关闭 server 即不可达 | 无链接/无文档/无配置 | ❌ 无（因为没有沙箱侧） | 随 overlay 一起补 |

---

## 8. 要"跑得通"必须补的五件事（按依赖序）

1. **快照 + 绑定**（数据层，1–2 天）
   `mcp_tool_snapshots(server_id, tool_name, schema, binding)`；
   绑定默认 `ptc`，支持 per-tool override；下单类工具 v1 不存在（无券商），但**规则位要留**。

2. **沙箱 overlay 生成**（api 侧 + 沙箱脚本，2–3 天）
   每工作区写 `tools/` 符号链接 + `mcp_client_config.json` + 文档树；
   单机 `local` provider 直接写目录；docker/daytona 走 `ExecServer::write` + 远端 `ln -s`；
   **flock 那段必须照抄**（多工作区共享一台机器时会踩）。

3. **沙箱 MCP 客户端**（Python，3–5 天）
   stdio 启动 + http/sse 请求 + 工具名折叠 + per-call `_require_enabled` + 结果体积上限。
   **这一层不写完，ptc 绑定的工具就是不可用的。**

4. **直接工具面**（api 侧，1–2 天）
   `direct` / `both` 的 schema 注入 `ToolSurface`；调用时按 bot 的 approval 档决定是否问人。

5. **egress relay**（api 侧 + 沙箱凭据文件，2 天）
   `/v1/egress/{grant_id}`：per-run token、header 白名单、**拒绝 direct-only 工具给沙箱调用者**。

**合计约 9–14 天**——这就是"看起来只是 MCP"的真实体量。

---

## 9. 明确不做

| 不做 | 原因 |
|---|---|
| brokerage 相关能力（订单工具绑定、交易权限联动） | 券商连接不在范围 |
| `mcp_tool_split` 的 vendor overlay（`overlay_tool_schemas`） | 只对券商 vendor 有用 |
| Composio 的 OAuth 细节 | 我们只需要"生成一个 composio server 行"这步 |

---

## 10. 一个执行建议

**不要按"接口条数"排批次**。MCP 的 22 条路由已经做完了（含用户级），
但**没有一行沙箱侧代码**——这正是"接口全绿、跑起来不通"的典型形态。

正确的切法是按上面 1→5 的顺序，第 3 步（沙箱客户端）单独一个批次，
并且它的验收必须是：**在 docker 沙箱里 `from tools.demo import echo` 能真的调到
一个 stdio MCP server**，而不是"接口返回 200"。

---

## 11. 迁移自 dsalpha 的 9 个插件包（issue #34）

这一节只讲**目录与预设资产**，不改上面的分层结论：stdio server 仍然要 sidecar
才能跑，控制面只注册 http/sse 的单 server 预设。

### 11.1 落点

| 资产 | 路径 | 谁读 |
|---|---|---|
| 插件目录（展示层事实） | `assets/plugins/<pack>/plugin.json` + `README.md` | `GET /api/v1/marketplace`（`plugin_catalog.rs`，`include_str!` 编进二进制） |
| MCP 预设（5 个带 `mcp.json` 的包） | `assets/mcp/<pack>.json` | `GET /api/v1/mcp/presets` + 工具面门禁（`mcp_presets.rs`） |
| stdio server 参考资产 | `assets/mcp/servers/<pack>/*.py` | 只给人看/给 sidecar 用，**控制面不 spawn** |

`assets/mcp/<pack>.json` 是**包清单**，不是单 server 预设：一个文件下挂该包的
全部 stdio server（`transport` / `command` / `args` / `env`），并带
`enabled` / `requires` / `reason`。`load_presets` 按"顶层有没有 `transport`"
区分两者，所以包清单不会误进工具面。

### 11.2 包 / 工具数 / 技能数 / 缺什么 / 默认状态

| 包 | MCP server（工具数） | 技能数 | 缺什么 | 默认状态 |
|---|---|---|---|---|
| `a-share` | `aktools`（4，uvx 外部包） | 4 | `uvx`、AKShare（首次约 150 MB）、出网 | preset disabled（`a-share.json`） |
| `alternative_data` | `x_api`（5）+ `scrape`（2） | 3 | `uv`/Python、`mcp`、`scrapling`、`httpx`、`X_BEARER_TOKEN` | preset disabled（`alternative_data.json`） |
| `langalpha_deliverables` | —（纯技能） | 9 | 无 MCP 依赖；技能资产在另一条迁移线 | 无 preset |
| `langalpha_market_data` | `price_data`（3）+ `fundamentals`（9）+ `macro`（5）+ `options`（3） | 0 | `uv`/Python、`data_client`、`FMP_API_KEY`、`GINLIX_DATA_URL` | preset disabled（`langalpha_market_data.json`） |
| `langalpha_research` | —（纯技能） | 21 | 无 MCP 依赖；技能资产在另一条迁移线 | 无 preset |
| `langalpha_service` | —（纯技能） | 3 | 无 MCP 依赖；技能资产在另一条迁移线 | 无 preset |
| `sec-filings` | `secedgar`（npx 外部包，数量随版本） | 2 | `npx`、Node.js 20+、出网；无 key | preset disabled（`sec-filings.json`） |
| `trading-desk` | —（纯技能） | 2 | 无 MCP 依赖；技能资产在另一条迁移线 | 无 preset |
| `yfinance` | `yf_price`（4）+ `yf_market`（7）+ `yf_fundamentals`（9）+ `yf_analysis`（14） | 0 | `uv`/Python、`yfinance`、`pandas`、`numpy` | preset disabled（`yfinance.json`） |

### 11.3 disabled 的策略

- `enabled: false` + `reason` 是**配置的显式状态**：`GET /api/v1/mcp/presets`
  会带 `disabled_reason` 列出来，`register_preset` / `attach_presets` 则直接
  `Ok(None)`，**不拨号、不进工具面**；
- `enabled: false` 但没写 `reason` 是配置错误（`PresetError::DisabledWithoutReason`），
  不允许"静默禁用"；
- `requires` 是声明性的人话/机器可读清单（`uv`、`FMP_API_KEY`、`npx`…），
  不做自动求值：控制面没有 Python/Node 依赖解析，假装能判断"满足"只会更糟；
- `enabled` 的 flat 预设（目前只有 `astock-data`）仍按原逻辑：地址配了才注册，
  `url_env` 没配 = 能力关闭。包清单因为是 stdio，即使有人把 `enabled` 改成
  `true` 也不会被注册——只有 sidecar 能启动它。

### 11.4 为什么 marketplace 用 `include_str!`

9 个 `plugin.json` 在编译期嵌入（`PACK_SOURCES`），和内置 Bot 市场同一策略：
不依赖进程 cwd / 部署是否带 `assets/`，同一 build 的部署看到同一份目录。
`catalog_covers_every_directory` 断言嵌入列表与 `assets/plugins/` 的目录逐项一致，
新增包忘接线会红。
