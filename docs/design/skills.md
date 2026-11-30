# 技能（Skills）：资产、列表合并、消息级注入

本文回答五件事：内置技能**从哪来**、`GET /skills` **返回什么**、消息里的
`skills: [...]` **怎么进上下文**、模型**怎么按需取内置技能的正文**，以及
**新增一个技能要改哪里**。

配套阅读：`docs/design/skills-alignment.md`（用户级 / 工作区级技能与物化，T7a）、
`docs/design/prefix-cache.md`（前缀缓存的不变量）、
`crates/roostbot-api/src/message_skills.rs`（实现与逐条理由）。

## 1. 三层技能，一份可见性规则

| 层 | 真相 | 谁可写 | 入选 `GET /skills` |
|---|---|---|---|
| **platform（内置）** | `assets/skills/<name>/SKILL.md`，`include_str!` 编进二进制 | 只能改代码 | `origin = "platform"`，恒可见 |
| **user** | `skills` 表，`workspace_id IS NULL` | 用户 | `origin = "user"` |
| **workspace** | `skills` 表，带 `workspace_id`；外加 agent 在沙箱里自装的目录 | 用户 / agent | `origin = "workspace"` |

可见性只有一条规则：**上层的同名行遮住下层，被遮住的那一层不出现在列表里**。
遮住别人的那一行带 `shadows_inherited = true`（前端据此禁掉"移到所有工作区"）。

```
workspace  >  user  >  platform
```

- `GET /skills`（不带 `workspace_id`）：platform + user 两层；user 同名行遮住内置。
- `GET /skills?workspace_id=`：platform + user + workspace 三层，按上表合并，
  再附上 agent 自装目录（`source: "agent"`，`origin: "workspace"`）。
- `GET /skills?all_scopes=true`：用户级 + 各工作区的行（不合并），任何一层出现过的
  名字都遮住内置项。
- 停用（`enabled = false`）**仍然遮住**下层：它不是不存在，只是没启用。
  `include_disabled=false` 时停用行不出现，它下面那一层也不会漏出来。

内置技能是**只读**的：`enabled` 恒 `true`、`editable = false`、
`deletable = false`、`disabled_scope = null`、`plugin_id = null`。
它们**不占配额**（`GET /skills/limits` 的 `used` 只数 DB 行）。

### 列表行的形状（前端 `SkillInfo`）

沿用 `feat/shape-p2b` 的字段，platform 行只是换了 `origin`：

```json
{
  "name": "morning-note",
  "scope": "platform",
  "origin": "platform",
  "tool_count": 0,
  "tools": [],
  "plugin_id": null,
  "disabled_scope": null,
  "shadows_inherited": false,
  "source": "platform",
  "description": "Daily research briefing on what moved overnight, …",
  "size_bytes": 6494,
  "file_count": 1,
  "entry": "SKILL.md",
  "command": null,
  "allowed_tools": [],
  "confirmed": true,
  "enabled": true,
  "editable": false,
  "deletable": false,
  "created_at": null,
  "updated_at": null
}
```

响应仍然是 `{ scope, items, skills }`（两个键同值）：前端
`ChatAgent/utils/api/skills.ts::getSkills` 读 `data.skills`，Plugins 页按
`origin` 分组（`platform` 落进 `builtIn` 分组），因此**内置技能无需改前端**就能展示。
`GET /skills/{name}/content` 对内置技能同样可用（整份 SKILL.md，`scope: "platform"`），
详情面板不会空。

## 2. 迁移全景：dsalpha 44 个迁入 + 1 个新写

### 计数口径（44 迁入 = 原有 8 + 本批 36，另加 #177 的 `equity-research`）

issue #21 的盘点：dsalpha 共 44 个 SKILL.md，已迁 8 个，剩余 36 个。按仓库复核
（2026-11-28）：

```bash
find /Users/hjx/dsalpha/plugins -name SKILL.md | wc -l    # 44
```

44 个，分布在 9 个插件包中的 7 个（`a-share` 4、`alternative_data` 3、
`langalpha_deliverables` 9、`langalpha_research` 21、`langalpha_service` 3、
`sec-filings` 2、`trading-desk` 2；`langalpha_market_data` / `yfinance` 只有 MCP
server、没有技能）。**本仓现有 45 个平台技能：迁移自 dsalpa 的 44 个（原有 8 +
本批 36），外加 #177 为投资工作流新写的 `equity-research`（见本节末尾）。**

