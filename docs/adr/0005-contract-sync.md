# ADR 0005：用可执行清单同步前端契约

- 状态：接受
- 日期：2026-11-26

## 背景

前端 `web/` 留在 dsalpha 仓库、不做改动；后端换成 roostbot。两者不再共享代码，
只有 HTTP/SSE 这一层接口。如果不同步，最容易出的问题是"前端调了一个后端没实现的接口"，
而且只有用户点到那个按钮才会发现。

勘察已经产出 web 的 432 个调用点（`dsalpha-rust-rewrite/data/client_calls.json`），可以直接用。

## 决策

1. **路由表是唯一真相**：`crates/roostbot-api/src/contract.rs` 的 `ROUTES` 既构建 Router，
   又通过 `roostbot-server --dump-routes` 导出 JSON。CI 校验导出的文件，而不是解析源码。
2. **前端清单进仓库**：`contract/api-contract.json`，342 条接口 + 358 个调用点。
3. **缺口用棘轮控制**：`coverage-budget.json` 的 `max_missing` 只降不升，CI 超过预算直接失败。
4. **外部路径显式归类**：Supabase / Console / Relay / 平台 `/api/auth/*` 不参与缺口统计。

## 代价

- 每次实现一批接口要手动调小预算（一次改一个数字，成本可接受）。
- 前端变更需要手动重跑 `sync-contract.mjs`；不做自动同步（跨仓库，且改动频率低）。

## 何时重估

如果前端也迁到本仓库，可以去掉清单，直接用 OpenAPI 生成两端类型。
