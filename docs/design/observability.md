# 可观测：指标目录（全链路）

> 目标：HTTP / 进程 / 回合 / 模型 / 工具 / 沙箱 / MCP / 存储 / 队列 **每一层都有指标**，
> 且能按 run 串起来。日志与 trace 见各层说明；指标进已有的 Grafana 栈。

## 0. 三条纪律（先定，否则 Grafana 会被基数拖死）

1. **label 基数**：`route` 用模板（`/threads/{id}`），**绝不放 `run_id` / `thread_id` / `user_id`**。
   需要按 run 定位时查日志或 trace。
2. **命名**：`<domain>_<thing>_<unit>`；单位后缀 `_seconds` / `_bytes` / `_total` / `_ms` 只选一种口径。
3. **直方图桶**：延迟用 `[0.005,0.01,0.025,0.05,0.1,0.25,0.5,1,2.5,5,10,30,60]`；
   秒级先想清楚上限（模型调用可能 60s+，SSE 可能小时级）。

## 1. 进程 / 主机

| 指标 | 类型 | 来源 | 说明 |
|---|---|---|---|
| `process_cpu_seconds_total` | counter | `metrics-process` | 进程 CPU |
| `process_resident_memory_bytes` | gauge | `metrics-process` | RSS |
| `process_open_fds` / `process_max_fds` | gauge | `metrics-process` | 泄漏排查 |
| `process_threads` | gauge | `metrics-process` | tokio 线程数 |
| `process_start_time_seconds` | gauge | 自己 | 重启检测 |
| `container_cpu_usage` / `container_memory_working_set_bytes` | — | **cAdvisor/node_exporter** | 容器层，已由栈提供 |
| `node_cpu` / `node_memory` / `node_filesystem_avail` | — | **node_exporter** | 主机层，已由栈提供 |

**注意**：主机/容器指标**不要自己造**，用 node_exporter / cAdvisor；我们只暴露进程级。

## 2. HTTP（RED）

| 指标 | 类型 | labels |
|---|---|---|
| `http_requests_total` | counter | `route, method, status` |
| `http_request_duration_seconds` | histogram | `route, method` |
| `http_requests_in_flight` | gauge | `route` |
| `http_response_bytes_total` | counter | `route` |
| `http_request_body_bytes_total` | counter | `route` |
| `sse_connections` | gauge | `stream=threads\|rooms` |
| `sse_slow_consumers_total` | counter | `stream`（`Lagged` 次数）|

**SSE 特殊**：长连接**不要**计入 `http_request_duration_seconds`（会把 p95 拉爆）；
单独用 `sse_connection_seconds` 直方图 + `sse_disconnects_total{reason}`。

## 3. 回合（Agent 主链路）

| 指标 | 类型 | labels |
|---|---|---|
| `runs_started_total` | counter | `source=thread\|room\|dm\|automation` |
| `runs_running` | gauge | — |
| `runs_finished_total` | counter | `status=completed\|cancelled\|interrupted\|failed` |
| `turn_duration_seconds` | histogram | `status` |
| `turn_steps` | histogram | — |
| `turn_tool_calls` | histogram | — |
| `approvals_pending` | gauge | — |
| `approval_wait_seconds` | histogram | `decision=approve\|deny\|timeout` |
| `inbox_pending` | gauge | `kind=steer\|queue` |
| `inbox_claims_total` | counter | `kind` |
| `compactions_total` | counter | `strategy` |
| `context_tokens_after_compaction` | histogram | — |

## 4. 模型（成本与流式）

| 指标 | 类型 | labels |
|---|---|---|
| `model_calls_total` | counter | `provider, model, outcome` |
| `model_duration_seconds` | histogram | `model, kind=complete\|stream` |
| `model_tokens_total` | counter | `model, kind=input\|output\|cache_read\|cache_write` |
| `model_prefix_cache_hit_ratio` | gauge | `model` |
| `model_ttft_seconds` | histogram | `model` |
| `model_chunk_gap_seconds` | histogram | `model` |
| `model_chars_total` | counter | `model` |
| `model_retries_total` | counter | `model, reason` |
| `model_fallbacks_total` | counter | `from, to` |

### 前缀缓存：怎么读、怎么排查

**两个出口同源**，别算两遍：

- `model_prefix_cache_hit_ratio{model}`（gauge，0..1）——**单次调用**的命中率，是"此刻"
  的状态，直接告警用这个；
- `model_tokens_total{kind="cache_read"} / {kind="input"}`——**累计**口径，看趋势。
  累计比值掩盖"最近掉下来了"，所以别用它做告警。

**口径**（有个坑，踩过）：`input_tokens` **含**命中部分。Anthropic 上报的
`input_tokens` 不含缓存，所以在 `roostbot-providers` 的适配层就把
`input + cache_read + cache_creation` 合成总输入；OpenAI 兼容家本来就含。
由此：