### 去重与冲突

- **同名的 8 个跳过**，保留本仓已按真实工具改写过的版本：
  `3-statements`、`chart-annotation`、`company-profile`、`earnings-analysis`、
  `earnings-preview`、`market-watch`、`morning-note`、`research-conventions`。
- **跨包同名冲突本批没有触发**：44 个名字在 dsalpha 里唯一，一个名字只在一个包里。
  `langalpha_research > langalpha_service > 其它` 的取用顺序因此没有实际用到，
  但口径留在这一节，后续真的撞名时按它取。
- 目录名 = frontmatter `name`，全部小写 kebab-case、全局唯一（测试
  `all_assets_are_embedded_and_named_consistently` 钉住）。

### 本批迁入的 36 个

"真实工具"列只列本部署**确实存在**的工具（前三四个；完整清单见
`crates/roostbot-tools/src/*.rs`）；"缺口"列就是资产正文开头
`## Availability in this deployment` 那一段要说的东西。

| 资产 | dsalpha 包 | 用到的真实工具 | 缺口（Availability 里写明） |
|---|---|---|---|
| `a-share-dragon-tiger` | `a-share` | `get_quote`, `get_daily_prices`, `get_market_overview` | 龙虎榜 / 席位 / 资金流（无 aktools；可选 astock 只覆盖行情） |
| `a-share-fundamentals` | `a-share` | `get_quote`, `get_daily_prices`, `get_market_overview` | 财报比率 / 研报 / 公告（无 aktools；可选 astock 覆盖三大表） |
| `a-share-limit-up` | `a-share` | `get_quote`, `get_daily_prices`, `get_market_overview` | 涨停 / 跌停 / 炸板池（无） |
| `a-share-market-review` | `a-share` | `get_quote`, `get_daily_prices`, `get_market_overview` | 涨跌家数 / 板块轮动 / 北向资金（无） |
| `browser` | `alternative_data` | `run_command` | 浏览器工具 / `agent-browser` CLI（无，能力开关默认关） |
| `catalyst-calendar` | `langalpha_research` | `get_quote`, `get_daily_prices`, `get_market_overview`, `read_file` | 财报与宏观日历、`WebSearch`/`WebFetch`（无） |
| `check-deck` | `langalpha_research` | `execute_code`, `publish_artifact` | issue 分类参考文件（未随二进制）；pptx 抽取 / 渲染脚本现在随 `pptx` 技能发布（`.agents/skills/pptx/scripts/`） |
| `check-model` | `langalpha_research` | `execute_code` | 参考文件（未随二进制）；xlsx `recalc.py` / `audit.py` 现在随 `xlsx` 技能发布 |
| `competitive-analysis` | `langalpha_research` | `execute_code` | 无数据工具；框架 / 单元经济参考文件未随二进制 |
| `comps-analysis` | `langalpha_research` | `get_quote`, `get_daily_prices`, `get_market_overview`, `read_file` | fundamentals / 共识 / 10-K（无） |
| `dcf-model` | `langalpha_research` | `get_quote`, `get_daily_prices`, `get_market_overview`, `read_file` | fundamentals / 宏观 / beta / ERP（无） |
| `docx` | `langalpha_deliverables` | `write_file`, `run_command`, `execute_code`, `publish_artifact` | 无（scripts/ 5 份、python-docx / pandoc / soffice 都在镜像里） |
| `html-report` | `langalpha_deliverables` | `run_command`, `execute_code`, `publish_artifact`, `show_widget` | 无（整页报告落文件；内联摘要走 `show_widget`） |
| `idea-generation` | `langalpha_research` | `get_quote`, `get_daily_prices`, `get_market_overview`, `read_file` | `screen_stocks`、float / 空头 / 新闻（无） |
| `impact-analysis` | `langalpha_research` | `get_quote`, `get_daily_prices`, `get_market_overview`, `read_file` | 财报 / 宏观序列 / 评级变动 / screener（无） |
| `initiating-coverage` | `langalpha_research` | `get_quote`, `get_daily_prices`, `get_market_overview`, `read_file` | filings / 共识 / peer 数据（无）、`Task`（改 spawn_agent） |
| `inline-widget` | `langalpha_deliverables` | `show_widget` | 无 |
| `interactive-dashboard` | `langalpha_deliverables` | `get_quote`, `get_daily_prices`, `get_market_overview`, `read_file`, `get_preview_url`, `run_command` | YF MCP（无）；Playwright 在镜像里、Docker 不在（改用 `run_command` 起进程 + `get_preview_url`） |
| `langalpha-doc` | `langalpha_service` | `read_file`, `write_file`, `list_dir`, `run_command` | 上游平台文档差异（记忆挂载、聊天 App、workflow 目录） |
| `market-regime` | `trading-desk` | `get_quote`, `get_daily_prices`, `get_market_overview`, `execute_code` | movers / screener / 经济日历 / `WebSearch`（无） |
| `model-update` | `langalpha_research` | `execute_code` | 无脚本缺口（xlsx `insert.py` / `recalc.py` 随 `xlsx` 技能发布） |
| `onboarding` | `langalpha_service` | `get_quote`, `get_daily_prices`, `get_market_overview`, `read_file` | 券商连接器（可选、未配置就没有）、Market brief、`WebSearch`、问题卡与建工作区工具（无） |
| `pdf` | `langalpha_deliverables` | `write_file`, `run_command`, `execute_code`, `publish_artifact` | 无（scripts/ 5 份、pdfplumber / poppler / pypdf / qpdf 都在镜像里） |
| `portfolio-diagnosis` | `langalpha_research` | `get_quote`, `get_daily_prices`, `read_file`, `list_dir` | yfinance 价格 / 公司信息 MCP（无） |
| `pptx` | `langalpha_deliverables` | `write_file`, `run_command`, `execute_code`, `publish_artifact` | 无（scripts/ 3 份、pptxgenjs / python-pptx / soffice 都在镜像里） |
| `run-workflow` | `langalpha_service` | `read_file`, `write_file`, `execute_code`, `spawn_agent` | `RunWorkflow` / `TaskOutput`（无）→ `spawn_agent` 手工扇出 |
| `sec-filing-review` | `sec-filings` | `get_daily_prices`, `read_file`, `execute_code` | `secedgar` MCP（无） |
| `sec-ownership` | `sec-filings` | `get_daily_prices` | `secedgar` MCP（无） |
| `sector-overview` | `langalpha_research` | `execute_code` | 无数据工具；分行业参考文件未随二进制 |
| `sepa-trend-template` | `trading-desk` | `get_quote`, `get_daily_prices`, `get_market_overview`, `execute_code` | `screen_stocks` / `get_company_overview`（无） |
| `thesis-tracker` | `langalpha_research` | `get_quote`, `get_daily_prices` | 无数据工具；sector-signals 参考文件未随二进制 |
| `trade-pitch` | `langalpha_research` | `get_quote`, `get_daily_prices` | 无数据工具；expression / judgment 参考文件未随二进制 |
| `ui-design` | `langalpha_deliverables` | `show_widget` | 无（纯设计口径） |
| `web-scraping` | `alternative_data` | `run_command`, `execute_code` | `scrape_page` / `scrape_pages`、Scrapling（无） |
| `x-api` | `alternative_data` | `get_daily_prices` | X 五个 MCP 工具 + vault token（无） |
| `xlsx` | `langalpha_deliverables` | `write_file`, `run_command`, `execute_code`, `publish_artifact` | 无（scripts/ 5 份、openpyxl / ironcalc / soffice 都在镜像里） |

