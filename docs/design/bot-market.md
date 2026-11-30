# Bot 市场与工具面

内置 Bot 市场（`/api/v1/market/bots`）的目录是**代码**：`assets/bot-market/catalog.json`
被 `include_str!` 编进二进制，同一个 build 的所有部署提供同一份目录。安装 = 把模板的
persona / skills / tools 复制成用户工作区里的一条 bot，目录之后再改也不回写副本。

这份文档记录两件容易被"看起来能跑"掩盖的事实：

1. **工具名映射**（issue #60）：目录里的 `template.tools` 是 dsalpha 旧名，安装 /
   修复时必须翻译成本部署 registry 的名字，否则 `narrow_tools` 会把 Bot 窄化成
   "两个恰好同名的行情工具"；
2. **默认身份**（issue #61）：普通新建对话**不自动绑 Bot**，工具全量；只有显式
   `bot_id` 的入口（Bot 卡片 / `/chat?bot=`）才绑定。

实现分别在 `crates/roostbot-api/src/bot_tool_names.rs`、`bot_market.rs` 与
`bot_resolver.rs`。

## 1. 目录是数据，registry 是事实

`assets/bot-market/catalog.json` 保留 dsalpha 的旧工具名。**我们没有把目录里的名字
改成 roostbot 名字**，而是在安装时统一映射，理由：

- 同一张映射表必须同时服务**新安装**与**存量 Bot 行**（启动时修复）。只改目录
  不能修复已经装出来的 Bot，映射表无论如何都要存在；
- 目录与 registry 解耦：registry 增减工具时只改 `bot_tool_names.rs` 一处，
  不用重写 71 个模板；
- 旧名保留在目录里，等于把"这些模板来自 dsalpha"的出处留在数据中；详情页会
  显示**映射后**的工具面，用户不会看到不可用的名字。

### 1.1 映射表

| dsalpha 旧名 | roostbot 名字 | 处理 |
|---|---|---|
| `get_quote` | `get_quote` | 同名，保留 |
| `get_daily_prices` | `get_daily_prices` | 同名，保留 |
| `get_market_overview` | `get_market_overview` | 同名，保留 |
| `agent_output` | `publish_artifact` | 语义等价：把工作区文件发布成制品 |
| `ShowWidget` | `show_widget` | 语义等价，只是名字改成注册表的蛇形拼法（#184） |
| `GetPreviewUrl` | `get_preview_url` | 同上 |
| `get_company_overview` | — | 没有对应的行情读接口，丢弃 |
| `get_market_movers` | — | 没有涨跌幅榜接口，丢弃 |
| `screen_stocks` | — | 没有条件筛选接口，丢弃 |
| `WebSearch` | `web_search` | 语义等价：映射到 #176 的网页搜索工具 |
| `WebFetch` | — | 需要正文抽取；本部署只有搜索摘要+链接，丢弃 |

"没有对应接口"的判断见 `crates/roostbot-tools/src/market.rs` 的模块文档；不把旧名
硬套到语义不同的工具上（例如 `WebFetch` → `run_command`），否则模型会拿到错误的
工具签名。

### 1.2 准入集合

`KNOWN_TOOL_NAMES` 是当前部署可能注册的 **39 个**工具名：

| 族 | 名字 |
|---|---|
| 文件 | `read_file` / `write_file` / `edit_file` / `grep` / `list_dir` |
| 执行 | `run_command` / `execute_code` |
| 子代理 | `spawn_agent` / `send_message` / `wait_agent` / `close_agent` |
| 计划 / 能力 | `update_plan` / `ask_user` / `thread_status` / `schedule_wakeup` / `publish_artifact` |
| 交付制品 | `show_widget` / `get_preview_url` |
| 知识库 | `list_knowledge_notes` / `read_knowledge_note` / `write_knowledge_note` / `search_knowledge_base` |
| 房间 | `list_rooms` / `read_room` / `post_to_room` |
| Bot / 交棒 | `list_bots` / `create_bot` / `delegate_to_analyst` / `report_to` |
| 行情 | `get_quote` / `get_daily_prices` / `get_market_overview` |
| 图表标注 | `draw_chart_annotation` / `manage_chart_annotations` |
| 研究（#176） | `web_search` / `news` / `portfolio` / `knowledge_search` / `workspace_history` |