| 现象 | 含义 |
|---|---|
| 比值 > 1 | **口径没统一**（历史 bug：Anthropic 上出现过 1832%） |
| 只有 `cache_write` 涨、`cache_read` 不动 | 前缀一直在变，或根本没复用 |
| 两个都恒为 0 | provider 那边没开缓存（见下表） |

**provider 差异**：

| provider | 缓存怎么生效 | 报写入量 |
|---|---|---|
| OpenAI 兼容（含 DeepSeek） | 自动按前缀命中；我们额外带 `prompt_cache_key`（前缀指纹）改善**路由亲和** | ❌ 不报（`cache_write` 恒 0） |
| Anthropic | **必须显式** `cache_control` 断点，否则永不命中 | ✅ 报 |

开关：`ROOSTBOT_ANTHROPIC_PROMPT_CACHE`、`ROOSTBOT_OPENAI_PROMPT_CACHE_KEY`
（都默认开，置 `0` 关）。策略读 env 在装配根（`apps/assembly`），provider 层保持纯。

**真实基线**（2026-12-06，DeepSeek `deepseek-chat`，18k token 的 system+工具表前缀）：

| 回合 | input | cache_read | 命中率 |
|---|---|---|---|
| 1（新前缀） | 18,099 | 896 | 4.95% |
| 2 | 18,099 | 17,920 | **99.01%** |
| 3 | 18,099 | 17,920 | **99.01%** |

新前缀第一次只有零星命中（同一段 system 在别的线程里被缓存过——DeepSeek 的缓存是
**内容寻址、跨线程**的）；第二回合起稳定 99%。命中部分按 1/10 价计费，等于每回合省下
约 16k token 的全价成本。

**命中率掉下来该查什么**（按可能性排序）：

1. **工具表变了** —— pack 按 bot 启停、MCP 连上/断开，都会改 `tools` 数组；
2. **会话头被重写** —— 头部应当是"写一次 + 追加"，不是每回合重算；
3. **窗口裁剪 / 上下文压缩** 动了历史前缀（默认 1000 轮 / 2000 条才裁，正常不会）；
4. 换了 provider 或模型（缓存按 provider + 模型分开）。

## 5. 工具 / 沙箱 / MCP

| 指标 | 类型 | labels |
|---|---|---|
| `tool_calls_total` | counter | `tool, ok` |
| `tool_duration_seconds` | histogram | `tool` |
| `tool_timeouts_total` | counter | `tool` |
| `sandbox_acquire_seconds` | histogram | `provider=docker\|daytona\|local` |
| `sandbox_leases_active` | gauge | `provider` |
| `sandbox_errors_total` | counter | `provider, kind` |
| `command_jobs_running` | gauge | — |
| `mcp_tool_calls_total` | counter | `server, binding=ptc\|direct\|both, ok` |
| `mcp_overlay_installs_total` | counter | `result` |
| `mcp_discovery_failures_total` | counter | `server` |

## 6. 存储

| 指标 | 类型 | labels |
|---|---|---|
| `db_pool_connections` | gauge | `state=idle\|used` |
| `db_pool_max_connections` | gauge | — |
| `db_acquire_wait_seconds` | histogram | — |
| `db_query_duration_seconds` | histogram | `op`（repo 方法名，低基数） |
| `db_errors_total` | counter | `kind=unique\|unavailable\|timeout` |
| `items_persist_batch_size` | histogram | — |
| `items_persist_duration_seconds` | histogram | — |
| `items_persist_failures_total` | counter | — |
| `frames_published_total` | counter | `bus=memory\|redis\|nats` |
| `frames_subscribers` | gauge | `bus` |
| `frames_publish_errors_total` | counter | `bus` |

PG 自身的连接数/锁等待/慢查询建议接 **postgres_exporter**，不要重复实现。

## 7. 队列与 worker（"正在 running 的 worker 数"拆成四个）

原文的"running worker"有歧义，拆开才可诊断：

| 指标 | 含义 | 来源 |
|---|---|---|
| `worker_processes` | worker 进程数 | 进程启动时注册 + cAdvisor |
| `worker_slots_active` | worker 并发槽位占用（代码里 `CONCURRENCY=4`）| 循环 inc/dec |
| `jobs_running` | DB 中 `status='running'` 的 job 数 | 定时查询（15s）|
| `jobs_queued` / `jobs_dead` | 队列深度/死信 | 定时查询 |
| `job_claim_latency_seconds` | 落库到被认领的延迟 | `run_at` vs `locked_at` |
| `job_attempts_total` | 重试次数 | claim 时 inc |

## 8. 日志与 trace（与指标对齐）