跳过的 8 个是本仓既有资产：它们不引用任何不存在的工具，因此没有 Availability 段；
用到的工具直接看资产正文（口径见 `docs/design/skills.md` 的历史版本）。

### #177 新写：`equity-research`

`equity-research` 不是从 dsalpa 的 `SKILL.md` 逐字迁来的（dsalpha 里没有同名资产，
只有 `equity_analyst` 子代理角色模板），而是按它的方法论、用本部署真实工具名写的
**单票研究流程**：持仓/历史 → 新闻/公告 → 行情与计算 → 估值/风险 → 报告。

- 真实工具：`portfolio`、`workspace_history`、`knowledge_search`、`read_file`、
  `list_dir`、`grep`、`news`、`web_search`、`get_quote`、`get_daily_prices`、
  `get_market_overview`、`execute_code`、`publish_artifact`；
- Availability 段点名没有的基本面/财报/期权/日历数据与正文抽取；
- `equity-analyst` 子代理角色把它与 `research-conventions` 一起预载，因此
  `load_skill` 能按名字命中（角色目录单测在 `subagent_roles::tests`
  `every_preloaded_skill_resolves_to_a_platform_skill`）。

### 不可用能力清单（Availability 段逐个点名）

| 能力 | 本部署状态 | 影响的资产 |
|---|---|---|
| `WebSearch` / `WebFetch` | `web_search` 已有（#176）；`WebFetch` 的整页正文抽取没有，搜索只返回摘要与链接 | 仍受影响的研究类、`catalyst-calendar`、`market-regime`、`onboarding` |
| `get_company_overview` / `screen_stocks` | 没有基本面 / 筛选工具 | `comps-analysis`、`dcf-model`、`idea-generation`、`impact-analysis`、`sepa-trend-template`、`market-regime` |
| yfinance 系 MCP（`yf_price` / `yf_fundamentals` / `yf_analysis` / `yf_market` / `search_tickers`） | 未随仓库发布 | `portfolio-diagnosis`、`interactive-dashboard`、`dcf-model`、`onboarding` |
| `get_sec_filing` / `secedgar` MCP | 没有 filings 工具 | `sec-filing-review`、`sec-ownership`、`comps-analysis`、`impact-analysis` |
| `get_earnings_calendar` / 经济日历 | 没有日历工具 | `catalyst-calendar`、`onboarding`、`interactive-dashboard` |
| `get_options_chain` / 空头 / float / 内部人 | 没有对应数据面 | `trade-pitch`、`idea-generation`、`impact-analysis` |
| AKShare `aktools` MCP（涨停池 / 龙虎榜 / 资金流 / 研报 / 公告） | 没有；可选 `astock-data` 连接器只覆盖行情与三大表 | `a-share-*` 四个 |
| `scrape_page` / `scrape_pages` / Scrapling | 没有 | `web-scraping` |
| X 五个 MCP 工具 + vault token | 没有 | `x-api` |
| `agent-browser` / 浏览器工具 | 能力开关默认关，工具面里没有 | `browser`、`interactive-dashboard` |
| `RunWorkflow` / `TaskOutput` / `.agents/workflows/` | 没有工作流执行器 | `run-workflow` |
| `Task` / `agentType` | 子代理用 `spawn_agent` / `wait_agent` / `send_message` / `close_agent` | `initiating-coverage`、`run-workflow` |
| `AskUserQuestion` / `manage_workspaces` | 没有问题卡、也没有建工作区的工具：问题写在回复里，工作区由用户在 App 里建 | `onboarding` |
| dsalpha 的 `references/` / `scripts/` / `assets/` 附件 | 交付类 8 个技能的 `scripts/` 与 `references/` 随二进制发布并物化到 `.agents/skills/<x>/`；研究类资产仍只有 SKILL.md | 研究类带参考文件的资产（`check-deck`、`sector-overview` 等） |
| 券商连接器 | 可选，未配置就没有 | `onboarding`、`portfolio-diagnosis` |

