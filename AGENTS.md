# 给编码代理（以及人）的规则

1. **前端是契约**。`web/` 不动，任何改动 API 形状的提交都要在 PR 里引用 `web/src/` 的调用点。
2. **不要引入 agent 框架**。循环在 `crates/roostbot-agent`，故意只有 ~150 行。要加能力就加中间件钩子，
   不要引入 langgraph/rig 的 agent loop（`docs/adr/0002`）。
3. **不要引入 ORM**。SQL 明文：迁移在 `crates/roostbot-db/migrations/`，查询在 `crates/roostbot-db/src/repo/`。
4. **并发正确性写在数据库里**。新不变量优先考虑唯一索引 / 部分唯一索引 / CAS，不要只写在应用层。
5. **错误只有一个出口**：`roostbot-api/src/error.rs`。领域层抛 `CoreError`，不要在 handler 里拼状态码。
6. **每个新接口至少一个契约测试**（`apps/server/tests/`），断言状态码 + 响应体 + 关键响应头。
7. **改设计先写 ADR**（`docs/adr/`），一行结论 + 代价 + 何时重估。
8. 提交前：`just ci`（fmt + clippy -D warnings + test）。
9. **交付走 PR**：子 agent 只 `git push -u origin <branch>` + `gh pr create`，**不本地 merge main**、
   不推 main、不删/不动别人的 worktree；CI 绿后由 Lead 或人 squash merge。
10. 不擅自动其他会话的实验分支/worktree（如 `feat/sqlite-local`、`git-review-*`）。