- 日志：stdout JSON（Promtail 采集）；**有 span 上下文时**顶层带 32 位 `trace_id` /
  16 位 `span_id`（`crates/roostbot-telemetry/src/logfmt.rs`），其余字段与第一批逐字一致；
  `run_id` / `thread_id` 通过 `run` span 的字段出现（span 内事件都能看到）。
  - 装了 OTel 层：id 就是交给 exporter 的 `SpanContext`，与 Tempo 里的 trace 逐一对应；
  - 没装 OTel 层：`TraceIdLayer` 生成**仅日志内可串**的后备 id（子 span 继承同一
    `trace_id`）。它不参与导出，是本地/未接采集时的关联口径。
- trace：`tracing-opentelemetry` + OTLP → Tempo；span 层级
  `http.request → run → gateway.issue_grant/gateway.vault → model.call → tool.call → sandbox.exec → compaction`；
  `db.query` 仍在第三批（见下）。
- 采样：默认 10%，`ROOSTBOT_OTEL_SAMPLE` 可调；错误/慢请求由 collector 补采。

## 9. 告警（10 条：第一批 6 条 + 第二批 4 条）

```yaml
# 第一批（全局 / 主链路）
- HTTP 5xx 比例 > 1% (5m)
- http_request_duration_seconds p95 > 2s (10m)
- runs_finished_total{status="failed"} 比例 > 5% (15m)
- model_ttft_seconds p95 > 3s (10m)
- approvals_pending > 50 (10m)
- jobs_dead > 0

# 第二批（组件内部）
- 网关 5xx 比例 > 1% (5m)                       # http_requests_total{job="roostbot-gateway"}
- tool_calls_total{ok="false"} 比例 > 5% (15m)   # 工具失败率
- sandbox_errors_total 10m 内 > 5                 # 执行面故障
- job_claim_latency_seconds p95 > 30s (10m)      # worker 认领延迟（队列堆积）
- model_prefix_cache_hit_ratio < 0.5 (30m)        # 前缀缓存掉下来（先是钱，再是疑似前缀被打碎）
```

## 10. 交付物

```text
crates/roostbot-telemetry/            初始化 + Prometheus 导出 + process 指标 + 日志↔trace
  ├ init.rs       tracing JSON + OTel layer + exporter（未配置时 no-op）
  ├ logfmt.rs     顶层 trace_id / span_id 注入（有 span 上下文时；形状其余不变）
  ├ http.rs       中间件：RED / in-flight / 响应字节
  ├ sse.rs        SSE 连接 / 慢消费者 / 断开原因
  ├ metrics.rs    指标目录 + Telemetry 句柄
  └ server.rs     GET /metrics（独立端口 ROOSTBOT_METRICS_ADDR，默认关）
ops/prometheus/roostbot.yml          抓取片段（api 9092 / worker 9093 / gateway 9094）
ops/grafana/roostbot-api.json        面板：服务 / HTTP / 回合 / 模型 / 存储 /
                                     内部链路 / 回合细节 / 队列 / 网关
ops/grafana/roostbot-alerts.yml      10 条告警（§9）
apps/gateway/                        网关接入 telemetry（RED 中间件 + gateway.* span）
```

**不做**：自己实现主机/容器/PG 指标（node_exporter / cAdvisor / postgres_exporter 已有）。

---

# 附：部署到 47.90 的接入契约（已确认）

roostbot 与 observability 栈**同机部署**（47.90.253.85），因此不需要任何新的基础设施。

## 现有栈（来自 `knowledge/infra/roost-observability-47.90.md`）

```text
Grafana     127.0.0.1:3300   → https://grafana.roostbots.com
Loki        127.0.0.1:3101   保留 14 天
Prometheus  127.0.0.1:9091   保留 30 天（只抓本机 target）
Tempo       127.0.0.1:3201   OTLP 4317/4318（只绑本机）
node_exporter 9101 · cadvisor 8081 · Promtail（收所有容器 stdout + nginx 日志）
```

## 我们的三个出口

| 信号 | 出口 | 配置 |
|---|---|---|
| 日志 | **stdout JSON**（已被 Promtail 采集，零配置）| 无需配置 |
| Trace | OTLP → `127.0.0.1:4317`（gRPC）或 `4318`（HTTP）| `OTEL_EXPORTER_OTLP_ENDPOINT` |
| 指标 | `GET /metrics` 文本端点，Prometheus 抓 | `ROOSTBOT_METRICS_ADDR=127.0.0.1:9092` |

**端口选择**：避开 9091/9101/8081/3101/3201/3300/4317/4318，用 **9092**（api）、**9093**（worker）、**9094**（gateway）。`ROOSTBOT_METRICS_ADDR=1|true|default` 时按 `service.name` 取默认端口，不会三个进程抢同一个端口。

## 服务身份

