# 批次索引

每个批次一份需求文档 + 开发约束，由 `scripts/gen-batch-docs.mjs` 生成。
数字（路由条数/完成状态）来自契约；叙述来自脚本里的 BATCHES（人工决策）。

## 1. 为什么按"切片"而不是按模块

342 条路由按模块平推会做成一堆孤立的 CRUD：每个模块单独能用，但拼不出一个
能演示的场景。所以分批的依据是**能跑通的一条链路**，每批结束时必须有一个
可执行的演示（见各批的"验收标准"）。

## 2. 批次一览

| 批次 | 标题 | 状态 | 文档 |
|---|---|---|---|
| 01 | 工作区与文件 | 已完成 | [batch-01-workspaces-files.md](./batch-01-workspaces-files.md) |
| 01b | 工作区与文件（进阶） | 未开始 | [batch-01b-workspace-files-advanced.md](./batch-01b-workspace-files-advanced.md) |
| 02 | 用户中心 | 已完成 | [batch-02-users.md](./batch-02-users.md) |
| 02b | 用户中心（进阶） | 已完成 | [batch-02b-user-center.md](./batch-02b-user-center.md) |
| 03 | 线程、回合与审批 | 已完成 | [batch-03-threads-approvals.md](./batch-03-threads-approvals.md) |
| 04 | 制品 | 已完成 | [batch-04-artifacts.md](./batch-04-artifacts.md) |
| 05 | MCP（工作区级 + 用户级 + 内置目录） | 已完成（配置面） | [batch-05-mcp.md](./batch-05-mcp.md) |
| 06 | 多智能体（bot / room / dm） | 未开始 | [batch-06-multi-agent.md](./batch-06-multi-agent.md) |
| 06b | bot 身份层（对齐 dsalpha） | 未开始 | [batch-06b-bot-identity.md](./batch-06b-bot-identity.md) |
| 07 | 自动化 | 未开始 | [batch-07-automations.md](./batch-07-automations.md) |
| 08 | 行情、记忆与技能 | 未开始 | [batch-08-market-memory.md](./batch-08-market-memory.md) |
| 09 | 支线集成（无需外部账号） | 已完成 | [batch-09-integrations.md](./batch-09-integrations.md) |
| 10 | 容器与执行面 | 进行中（provider 层已完成） | [batch-10-container-exec.md](./batch-10-container-exec.md) |
| 11 | 电脑（Computer 产品层） | 未开始 | [batch-11-computers.md](./batch-11-computers.md) |
| 12 | 外部集成（除 claude-code） | 未开始 | [batch-12-external-integrations.md](./batch-12-external-integrations.md) |

## 3. 依赖关系

```text
1 工作区与文件 ─┬─→ 3 线程与审批 ─┬─→ 6 多智能体 ─→ 7 自动化
                │                 └─→ 8 行情/记忆/技能
                ├─→ 4 制品 ──→ 9 支线集成（分享）
                └─→ 5 MCP（配置面）  ← 执行面等容器
2 用户中心 ─────┘（提供 plan_tier / BYOK）
```

## 4. 明确不实现（已移交或不做）

| 路由 | 处理 | 原因 |
|---|---|---|
| `GET /api/v1/workspaces/quota` | **移交 roost-console** | 配额与计费收敛到 console |
| `GET /api/v1/mcp/brokerages` | **不做** | 券商连接不在本项目范围 |
| `PATCH /api/v1/mcp/brokerages/{name}/enabled` | **不做** | 同上 |
| `GET /api/v1/mcp/brokerages/{name}/icon` | **不做** | 同上 |

### 待确认（疑似同属交易域，暂缓实现）

`orders`（2）、`users/me/portfolio`（4）、`users/me/trading-permission`（2）、
`connected-apps`（5）、`oauth`（6）。

它们要么依赖券商连接，要么是交易权限/持仓数据；**在确认归属之前不实现**。

## 5. 每批结束时必须做的三件事

1. 重新生成 `contract/implemented-routes.json`（`--dump-routes` 输出）；
2. `node scripts/gen-progress.mjs` 刷新进度看板；
3. `bash scripts/pg-smoke.sh` 连真库跑一遍（迁移 + 端到端），并更新
   `docs/design/pg-smoke.md` 里的结论。

**不要出现"代码里有、清单里没有"的路由。** `contract/` 下的清单是唯一事实源。

## 6. 通用门禁

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh
node scripts/gen-progress.mjs
```
