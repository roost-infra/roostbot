# ADR 0032：按 workspace 裁剪工具面（工具/MCP 启停 + 暴露模式）

- 状态：**接受（Accepted）**
- 日期：2026-11-29
- 关联：#193；ADR 0029（harness 与 domain pack 的边界）、ADR 0013（items 是历史真相）、
  AGENTS.md 规则 4（并发正确性写在数据库里）
- 代码：`crates/roostbot-db/migrations/0050_workspace_tool_settings.sql`、
  `crates/roostbot-store/src/workspace/`、`crates/roostbot-api/src/tool_surface.rs`、
  `crates/roostbot-api/src/routes/workspace_tool_surface.rs`、
  `crates/roostbot-api/src/conversation.rs`

## 0. 一句话

工作区级工具配置（`enabled_tools` / `disabled_tools` / `enabled_mcp_servers` /
`tool_exposure_mode`）存在**独立的 jsonb 表**里，在**回合装配的最后一层**
（direct 工具之后、PTC 二次装配之前）投影到 `ToolRegistry`，因此下一回合才生效、
历史系统提示词永不被重写。

## 1. 背景

今天能裁剪工具面的地方只有两处，都不够：

- **部署级**：执行面 / 行情上游关掉时根本不注册（`with_market_tools` 的能力门禁）；
- **Bot 级**：`bots.tools_allow` / `tools_deny`（`bot_resolver::TurnTools::narrow`）。

用户视角缺的是"**这间工作区**里我不想让模型碰 `execute_code`"。dsalpha 里这是
per-workspace 的 MCP/plugin/skill 启停 + `tool_exposure_mode` + `tool_surface`
中间件；roostbot 的 `docs/design/dsalpha-workflow-parity.md` 把
`tool_surface（按 workspace/插件裁剪工具）` 列在中间件链上，一直没有实现。

工具面越大，每一步付的输入 token 越多（`specs` 是系统前缀的一部分，见
`docs/design/prefix-cache.md`）。"描述压成一行"因此是**真实的成本开关**，
不是 UI 洁癖。

## 2. 决策

### 2.1 存储：独立表，不加 `workspaces` 列

```sql
create table workspace_tool_settings (
    workspace_id  uuid primary key references workspaces(id) on delete cascade,
    settings      jsonb not null default '{}'::jsonb,
    updated_at    timestamptz not null default now()
);
```

为什么不给 `workspaces` 加 `settings` jsonb 列（`threads.settings` 的做法）：

- 工作区列表 / CRUD 的每一行都会被读到（`WorkspaceRow` → `Workspace` 有无 5 处
  构造点），把"只有回合装配才看"的配置塞进去，等于让列表查询多背一份无用 JSON；
- 工具配置是**每工作区最多一行**的稀疏数据，独立表的 `primary key` 就是它的形状，
  `on delete cascade` 让删工作区不用记第二件事（不变量进数据库，AGENTS.md 规则 4）；
- 将来加"按线程覆盖"时是第二张表，不是往同一个 jsonb 里加嵌套层。

**没有行 = 全部默认**（工具面不裁剪、`detailed`）。不写默认行：默认值意味着
"用户配置过"，而这里需要区分"没配过"与"配成默认值"（前者不产生读放大）。

### 2.2 字段

| 字段 | 语义 | 默认 |
|---|---|---|
| `enabled_tools` | 白名单。**非空**时只剩这些（与 `disabled_tools` 求差后） | `[]` = 不限制 |
| `disabled_tools` | 黑名单，**永远赢**（与 `bots.tools_deny` 同一口径） | `[]` |
| `enabled_mcp_servers` | MCP server 白名单。**非空**时只保留这些 server 的工具 | `[]` = 不限制 |
| `tool_exposure_mode` | `detailed`（原样）/ `compact`（描述压成一行） | `detailed` |

名字口径：

<!-- coderabbit-ai-generated:v1 -->

<!-- coderabbit-ai-generated-section:v1:775dc244ed3655fba7b40f5955099aba1d02d80b9849cac8079dbbbe6388bb00 -->

