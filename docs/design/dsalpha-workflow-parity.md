# dsalpa 工作流拆解 vs roostbot 对齐清单

参考实现：`/Users/hjx/dsalpha`（只读）。本地部署副本：`/Users/hjx/dsalpha-local`
（worktree，`local-deploy` 分支，sandbox=docker、LLM=deepseek-flash）。

> 结论先说：dsalpha 的"会看持仓、翻历史、搜新闻"不是某个神奇工具，而是
> **提示词编排 + profile 文件 + 技能 + 子 agent + MCP 工具面**五层共同作用。
> roostbot 目前只对齐了工具调用这一层的一小部分。

## 1. 拓扑与运行时

```
backend(FastAPI, uv/py3.13) + worker(celery) + frontend(Next) + Postgres + Redis
沙箱 provider：daytona / e2b / docker（本副本用 docker）
插件 = MCP server（uvx/npx/本地 python），按 workspace 启停
PTC：execute_code 在沙箱里跑 python，MCP 工具以 `tools.<server>` 形式生成 SDK
```

## 2. System prompt 组装（`src/ptc_agent/agent/prompts/`）

基础 `system.md.j2` + components（按序注入）：

```
user_profile          → 身份/时区/语言/研究深度/输出格式偏好
workspace_context     → agent.md 注入 + 相邻工作区 + ../.agents/threads.jsonl 历史
memory                → .agents/user/memory/ + .agents/memory/（索引自动注入）
task_workflow         → 每个任务一个目录；先读历史任务；产出落目录；更新 agent.md
data_processing       → 先 dump 原始数据再处理，只把摘要给模型
tool_guide            → 三层工具（core / financial direct / MCP-via-Python）
subagent_coordination → Task() 起子 agent 的规则
citation_rules        → 结论必须带来源与时间
output_guidelines     → 报告格式（HTML/Markdown/图表）
trading_permission / order_governance → 交易权限边界
```

关键工作流规则（原文摘录）：

- 每个任务建 `<task_name>/`，里面 `data/`、`charts/`；复杂分析写报告到任务目录
- `agent.md` 是工作区索引（<2000 词），每次对话自动注入；历史任务用 `ls` 看
- memory 分 user / workspace 两级，`memory.md` 只是索引，细节文件带 frontmatter 类型
- 数据先落盘再处理；大结果不进上下文

## 3. 工具面（三层）

### Core（直接调用）

```
Read/Write/Edit/Glob/Grep/Bash/ExecuteCode
web_search / web_fetch（provider: tavily/bocha/serper/exa/parallel）
Task（子 agent）/ TodoWrite / ShowWidget / chart annotation
```

### Financial Direct（工具调用，数据即答案）

```
get_quote                实时价
get_company_overview     公司画像 + 基本面 + 分析师
get_daily_prices         历史 OHLCV（12 市场）
get_market_overview      指数 + 板块（us/cn/hk/jp/uk/eu/global）
get_options_chain
screen_stocks
get_sec_filing           10-K/10-Q/8-K/电话会/财务
watch_market             盘中价格 watch（feed 推送到下一轮）
```

### MCP（只能在 Python 里 `from tools.<server> import ...`）

| 插件 | server | 数据 |
|---|---|---|
| langalpha-market-data | price_data / fundamentals / macro / options | OHLCV、财务、宏观、期权 |
| yfinance | yf_price / yf_market / yf_fundamentals / yf_analysis | 价格、市场、报表、分析师/持仓/内部人/新闻 |
| a-share | aktools | A 股行情、涨停池、龙虎榜、资金流、财报、研报、公告 |
| sec-filings | secedgar | EDGAR filing/XBRL/内部人/机构持仓 |
| alternative-data | x_api / scrape | X 搜索、反爬网页抓取 |
| langalpha-research | — | 研究技能包（见下） |
| langalpha-deliverables | — | 报告/图表/Office 交付物 |
| langalpha-service | — | 定时任务/工作流/记忆/文档 |

## 4. 技能（`plugins/*/skills/*/SKILL.md`，读文件激活）

```
a-share:        dragon-tiger / limit-up / market-review / fundamentals
research:       portfolio-diagnosis(!) / morning-note / thesis-tracker / comps-analysis
                dcf-model / 3-statements / earnings-analysis / earnings-preview /
                initiating-coverage / sector-overview / catalyst-calendar /
                competitive-analysis / trade-pitch / idea-generation / impact-analysis /
                model-update / check-model / check-deck / company-profile / research-conventions
deliverables:   html-report / inline-widget / interactive-dashboard / chart-annotation /
                docx / pptx / xlsx / pdf / ui-design
alternative:    browser / web-scraping / x-api
service:        onboarding / run-workflow / langalpha-doc
```

