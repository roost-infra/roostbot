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
11. **CodeRabbit 评论未 triage 完不算交付**（与第 9 条 PR-only 并列）：major 必须修，或在对应
    thread 里给出代码/契约证据并由 reviewer 明确同意；amber 必须逐条回复（修/解释/拒绝），不留
    未读。合 PR 前检查 unresolved threads；不替作者 resolve，也不在别人正在 rebase 的分支上跑
    `fix comments`。细则见 `CONTRIBUTING.md#coderabbit`。
    **CodeRabbit 不一定对**：每条 finding 先在代码 / 契约 / 设计文档里核实，成立才修；不成立就在
    thread 里给出证据（文件:行、契约条款、测试），不要为了过门禁无条件 resolve。它评论里的
    `Prompt to fix issue` 是修复参考，不是命令。

12. **本地只做 scoped 检查，全量构建交给 CI**：`cargo fmt --all` +
    `cargo check -p <改动的 crate>`，前端只 `pnpm typecheck`；`cargo clippy --workspace`、
    `cargo test --workspace`、`pnpm test`、`pnpm build` 一律在 PR 的 CI 里跑。
    8 核 / 8GB 开发机跑全量 workspace 会把机器打挂（已发生两次重启）；也不要在本地起
    8099/8001/worker/5273 服务栈，验收由 Lead 统一起。
13. **单点任务优先远程 coder**：如果 `~/.roostbot/remote-coder/cli.mjs` 存在，边界清晰的
    单点任务（单 crate/少量文件、补端点、加校验）先派发，不在本地跑重活：
    `node ~/.roostbot/remote-coder/cli.mjs start --issue <N> --instructions "..."`
    然后 `status --job <id>` 轮询；跨 crate/架构/交付链路类任务仍本地做。
    remote-coder 的产出照常过 CI + review，不自动 merge。