```text
service.name        = roostbot-api / roostbot-worker / roostbot-gateway
service.instance.id = {hostname}-{pid}
deployment.environment = ROOSTBOT_ENV（dev/staging/prod）
service.version     = CARGO_PKG_VERSION
```

Grafana 里按 `service=~"roostbot.*"` 过滤即可；与 dsalpha 的 `roost-dsalpha` 面板并列。

## Prometheus 抓取片段

```yaml
# /opt/observability/prometheus.yml 追加
scrape_configs:
  - job_name: roostbot-api
    static_configs: [{ targets: ['127.0.0.1:9092'] }]
  - job_name: roostbot-worker
    static_configs: [{ targets: ['127.0.0.1:9093'] }]
```

## nginx（若走 nginx 反代）

```nginx
location /api/ { gzip off; proxy_buffering off; }
```

**两条都要**：`gzip off` 防止压缩缓冲，`proxy_buffering off` 防止 nginx 攒包。
应用侧已经发了 `Cache-Control: no-cache` + `X-Accel-Buffering: no`（`4e7d1ce`）。

## 已知缺口（沿用现有栈的现实）

- Loki / Prometheus / OTLP **没有 TLS/认证**，只能同机或内网；
- 现有告警**没有 contact point**（不会真发通知）；
- 目前只采集 47.90；roostbot 若扩到 47.79/47.82，需各装 exporter + 解决跨机鉴权。

## 交付清单（本仓库）

```text
crates/roostbot-telemetry/          init + OTLP trace + Prometheus 文本导出
ops/prometheus/roostbot.yml         抓取片段（给运维合并到 /opt/observability）
ops/grafana/roostbot-api.json       面板（服务/HTTP/回合/模型/存储）
ops/grafana/roostbot-alerts.yml     告警规则（6 条）
```

---

# 实现状态（第一批，2026-11-27）

## 落地清单

```text
crates/roostbot-telemetry/           init（no-op 判定）+ OTLP trace + Prometheus 文本导出
  ├ config.rs                        环境解析 / 采样率 / 指标地址（no-op 的唯一判断点）
  ├ init.rs                          provider / tracing 层 / 关停（flush + shutdown）
  ├ metrics.rs                       指标目录（名字、label、桶）+ Telemetry 句柄
  ├ http.rs                          axum 中间件：RED / in-flight / 响应字节
  ├ sse.rs                           SSE 连接守卫（连接数 / 时长 / Lagged / 断开原因）
  └ server.rs                        GET /metrics（应用指标 + 进程指标）
ops/prometheus/roostbot.yml          两个 job 的抓取片段（9092 api / 9093 worker）
ops/grafana/roostbot-api.json        面板：服务概览 / HTTP RED / 回合 / 模型 / 存储
ops/grafana/roostbot-alerts.yml      6 条告警（§9）
```

## 开关（未配置 = no-op）

| 环境变量 | 作用 | 默认 |
|---|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | OTLP/HTTP trace 端点，例如 `http://127.0.0.1:4318` | 不导出 |
| `ROOSTBOT_METRICS_ADDR` | `GET /metrics` 监听地址；`1`/`true`/`default` 用默认端口 | 不开启 |
| `ROOSTBOT_OTEL_SAMPLE` | 采样率 `0..=1` | `0.1` |
| `ROOSTBOT_ENV` | `deployment.environment` | `dev` |

**no-op 的唯一判断点**在 `crates/roostbot-telemetry/src/init.rs`：

```rust
if trace_endpoint.is_none() && metrics_addr.is_none() {
    return Ok(TelemetryGuard::disabled());
}
```

两个出口都没配时不装 exporter、不绑端口、不装全局 provider、不起线程；`AppState`
默认持有 `Telemetry::disabled()`，每次打点只是一次 `Option` 判断。所有单测因此零依赖：
不需要 collector、不需要端口、不会互相抢进程环境变量。

端口按附录契约：**9092（api）/ 9093（worker）**，只绑 `127.0.0.1`。

## 已接指标

