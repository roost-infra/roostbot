# 服务拓扑：现在两个二进制，将来最多六个进程

> 问题：后端能不能拆成独立服务部署？状态都在 DB 里，大规模部署会好一些吗？
> 结论：**按"运行时形态"或"信任边界"拆，最多 6 个进程；不按领域拆成微服务。**
> 状态在 DB 只是前提，真正决定能不能拆的是**写入所有权**。

---

## 1. 先说反模式：拆了进程、共用一个库

"每个模块一个服务，共用一个 Postgres"是分布式单体——两头不讨好：

- 拿不到微服务的好处（独立扩缩、独立发布、故障隔离）；
- 却背上了微服务的成本（网络调用、超时、重试、分布式追踪）；
- 而且**schema 变更仍然全局耦合**：改一列要协调所有服务。

真正的拆法是：**一个服务拥有一组表，别人只能经 API 读**。

---

## 2. 什么时候该拆进程：看运行时形态，不看领域

按领域拆（threads 服务、workspaces 服务、mcp 服务…）是错的，因为：
勘察里 16 个领域构成一个强连通分量，拆开就是几万次跨网络调用。

按**运行时形态**拆才对，因为它们的扩缩维度完全不同：

| 进程 | 形态 | 扩缩依据 | 能否无状态 |
|---|---|---|---|
| **api** | 无状态、短请求 + SSE 长连接 | 连接数、QPS | 是（会话在 DB） |
| **worker** | 有状态的后台循环 | 队列积压 | 是（认领在 DB） |
| **runner** | 重计算、长回合、容器内 | 并发回合数 | 是（事件推回 api） |
| **gateway** | 无状态、起回合时的短请求 | 起回合 QPS | 是（grant 短时且自包含） |
| **channels** | 入站 webhook / 轮询 | 外部事件速率 | 是 |
| **market-data** | 读多写少、上游代理 | 缓存命中、上游配额 | 是（缓存在 Redis） |

**五个都是无状态的**——这是我们的设计给的（ADR 0003 事件即真相、ADR 0011 runner 不写库）。

`gateway` 是这批里唯一**不按运行时形态**拆的：它按**信任边界**拆（凭证与密钥的
权威，ADR 0023），与 Codex 把 `exec-server` 拆出去的理由相同（见 §6.5）。

---

## 2.5 不属于我们的服务：`roost-console`

配额、计费与套餐权益（entitlements）已收敛到独立的 **`roost-console`** 服务，
**不在本仓库实现**。由此产生三条约束：

| 约束 | 说明 |
|---|---|
| 不建 quota/计费表 | `GET /workspaces/quota` 一类端点移交 console；我们不自建 quota 服务 |
| 不建套餐表 | `plan_tier` 来自 console 的 entitlements；当前固定 0，接线后改为调 console |
| 走 service token 调用 | 与其它内网服务一致，用 `INTERNAL/SERVICE TOKEN`，不用用户 JWT |

画在总图上是这样：

```text
浏览器 → roostbot（本仓库） → roost-console（配额/计费/权益，独立部署）
                              → runner（执行，见 ADR 0011）
                              → gateway（授权 / 权限 / vault，见 ADR 0023）
```

## 3. 五个进程与表的所有权

| 进程 | 拥有的表（唯一写者） | 只读 |
|---|---|---|
| **api** | `threads` `turns` `items` `users` `workspaces` `artifacts` `approvals` | 全部（诊断用） |
| **worker** | `jobs` `outbox` `compaction_*` `usage_*` | `turns`（读状态） |
| **runner** | **不写任何表** | 无（不连 DB） |
| **gateway** | `user_vault_secrets` `grants` | `bots` `workspaces` `mcp_servers`（只读） |
| **channels** | `channel_bindings` `external_messages` | `threads`（经 api） |
| **market-data** | 无（只写 Redis 缓存） | 无 |

这张表是整个拓扑的核心。**runner 不写表是关键**：它让"把执行搬进容器"不需要任何分布式事务。
**gateway 独占密钥表也是关键**：明文只在网关解密，api / worker 拿到的只是本回合
被引用的那几条（经 `/internal/v1/grants`），所以"谁能看见密钥"由进程边界回答，
而不是由代码里有没有写好判断决定。

---

## 4. 三个阶段

### 阶段 0（现在）：两个二进制

```
roostbot-server   （api + worker 两个 bin，同一个镜像，同一份配置）
roostbot-gateway  （独立进程：授权 / 权限快照 / vault 签发，默认只监听回环）
Postgres
```

26 个 crate 在编译期就是模块边界，**不需要网络边界**。

### 阶段 1：拆 worker 与 runner（零代码改动）

- `roostbot-worker` 已经是独立 bin → 单独部署；
- runner 按 ADR 0011 进容器 → 与控制面只有 4 个端点。

**触发条件**：队列开始积压，或需要把执行与 API 独立发版。

### 阶段 1.5：拆 gateway（已做，ADR 0023）

