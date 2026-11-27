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
  ├ http.rs       中间件：RED / in-flight / SSE
  ├ db.rs         池 gauge + query 计时
  └ worker.rs     槽位 / job 队列 gauge
GET /metrics（独立端口 ROOSTBOT_METRICS_ADDR，默认关）
ops/grafana/dashboards/roostbot.json
ops/grafana/alerts.yml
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
ops/grafana/roostbot-api.json       面板（服务/HTTP/回合/模型/工具）
ops/grafana/roostbot-alerts.yml     告警规则（6 条）
```