### 工具名改写规则

逐条按 `crates/roostbot-tools/src/*.rs` 的 `*_TOOL` 常量与注册表改：

| dsalpha 写法 | 本仓写法 | 说明 |
|---|---|---|
| `Read` / `Write` | `read_file` / `write_file` | 文件工具还有 `edit_file` / `grep` / `list_dir`（见 `docs/design/file-tools.md`） |
| `Bash` | `run_command` | 有执行面才注册；沙箱里没有时不要假装跑过 |
| `ExecuteCode` | `execute_code` | 沙箱 Python；`from roostbot_tools import <tool>` 可反调工具 |
| `Edit` | `edit_file` | 精确替换一段文本；默认要求恰好匹配一次，`replace_all` 改全部 |
| `Grep` / `Glob` / `LS` | `grep` / `list_dir` | 内容搜索走 `grep`（无需拼 bash），文件名模式用 `list_dir` + `glob` 参数 |
| `Task` / `agentType` | `spawn_agent` / `wait_agent` / `send_message` / `close_agent` | 子代理是后台回合，不是脚本里的 `agent()` |
| `ShowWidget` / `GetPreviewUrl` | 本仓真有（`show_widget` / `get_preview_url`，见 §工具面） | 名字改蛇形，语义不变 |
| `get_quote` / `get_daily_prices` / `get_market_overview` | 同名保留 | 本仓真有 |
| `draw_chart_annotation` / `manage_chart_annotations` | 同名保留 | 本仓真有 |
| `get_company_overview` / `screen_stocks` / `get_sec_filing` / `get_options_chain` / `get_earnings_calendar` / `yf_*` / `scrape_page*` / `search_posts` / `search_interfaces` / `get_data` / `RunWorkflow` | **删除调用，写进 Availability** | 不编造替代工具名 |