理由不是扩缩，而是**信任边界**：凭证与密钥的权威不该长在 api 的起回合路径里。
起回合 / 拉起 computer 只调一次 `POST /internal/v1/grants`，之后模型流、工具调用、
文件读写、SSE 都不回网关（**它不是反代**）。

**触发条件**：已经触发——鉴权、审批与 vault 滑在 api / worker 里，
`DEV_NO_AUTH` 之类的放行容易变成生产路径上的分支。

### 阶段 2：拆 channels 与 market-data

这两块天然独立：入站 webhook 与行情代理，都是"读多写少 + 外部依赖不稳"。

**触发条件**：某个渠道的上游限流拖累了主 API；或行情 QPS 打满连接池。

### 阶段 3（可能永远不做）：拆 turn 编排

只有当"回合编排"本身成为瓶颈（例如需要独立的事务边界或独立的扩容策略）时，
才把 `turns/items` 的写入从 api 挪到一个独立 orchestrator。

**这是唯一需要动表的拆分**，代价最高，所以放最后。

---

## 5. 现在就做（成本低、决定将来能不能拆）

| 事项 | 为什么现在做 |
|---|---|
| 每个模块只经 repo 接口访问 DB（已有 `roostbot-store` / `roostbot-db`） | 将来换实现或搬到独立服务时只换一层 |
| 后台任务一律进 `jobs` 表，不 direct call | 拆 worker 时零改动 |
| 遵守单写者：一张表只有一个进程写 | 避免分布式事务 |
| 事件/ID 全局贯通（trace_id、request_id） | 拆开后可追踪 |
| 内部调用用 service token + 明确版本（`/internal/v1`） | 拆开后可鉴权 |
| **一个迁移所有者**（所有迁移仍由 api 的发布流程执行） | 避免多服务各自改 schema |

## 6. 现在就别做

| 别做 | 理由 |
|---|---|
| 按领域拆 16 个服务 | 强连通分量，拆完是几万次 RPC |
| 服务间共享表 | 分布式单体 |
| 把网关做成反代（转发 SSE / 模型流 / 工具 RPC / 文件） | 网关是权威，不是数据面（ADR 0023） |
| 引入消息队列（Kafka/RabbitMQ） | Postgres `SKIP LOCKED` 足够；多一个中间件就多一套运维 |
| 服务网格 / sidecar | 5 个进程不需要 |
| 现在就上多区域 | 单区域 + 容器密度已经够 |

---

## 6.5 先例：Codex 的 app-server 也是模块化单体

`codex-rs` 有 **124 个 crate**，但只产出一个二进制（`codex`，`app-server` 是它的子命令）。
crate 数量是**编译期**的手段，不是部署拓扑。

它的真实形态是：

```text
codex app-server            一个进程，持有全部会话状态
      │
      ├─ 124 个 crate        编译期模块边界（core / protocol / tools / sandboxing …）
      ├─ UDS 控制套接字       CLI / TUI / IDE 扩展作为客户端连上来
      ├─ app-server-daemon   守护进程管理长活实例，stdio-to-uds 把 stdio 客户端桥到 UDS
      └─ exec-server         唯一拆出去的进程（安全边界：执行与沙箱）
```

**关键点**：它拆分进程的唯一理由是**信任边界**（命令执行要隔离），不是"领域不同"。
线程、工具、配置、遥测、认证全在一个进程里。

| Codex | 我们 |
|---|---|
| `core` + `tools` + `protocol` | `roostbot-agent` + `roostbot-tools` + `roostbot-protocol` |
| `app-server` | `roostbot-api` |
| `app-server-protocol` / `-client` | `roostbot-protocol`（有线协议）；**client 待建** |
| `exec-server`（UDS） | runner（容器内，HTTP 四端点） |
| `sandboxing` / `execpolicy` | `roostbot-exec` / `roostbot-policy` |
| `cli` / `tui` | web 前端（不在本仓库） |
| 124 个 crate | **26 个**（我们不需要为编译时间付这么大代价） |

### 我们能抄的一条、不该抄的一条

**该抄**：`app-server-client` 这个 crate。它把"调用自己"变成类型安全的库调用——
测试、worker、将来的 CLI 都用它。我们已经补了 `roostbot-client`（**骨架**）：
路径构造 + DTO 解析 + SSE 增量解码 + `Transport` trait（传输可替换，真 HTTP 待接）。

**不该抄**：124 个 crate 的粒度。它服务于百人团队与全球发行的编译时间，
一个 3–4 人团队维护 26 个 crate 已经到上限，再多就是负担。

## 7. 成本视角

每个服务都要付：部署流水线、配置管理、指标与告警、值班手册、版本矩阵。
3–4 人团队维护 5 个进程已经接近上限。

**结论**：**模块化单体（26 个 crate）+ 最多 6 个进程**。
拆进程的判据有两个：**扩缩维度是否不同**（runner 按并发回合、worker 按队列积压），
或**是否跨信任边界**（gateway：凭证与密钥；runner：执行与沙箱）。

> 注：ADR 0012 原写"最多五个进程"，ADR 0023 把 gateway 加进来后为六个。