它是**准入集合**，不是某个部署的实际 registry：执行面或行情上游关掉时这些名字
仍可留在 allow 里（能力打开后自然生效）；运行时仍以 `bot_resolver::narrow_tools`
对实际注册表求交集为准。MCP direct 工具（`mcp__…`）是动态名字，不在准入集合里，
存量修复会原样保留。

## 2. 安装路径（严格映射）

`POST /api/v1/market/bots/{slug}/install`：

1. 目录里的 `tools_allow` 逐个查 `LEGACY_TOOL_ALIASES` / `KNOWN_TOOL_NAMES`；
2. 映射结果去重、保序写进新 Bot；
3. 映射不上的名字进安装响应的 `dropped_tools`，并记 `WARN` 日志；
4. **映射后为空而输入非空** → 写空列表（= 全部工具），响应里带 `warnings`：
   `模板里的工具名全部无法映射，已写空白名单（= 全部工具）`。

空 allow 在 `narrow_tools` / `is_tool_allowed` 里的语义是**全集**；这条兜底保证
"一个名字都没映射上"不会变成"一个工具都不能用"。

运行时的第二道保险：`narrow_tools` 发现 `allow` 非空、但与**实际注册表**零交集
（例如某部署把整族能力都关了），也原样返回全集并记 `WARN`。安装时的准入集合
`KNOWN_TOOL_NAMES` 包含可选能力（执行面 / 行情），实际是否注册由部署决定；
第二道保险覆盖"准入集合里有、但这个部署没注册"的极端情况。

201 响应的新增字段都是可选的（旧消费方不受影响）：

```json
{
  "install_id": "…",
  "bot": { "bot_id": "…", "name": "…", "workspace_id": "…" },
  "dropped_tools": ["WebSearch", "get_company_overview"],
  "warnings": []
}
```

## 3. 存量 Bot 行（启动时一次性修复）

`bot_tool_names::repair_installed_bots` 在 `apps/server/src/main.rs` 启动时调用，
跨用户扫描活 Bot（同一张映射表，宽松模式）：

- 只处理**已知旧名**：有映射的写回新名，无映射的丢弃；
- **不认识的名字原样保留**——用户自己配置的 `mcp__…` / 新工具不能被一次修复清掉；
- 结果为空而原来非空 → 写空 allow（= 全量），记 `WARN`；
- 只在实际发生变化时写库，因此**幂等**：第二次启动 `updated == 0`；
- 修复失败只 `WARN`，不拦启动。

启动修复的扫描上限是 10,000 行活 Bot（每用户上限 20，正常部署远小于此）。

## 4. 默认身份（issue #61，方案 A）

`bot_resolver::resolve_turn_bot`：

| 线程状态 | 行为 |
|---|---|
| 带 `bot_id` | 用该 Bot；paused → 409 `bot_paused` |
| 带 `bot_id` 但 Bot 已删 / 不属于用户 | **改绑**到地方默认（Home 懒创建 CoS；其它工作区取最老的 analyst） |
| **没有** `bot_id` | **不绑 Bot**：generic roostbot，工具全量（31），system 无身份段 |

显式入口在 `POST /api/v1/threads` 里带 `bot_id`（Bot 卡片 / `/chat?bot=`），
创建时就写进线程，第一条消息便以该身份跑。省略 `bot_id` 时：

- 不落到"工作区最新的 analyst"（旧行为会把普通对话静默窄化）；
- 不懒创建 Home CoS；
- 已经是 legacy（`bot_id = null`）的线程第一次使用也不会被盖章。

`bot_id` 必须是当前用户自己的、且属于该工作区的 Bot：不存在 / 别人的 → 404
`bot_not_found`，跨工作区 → 400 `bot_workspace_mismatch`。

显式绑定的线程由 issue #57 的会话 system 注入身份段（name / role / persona，
位于基础提示之后）；generic 线程没有身份段，system 与引入身份之前逐字节一致。

## 5. 测试

- `bot_tool_names`：映射表、未知丢弃、全空兜底、修复幂等、每个模板映射后
  `tools_allow ⊆ KNOW_TOOL_NAMES` 且非空；
- `bot_market`：安装写入的是映射后的名字、详情页展示映射后的工具面；
- `bot_resolver`：无身份 → `None`、显式 `bot_id` 生效、删除后改绑、全量 31 工具；
- `apps/server/tests/bot_identity.rs`：`POST /threads` 不带 `bot_id` → 201 无身份、
  首回合不盖章；带 `bot_id` → 绑定且首回合使用它的模型。