- 内置工具用 registry 里的真名（`execute_code` / `run_command` / `read_file` …）；
- MCP 工具仍用 registry 公布的名字（见 `mcp_direct::direct_tool_name`）。该名字的
  前缀可能被规范化或截断，不能用来判断 server 身份。direct、预设及 sidecar 工具在
  注册时记录其配置原名；`enabled_mcp_servers` 和 `enabled_tools` 的整台 server
  简写按这个原名匹配。`enabled_tools` 中含 `__` 的名字只表示具体工具；原名含 `__` 的
  server 用 `enabled_mcp_servers` 选择。没有来源信息但名字含 `__` 的工具在 server 白名单非空时
  不出现。
- `disabled_tools` 只接受具体工具名，不接受整台 server 的简写。

<!-- /coderabbit-ai-generated:v1 -->

### 2.3 写入时校验（HTTP 400）

<!-- coderabbit-ai-generated:v1 -->

<!-- coderabbit-ai-generated-section:v1:d4b10776d8b6332de2a35fcb0fe4b34478fdceaa4fb5c4c27062666234a80f70 -->

| 情况 | `detail.code` |
|---|---|
| 同一个名字同时在 `enabled_tools` 与 `disabled_tools` | `tool_conflict` |
| 白名单里有未知工具或 server，或黑名单里有非具体工具名 | `unknown_tool` |
| `enabled_mcp_servers` 里有不可见的 server | `unknown_mcp_server` |

<!-- /coderabbit-ai-generated:v1 -->

"可见 server" = 工作区行 ∪ 该用户继承的用户级 server ∪ 内置浏览器 server ∪
`assets/mcp/` 预设。**内置工具名的准入集合**用
`bot_tool_names::KNOWN_TOOL_NAMES`（它就是为"部署关了某项能力但名字仍然合法"
而存在的），不是当前 registry 的实际内容——否则关掉执行面的部署没法提前配好
`execute_code`。

`<server>__<tool>` 形式的工具名：server 必须可见；tool 段在**该 server 的快照已
同步时**必须逐字在快照里（挡住 `gh__create_isssue` 这类拼写错误），未同步时只校验
形状（强校验会让"先配后同步"不可用）。

目录读取失败（`mcp_servers` / 用户级 server 读不出来）**不**降级成"空目录"：那是
503 `mcp_unavailable` / 500，而不是把一次存储抖动读成 400 `unknown_mcp_server`。

**为什么在写入时报错而不是回合时静默跳过**：配置写错了却表现成"工具面里少了
几个工具"，没人能定位。

### 2.4 生效时机：下一回合（装配点固定）

投影发生在 `conversation::spawn_run` 的**最后一段**：

```
内置工具 → 身份窄化（bots.tools_*）→ direct MCP 工具 → 【工作区裁剪】→
【exposure 装饰器】→ PTC 二次装配 → 计时装饰器 → Engine
```

三个约束决定了这个位置：

1. **必须在 direct 之后**：MCP 工具名到这一步才存在（预设还要走 `tools/list`）；
2. **必须在 PTC 二次装配之前**：`execute_code` 的 SDK 只导出**本回合真正允许**
   的工具（`render_sdk(surface)`）。裁剪放在它之后，脚本侧就还能调到被禁的工具；
3. **exposure 在 PTC 之前**：SDK 里每个工具的 docstring 来自同一个 `spec`，
   先压描述则脚本侧签名一起变小。

**读失败 = 空工具面（fail closed）**：`settings_for_workspace` 返回 `None` 只表示
"读失败"，此时本回合**一个工具都不暴露**——不知道用户禁用了什么时，"按默认装配"
等于把已禁用的工具还回去（违反验收口径）。"没有配置行"不是 `None`：存储层对没有行
返回默认值，两者在类型上就分得开。

配置只在**回合开始时读一次**（`WorkspaceStore::tool_settings`），所以：

- **运行中改配置 = 下一回合生效**，与 skills 的追加语义一致（
  `ThreadSettings::skills_hash` 决定"要不要往系统提示里追加一段"，已发的历史
  永不重写）；
- 回合内不会再读库，一个回合看到的工具面是自洽的（`ToolSurface` 每步抓快照，
  但 registry 整个回合不变）。

### 2.5 `tool_exposure_mode`：两个词表收敛

现存三套词表，本 ADR 收敛为**同一个枚举的两个拼写**：