| 指标 | 类型 | 打点位置 | 备注 |
|---|---|---|---|
| `http_requests_total{route,method,status}` | counter | `roostbot-telemetry::http::track` | route 用 `MatchedPath` **模板** |
| `http_request_duration_seconds{route,method}` | histogram | 同上 | **SSE 不计**（`*/events` 跳过） |
| `http_requests_in_flight{route}` | up-down → gauge | 同上 | 只到响应头写完；SSE 连接数看 `sse_connections` |
| `http_response_bytes_total{route}` | counter | 同上 | 只有已知 body 长度才记 |
| `sse_connections{stream}` | up-down → gauge | `SseGuard`（threads/rooms/computers） | `Drop` 递减，客户端断连不漏 |
| `sse_connection_seconds{stream}` | histogram | `SseGuard::drop` | 连接存活时长 |
| `sse_slow_consumers_total{stream}` | counter | 三处 `Lagged` 分支 | |
| `sse_disconnects_total{reason}` | counter | `SseGuard` | `turn_completed` / `channel_closed` / `client_closed` |
| `runs_started_total{source}` | counter | `conversation::spawn_run` | `thread` / `room` / `automation`（`dm` 预留） |
| `runs_running` | up-down → gauge | spawn 起跑 / 终态落库 | |
| `runs_finished_total{status}` | counter | 终态落库后 | `completed` / `cancelled` / `interrupted` / `failed` |
| `turn_duration_seconds{status}` | histogram | 同上 | 起跑 → 终态落库 |
| `approvals_pending` | gauge | `telemetry_sampler`（15s SQL） | `approvals.status='pending'` |
| `inbox_pending{kind}` | gauge | 同上 | `steer` / `queue`（`interrupt` 并入 queue） |
| `model_calls_total{provider,model,outcome}` | counter | `stream_metrics::TimedModel` | 每次尝试都计（含重试），`ok`/`error` |
| `model_duration_seconds{model,kind}` | histogram | 同上 | `kind=complete|stream` |
| `model_tokens_total{model,kind}` | counter | 同上 | `input` / `output` / `cache_read` |
| `model_ttft_seconds{model}` | histogram | `spawn_run` 收尾（读 `stream_metrics`） | 没有正文增量不观测 |
| `model_chunk_gap_seconds{model}` | histogram | 同上 | **每回合记 p50/p95 两个观测**（近似，见下） |
| `db_pool_connections{state}` / `db_pool_max_connections` | gauge | `telemetry_sampler` | `sqlx` 的 `size()/num_idle()/options()` |
| `items_persist_batch_size` | histogram | `conversation` 的 writer 任务 | 一次批量 append 的 item 数 |
| `items_persist_duration_seconds` | histogram | 同上 | 只计 `append`，不含组批等待 |
| `items_persist_failures_total` | counter | 同上 | |
| `worker_slots_active` | up-down → gauge | `apps/worker` 主循环 | 领取任务 +1，结束 -1 |
| `jobs_running` / `jobs_queued` / `jobs_dead` | gauge | `telemetry_sampler`（15s SQL） | DB 是权威；`done` 不暴露 |
| `process_cpu_seconds_total` / `process_resident_memory_bytes` / `process_open_fds` / `process_max_fds` / `process_threads` / `process_start_time_seconds` / `process_virtual_memory_*` | counter/gauge | `metrics-process`（`metrics` facade） | 与业务指标合并渲染在同一个 `/metrics` |

进程指标为什么分两条路：`metrics-process` 只能写 `metrics` facade，而业务指标走 OTel
SDK。`/metrics` 用 `metrics-exporter-prometheus` 渲染进程指标、用
`opentelemetry-prometheus` 渲染业务指标，两段文本拼在同一个响应里（名字不重叠）。

## trace 状态

- OTLP/**HTTP**（`http-proto` + `reqwest-blocking-client`），**没有 tonic/gRPC 依赖**；
  47.90 的 Tempo 4318 直接可用：`OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318`。
- 采样：`ParentBased(TraceIdRatioBased(ROOSTBOT_OTEL_SAMPLE))`，默认 10%。
- 服务身份：`service.name` / `service.instance.id={hostname}-{pid}` /
  `deployment.environment` / `service.version`，以 OTel `Resource` 写进 trace 与
  Prometheus 的 `target_info`。
- `tracing` 的 span 经 `tracing-opentelemetry` 进 OTLP；未配置 trace 时 tracing 初始化
  与原来的 `fmt().json()` 完全等价。
- **第二批已补**：`trace_id` / `span_id` 已进 JSON 日志，业务 span 已显式建
  （见下"第二批实现状态"）；`db.query` 仍延后到第三批。

## 口径与近似（读面板前先看）

1. **route 模板**：取自 axum `MatchedPath`（如 `/api/v1/threads/{thread_id}`），
   不是请求里的真实 UUID；`run_id` / `thread_id` / `user_id` **不进任何 label**。
   代价是路由未匹配的 404 不进中间件（不产生高基数 label，也不计入 5xx 分母）。
2. **SSE 与 HTTP 分开**：`*/events` 只计请求数与 SSE 系列指标，
   **不**进 `http_request_duration_seconds`；`http_requests_in_flight` 统计的是
   "响应头还没写完"的请求，SSE 一旦开始推送就已经归还——活跃长连接看
   `sse_connections{stream}`。
3. **`model_chunk_gap_seconds`** 的原始 gap 序列只在进程内（`stream_metrics`）。
   导出时为控制内存，每回合只记 p50 与 p95 两个观测值，直方图是"回合分位数的分布"，
   不是"所有 gap 的分布"。要看单回合原始数据查日志 `target=roostbot::stream_metrics`。
4. **`runs_running` / `worker_slots_active` / `sse_connections`** 是 OTel
   up-down counter，Prometheus 里呈现为 gauge；进程崩溃时它们不会自动归零
   （没有 DB 对账），重启后从 0 重新计。
5. **`jobs_*` / `approvals_pending` / `inbox_pending`** 是 15s 采样，瞬时值；
   短命的 pending 行可能采不到（例如 1 秒内就被审批掉的）。
6. **DB 查询本身不监控**：`db_query_duration_seconds` / `db_errors_total` /
   `db_acquire_wait_seconds` 留到第三批（`roostbot-db` 有 311 个 repo 方法，
   需要先定 sqlx 统一埋点层，见下）。

## 第二批（2026-11-29）实现状态

目标：把**服务内部**的可观测补齐——gateway / server / worker 的指标、结构化日志
上下文（`trace_id` / `span_id`）与内部关键路径 span；告警从 6 条增加到 10 条。

### 落地清单

```text
crates/roostbot-telemetry/
  ├ logfmt.rs      JSON 日志顶层 trace_id / span_id（有 span 上下文时；形状其余不变）
  ├ metrics.rs     第二批 20 个指标方法（回合细节 / 模型 / 工具 / 沙箱 / MCP / 队列）
  └ config.rs      指标默认端口按 service 区分（api 9092 / worker 9093 / gateway 9094）