技能由 `SkillsMiddleware` 按可用列表注入；模型先读 SKILL.md 再执行。
子 agent 可 `preload_skills`（如 `creating-financial-models`, `xlsx`）。

## 5. 记忆 / 持仓 / 历史（"看持仓"的真实机制）

```
.agents/user/profile/preference.json   风险偏好/风格/研究深度/输出格式
.agents/user/profile/watchlist.json    自选（多个列表）
.agents/user/profile/portfolio.json    持仓：quantity + cost basis
.agents/user/profile/README.md         JSON schema（模型编辑前必读）
.agents/user/memory/memory.md          跨工作区记忆索引（自动注入）
.agents/memory/memory.md               工作区记忆索引（自动注入）
agent.md                               工作区索引（自动注入）
../.agents/threads.jsonl               历史会话 transcript（可 grep 检索）
```

`user_profile.md.j2` 明确告诉模型：**问题涉及持仓/组合表现时先读 portfolio.json**；
`user_data_counts.portfolio_count` 进上下文；`portfolio-diagnosis` 技能给诊断流程。
没有"get_portfolio 工具"——持仓是**文件 + 提示词**。

## 6. 子 agent（`agent_config.yaml` + builtins）

```
research        web_search + filesystem（只读，带引用）
general-purpose 全量工具
data-prep       execute_code + finance（批量取数）
equity-analyst  execute_code + finance + web_search（估值/财报）
report-builder  报告交付
```

每个角色有 role prompt（方法论/输出格式/禁止编造）+ 独立工具矩阵；
`Task()` 后台跑、`update` steer、`resume` 续跑。

## 7. 股票分析实际工作流（综合 skills + prompt）

```
1. 读用户画像 / portfolio.json / watchlist.json
2. 读 agent.md + memory 索引 + 相关历史任务/transcript
3. 搜新闻（web_search / a-share 研报公告 / SEC filings / X）
4. 拉数据（direct tools 或 MCP 批量 dump 到任务目录）
5. 调技能：portfolio-diagnosis / comps / dcf / earnings-analysis / thesis-tracker
6. 产出：任务目录报告（html/markdown/图表）+ agent.md 索引 + 引用来源
7. 需要时 Task() 给 equity-analyst/data-prep 并行
```

## 8. 中间件链（决定"自动"行为）

```
runtime_context（profile/clock/baseline 每轮重建）
skills（读 SKILL.md → loaded_skills）
market_watch（盘中价格 feed 注入）
order_governance + trading_permission（交易边界）
provenance（引用追踪）
tool_surface（按 workspace/插件裁剪工具）   ← 已实现：#193 / ADR 0032
background_subagent（后台 Task）
compaction / caching / resilience
```

## 9. roostbot 缺口（对应 issue）

| dsalpa 能力 | roostbot 现状 | issue |
|---|---|---|
| profile/portfolio/watchlist 文件 + 提示词 | 只有 investing_profile（无持仓文件/无读取指令） | #176 #177 |
| agent.md + memory 索引自动注入 | memory 索引 / workspace 块 / 时钟规则 / 任务目录已自动注入（#188），每回合时间戳单独追加；无 `agent.md` 约定与注入 | #177 |
| threads.jsonl 历史检索 | 无 | #176 |
| web_search / news / x | 无工具（仅 REST /news） | #176 |
| a-share MCP（涨停/龙虎/资金流/研报/公告） | 自建 clist 聚合（4 端点） | #172 #173 #104 |
| finance direct tools | 仅 quote/daily/overview/indicators | #176 |
| 研究/交付技能（20+） | 平台技能 44 个，但无金融方法论 | #177 |
| 子 agent 角色矩阵 | spawn_agent + 自建 bot，无内置角色 | #177 |
| 报告/图表交付 | publish_artifact + `show_widget` 内联 + `get_preview_url` 预览面板（#184；html-report / inline-widget / interactive-dashboard 技能随二进制发布） | #177 #184 |
| tool_surface（按 workspace 启停工具/MCP + 暴露模式） | `workspace_tool_settings` + `tool_surface::apply`（#193） | — |

## 10. 对齐策略（建议顺序）

1. **#176 工具 + 上下文**：portfolio/watchlist 文件同步 + web_search/news + history 检索
2. **#177 提示词/技能/角色**：把 dsalpa 的 task_workflow/data_processing/memory/output
   条款移植进 roostbot 的 system 段；移植 6 个核心技能；建 5 个子 agent 角色
3. **#172/#173 面板数据**：a-share 涨停/龙虎/资金流（dsalpha 用 aktools MCP，我们自建）
4. 用同一条 prompt 在两边跑，diff 工具调用序列与报告结构，作为验收
