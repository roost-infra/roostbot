# 执行位置：runtime 跑在哪儿

> 问题：dsalpha 的 loop 跑在 API 进程里、多租户共享；我们的 native loop 和 ACP harness 放哪？
> 结论：**默认放进"一个 workspace 一个容器"的 runner 里**，控制面只编排。
> 与 `roost-cloud` 的 docker runtime 一致（`docs/design/docker-runtime.md`）。

---

## 1. 三个候选位置

| 位置 | 谁这么做 | 隔离 | 迁移成本 | 多租户风险 |
|---|---|---|---|---|
| **A. API 进程内** | dsalpha | 无（同进程多租户） | 最低 | 高（一个租户的回合能拖垮整个 worker） |
| **B. 独立 runner 进程**（同机，另一进程） | — | 进程级 | 中 | 中（仍需 self 调度与资源限制） |
| **C. 工作区容器内** | roost-cloud | 容器级 | 高（要建 runner 协议与镜像） | **低** |

dsalpha 是 A，而且它为此付了很重的代价。

---

## 2. dsalpha 的 in-process 多租户代价（来自勘察）

因为 loop 与 API 同进程、共享连接池、多个用户同时跑，它不得不建：

| 机制 | 解决的问题 | 复杂度 |
|---|---|---|
| `WriterGuard`：一个 run 独占一条物理连接，同时承载 advisory lock + 终态 SQL + 该 run 的 saver | 保证"单一写者"，进程崩了锁与写能力一起丢 | 每 run 一条连接；锁丢了要降级、要排空 in-flight |
| 30 个部分唯一索引 | 跨 worker 的准入与去重 | 索引即语义，改一处要审全局 |
| `hook_outbox` + 恢复扫描器 | 跨进程的延迟工作与孤儿收尾 | 17 种 job、租约、死信 |
| 跨 worker 取消（pub/sub） | 用户在 A worker 点取消，回合在 B worker 跑 | 又要一层广播 |

这些机制**不是 LangGraph 带来的**，是"loop 与共享 DB 在同一个多租户进程里"带来的。

---

## 3. 推荐位置：C（容器内），native 与 ACP 并列

```text
浏览器
  │ REST + SSE
  ▼
控制面（roostbot-api + worker）
  │ 只做：鉴权、回合账本、事件落库、SSE 扇出、token 签发
  │ 不执行任何 agent 代码、不碰用户文件
  │
  │ RuntimeProvider（docker / daytona / kubernetes / local）
  ▼
工作区容器（一个 workspace 一个）
  ├─ roostbot-runner         ← 我们的 Rust 二进制
  │    ├─ native loop（roostbot-agent）
  │    └─ ACP adapter（dsh / claude-code / grok-build / codex）
  └─ /workspace              ← 用户文件
```

**为什么 native 也进容器**：

1. **隔离**：一个租户的回合跑飞了只影响自己的容器；
2. **就近**：工具要读写 `/workspace`，在容器内是本地文件系统，不需要跨网络；
3. **统一**：native 与 ACP 同一位置，`AgentAdapter` 的实现形态一致（都在 runner 里）；
4. **摆脱第 2 节那套机制**：一个容器只服务一个 workspace，**不需要跨租户围栏**。

第 4 条是最大收益：`WriterGuard` 那种"一条连接兼三职"的设计，在容器模型里失去存在理由。

---

## 4. 控制面 ↔ runner 的小协议

runner 不是"另一个 API"，只有四个端点：

```
POST /turn        { turn_id, thread_id, runtime, prompt, settings, mcp_servers[], budget }
                  → 202 { accepted: true }
GET  /turn/{id}/events?after=<seq>     SSE，与对前端的帧同构（同一套 Notification）
POST /turn/{id}/cancel { reason }
GET  /health      { ready, runtimes: [{kind, available, auth}] }
```

鉴权：控制面签发 **workspace token**（HMAC、短时、绑定 workspace_id + turn_id），
runner 每个请求校验；token 不能用于任何其它端点。

> 与 roost-cloud 一致：它用 `ROOST_CP_HOST/PORT` + workspace token 让容器回调控制面。
> 我们反向——控制面调 runner，因为 SSE 由控制面扇出给浏览器，容器不需要主动外联。

**关键决定：runner 不连数据库。**
事件由 runner 推给控制面，控制面落库。否则又会回到"多进程共享 DB + 锁"的老路。

---

## 5. 一个 workspace 里能同时跑几个回合？

| 场景 | 规则 |
|---|---|
| 同一 workspace 的不同 thread | **允许并行**（不同 turn_id，各自一条事件流） |
| 同一 thread | 串行（同 roost-cloud 的"一轮一答"） |
| 子代理 | 在 runner 内并行，事件带同一 `turn_id`、不同 `thread_id` |
| 资源 | 容器级 cpus/memory 限制；超限 → runner 拒绝新 turn（`503` + `detail.code=runner_busy`） |

---

## 6. MVP 可以先走 A，但要按 C 的形状写

零用户阶段可以先在 API 进程内跑 native loop，省掉 runner 协议。**但必须遵守三条**，
否则后面搬进容器要重写：

1. **事件走 `RuntimeSink`**，不要直接写 SSE —— 位置无关（现在能进程内，将来能跨网络）。
2. **回合账本在控制面**，runner 不写 DB（进程内也一样，只是调用同一个 store 接口）。
3. **取消走 turn_id + reason**，不要依赖 future 被 drop。

满足这三条时，从 A 切到 C 只需要把 `AgentSession` 的实现从"进程内"换成"HTTP 客户端"。

---

## 7. 单机自托管模式

自托管（`local` provider）时容器退化成"本机子进程"，其余不变：
runner 仍是独立进程，控制面仍通过同样的四个端点调它。
这样**只有一种代码路径**，不需要为自托管维护第二套执行模型。

---

## 8. 与 `GET /v1/runtimes` 的关系

| 探测位置 | `scope` | 什么时候用 |
|---|---|---|
| 控制面 | `control_plane` | 展示"平台侧支持哪些 harness" |
| 工作区容器 | `workspace` | 展示"你这个工作区里实际能用哪些" |

两者可能不同：控制面装了 Claude Code，但某个工作区镜像里没装。
**前端选择器应该以 `scope: workspace` 的结果为准**；`control_plane` 只用于诊断。