| 出处 | 取值 | 现在 |
|---|---|---|
| `mcp_presets::ToolExposureMode`（Rust） | `summary` / `full` | 保留；`parse` 额外接受 `detailed`（= `full`） |
| `apps/web` MCP 表单 | `summary` / `detailed` | 不变 |
| `assets/plugins/*/plugin.json` | `summary` / `detailed` | 不变（此前 Rust 侧会拒绝 `detailed`） |
| **工作区配置** | `detailed` / `compact` | 新增 |

工作区级的 `compact` **不**复用预设的 `summary`：预设的 `summary` 是"160 字上限
的摘要"（还是一段话），`compact` 是"一行"（≤ 80 字、省略号计入上限，且换行压平）。两者可以同时
存在（预设先 `summary`，工作区再 `compact`），语义上后者更狠，取交集没有歧义。

`schema` 两种模式下都**原样保留**：模型要靠它传参，压 schema 等于让调用失败。

### 2.6 与 pack / manifest（ADR 0029）的边界

ADR 0029 的 `manifest.toml` 里 `[[tools]]` 声明的是"这个 pack 提供哪些工具"，
**不是"某个工作区启用哪些"**。本 ADR 的配置是**实例级**（用户数据），manifest 是
**包级**（代码）。两者在 `ToolRegistry` 合流，顺序是：

```
pack 声明（代码）→ registry 注册（含部署能力门禁）→
bot 的作用域（数据）→ 工作区的作用域（数据）→ 暴露模式
```

因此本 ADR 不改 manifest schema，也不让 pack 决定默认启停——pack 若要"默认关"，
走部署门禁（`enabled: false` + `reason`，预设/插件已有的机制）。

## 3. 代价

- 多一张表、两个接口、一层装饰器；回合装配多一次读库（每回合一次，不是每步）。
- "名字里有 `__` = MCP 工具"是**约定而非类型**：将来若有内置工具名带 `__`，
  它会在 `enabled_mcp_servers` 非空时被一起下线（fail closed）。加这种名字时
  必须同时改这里。
- **已知旁路（不在本 ADR 的范围内，记在这里）**：沙箱里的 MCP wrapper
  （`tools/` 包 + `mcp_client.call_tool(server, tool)`）是按**工作区**生成的
  （`mcp_overlay::install_workspace_tools`），它的 `ExcludedTools` 目前只由
  `binding=direct` 填充，不读本 ADR 的配置。所以 `execute_code` 仍开启时，脚本可以
  绕过模型工具面直接 import wrapper 调用被禁的工具。补齐它需要把"本回合允许面"
  下沉到 overlay/客户端的调用校验（overlay 是工作区级、不是回合级，还要在配置
  变更时重新生成），属于独立的设计改动，放在后续 ticket。
- 白名单与 `bots.tools_allow` 是**两个正交作用域**，都非空时取交集。用户可能
  困惑"为什么 bot 允许但工作区不允许"——这是刻意的（工作区是更外层的边界）。
- **零交集不回退**：`bots.tools_allow` 与注册表零交集时回退成全集并 WARN（issue #60，
  安装期准入的后果），工作区白名单**不回退**——交集为空就是空工具面（provider 不
  发 `tools` 字段）。工作区是更外层的限制，"想限制"不该变成"全部放开"。
- `compact` 会丢掉描述里的细节，某些工具的调用正确率可能下降；默认 `detailed`
  保证升级不改行为。

## 4. 非目标

- 不做**每线程**覆盖（下一步需要时是第二张表 + `threads.settings` 引用）。
- 不做"按角色（role）裁剪"：dsalpha 的 `tool_surface` 有 role 维度，roostbot 的
  角色就是 bot 的 `tools_allow`。
- 不改插件/预设的启停存储：`mcp_servers.enabled` / `skills.enabled` 已存在，
  `enabled_mcp_servers` 是更外层的白名单，不是它们的替代。
- 不提供 UI：`apps/web` 不动（前端是契约，本 PR 只加后端形状，并按 AGENTS 规则
  1 在 PR 里引用现有调用点）。

## 5. 何时重估

- 出现"同一用户多个工作区想共用一份配置"的真实需求 → 加用户级默认表，工作区级
  退化成覆盖；
- `compact` 后工具调用错误率上升（`tool.call` 的 `outcome=error` 占比）→ 调整
  字符上限或改为"仅压缩高频工具"；
- 回合装配里出现第三个裁剪作用域 → 把三处合成一个 `ToolSurfacePolicy` 类型，
  而不是继续串行叠加。