apps/gateway/      telemetry 初始化 + RED 中间件 + gateway.* span（此前完全未接入）
crates/roostbot-agent/      model.call / tool.call span；tool_* / model_retries 指标
crates/roostbot-sandbox/    ObservedProvider 装饰器：sandbox.exec + acquire/lease/errors
crates/roostbot-tools/      command_jobs_running（交棒后长命令，RAII 守卫）
crates/roostbot-compaction/ compaction span + compactions_total / context_tokens_after_compaction
crates/roostbot-api/        run span、turn_* / approval_wait / inbox_claims / model_chars / mcp_*
apps/worker/                job span、job_claim_latency / job_attempts
crates/roostbot-db/         Job.run_at（认领延迟所需元数据，不改队列语义）
ops/grafana/                面板 +4 行（内部链路 / 回合细节 / 队列 / 网关）、告警 10 条
```

### 已接指标（第二批新增）

| 指标 | 类型 | 打点位置 | 口径 / 备注 |
|---|---|---|---|
| `turn_steps` | histogram | `conversation::spawn_run` 收尾 | `Usage.steps`；失败回合无 Usage，**不观测**（不伪造 0） |
| `turn_tool_calls` | histogram | 同上 | `TimedTool` 在 `Tool::call` 入口计数（真正进工具实现的调用；审批拒绝 / 未找到工具不算） |
| `approval_wait_seconds{decision}` | histogram | `routes::approvals` 作答路径 | `decided_at - created_at`；`timeout` 档在"作答时发现已过期"路径用 `expires_at - created_at`（worker sweep 拿不到逐行时间，见缺口） |
| `inbox_claims_total{kind}` | counter | `ApiInbox::claim_steering` / `claim_next_queued` | `steer` / `queue`（`interrupt` 并入 queue，与 §3 目录一致） |
| `compactions_total{strategy}` | counter | `roostbot-compaction::CompressionHook` | `summary` / `budget`（只在真的发生压缩时记） |
| `context_tokens_after_compaction` | histogram | 同上 | 压缩账本里的 `tokens_after`（估算 token，不是 provider 计量） |
| `model_chars_total{model}` | counter | `conversation::spawn_run` 收尾 | 流式正文增量字符数（`stream_metrics.chars`） |
| `model_retries_total{model,reason}` | counter | `agent::Engine::stream_model_with_retry` | `reason` ∈ `rate_limit` / `server` / `network` / `timeout` / `unknown`（provider 按 429/5xx/网络/超时分类；旧构造点无分类信息记 `unknown`） |
| `model_fallbacks_total{from,to}` | counter | `agent::Engine::stream_with_retry` | issue #187：`from` / `to` 都是**目录 key**（`models.json` 的模型 key，基数受清单约束），不是 provider 的 model_id、也不是错误原文。降级成功/失败都记（它数的是"切了几次"，不是"切成了几次"） |
| `tool_calls_total{tool,ok}` | counter | `agent::execute_tool`（引擎调工具唯一出口） | `tool` 取注册名；工具面外调用记 `unknown`；`ok=true|false` |
| `tool_duration_seconds{tool}` | histogram | 同上 | 含沙箱内命令的墙钟（LONG_BUCKETS） |
| `tool_timeouts_total{tool}` | counter | 同上 | 只记 `ToolError::Timeout`（与普通失败分开） |
| `sandbox_acquire_seconds{provider}` | histogram | `roostbot-sandbox::ObservedProvider::create` | 从请求执行面到拿到租约（含等 Ready） |
| `sandbox_leases_active{provider}` | gauge | 同上（create 去重 +1 / remove 成功 -1） | 按 `(provider, handle.id)` 去重（create 幂等）；进程重启从 0 计 |
| `sandbox_errors_total{provider,kind}` | counter | 生命周期 / 执行失败分类 | `kind` ∈ `transient` / `gone` / `host_unavailable` / `host_lost` / `fatal`；策略拒绝不记 |
| `command_jobs_running` | gauge | `roostbot-tools::RunCommand` 交棒后 waiter | RAII guard：成功 / 失败 / panic unwind 都会 -1；只算交棒后仍在跑的长命令 |
| `mcp_tool_calls_total{server,binding,ok}` | counter | `api::mcp_direct::McpDirectTool::call` | `binding` ∈ `direct` / `both`（PTC wrapper 路径不在 API 面） |
| `mcp_overlay_installs_total{result}` | counter | `api::mcp_overlay` | `installed` / `skipped` / `error` |
| `mcp_discovery_failures_total{server}` | counter | `mcp_presets` / `browser_snapshot` / `mcp_oauth` 刷新 | 发现失败只记 server（`browser` / 预设名），不记工具名 |
| `job_claim_latency_seconds` | histogram | `apps/worker::run_once` 认领后 | `run_at`（落库 / 退避重排的到期时刻）→ 认领时刻；负延迟夹到 0 |
| `job_attempts_total` | counter | 同上 | 每次认领 +1（含重试；DB 同一 CAS 里 attempts+1） |

### span 层级（已落地）

```text
http.request（tower-http，第一批）
└─ run（api spawn_run；run_id / thread_id / source 字段）
   ├─ gateway.issue_grant → gateway.vault（网关进程内，另一条链路）
   ├─ model.call（每次上游尝试；model / attempt）
   ├─ tool.call（工具名；引擎调工具唯一出口）
   │  └─ sandbox.exec（provider / op）
   ├─ compaction（strategy / tokens_before / tokens_after）
   ├─ inbox.claim（kind / run_id 或 thread_id）
   └─ mcp_overlay.install（workspace_id）
