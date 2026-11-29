# ADR 0024：网关是授权与密钥的权威，不进数据面

- 状态：**接受（Accepted，#126 实施中）**
- 日期：2026-11-29
- 关联：#126、ADR 0004（内部服务令牌）、ADR 0011（runner 在执行面）、
  ADR 0012（进程拓扑，本 ADR 修订其进程数）、ADR 0020（知识库 vault，**不在本 ADR 范围内**）
- 代码：`apps/gateway`（`roostbot-gateway`）、`crates/roostbot-grant`、
  `crates/roostbot-vault`、`crates/roostbot-api/src/gateway.rs`

## 结论

1. **新增独立进程 `roostbot-gateway`：鉴权、agent 权限、vault 的权威**。它**不是**
   数据面反代——没有 SSE、模型流、工具输出、工作区文件的转发路由。
2. **起回合 / 拉起 computer 时只调一次** `POST /internal/v1/grants`，拿一张短时
   grant（默认 300 秒，允许 30–900）。之后模型调用、工具调用、文件读写、SSE
   **都不再回网关**：工具在本地按 grant 里的权限快照执行。
3. **grant 是这一回合"能做什么"的全部**：`exp` / `iat` / `jti`、`user_id`、
   `subject`（`run` 或 `computer`，恰好一个）、bot 身份、工具权限快照
   （allow / deny / guarded / approval）、沙箱策略快照（含可写根）、egress、
   vault 指纹 + 被引用的名字。**没有明文。**
4. **明文只出现一次**：签发响应里的 `vault.secrets`。列表接口不返回明文，
   没有 reveal 路由，沙箱只能用 `${vault:NAME}` 引用。
5. **单写者**：`user_vault_secrets`（以及将来的 `grants` 表）只由 gateway 写，
   api / worker 只经内部 API 调用。v1 共用同一 Postgres，但迁移仍由 api 的发布
   流程执行（ADR 0012）。
6. **失败就是失败**：配置了网关但连不上 / 非 2xx → 起回合 **503
   `gateway_unavailable`**，不回退到进程内解密。非 dev 缺 `ROOSTBOT_GATEWAY_URL`
   → 进程启动失败，回合路径再拒一次（503 `gateway_unconfigured`）。
   dev 缺配置时走既有的进程内发布路径（WARN）——那是本机开发的便利，不是
   生产可用的降级。
7. **网关默认只监听回环**（`ROOSTBOT_GATEWAY_ADDR`，默认 `127.0.0.1:8001`）。
   它是信任边界，不是公网入口。

## 内部 API

| 端点 | 作用 |
|---|---|
| `POST /internal/v1/grants` | 申请一次回合或一台 computer 的 grant |
| `POST /internal/v1/grants/introspect` | 校验 grant 并返回声明（`active=false` 时带 `reason`） |
| `GET /health` | compose 健康检查（不鉴权，不返回任何状态） |

鉴权用内部服务令牌（ADR 0004）：`Authorization: Bearer <ROOSTBOT_SERVICE_TOKEN>`，
定长比较，失败只回 401。

## 背景：为什么不是"再加一条调用链"

拆分前的形状是：Bearer 前缀当用户、`DEV_NO_AUTH` 在生产也能放行、vault 签发
（快照 → 解封 → 写 0600 文件）长在起回合路径里。也就是说**授权的权威**和
**执行的状态**混在一个进程里，任何"临时放行"都会变成生产路径上的分支。

问题不是链路太短，而是权威没有落在一个地方。所以网关**不转发数据**，只发一张
票；同一个进程里的 api 与将来的 runner / computer 都只是这张票的消费方。

## 进程拓扑的修订

ADR 0012 的"最多五个进程"改为**最多六个**：

```text
api / worker / runner / gateway / channels / market-data
```

网关与它们并列的唯一理由是**信任边界**（凭证与密钥），不是领域不同——
这与 ADR 0012 借用 Codex 的 `exec-server` 先例是同一条判据。

## 代价

- **起回合多一次内网往返**（毫秒级）。网关在起回合的**关键路径**上：它挂了就
  起不了新回合。已在跑的回合不受影响（工具不再回网关）。
- **多一个进程要配两把密钥**：`ROOSTBOT_GRANT_KEY`（32 字节 base64，签 grant）
  与 `ROOSTBOT_VAULT_KEY`（vault 封装）。两把都只在网关；api 只保留
  **封装**方向（用户填 key 时用），不做解密。
- **权限是快照**：回合中途改 bot 的工具权限只对**下一回合**生效。这是有意的：
  一回合内权限稳定才能让沙箱与审批可预测。
- **仍共用一个 Postgres**：靠单写者约定 + 迁移所有权，不靠网络隔离。真要隔离
  再谈独立库，不在这版。
- 多一套部署单元：健康检查、日志、升级顺序（网关先于 api 就绪）。

## 本 ADR 不做

- 反代 SSE / 模型流 / 工具 RPC（PTC 回连**不**进网关）；
- 把审批卡 / `approvals` 表搬到网关（仍在 api；grant 只带"哪些动作要审批"的快照）；
- 实现 runner 进程或 computer 容器（ADR 0011）；
- ADR 0004 的 JWKS 用户登录（接口留着，本版不拖住）；
- 动 knowledge vault（#107 / ADR 0020）。

## 何时重估

- **起回合 QPS 打满网关** → 网关无状态（签名密钥共享），直接加副本；
  只有需要吊销才引入共享状态。
- **需要在途吊销** → 加 `grants` 表 + `POST /internal/v1/grants/revoke`；
  v1 只靠短 TTL，不做吊销表。
- **computer 的生命周期长过 TTL** → 引入刷新（`introspect` 后换新票），
  而不是把 TTL 拉长成"长期用户 JWT"。
- **解密搬进 KMS / HSM** → 网关退化为纯签发，本 ADR 重写。
- **工具面真的需要集中授权**（而不是快照） → 那说明 ADR 0011 的执行边界设计
  有问题，先改那里，不要给网关加数据面。
