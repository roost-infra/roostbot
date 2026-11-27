# 线程后台命令（`/threads/{id}/commands`）

交棒（hand-off）出去的命令的 HTTP 面。数据源**只有** `command_jobs` 账本
（迁移 `0015_exec_jobs.sql`）：交棒时 `run_command` 写一行 `running`，进程内的
等待器 / worker 的 watcher 收口成 `done` / `failed` / `killed` 并写
`stdout_tail` / `stderr_tail`。

三个接口：

| 方法 | 路径 | 用途 |
|---|---|---|
| GET | `/api/v1/threads/{thread_id}/commands?limit=50` | 列表（新的在前） |
| GET | `/api/v1/threads/{thread_id}/commands/{command_id}` | 单条详情 + 输出尾部 |
| POST | `/api/v1/threads/{thread_id}/commands/{command_id}/stop` | 停止（**501**，见下） |

都需要 Bearer；线程必须属于当前用户，否则统一 **404**（不泄露存在性）。

## 列表

`?limit=` 可选，默认 50，夹到 `1..=200`。响应：

```json
{
  "thread_id": "01a2…",
  "commands": [
    {
      "command_id": "01a2…",            // command_jobs.id（UUID）
      "tool": "Bash",
      "description": "npm test",
      "command": "npm test",
      "status": "running",
      "exit_code": null,
      "failure_reason": null,
      "tool_call_id": null,
      "log_path": "",
      "started_at": "2026-11-27T00:00:00.000Z",
      "handed_off_at": "2026-11-27T00:00:00.000Z",
      "ended_at": null
    }
  ]
}
```

形状对齐前端 `apps/web/src/types/commands.ts` 的 `CommandRun`。逐字段来源：

| `CommandRun` | 本服务给什么 | 说明 |
|---|---|---|
| `command_id` | `command_jobs.id` | — |
| `tool` | 常量 `"Bash"` | 只有 `run_command` 写这张表；`execute_code` 走 `ptc_runs` |
| `description` | **`command` 原文** | 账本不存 agent 的说明；命令原文是真实替代（托盘按它命名） |
| `command` | `command_jobs.command` | 额外字段（前端类型里没有，忽略即可） |
| `exit_code` | `command_jobs.exit_code` | 运行中为 `null` |
| `tool_call_id` | **恒 `null`** | 账本不存 tool call id。代价：托盘行不可点开工具卡（`CommandListRows` 对 null 有分支，不会崩） |
| `log_path` | **恒 `""`** | 本部署**没有** `.agents/threads/…/commands/*.log` 这类文件。**不编造路径**；尾部输出看详情接口 |
| `started_at` | `command_jobs.started_at` | 见下面「时间语义」 |
| `handed_off_at` | 同上 | 账本行的写入时刻就是交棒时刻 |
| `ended_at` | `command_jobs.ended_at` | 运行中为 `null` |
| `status` | 映射 | `running→running`、`done→completed`、`killed→stopped`、`failed→failed` |
| `failure_reason` | 推导 | `failed` 且有退出码 → `exit`；没有退出码 → `lost`（电脑失联） |
| `stopping` | 不返回 | 本部署没有可用的 stop，见下 |

### 时间语义（与 dsalpha 的差异）

账本只在**交棒**时写行，命令真正的开始时刻（工具等它的 `wait_secs`，默认
300s）**没有落库**。所以 `started_at = handed_off_at = command_jobs.started_at`。
托盘里的"N 分钟"会比真实运行时间短一段等待期。**不**用 `started_at - wait_secs`
反推：那会假装每条命令都恰好等满上限。

## 详情

返回列表行**加上** `thread_id` 与两条尾部输出（各最多 8 KiB，`TAIL_LIMIT`）：

```json
{
  "thread_id": "01a2…",
  "command_id": "01a2…",
  "tool": "Bash",
  "description": "cargo test",
  "command": "cargo test",
  "status": "failed",
  "exit_code": 101,
  "failure_reason": "exit",
  "tool_call_id": null,
  "log_path": "",
  "started_at": "2026-11-27T00:00:00.000Z",
  "handed_off_at": "2026-11-27T00:00:00.000Z",
  "ended_at": "2026-11-27T00:05:00.000Z",
  "stdout_tail": "…",
  "stderr_tail": "error[E0308]: …"
}
```

未知 `command_id`、或该命令属于别的线程 → 404 `command_not_found`；不是 UUID →
400 `invalid_command_id`。

## stop：501，不是假的 killed

`POST …/commands/{command_id}/stop`：

- 运行中的命令 → **501 `command_stop_unsupported`**。交棒后的命令跑在独立任务 /
  容器 / 宿主机上，`roostbot-exec` 的 `ExecServer` 只有「发起 + 等结果」，**没有
  kill / cancel API**，控制面拿不到进程句柄。回 `{stopped:true}` 是撒谎。
- 已结束的命令 → **409 `command_already_ended`**（没有可停止的对象）。
- 未知 / 别的线程 → 404 `command_not_found`。

`killed` 状态仍可能出现：由 provider 自己终止（例如 provider 侧超时）时收口。
那一行会以 `status: "stopped"` 展示。

## 没有的字段，为什么不用别的凑

| 前端字段 | 账本有吗 | 我们的选择 |
|---|---|---|
| `log_path` | 没有日志文件 | 空串（不编路径）；尾部输出走详情接口 |
| `tool_call_id` | 没有 | `null`（前端有 null 分支） |
| `description` | 没有 agent 说明 | 用 `command` 原文（真实，不是编造） |
| 精确开始时刻 | 没有 | 用交棒时刻，并在本文档写明误差来源 |

## 测试

`crates/roostbot-api/src/routes/thread_lifecycle.rs` 的 A2 测试覆盖：列表顺序 /
limit / 三种状态的形状、详情尾部与退出码、`lost` 推导、404 / 400 边、
stop 的 501（含完整路由）与 409。
