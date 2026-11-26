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

## 2.5 先分清两个轴：loop 在哪 vs 工具在哪

"沙箱"这个词被用混了。它一般指**agent 写代码 / 跑命令的地方**；
而 **loop（调模型 → 派工具 → 追加消息 → 再调模型）本质上永远在某个进程里**，
从来不在"沙箱"里跑。

两个轴各自独立：

| | 工具执行：同进程 | 工具执行：同机 OS 沙箱 | 工具执行：远端沙箱 |
|---|---|---|---|
| **loop 在 API 进程** | 危险（无隔离） | Classic Codex（seatbelt / landlock） | **dsalpha**（loop 在 worker，工具在 Daytona） |
| **loop 在独立 runner 进程** | 少见 | runner 自己套 bwrap | 混合（runner 调远端沙箱） |
| **loop 在容器里** | — | — | **roost-cloud / 本方案默认** |

看第三行：容器里跑着 loop 进程，工具是它的子进程（`bash`、跑 Python），
**容器同时是"loop 的宿主"和"工具的沙箱"**。这是共置（co-location），不是"loop 跑在沙箱里"。

### 三种拓扑的代价

| 拓扑 | 代表 | 代价 |
|---|---|---|
| A. loop 在 API worker，工具在远端沙箱 | dsalpha | 每次文件读写都是网络 RPC（所以才需要 livefs 挂载、`If-Match` CAS、generation 切换）；loop 多租户共享进程 → WriterGuard 那套围栏 |
| B. loop 与工具同机、OS 沙箱 | Codex | 文件是本地的（快），但隔离靠 OS 机制，跨平台实现差异大 |
| **C. loop 与工具同在容器** | roost-cloud | 文件本地、隔离靠容器；代价是容器生命周期管理（第 6.1 节的成本话题） |

**为什么 roostbot 选 C**：我们的 agent 重度读写工作区文件、还要在沙箱里跑生成的 Python（PTC）。
把 loop 放进容器后，这两件事都变成本地文件系统操作 —— A 拓扑里那些
"跨网络文件协议 + 一致性 CAS" 的问题整类消失。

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

## 6.1 成本：先算清楚再说

先纠正一个粒度：**是一个 workspace 一个容器，不是一个用户一个容器**。
一个用户可以有 N 个工作区，所以闲置成本按 workspace 计。

### 三个粒度

| 粒度 | 闲置成本 | 冷启动 | 适用 |
|---|---|---|---|
| **每次回合临时沙箱**（turn 结束即销毁） | ≈ 0 | 每回合 5–60s | 纯分析、无状态、不想留文件 |
| **workspace 容器 + 闲置停机**（默认） | 只有存储 | 3–10s（同机 bind mount 最快） | 绝大多数场景 |
| **workspace 容器常驻** | 高 | 0 | 付费档 / `always_on` |

### 数量级（估，按公有云块存储与 8vCPU/32GB 机型）

| 项 | 量级 |
|---|---|
| 容器空闲占用 | runner（Rust）~40MB；按需再拉起 harness（Node/Python 150–300MB） |
| 单机密度（32GB 内存） | 约 **40–60** 个"只跑 runner"的容器（0.5 vCPU / 512MB 预留） |
| 满打满算的单容器月成本 | 约 **$4–8**（8vCPU/32GB 机型 $200–400/mo ÷ 50） |
| **闲置停机**后的成本 | 只剩磁盘：约 **$0.08/GB·月**，一个 2GB 工作区 ≈ $0.16/月 |
| 冷启动 | `docker start` 已有容器 **0.5–2s**；镜像没预热则要 10s+（所以必须预拉镜像） |

也就是说：**"停掉"之后几乎不花钱，"跑着"才花钱**。这和"一个用户一个常驻容器"的成本差一个量级。

### 真正的成本驱动不是容器数，是并发

如果 100 个用户在同一分钟各跑一个回合，就需要 100 个容器同时活着——
换成"进程内 loop"也一样要 100 份 CPU/内存，只是省了容器编排开销。

**所以成本模型的关键是**：闲置多久停、停了怎么快速起、文件放哪。

### 三个杠杆

| 杠杆 | 做法 | 代价 |
|---|---|---|
| **scale-to-zero** | 回合结束 → 空闲 5–10 分钟 → `stop`（保留卷/bind mount） | 回来后 3–10s 冷启动 |
| **温池** | 预先起 N 个未分配容器，分配时直接换上工作区挂载 | 常备 N 份内存 |
| **分层** | 免费档 scale-to-zero；付费档 `always_on` | 定价模型要能覆盖常驻成本 |

### 一个诚实的结论：零用户阶段容器更贵

容器模型的固定成本（镜像、worker、卷管理、预热）在**用户很少**时不划算：

- **MVP / 自托管**：native loop 跑在 API 进程里（ADR 0011 的迁移路径），
  零基础设施，用户一多再切容器；
- **有稳定用户后**：切到"一个 workspace 一个容器 + scale-to-zero"，
  单位成本从"每用户一份常驻"降到"每活跃回合一份"。

容器不是为了省钱，是为了**隔离与安全**——当你要跑"能下单、能读用户文件"的 agent 时，
这个钱必须花。省钱的手段是"停掉"，不是"省掉容器"。

## 6.2 模型调用由谁发出：key 不能进容器

loop 在容器里，就意味着"调模型"这个动作发生在容器内。于是有个安全问题：
**模型 key 要不要下发到容器？**

| 方案 | 做法 | 评价 |
|---|---|---|
| key 进容器 | env / 文件注入，容器直连上游 | 简单，但容器里任何进程都能读到；容器被攻破 = key 泄露 |
| **控制面代理**（推荐） | 容器调 `http://cp/turn/{id}/llm`，控制面加 key 转发上游 | key 永不进容器；代价是多一跳（同机/VPC 内，~1ms） |
| 上游签发短时 token | 控制面换一个只对本次会话有效的 token | 折中；依赖上游支持 |

**推荐控制面代理**：它同时解决三件事 ——
key 不进容器、用量归因天然落在控制面（计费不用信 harness 上报）、
上游限流与重试可以统一做。这与 ADR 0010 里"用量必须自己看得见"是一致的。

代理只做转发与记账，不理解协议内容（透传 body），避免变成第二个模型网关。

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
