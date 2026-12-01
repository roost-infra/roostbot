# 金融数据工具（issue #310）

## Native 行情 / 公司数据

`roostbot-finance-tools` 注册（行情上游可用时）：

| 工具 | 作用 | 数据源 |
|---|---|---|
| `get_quote` | 批量最新报价 | `/api/v1/market-data/snapshots/*` |
| `get_daily_prices` | 日线 OHLCV | `/api/v1/market-data/daily/*` |
| `get_market_overview` | 市场状态 + 主要指数 | snapshots + market-status |
| `get_company_overview` | quote + 财务 + 分析师共识 + earnings 的一次快照 | `stocks/{symbol}/overview` + `analyst-data` |
| `get_earnings` | 最近几个季度营收 / 净利 / EPS / 利润率 | `stocks/{symbol}/overview` 的 `quarterlyFundamentals` |
| `get_sec_filing` | 美股 10-K / 10-Q / 8-K：章节 + XBRL + EDGAR URL | SEC EDGAR（`state.sec_fetcher`） |

模型可见内容统一是 `{summary, artifact}`：`summary` 进 context，结构化数据在
`artifact`。每个新工具都带 `as_of` / `source` / `currency`；部分块失败时
`artifact.fallbacks` 写明来源与原因（`source` + `reason`），**不返回空对象冒充成功**。

- **组合调用**：`get_company_overview` 一次并发请求 `overview` 与
  `analyst-data`；`analyst-data` 失败只降级成 fallback note，概览本身失败才报错。
- **A 股 / 港股**：原生东财 F10 的财务 / 评级目前只覆盖美股；A 股调用
  `get_company_overview` 仍返回 quote，财务块缺失会明确写进 `fallbacks`。
  `get_earnings` 在没有任何季度财务时返回 `earnings_unavailable`，不是空成功。
- **SEC 边界**：`get_sec_filing` 只接受美国 SEC filer；`.SH` / `.SZ` / `.HK`
  或纯数字代码直接报 `sec_not_us_filer`。引用 filing 时必须带
  `artifact.edgar_url` / `primary_document_url`。章节正文截断到 6k 字符，
  摘要只列标题。
- **大结果落 artifact**：财务历史、filing sections、XBRL facts 都在 artifact；
  summary 只留关键数字与标题。

## 研究工具（issue #176）

五个面向股票分析的研究/上下文工具：

| 工具 | 作用 | 效果位 | 数据源 | 能力门禁 |
|---|---|---|---|---|
| `web_search` | query → 标题 / URL / 摘要 / 时间 | `READ_ONLY \| NETWORK` | Tavily / Serper provider 链 | 没有 provider key 不注册 |
| `news` | symbol / 关键词 / 时间窗 → 资讯 | `READ_ONLY \| NETWORK` | `/api/v1/news` 代理 | 没有 `ROOSTBOT_MARKET_BASE_URL` 不注册 |
| `portfolio` | 当前用户持仓（只读） | `READ_ONLY` | `user_center` store | 没有 principal 不注册 |
| `knowledge_search` | 知识库关键词 → 路径 / 片段 | `READ_ONLY` | `/api/v1/knowledge/search` 同一实现 | 没有 principal 不注册 |
| `workspace_history` | 最近报告 / 笔记（按 mtime） | `READ_ONLY` | 工作区根 + `.agents/{user,workspace}` | 没有工作区不注册 |

五个都只读、可并行，不需要人工审批。`web_search` / `news` 只额外声明
`NETWORK`，不影响 `supports_parallel`。

## 分层

```
roostbot-tools/src/research/        # trait + 工具参数/形状 + 超时/降级
        ▲
        │ Arc<dyn ...Service>
roostbot-api/src/research_tools.rs  # 接真实数据面（proxy / store / routes）
```

工具 crate 不认识 HTTP、数据库或工作区路径；宿主也不重新实现业务规则：

- 新闻复用 `market::proxy::forward`（缓存、429 退避、stale 降级同一条路）；
- 知识库搜索直接调 `routes::knowledge::search`（路径归一化、扫描上限只有一份）；
- 持仓读 `user_center` store，**不直连数据库**（保持 api 单写者）；
- 历史只扫元数据，读正文仍交给 `read_file`。

## 回包形状（模型可见的 `content`）

```jsonc
// web_search
{"query":"…","count":3,"provider":"tavily","degraded":false,"errors":[],
 "results":[{"title":"…","url":"https://…","snippet":"…","published_at":"2026-01-02T03:04:05Z","provider":"tavily"}]}

// news
{"symbol":"AAPL","query":null,"since":"…","until":null,"count":2,"stale":false,
 "source":"upstream","items":[{"title":"…","source":"Wire","published_at":"…","url":"…","summary":"…"}]}

// portfolio
{"count":1,"holdings":[{"symbol":"AAPL","name":"AAPL","quantity":10.0,"cost":100.0,
 "market_value":null,"pnl":null,"pnl_pct":null,"currency":"USD","price_as_of":null}]}

// knowledge_search
{"query":"NVDA","count":1,"hits":[{"path":"research/nvda.md","snippet":"…"}]}

// workspace_history
{"count":2,"entries":[{"path":"reports/2026-q1.md","kind":"report","title":"2026-q1",
 "size":1234,"updated":"2026-01-02T03:04:05.000Z"}]}
```

## 边界与降级

- **web_search**：provider 按 Tavily → Serper 的顺序尝试；单个 provider 失败 /
  超时就记一条错误并继续，`degraded=true`。结果按 URL 去重（忽略 fragment、
  末尾 `/`、大小写）。全部失败才返回稳定错误 `web_search_timeout` /
  `research_unavailable`。
- **news**：`stale=true` 原样透传（过期缓存不是错误）；超时是稳定 code
  `news_timeout`。
- **portfolio**：store 没有 mark price 时 `market_value` / `pnl` / `pnl_pct`
  为 `null`，**不拿成本价冒充市价**；`cost` 是每单位成本。
- **截断**：标题 200 字、搜索摘要 500 字、新闻摘要 400 字、知识片段 300 字；
  长正文一律回链接 / 路径，由模型按需再读。
- 全部工具都有整体超时（默认 15s，`ResearchToolsDeps::with_timeout` 可覆盖），
  超时错误带稳定 code（`<tool>_timeout`）。

## 配置

部署级环境变量（不新增 Settings 字段）：

| 变量 | 作用 |
|---|---|
| `ROOSTBOT_TAVILY_API_KEY` | 启用 Tavily provider |
| `ROOSTBOT_TAVILY_BASE_URL` | 覆盖 Tavily 地址（默认 `https://api.tavily.com`） |
| `ROOSTBOT_SERPER_API_KEY` | 启用 Serper provider（Tavily 失败时降级） |
| `ROOSTBOT_SERPER_BASE_URL` | 覆盖 Serper 地址（默认 `https://google.serper.dev`） |

## 验收（本地 `SANDBOX_PROVIDER=local`）

1. `portfolio` 读到当前 principal 的持仓；
2. `workspace_history` 找到一篇历史报告，`read_file` 读正文；
3. `news` 或 `web_search` 搜到一条资讯（未配置外部 provider 时前者也可用）；
4. `get_quote` 拉行情；
5. 模型基于 1–4 产出分析。

`web_search` 的超时 / 降级 / 去重由 `roostbot-tools` 的 fake provider 单测覆盖；
其余四个各有一条 fake service 的成功 + 超时测试，news 另有 stale 透传测试。
