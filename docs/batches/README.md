# 批次索引

每个批次一份需求文档 + 开发约束，由 `scripts/gen-batch-docs.mjs` 生成。
数字（路由条数/完成状态）来自契约；叙述来自脚本里的 BATCHES（人工决策）。

| 批次 | 标题 | 状态 | 文档 |
|---|---|---|---|
| 01 | 工作区与文件 | 已完成 | [batch-01-workspaces-files.md](./batch-01-workspaces-files.md) |
| 02 | 用户中心 | 已完成 | [batch-02-users.md](./batch-02-users.md) |
| 03 | 线程、回合与审批 | 已完成 | [batch-03-threads-approvals.md](./batch-03-threads-approvals.md) |
| 04 | 制品 | 已完成 | [batch-04-artifacts.md](./batch-04-artifacts.md) |
| 05 | MCP（工作区级配置） | 已完成（配置面） | [batch-05-mcp.md](./batch-05-mcp.md) |
| 06 | 多智能体（bot / room / dm） | 未开始 | [batch-06-multi-agent.md](./batch-06-multi-agent.md) |
| 07 | 自动化 | 未开始 | [batch-07-automations.md](./batch-07-automations.md) |
| 08 | 行情、记忆与技能 | 未开始 | [batch-08-market-memory.md](./batch-08-market-memory.md) |
| 09 | 支线集成 | 未开始 | [batch-09-integrations.md](./batch-09-integrations.md) |

## 依赖关系

```text
1 工作区与文件 ─┬─→ 3 线程与审批 ─┬─→ 6 多智能体 ─→ 7 自动化
                │                 └─→ 8 行情/记忆/技能
                ├─→ 4 制品 ──→ 9 支线集成（分享）
                └─→ 5 MCP（配置面）  ← 执行面等容器
2 用户中心 ─────┘（提供 plan_tier / BYOK）
```
