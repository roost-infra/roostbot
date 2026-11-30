# 沙箱用量上报契约（`POST /internal/v1/usage/sandbox`）

- 相关：issue #231、`crates/roostbot-billing/src/usage.rs`、
  `crates/roostbot-db/migrations/0061_billing_usage.sql`
- 状态：**服务间接口**（服务 → Console），不是前端契约。
- 幂等键与 issue #231 原文的差异见下文「幂等键」；Console 侧需按本文口径接受带
  区间后缀的键（部署前置条件，未在本仓验证）。

## 请求

`POST /internal/v1/usage/sandbox`，body：

```json
{
  "idempotency_key": "roostbot:docker:sb-1:1700000000000",
  "user_id": "user-1",
  "provider": "docker",
  "sandbox_id": "sb-1",
  "resources": { "cpu": 2.0, "memory_gb": 4.0, "disk_gb": 10 },
  "seconds": 60.0,
  "tier": "standard",
  "started_at": "2026-01-01T00:00:00.000Z",
  "ended_at": "2026-01-01T00:01:00.000Z"
}
```

`resources` 与创建沙箱时 `SandboxSpec.cpus/memory_mb` 使用**同一份档位解析结果**
（`crates/roostbot-api/src/computers.rs::tier_resources`），不再出现「按 2 CPU 创建、
按 4 CPU 上报」。`tier` 是这段运行**开始时**的档位快照；运行中改档位只影响下一次启动。

## 幂等键

```
roostbot:<provider>:<sandbox_id>:<started_at_millis>
```

- issue #231 原文写的是 `roostbot:<provider>:<sandbox_id>`；实现增加了
  `started_at` 毫秒后缀，原因：同一个 provider 沙箱会被复用（Daytona 唤醒同名
  沙箱 / Docker 固定容器名）。只有 `(provider, sandbox_id)` 时，resume 后的新区间
  会与上一段拿到同一个键，Console 会按「重复」吞掉新区间的用量。
- 后缀是**区间身份**，不是随机值：`started_at` 是控制面每次起沙箱时写下的时刻，
  同一区间重试上报必须得到同一个键（`sandbox_usage_key` 是纯函数）。
- 本地 `sandbox_runs` 的主键是 `(provider, sandbox_id, started_at)`，与键一一对应；
  两处不要各自换口径。
- **前置条件**：Console 的去重实现必须把完整键（含后缀）当作不透明字符串处理。
  Console 若只接受 issue #231 的三段格式，resume 区间的计费需要先在 Console 侧
  确认新键格式——这是跨仓契约，本仓不能单方面假设。

## 失败分类

| 结果 | 分类 | 本地动作 |
|---|---|---|
| 网络不可达 / 5xx / 401、402、403、404 | 可重试 | `reported_at` 保持 null，worker 退避重试 |
| 409 | 已结算 | 按已上报处理，不重复扣 |
| 其余 4xx（含 429 产品上限） | 永久失败 | `reported_at = now()` + `report_error` |
| 2xx 但响应不是认识的 JSON | 可重试 | 视为代理维护页 / 网关错误页，保留重试 |

上限 / 超时后的终态策略由部署按 Console 容量决定，本仓目前只做有界退避
（5s 起步翻倍，封顶 5 分钟）。

## 关闭事实的持久化

关闭事实分两步：先写 `sandbox_close_intents`（一段区间 = 一行，主键与
`sandbox_runs` 相同），再写 `sandbox_runs` 事实行，事实行写入成功后删除意图。
事实行写失败（或进程在两步之间退出）时 worker 每轮把意图补写成事实行，再用
`claim_due` 正常上报；日志不是重试机制。

三条生命周期路径的顺序与失败语义不同（都刻意如此）：

| 路径 | 顺序 | 意图写入失败 |
|---|---|---|
| stop | provider.stop 成功后：写意图 → 写事实 | 只记 error 日志，不拦停机（停机是用户动作） |
| reinstall | 写意图 → provider.remove → 新建沙箱并写事实 | 中止重建（返回 503），避免旧区间账单静默消失 |
| delete | 软删与意图**同一事务**提交 → 写事实 | 事务失败即删除失败（不写任何账单行） |

delete 的意图与软删在同一事务里提交：worker 只会在软删成功后看到意图，因此软删
失败不会把仍在运行 / 仍然存在的区间当成关闭事实；事务提交后进程若在补写事实行前
退出，意图仍会被 worker 补写。