job（worker，job_id / kind / attempt）
approval.answer / gateway.introspect（路由层）
```

`db.query` 仍未建（见第三批）：现在给 311 个 repo 方法逐个加 `#[instrument]` 的
维护成本 > 收益，先靠 `items_persist_*` + pool gauge 诊断。

### 日志 ↔ trace（第二批）

- 有 span 上下文的事件：JSON 顶层最前面多 `trace_id`（32 hex）/ `span_id`（16 hex），
  其余字段（timestamp / level / fields / target / span / spans）与第一批逐字一致；
  无 span 的事件不注键。
- 配置了 `OTEL_EXPORTER_OTLP_ENDPOINT`：id 取 tracing-opentelemetry attach 的
  `SpanContext`，与 Tempo 里的 trace **逐字一致**（有单测对比）。
- 未配置 trace：`TraceIdLayer` 生成仅日志内可串的后备 id（子 span 继承同一 trace_id，
  不参与导出）。这是本地 / 未接 collector 时的关联口径，不代表 Tempo 里有 trace。

### 网关（第二批新增接入）

- 身份：`service.name=roostbot-gateway`，指标端口 **9094**（`ROOSTBOT_METRICS_ADDR=1`
  时按服务名取默认）。
- 指标：HTTP RED（`/health` + 两条内部 grant 路由，route label 用模板）+
  `process_*`；此前网关只有 `fmt().json()` 日志。
- span：`gateway.issue_grant`（user/bot/workspace/run/computer 字段）、
  `gateway.vault`（workspace_id；明文凭据不进任何日志 / span）、`gateway.introspect`
  （token 凭据不进字段）。
- 抓取：`ops/prometheus/roostbot.yml` 新增 `roostbot-gateway` job；面板新增"网关"行；
  告警新增"网关 5xx 比例 > 1%"。

### 口径与近似（第二批，读面板前先看）

1. **`tool` label**：取注册名；引擎拿不到工具实现时记 `unknown`（不把模型自由文本
   写进 label）。MCP direct 工具会**同时**计入 `tool_calls_total{tool=...}` 与
   `mcp_tool_calls_total`——两个面分别回答"工具面整体健康"与"某 MCP server 健康"，
   没有重复口径问题。
2. **`turn_tool_calls` 与 `tool_calls_total` 分母不同**：前者只算进到
   `Tool::call` 的调用（回合账本），后者算引擎派发的全部调用（含工具面外 /
   审批拒绝前）；两者不相等是预期。