另外两条口径：

- **证据标签统一到 `research-conventions` 的闭集**：dsalpha 的 `fact` 改成
  `reported`，`assumption` 改成 `model-derived`（`research-conventions` 的
  §1 那张表是唯一来源）。
- **附件指针改成工作区路径**（#184 起）：8 个交付类技能的 `scripts/` 与
  `references/` 随二进制发布，物化在 `.agents/skills/<x>/`。但 `run_command`
  拒绝 `.agents/`（ADR 0030 / ADR 0033），所以正文统一写
  「`read_file` 读 `.agents/skills/<x>/scripts/<name>.py` → `write_file` 落
  `<task>/scripts/<name>.py` → `run_command python <task>/scripts/<name>.py`」，
  参考文件同理落 `<task>/references/`。`references/` / `scripts/` 不再写
  `(a reference file not shipped here)`；那句只保留给**没有随二进制发布**的
  研究类资产（`check-deck`、`check-model`、`model-update` 等）。

### 测试口径

- `platform_skills::tests::all_assets_are_embedded_and_named_consistently`：
  45 个资产、名字唯一、frontmatter `name` == 目录名、`description` 非空、
  排序固定。
- `platform_skills::tests::assets_do_not_claim_missing_tools_outside_availability`：
  **先切掉 Availability 段**再查不存在的工具名——缺口写进 Availability 是要求，
  切掉之后还出现就是"假装能调用"。
- `platform_skills::tests::every_skill_names_its_gaps_or_claims_nothing`：
  正文引用了未随二进制发布的附件，就必须有 Availability 段。
- `routes::skills::platform_tests`：列表默认返回 45 行、遮住一层后仍是 45 行
  （用户行补位）、停用后 44 行。
- `conversation::tests::newly_migrated_skills_inject_their_real_bodies` 与
  `routes::threads::message_skill_tests::newly_migrated_skills_are_accepted_by_send`：
  `SendBody.skills: ["dcf-model", "sec-filing-review"]` 能过路由，且尾部那条
  临时消息里是这两份真实正文（含 Availability 段）。

## 3. 消息级技能：`skills: [...]`

### 请求

```json
POST /api/v1/threads/{thread_id}/messages
{ "message": "标一下 205 这条线", "skills": ["chart-annotation"] }
```

- 每条消息**最多 3 个技能**，第 4 个是 400 `too_many_skills`。
- 名字去空白、大小写不敏感去重；非法字符（`/`、`\\`、`.` 开头…）是 400
  `unknown_skill`（它本来也不可能是一个技能）。
- 两层都没有 → 400 `unknown_skill`（`{code, skill, message}`），
  且**发生在建线程、占回合槽之前**：被拒的发送不留下线程、不占 run。
- 缺省 / 空数组 = 不带技能，请求体与消息形状与从前**逐字节相同**（有快照测试）。
- `additional_context` 里 `{"type":"skills",…}` 仍然整项忽略——消息级技能只走
  `skills` 字段，避免两条语义不清的入口。

> 前端现状：`MarketView` 把 `skills: ['chart-annotation']` 放进导航 state，
> `ChatView` 又把它合进 `additional_context`（`{type:"skills"}`）。
> 本批**没有改前端**，所以行情页目前仍走 ignored 的上下文类型；
> 要让它生效，前端把同一个数组放进请求体的 `skills` 字段即可（后端已就绪）。

### 解析顺序

```
<workspace>/.agents/skills/<name>/SKILL.md   ← 用户级 + 工作区级 + agent 自装（物化产物）
        ↓ 没有
assets/skills/<name>/SKILL.md                ← 内置资产（编译进二进制）
```

