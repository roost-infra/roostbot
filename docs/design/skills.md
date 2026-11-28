# 技能（Skills）：资产、列表合并、消息级注入

本文回答四件事：内置技能**从哪来**、`GET /skills` **返回什么**、消息里的
`skills: [...]` **怎么进上下文**、以及**新增一个技能要改哪里**。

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

## 2. 迁入了哪 8 个，改了什么

来源：dsalpha `/Users/hjx/dsalpha/plugins/*/skills/*/SKILL.md`（共 44 个），
本批只迁与现有工具配套的 8 个：

| 资产 | 来源 | 用到的真实工具 |
|---|---|---|
| `chart-annotation` | `langalpha_deliverables` | `draw_chart_annotation`、`manage_chart_annotations`、`get_daily_prices`、`get_quote`、`execute_code` |
| `morning-note` | `langalpha_research` | `get_quote`、`get_daily_prices`、`get_market_overview`、`search_knowledge_base`、`read_knowledge_note`、`write_file`、`publish_artifact` |
| `market-watch` | `langalpha_research` | `get_quote`、`get_daily_prices`、`get_market_overview`、`schedule_wakeup` |
| `earnings-analysis` | `langalpha_research` | `get_daily_prices`、`read_file` / `write_file` / `list_dir`、`search_knowledge_base`、`execute_code`、`publish_artifact` |
| `earnings-preview` | `langalpha_research` | 同上 |
| `company-profile` | `langalpha_research` | `get_quote`、`get_daily_prices`、`get_market_overview`、`execute_code`、`write_file`、`publish_artifact` |
| `3-statements` | `langalpha_research` | `execute_code`、`read_file` / `write_file` / `list_dir`、`publish_artifact` |
| `research-conventions` | `langalpha_research` | 无（纯规则层，被其它技能引用） |

改写口径（每条都落进了资产正文）：

- **工具名换成本仓库真实存在的**：`get_quote` / `get_daily_prices` /
  `get_market_overview`、`draw_chart_annotation` / `manage_chart_annotations`、
  `read_file` / `write_file` / `list_dir`、`run_command`、`execute_code`、
  `list_knowledge_notes` / `read_knowledge_note` / `write_knowledge_note` /
  `search_knowledge_base`、`list_rooms` / `read_room` / `post_to_room`、
  `spawn_agent` / `send_message` / `wait_agent` / `close_agent`、`update_plan`、
  `list_bots` / `create_bot` / `delegate_to_analyst` / `report_to`、
  `thread_status`、`schedule_wakeup`、`publish_artifact`。
- **删掉本部署没有的能力**：`WebSearch` / `WebFetch`、`get_company_overview`、
  `yf_analysis`（共识 / 评级 / 机构持股）、`get_earnings_calendar`、
  `get_economic_*`、`get_sec_filing`、`get_shares_float`、`get_short_data`、
  `get_options_chain` / `get_options_snapshot`、`watch_market`（没有订阅式行情
  推送）、`run_workflow`、`delegate_to_analyst` 的旧语义。
  这些位置改成两件事：**能做的**（行情、工作区、知识库、Python）与
  **明确的缺口**（`not provided` + "什么输入能补上"）。
- **数据路径统一 `/api/v1/market-data/*` 口径**：工具封装的就是它，资产里写的是
  工具名，服务端出处只在"数据从哪来"一句里出现一次。
- **跨技能引用改为可解析的名字**：不再指向
  `.agents/skills/<other>/references/*.md`（那些文件没有迁、内置技能也不物化到
  工作区），改成"读 `research-conventions` 这个技能"——用户在消息里一并点名即可。
  `research-conventions` 因此是**自包含**的：证据分层、标签集、判据、市场数据口径、
  readiness ladder 都在正文里。
- **frontmatter 只留 `name` / `description`**：列表与注入都读这两个字段。

有三条判据把"能不能迁"钉死，也都写进了测试
（`platform_skills::tests::assets_do_not_reference_missing_tools`）：资产里出现
不存在的工具名，测试就红。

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
  清单仍然只说"有哪些技能、正文用 read_file 读"，正文的按需注入由本特性承担。

### 在跑线程

线程正在跑时，消息进收件箱（`inbox`），而收件箱只存文本：技能正文是**回合级**
注入的，没法随 `steer` 插进正在跑的那一步。所以这种消息直接 409
`skills_unsupported_while_running`（与图片同一个理由：宁可让用户重发，也不要
静默丢掉他点名要的东西）。

### `/retry`

没有实现。本仓库目前没有 `POST /threads/{id}/retry` 路由（前端 retry 走"重新
POST 最后一条 user 消息"），所以"retry 也接受 skills"是可选项，等这条路由落地时
把 `skills` 一起带下去即可。

## 4. 怎么新增一个内置技能

1. 写 `assets/skills/<name>/SKILL.md`：frontmatter 只有
   `name`（= 目录名）与 `description`（列表里显示，一行）。
2. 在 `crates/roostbot-api/src/platform_skills.rs` 的 `PLATFORM_SKILLS` 里加一行
   `platform_skill!("<name>")`。**顺序 = 列表顺序**，出口仍会按名字排。
3. `cargo test -p roostbot-api --lib platform`：现有测试会检查
   "8 个资产齐全"（数字要一起改）、名字唯一、frontmatter 与常量表一致、
   资产里不含不存在的工具名。
4. 只改正文不改名字时，不需要动代码（`include_str!` 会重编）。

新增**用户级**技能不需要改代码：`POST /api/v1/skills`（JSON 或 zip），
物化后落在 `.agents/skills/<name>/`，同名时自动遮住内置技能。

其它 36 个 dsalpha 技能没有迁：它们依赖本部署没有的数据面（ filings、共识、
期权、新闻搜索、pptx/xlsx 脚本），迁过来只能是一堆 `not provided`。等对应能力
落地再逐个迁（同一套资产目录与测试口径）。