3. **`approval_wait_seconds{decision="timeout"}` 覆盖不全**：只有"作答时发现已过期"
   的路径能拿到逐行时间；worker 的 30s `expire_overdue` 只返回行数，拿不到每行
   `created_at`。要补需要让 sweep 返回行（第三批）。
4. **`sandbox_leases_active`** 按 `(provider, handle.id)` 去重，`stop` / `archive`
   只释放计算不结束租约；进程重启后从 0 重新计（无 DB 对账，与 `runs_running` 同口径）。
5. **`command_jobs_running`** 只统计交棒后仍在跑的**长命令**，不是所有
   `run_command` 调用；进程被 kill 时 gauge 随进程消失。
6. **降级的两个观测出口互补**：`model_fallbacks_total{from,to}` 是**次数**，
   `Usage.model` / `Usage.fallbacks`（落 `runs.usage`）是**结果**（这一回合实际
   服务的是谁、切了几次）。只查指标看不出是哪个回合切的，只查 usage 看不出
   是从哪切到哪——两者都要（ADR 0031）。逐次调用的账本看
   `Usage.model_usage[]`（含摘要调用与 `source=subagent` 的归集条目，
   见 ADR 0038 / `docs/design/model-usage.md`）；顶层聚合值仍是 UI 口径。
7. **`model_retries_total` 的 reason**：只有可重试的 `UpstreamClassified` 会打点
   （provider 按 429 / 5xx / 网络 / 超时分类）；`unknown` 表示"可重试但没分类信息"。
8. **`mcp_tool_calls_total` 的 binding** 只覆盖 API 的 direct 面（`direct` / `both`）；
   PTC wrapper 的远端调用在 `tool_calls_total` 里（tool 名即包装工具），不在这里重复。
9. **`turn_steps` 在失败回合缺失**：失败回合没有可信用量，直方图不观测（不是 0 步）。

### 第三批延后

| 组 | 项 | 为什么延后 |
|---|---|---|
| 存储 | `db_query_duration_seconds{op}`、`db_errors_total{kind}`、`db_acquire_wait_seconds` | `roostbot-db` 311 个 repo 方法逐个埋点不划算；先定 sqlx 统一层（或按 hot path 白名单） |
| 帧总线 | `frames_published_total`、`frames_subscribers`、`frames_publish_errors_total` | 三个实现（memory / redis / nats）分散在 api 与两个 crate，需要先统一 trait 钩子 |
| HTTP | `http_request_body_bytes_total` | 只有读完 body 才准；会把流式请求变成缓冲，违背 SSE 设计 |
| 进程 | `worker_processes` | cAdvisor 已有，不重复造 |
| 审批 | timeout sweep 的逐行等待时长 | 需要 sweep repo 返回行（与 #81 清扫口径一起改） |
| trace | `db.query` span | 同存储组：先有 sqlx 统一层 |

## 运维接入（47.90）

1. **合并抓取片段**：把 `ops/prometheus/roostbot.yml` 的三个 job 追加到
   `/opt/observability/prometheus.yml` 的 `scrape_configs`，重启 Prometheus
   （`docker compose restart prometheus`）。Targets 页应出现
   `roostbot-api` / `roostbot-worker` / `roostbot-gateway` 且 `up=1`。
2. **导入面板**：Grafana → Dashboards → Import，上传
   `ops/grafana/roostbot-api.json`（folder `Roost`，uid `roostbot-api`）。
   它假设数据源 uid 是 `prometheus`（现有栈的默认数据源）。第二批新增
   "内部链路 / 回合内部细节 / 队列·worker / 网关"四行。
3. **告警**：把 `ops/grafana/roostbot-alerts.yml` 放到
   `/opt/observability/grafana/provisioning/alerting/` 后重启 Grafana；
   或在 Grafana Alerting 里照抄 10 条。**现有栈没有 contact point**，规则会 firing
   但不会发通知——要收通知先加 contact point。
4. **给三个进程配环境变量**（部署侧）：
   ```text
   api:     ROOSTBOT_METRICS_ADDR=127.0.0.1:9092  OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
   worker:  ROOSTBOT_METRICS_ADDR=127.0.0.1:9093  OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
   gateway: ROOSTBOT_METRICS_ADDR=127.0.0.1:9094  OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
   ```
   都不配 = 完全 no-op（旧部署升级不会突然开端口）；`ROOSTBOT_METRICS_ADDR=1`
   时默认端口按服务区分（api 9092 / worker 9093 / gateway 9094）。
5. nginx 若反代 API，SSE 的两条（`gzip off` + `proxy_buffering off`）照旧，与
   指标无关（`/metrics` 只绑本机，不应经 nginx 暴露）。
