# 接入 astock-data-mcp（A 股数据 MCP）

> 上游：[`astock-data-mcp`](https://github.com/JingxuanC)（本地开源于
> `/Users/hjx/project/astock-data-mcp`）。A 股 47 个工具 / 6 个业务域，数据源直连
> 东财 / 新浪 / 腾讯 / 同花顺 / mootdx(通达信) / 巨潮，**零 akshare**。
>
> 本仓只做**客户端**：预设 `assets/mcp/astock-data.json` + 解析/过滤
> （`crates/roostbot-api/src/mcp_presets.rs`）。Python 服务不在本仓、不打包、不代管。

## 1. 起服务

```bash
# 本仓脚本：检查依赖 → 前台起在 127.0.0.1:50052
scripts/run-astock-mcp.sh

# 等价手跑
cd /Users/hjx/project/astock-data-mcp
python3 -m pip install -r requirements.txt     # requests pandas numpy lxml mootdx
python3 server.py --port 50052

# 临时 venv（依赖不污染系统 python；按 requirements.txt 装，numpy 会落到 1.26.x）
python3 -m venv /tmp/astock-venv-clean
/tmp/astock-venv-clean/bin/python -m pip install -r requirements.txt
ASTOCK_MCP_PYTHON=/tmp/astock-venv-clean/bin/python scripts/run-astock-mcp.sh
```

自检（三个端点都不需要鉴权）：

```bash
curl -s http://127.0.0.1:50052/health   # {"status":"ok","tools":47,...}
curl -s http://127.0.0.1:50052/tools    # 47 个工具的 name/description/inputSchema
```

其它跑法：

| 方式 | 命令 | 暴露工具 |
|---|---|---|
| 整跑（默认） | `python3 server.py --port 50052` | 47 |
| 分域（故障隔离） | `python3 mcp_domain_server.py --domain market --port 50056` | 12 |
| Docker | `docker compose up -d` | 47 |

分域端口：market 50056 / sentiment 50055 / fundamental 50054 / research 50057 /
corporate 50058 / options 50059。**注意**：`mcp_domain_server.py` 的域映射是 45 个
工具的旧快照，后加的 `get_a_market_snapshot`、`get_a_trade_universe` 不在任何域里，
所以分域模式拿不到它们；要这两个就走整跑。

鉴权（可选）：不配 `MCP_LICENSE_FILE` = 开放模式。配了之后：

- `POST /mcp` 的 `initialize` / `tools/list` **仍不校验**（便于发现）；
- `POST /mcp` 的 `tools/call` 与 `POST /call-tool` 校验 `X-License-Key: ak_xxx`，
  失败回 JSON-RPC `-32001` / HTTP 401；
- 每日额度在 `tools/call` 里**先扣后跑**（失败不退），超额回 `-32029`。

## 2. `/mcp` 的传输形态（核对过源码的结论）

**Streamable HTTP，但只有 POST JSON-RPC 一半，没有 SSE 流。**

| 项 | 实际行为 | 源码位置 |
|---|---|---|
| 入口 | `POST /mcp`，请求体 `Content-Type: application/json` | `server.py:2548` |
| 应答 | `application/json` 单条 JSON-RPC 回复（**从不**回 `text/event-stream`） | `server.py:2610/2619` |
| 会话头 | `initialize` 回 `Mcp-Session-Id: <uuid4>`，但**后续请求不校验**它（无状态） | `server.py:2596-2601` |
| 协议版本 | 上报 `2025-03-26`；我们不请求版本协商，按 `2025-06-18` 发也能用 | `server.py:2605` |
| 方法 | `initialize` / `notifications/initialized` / `tools/list` / `tools/call`，其余回 `-32601` | `server.py:2595-2681` |
| 鉴权 | 请求头 `X-License-Key`（不是 `Authorization: Bearer`）；默认开放 | `server.py:2507` |
| 错误形状 | `tools/call` 失败走 `result.content[].text` + `isError: true`，**不是** JSON-RPC error（只有未知工具/鉴权/额度才用 `error`） | `server.py:2660-2675` |

对本仓的含义：

- `mcp_direct.rs` 的 `http`/`sse` 两条路都能发（都是 POST + 接受 JSON 应答），预设里
  写 `"transport": "http"`；
- 服务端不校验 `Mcp-Session-Id`，会话丢失不会掉线；我们仍按规范把它带回去；
- 工具错误是「成功的 JSON-RPC + `isError`」，`mcp_direct::unwrap_content` 的行为正好
  对上（`isError` 的正文原样给模型，不抛传输错误）。

## 3. 工具清单（47 个，核对自 `server.py` 的 `@tool(...)` 注册）

| 域 | 个数 | 工具 |
|---|---|---|
| market | 14 | `get_a_realtime` `get_a_hist` `get_a_intraday` `get_a_indices` `get_a_stock_info` `get_a_search` `get_a_time_info` `get_a_trade_universe` `get_a_market_snapshot` `get_a_fund_flow_120d` `get_a_fund_flow_minute` `get_a_north_flow` `get_a_north_flow_minute` `get_a_news` |
| sentiment | 14 | `get_a_limit_up_pool` `get_a_broken_board` `get_a_limit_down_pool` `get_a_yesterday_zt` `get_a_zt_reason` `get_a_board_emotion` `get_a_dragon_tiger` `get_a_daily_dragon_tiger` `get_a_hot_rank` `get_a_hot_reason` `get_a_em_hot_rank` `get_a_hot_concept` `get_a_industry_rank` `get_a_concept_blocks` |
| fundamental | 5 | `get_a_financials` `get_a_financial_statements` `get_a_mootdx_finance` `get_a_mootdx_f10` `get_a_eps_forecast` |
| research | 6 | `get_a_reports` `get_a_industry_reports` `research_reports` `download_report_pdf` `get_a_irm_qa` `get_a_announcements` |
| corporate | 5 | `get_a_dividend` `get_a_holder_num` `get_a_lockup_expiry` `get_a_margin` `get_a_block_trade` |
| options | 3 | `get_a_option_codes` `get_a_option_tquote` `get_a_option_greeks` |

> README 的小标题写「market · 行情（12）」是旧数字；按 `@tool` 实际注册是 14 个
> （`trade_universe` 与 `market_snapshot` 后加，README 表里已列，标题没同步）。

**我们只暴露 8 个**（`assets/mcp/astock-data.json` 的 `expose`）：

- market：`get_a_realtime` `get_a_hist` `get_a_intraday` `get_a_indices`
  `get_a_search` `get_a_stock_info`
- fundamental：`get_a_financials` `get_a_financial_statements`

> 预设里**没有** `get_a_finance` / `get_a_valuation` 这两个名字——上游从来没有过，
> 财报相关的真名是 `get_a_financials`（腾讯行情推导的 PE/PB/市值/EPS）与
> `get_a_financial_statements`（新浪三表）。写错的名字会被
> `filter_tools` 静默过滤成"没有这个工具"，所以名字必须按上游核对。

其余 39 个（涨停池、龙虎榜、资金流、研报、期权、F10…）**暂不暴露**：它们要么是
重口径的题材/情绪数据，要么单次结果极大（`get_a_trade_universe` 全市场），等有明确
的 agent 任务再逐个加进 `expose` ——加一个就多一份上下文成本，不是"越多越好"。

## 4. 与行情薄层的分工

本仓的「行情」有两条路，服务对象不同，**不互相替代**：

| | `/api/v1/market-data/*`（`crates/roostbot-api/src/market/`） | astock-data MCP |
|---|---|---|
| 消费者 | 前端面板 / 产品接口 | agent 的工具面 |
| 契约 | `docs/contracts/market-data.md`：`{data, as_of, stale, source}` 信封、TTL 缓存、`stale` 降级、`market_unconfigured` 503 | MCP `tools/list` + `tools/call`，无本仓契约 |
| 覆盖 | 快照（个股/指数）、日线、状态；原生东财源或 `ROOSTBOT_MARKET_BASE_URL` 上游 | 全市场宽度、涨停/炸板/跌停、龙虎榜、资金流、北向、新闻、财报三表、研报、期权、F10 |
| 口径 | 原生东财（与前端显示一致） | 每个工具自带源（腾讯/新浪/东财/同花顺/mootdx/巨潮），结果里带 `source` 字段 |
| 故障 | 缓存兜底 + `stale: true` | 工具返回 `isError` 正文或 JSON-RPC error，无缓存兜底 |

规则：

1. **面板要的东西一律走 `/market-data/*`**，不要为了少写一个接口把 MCP 塞进前端链路
   （MCP 是 agent 的工具协议，不是产品 API）。
2. **MCP 只承载"面板没有的深度数据"**。两边都能给的「最新价 / 日 K」请优先用面板
   （有缓存、有 `as_of`、有降级）；agent 若用 MCP 的 `get_a_realtime`，回答里必须带
   工具返回的 `source`，避免和面板口径打架。
3. 本仓**不自建行情库**（`docs/contracts/market-data.md` 的产品口径），所以 MCP 的
   数据也不落库、不做二次缓存——缓存是上游 sidecar 的事（`DATA_CACHE_DIR`，默认 300s）。

## 5. 接入本仓（预设）

预设文件：`assets/mcp/astock-data.json`。字段语义：

| 字段 | 语义 |
|---|---|
| `name` | server 名；工具面对模型的名字是 `<name>__<tool>`，如 `astock-data__get_a_realtime` |
| `transport` | `http` / `sse`（预设**拒绝** `stdio`：控制面拨不到沙箱里的进程） |
| `url_env` | 地址来源的环境变量。**声明了它 = 部署开关**：变量没配 → `url: None` → **不注册** |
| `default_url` | 规范地址（文档/排查用）；只有**没**声明 `url_env` 时才作为实际地址 |
| `expose` | 域名 → 只暴露的工具。不在这里的工具在注册时被过滤掉 |
| `tool_exposure_mode` | `summary`（默认）：描述压到首句、≤160 字符，schema 原样；`full`：原样透传 |

开启：

```bash
export ROOSTBOT_ASTOCK_MCP_URL=http://127.0.0.1:50052/mcp
```

行为（`crates/roostbot-api/src/mcp_presets.rs`）：

- **未设 `ROOSTBOT_ASTOCK_MCP_URL` → 不注册**，工具面里没有 `astock-data__*`，
  也不会去拨 `default_url`（能力关闭是明确的，不是"连不上"）；
- 设了 → 装配工具面时 `initialize` + `tools/list`，用 `expose` 过滤后注册；
- 坏预设（未知 `transport` / 空 `expose` / 非 http(s) 地址 / 未知字段）→
  `load_preset` 报错，该预设不注册并记 `error` 日志——不做"尽力而为"的猜测；
- 预设目录可用 `ROOSTBOT_MCP_PRESETS_DIR` 覆盖（默认 `<cwd>/assets/mcp`）。

排查：

```bash
# 上游活不活（不经过 roostbot）
curl -s http://127.0.0.1:50052/health
# 上游工具名是否与我们 expose 的一致（对不上 = 注册了 0 个工具，日志里 filtered_out 会很大）
curl -s http://127.0.0.1:50052/tools | python3 -c \
  'import json,sys; print("\n".join(t["name"] for t in json.load(sys.stdin)["tools"]))'
# 我们的注册结果看日志：`预设 MCP 已注册 preset=astock-data registered=8 filtered_out=39`
```

## 6. 上下文成本

工具面成本 ≈ 工具数 × 每工具（JSON Schema 占大头 + 描述）。按上游 `server.py` 的
`@tool(...)` 原样序列化（`name + description + inputSchema`，单位：字符，1 token ≈
3.5–4 字符，中文描述会更高）：

| 暴露范围 | 字符数 | 估算 token |
|---|---|---|
| 全部 47 个 | ≈ 19.3k | ≈ 4.8k–6k |
| 本预设 8 个（`summary`） | ≈ 3.4k | ≈ 0.9k–1.2k |

平均每工具约 400 字符 / ~100 token（`get_a_trade_universe` 单独就 1.2k 字符）。
所以：

- 8 个工具 ≈ 上下文预算的 1%（按 128k 窗算），可以接受；
- 全量 47 个 ≈ 4–5%，也还行，但**每次请求**都付；真要用时按任务分批加进 `expose`；
- `summary` 只压描述（本预设里 8 个工具描述 65–291 字符，压后 ≤160），schema 不动
  ——schema 才是 token 主项，压描述省的是零头。要真省就在 `expose` 里少列工具。

## 7. 本批做了什么 / 没做什么

做了：

- `assets/mcp/astock-data.json` 预设 + `crates/roostbot-api/src/mcp_presets.rs`
  （解析、校验、`filter_tools`、注册、`PresetMcpTool`）；
- 单测全离线：预设 6 条以上 + 过滤 3 条 + 本地假 MCP HTTP server（axum）跑
  `initialize`/`tools/list`/`tools/call`，验证 8→6 与未配置→不注册；
- `scripts/run-astock-mcp.sh`（依赖探测，不替用户装依赖；支持 `ASTOCK_MCP_PYTHON`
  指向临时 venv）；
- **真机端到端**（2026-11-28）：真实 Python sidecar 47 工具 → 本仓只注册 `expose`
  的 8 个；agent 通过预设调 `get_a_realtime` 拿到真实行情；sidecar 挂起时 5s
  超时降级、回合继续。

没做（明确的边界，不是遗漏）：

- **另外 39 个工具没有 expose**（涨停池、龙虎榜、资金流、研报、期权、F10…），
  要加就逐个进 `expose`；
- 没有给预设加健康检查 / 结果缓存 / 落盘：URL 配了但 sidecar 没起，每次装配工具面
  会等一次 5s 超时（`PRESET_DISCOVERY_TIMEOUT`）后降级；
- 没有把预设接进 `builtin_mcp.json` 的前端列表（预设不是"内置服务"，不做开关）；
- 没有做 47 工具全量 e2e / 压测：本次只真机调用了 `get_a_realtime` 一条（其余 7 条
  的 `tools/list` 注册已覆盖），也没有测上游数据源故障时的具体错误文案。

## 8. 真机端到端验证（2026-11-28）

### 环境

| 项 | 值 |
|---|---|
| sidecar | `/Users/hjx/project/astock-data-mcp`（`server.py`，47 工具） |
| Python | 3.9.6；干净 venv `/tmp/astock-venv-clean`（按 `requirements.txt` 安装） |
| 已装依赖 | requests 2.32.5 / pandas 2.3.3 / numpy **1.26.4** / lxml 6.2.0 / mootdx 0.11.7 |
| sidecar 端口 | `127.0.0.1:50052`（`/health`：`{"status":"ok","version":"1.0.0","tools":47,"auth":false}`） |
| 本仓二进制 | `cargo build -p roostbot-server`（分支 `feat/integration-verify`） |
| 本仓端口 | `127.0.0.1:8100`（临时实例，**没有碰 8099**） |
| 预设开关 | `ROOSTBOT_ASTOCK_MCP_URL=http://127.0.0.1:50052/mcp` |
| 模型 | 本地 OpenAI 兼容假模型（`:18082`）：第一轮返回 `astock-data__get_a_realtime` 的 `tool_call`，第二轮把工具结果原样带回 |

> 依赖说明（如实记录）：干净 venv 按 `requirements.txt` 装到了 `numpy 1.26.4`，
> 满足 `numpy>=1.26,<2`；系统 Python 里另外装的 `numpy 2.0.2` 本次**没有使用**。
> 临时 venv 里还带了 mootdx 依赖的 `py_mini_racer`，Python 3.9 下可正常安装。

### 实测摘要

1. **sidecar 直连**（绕开本仓，先确认上游真的活着）：

   ```bash
   curl -s http://127.0.0.1:50052/health
   # {"status":"ok","version":"1.0.0","tools":47,"auth":false}
   curl -s -X POST http://127.0.0.1:50052/mcp -H 'Content-Type: application/json' \
     -d '{"jsonrpc":"2.0","id":3,"method":"tools/call",
          "params":{"name":"get_a_realtime","arguments":{"symbol":"600519"}}}'
   # result.content[0].text:
   # [{"symbol":"600519","name":"贵州茅台","price":1472.36,"change":3.36,
   #   "pct_change":0.23,"prev_close":1469.0,"pe":22.4,"pb":6.79}]
   ```

2. **只注册 expose 的 8 个**。服务端启动后第一次装配工具面（首条消息）日志：

   ```text
   预设 MCP 已注册 preset=astock-data url=http://127.0.0.1:50052/mcp registered=8 filtered_out=39
   ```

   同一次回合发给模型的 `tools` 数组共 34 个（26 个非 astock + 8 个 astock），
   `astock-data__*` 恰好是预设里的 8 个：`get_a_realtime` `get_a_hist`
   `get_a_intraday` `get_a_indices` `get_a_search` `get_a_stock_info`
   `get_a_financials` `get_a_financial_statements`。

3. **`tools/call get_a_realtime` 真实返回**。第一次调用被线程默认 bot 的审批门拦下
   （bot `Chief of Staff`，`approval=ask`；`item_started` 的 `type=approval_request`、
   `reason=需要确认 astock-data__get_a_realtime`——这是审批策略，不是 sidecar 故障）；
   `POST /api/v1/approvals/{id}/answer {"decision":"approve_always"}` 续跑回合产生：

   ```text
   event: item_completed  type=tool_result  ok=true
   preview: [{"amount":5849110000.0,"change":3.36,"high":1481.41,...,"name":"贵州茅台",
              "price":1472.36,"symbol":"600519","turnover":0.32,"volume":3980800}]
   ```

   随后的 assistant message 是 `TOOL_RESULT_RECEIVED: [...同一份行情...]`，
   证明结果是从本仓的 MCP 客户端 → sidecar → 腾讯行情一路拿回来的，不是假模型编的。

4. **sidecar 不在时 5s 超时降级**。用 `SIGSTOP` 让 sidecar 还能被 connect、但不回
   HTTP（比直接 kill 更接近"卡住"）：

   ```text
   POST message 立即返回（run 异步起跑）
   模型第一次收到请求: 5.19s（装配工具面等满 PRESET_DISCOVERY_TIMEOUT=5s）
   该请求 tools: 26 个，astock-data__* = 0
   回合: status=completed（没有因为 sidecar 不在而失败）
   服务端日志: ERROR 预设 MCP 不可用；跳过这个 server
              error=发现 astock-data 的工具失败: 连接 MCP server 失败:
                    error sending request for url (http://127.0.0.1:50052/mcp)
   ```

   恢复 `SIGCONT` 后 `/health` 立即返回 200。发现发生在**每次装配工具面**（本次第
   1、2 个回合的日志都各出现一次 `registered=8`，第 3 个回合是 `不可用`），所以
   sidecar 恢复后下一个回合应重新注册；本次没有再发第 4 个回合复测这一点。

### 失败模式 / 排查

| 现象 | 含义 | 处理 |
|---|---|---|
| 日志 `预设 MCP 已注册 ... registered=0` | URL 通了，但 `expose` 的名字一个都对不上（上游改名/写错） | 用 `curl :50052/tools` 对真实名字 |
| 日志 `预设 MCP 不可用；跳过这个 server` | sidecar 没起 / 卡住 / 端口不通 | 先 `curl :50052/health`；回合会降级继续，但工具面没有 astock |
| 首条工具调用返回 `approval_request` | 审批门要求确认，不是 sidecar 报错 | `approve` / `approve_always`（后者本线程不再问同名工具） |
| `tools/call` 返回 `isError: true` | 上游数据源/参数错误，走"成功的 JSON-RPC + isError 正文" | 看正文；不要把它当成传输失败重试 |
| 行情为空/字段缺 | 上游源（腾讯/新浪/东财…）盘后/停牌/限流 | 如实告诉用户，不要补造数字；换交易时段重试 |
| 工具面突然少了 astock | `ROOSTBOT_ASTOCK_MCP_URL` 没配 / 配在别的进程 | 这是部署开关；未配置 = 能力关闭，不是故障 |

### 复现边界

- 本次只起了一个整跑 sidecar（47 工具），没有测分域 `mcp_domain_server.py`；
- 只真机调用了 `get_a_realtime`，其余 7 个只验证了注册与 schema；
- 行情是测试时点的真实快照，隔天复跑价格会变，不要拿本文的数字当断言基线。

## 沙箱 sidecar 启动（issue #87）

a-share 的 `aktools` 是 stdio MCP（`uvx --from aktools==0.1.13 aktools-mcp`）。
**进程在沙箱里启动**，控制面不 spawn 任何 MCP 进程：

1. 控制面用 `ExecServer::write_file` 把 `daemon.py` + `server.json` 写进
   `<workspace>/.roostbot/mcp-sidecar/a-share/aktools/`；
2. `exec(["python3", daemon.py, "start"])` 在沙箱里拉起常驻 daemon，daemon 再
   spawn `uvx …` 并持有它的 stdin/stdout；
3. 控制面把 JSON-RPC 请求写进沙箱 `in/<id>.json`，轮询 `out/<id>.json` 取回复
   （`crates/roostbot-api/src/mcp_stdio_bridge.rs`）；
4. 工具面出现 `a-share__get_quote`；`tools/call` 经同一条 exec/file 桥转发。

启用前置：

```bash
ROOSTBOT_MCP_SIDECAR=1
# 可选：ROOSTBOT_MCP_SIDECAR_PACKS=a-share（默认就是 a-share）
# 沙箱镜像里必须有 python3 + uvx（roostbot-sandbox 镜像有；
# debian:bookworm-slim 默认镜像没有），并且能出网。
```

首次启动 uvx 会下载 AKShare 依赖（约 150 MB）；第一回合 tools/list 可能因
超时先不出现工具，daemon 会继续启动，下一回合再出现。

### 具体卡点（未关 issue）

- `ExecServer` 只有**一次性** `exec`：没有持久 stdin/stdout / session API，
  所以控制面不能直接对着沙箱里的 MCP 子进程做 stdio 流。当前用 daemon + 文件
  spool 绕过（功能可用，但不是流式；每次请求多两次 exec/file 往返）。
  真流式需要给 provider 加 `open_session`（docker `exec -i` / daytona 流式
  process API），不在现有 trait 里。
- 默认 docker 镜像 `debian:bookworm-slim` 没有 python3/uvx；不换镜像时 sidecar
  无法启动。用 #96 的 roostbot-sandbox 镜像或自定义镜像。
- Daytona 的真实后台进程存活/文件可见性未实测（本环境无凭据）；docker 真实
  容器也未在本机跑通（镜像拉取成本），测试用 `LocalExecServer` 验证同一
  exec 面协议。