只读**入口文件**（`SKILL.md`）。需要更深的内容由模型自己 `read_file`——请求体
不该触发任意文件读取，也不该把 `references/` 一起灌进上下文。

### 注入落点

解析出的正文被追加成**本轮历史的最后一条 user 临时消息**：

```text
system  ……会话级头部（逐字节稳定，不因技能变化）……
user    "之前的对话"
assistant "……"
user    "标一下 205 这条线"                    ← 本轮正文（items 里的那条）
user    <skill name="chart-annotation">        ← 本模块注入，只在这一轮
        …SKILL.md 正文（已剥 frontmatter，≤ 48 KiB，超了标"已截断"）…
        </skill>
```

三条硬约束：

1. **不是 system**：系统消息是请求第 0 条，改它 = 整段前缀缓存失效。
2. **不落 items**：`load_history` 从 items 投影，所以下一轮的历史、
   `GET /threads/{id}`、前端气泡里都没有技能正文。技能是"这一轮的做法"，
   不是用户说过的话。
3. **被识别为 ephemeral**：`roostbot_agent::prefix_diag::EPHEMERAL_MARKERS` 认
   `<skill name=` 这个开头，`stable_prefix_hash` 因此不含技能正文。技能正文出现
   在尾部，只影响尾部那几个 token。

### 与 prefix 缓存的账

- 不带技能：请求与从前完全一致（快照测试锁住）。
- 带技能：稳定前缀（system + tools + 历史到第一条 ephemeral）**不变**；新增的只有
  尾部一条消息。下一轮这条消息不在历史里，所以下一轮的前缀 = 上一轮去掉技能尾部
  之后的部分 + assistant 回复，缓存仍然能命中到"用户那句话"为止。
- 会话级技能**清单**（`skills_prompt`，每回合一条 system）不受本特性影响：
  清单仍然只说"有哪些技能、正文怎么取"（内置用 `load_skill`、工作区文件用
  `read_file`，见 §4），正文的按需注入由本特性承担。

### 在跑线程

线程正在跑时，消息进收件箱（`inbox`），而收件箱只存文本：技能正文是**回合级**
注入的，没法随 `steer` 插进正在跑的那一步。所以这种消息直接 409
`skills_unsupported_while_running`（与图片同一个理由：宁可让用户重发，也不要
静默丢掉他点名要的东西）。

### `/retry`

没有实现。本仓库目前没有 `POST /threads/{id}/retry` 路由（前端 retry 走"重新
POST 最后一条 user 消息"），所以"retry 也接受 skills"是可选项，等这条路由落地时
把 `skills` 一起带下去即可。

## 4. 内置技能的发现与加载

### 发现：物化后的文件 + 清单

会话 system 里的技能清单由 `conversation::turn_skill_prompt` 合并（T8b 的
`sync_session_system` 每回合算一次）。issue #91 起平台技能也物化：

```
用户 DB（user 级） → 工作区 DB（workspace 级） → agent 自装（物化目录）
        ↓ 同名遮住
平台内置（PLATFORM_SKILLS，45 个）→ `.agents/skills/<name>/SKILL.md`
```

- 平台内置写进工作区，内容按**整棵文件树**的 sha256 比对，变才写；目录清单在
  `.roostbot/skills-manifest.json`。GC 只删这份清单里登记过、且不再启用的目录；
- 一个平台技能不止一份 `SKILL.md`（#184）：交付类技能还带 `scripts/*.py` 与
  `references/*`，物化时整棵树落到 `.agents/skills/<name>/` 下，多余文件被
  `prune_extra_files` 清掉（含 `__pycache__`）。`size` / `file_count` 按真实文件
  集算，不再是恒定的 1；
- 同名时上层遮住内置项——与 `GET /skills` 的 shadow 语义完全一致：
  工作区 > 用户 > platform，**停用的 DB 行也遮住**（"停用不是不存在"），
  文件与清单都以用户版本为准；
- `bots.skills` 非空时，清单与 `load_skill` 都按同一张白名单收窄；
- 清单头是 dsalpha 的 `## Available Skills`，激活方式是读
  `.agents/skills/{name}/SKILL.md`。用户/工作区/agent 自装在 `### Your skills`。
  `load_skill` 仍可按名字取正文，但不再是内置技能的唯一入口。

