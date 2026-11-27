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
| `model_tokens_total` | counter | `model, kind=input\|output\|cache_read` |
| `model_ttft_seconds` | histogram | `model` |
| `model_chunk_gap_seconds` | histogram | `model` |
| `model_chars_total` | counter | `model` |
| `model_retries_total` | counter | `model, reason` |

`model_tokens_total{kind=cache_read} / model_tokens_total{kind=input}` = **缓存命中率**，
和 `stream_metrics` 里的 `cache_hit_ratio` 同源，别算两遍。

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

- 日志：stdout JSON（已有）；**每条带 `run_id`/`thread_id`（有则带）、`trace_id`/`span_id`**；
- trace：`tracing-opentelemetry` + OTLP → Tempo；span 层级
  `http.request → run → model.call → tool.call → sandbox.exec → db.query`；
- 采样：默认 10%，`ROOSTBOT_OTEL_SAMPLE` 可调；错误/慢请求由 collector 补采。

## 9. 告警（先 6 条）

```yaml
- HTTP 5xx 比例 > 1% (5m)
- http_request_duration_seconds p95 > 2s (10m)
- runs_finished_total{status="failed"} 比例 > 5% (15m)
- model_ttft_seconds p95 > 3s (10m)
- approvals_pending > 50 (10m)
- jobs_dead > 0
```

## 10. 交付物

```text
crates/roostbot-telemetry/            初始化 + Prometheus 导出 + process 指标
  ├ init.rs       tracing JSON + OTel layer + exporter（未配置时 no-op）
  ├ http.rs       中间件：RED / in-flight / 响应字节
  ├ sse.rs        SSE 连接 / 慢消费者 / 断开原因
  ├ metrics.rs    指标目录 + Telemetry 句柄
  └ server.rs     GET /metrics（独立端口 ROOSTBOT_METRICS_ADDR，默认关）
ops/prometheus/roostbot.yml          抓取片段
ops/grafana/roostbot-api.json        面板
ops/grafana/roostbot-alerts.yml      6 条告警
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

**端口选择**：避开 9091/9101/8081/3101/3201/3300/4317/4318，用 **9092**（api）、**9093**（worker）。

## 服务身份

```text
service.name        = roostbot-api / roostbot-worker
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
- **延后**：`trace_id`/`span_id` 还没进 JSON 日志（需要在 fmt 层做自定义字段注入）；
  业务 span（`run → model.call → tool.call → sandbox.exec → db.query`）还没显式建，
  现在只有 `tower-http` 的请求 span。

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
   `db_acquire_wait_seconds` 延后（会给每个 repo 调用点加计时，属于第二批）。

## 延后到第二批

| 组 | 指标 |
|---|---|
| 回合细节 | `turn_steps`、`turn_tool_calls`、`approval_wait_seconds`、`inbox_claims_total`、`compactions_total`、`context_tokens_after_compaction` |
| 模型细节 | `model_chars_total`、`model_retries_total`（需要 provider 适配器上报重试原因） |
| 工具 / 沙箱 / MCP | `tool_calls_total`、`tool_duration_seconds`、`tool_timeouts_total`、`sandbox_acquire_seconds`、`sandbox_leases_active`、`sandbox_errors_total`、`command_jobs_running`、`mcp_*`（需要各执行面统一打点） |
| 存储细节 | `db_acquire_wait_seconds`、`db_query_duration_seconds{op}`、`db_errors_total{kind}`、`frames_published_total`、`frames_subscribers`、`frames_publish_errors_total` |
| 队列细节 | `worker_processes`（cadvisor 已有）、`job_claim_latency_seconds`、`job_attempts_total` |
| HTTP 细节 | `http_request_body_bytes_total`（要读完 body 才准，先不做） |
| trace 细节 | 业务 span 层级、`trace_id` 进日志 |

## 运维接入（47.90）

1. **合并抓取片段**：把 `ops/prometheus/roostbot.yml` 的两个 job 追加到
   `/opt/observability/prometheus.yml` 的 `scrape_configs`，重启 Prometheus
   （`docker compose restart prometheus`）。Targets 页应出现
   `roostbot-api` / `roostbot-worker` 且 `up=1`。
2. **导入面板**：Grafana → Dashboards → Import，上传
   `ops/grafana/roostbot-api.json`（folder `Roost`，uid `roostbot-api`）。
   它假设数据源 uid 是 `prometheus`（现有栈的默认数据源）。
3. **告警**：把 `ops/grafana/roostbot-alerts.yml` 放到
   `/opt/observability/grafana/provisioning/alerting/` 后重启 Grafana；
   或在 Grafana Alerting 里照抄 6 条。**现有栈没有 contact point**，规则会 firing
   但不会发通知——要收通知先加 contact point。
4. **给两个进程配环境变量**（部署侧）：
   ```text
   api:    ROOSTBOT_METRICS_ADDR=127.0.0.1:9092  OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
   worker: ROOSTBOT_METRICS_ADDR=127.0.0.1:9093  OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
   ```
   两个都不配 = 完全 no-op（旧部署升级不会突然开端口）。
5. nginx 若反代 API，SSE 的两条（`gzip off` + `proxy_buffering off`）照旧，与
   指标无关（`/metrics` 只绑本机，不应经 nginx 暴露）。