平台目录对文件工具只读（`write_file` / `remove` 拒绝）。用户技能与 agent 自装
不在平台清单里，GC 不会删它们。

### 加载：`load_skill(name)`

实现：`crates/roostbot-tools/src/skills.rs`（工具与 `SkillCatalog` 窄接口）+
`crates/roostbot-api/src/skill_catalog.rs`（三层解析）。

```json
{ "name": "market-watch" }
```

解析顺序（`ApiSkillCatalog::load`）：

```
<workspace>/.agents/skills/<name>/SKILL.md   ← 用户/工作区 DB 的物化产物 + agent 自装
        ↓ 没有
工作区 DB 行 → 用户 DB 行                     ← 回源 SkillStore（物化缺失时兜底）
        ↓ 没有
assets/skills/<name>/SKILL.md                ← 平台内置（编译进二进制）
```

- **返回正文**：磁盘/DB 用 `skills_sync::strip_frontmatter`，内置用
  `PlatformSkill::body()`。frontmatter 是清单的元数据，不是给模型执行的指令；
  工具输出就是模型读到的正文（与消息级注入同形）。
- **未知名字明确报错**：`ToolError::NotFound` 的消息是
  `unknown skill: <name>`，不静默返回空正文。
- **停用行遮住内置**：命中停用 DB 行时返回 `skill disabled: <name>`，
  **不回退**到内置版本（否则用户以为关掉了，模型还在按内置技能办事）。
- **名字 = 路径段**：只允许字母、数字与 `. - _`（与 `routes::skills` 同一字符集），
  非法名字是参数错误，不查磁盘。
- **能力门禁**：`SkillToolsDeps::unavailable()` 时 `with_skill_tools` 原样返回
  registry——没有技能解析能力的宿主（headless / 未装配技能存储）不会广告一条
  必然失败的工具。`roostbot-api` 在线程/工作区读不到时也不注册。
- 名字大小写不敏感；返回的 `name` 是规范名（磁盘目录名 / DB 行名 / 资产名）。

### 测试

- `skills_prompt::tests::platform_entries_tell_the_model_to_read_skill_md`：
  清单头是 Available Skills，激活方式是读 SKILL.md；
- `conversation::tests::session_system_lists_platform_skills_as_files`：
  空工作区的新线程，system 里 45 个内置项一个不少，磁盘上的文件也可读；
- `conversation::tests::user_skill_shadows_the_platform_entry`：同名用户技能遮住
  内置项，其它内置项不受影响；
- `skill_catalog::tests`：工作区文件 / DB / 平台三层各命中一次，未知名字返回
  `None`（工具层翻成 `unknown skill`），停用遮住内置，白名单外不可加载，
  非法名字拒绝；
- `conversation::tests::load_skill_is_registered_for_a_workspace_turn` /
  `load_skill_is_not_registered_without_a_workspace`：装配层真的把工具广告给模型，
  工作区读不到时不广告；
- `roostbot_tools::skills::tests`：工具返回正文原文、未知名字报
  `unknown skill: <name>`、无技能服务时**不注册**。

## 5. 怎么新增一个内置技能

1. 写 `assets/skills/<name>/SKILL.md`：frontmatter 只有
   `name`（= 目录名）与 `description`（列表里显示，一行）。
2. 在 `crates/roostbot-api/src/platform_skills.rs` 的 `PLATFORM_SKILLS` 里加一行
   `platform_skill!("<name>")`。**顺序 = 列表顺序**，出口仍会按名字排。
3. `cargo test -p roostbot-api --lib platform`：现有测试会检查
   "45 个资产齐全"（数字与名字清单要一起改）、名字唯一、frontmatter 与常量表
   一致、Availability 之外不含不存在的工具名。
4. 只改正文不改名字时，不需要动代码（`include_str!` 会重编）。

新增**用户级**技能不需要改代码：`POST /api/v1/skills`（JSON 或 zip），
物化后落在 `.agents/skills/<name>/`，同名时自动遮住内置技能。

dsalpha 的 44 个技能现在都在本仓（见 §2），另有 #177 的 `equity-research`。后续
dsalpha 再加技能时，按同一条路径迁：改名 → 把不存在的工具写进 Availability →
加进 `PLATFORM_SKILLS` → 数字与清单一起改 → 跑门禁。
