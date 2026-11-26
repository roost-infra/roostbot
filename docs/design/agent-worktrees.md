# Agent 协作：一个 agent 一个 worktree + 分支

> 起因：前三轮并发都出了同一类事故——共享工作区导致
> `git add -A` 卷进别人未提交的文件、`fmt --all` 撞半成品模块、
> `Cargo.lock` 的改动被别的提交捎带。约定管不住，改成隔离。

## 规则

1. **每个 agent 一个 worktree + 一个分支**，目录在仓库外：`../roostbot-wt/<slug>`，
   分支名 `feat/<slug>`（工具：`scripts/wt.sh new <slug>`）。
2. **独立 `CARGO_TARGET_DIR`**：`export CARGO_TARGET_DIR=../roostbot-wt/.target-<slug>`。
   共用一个 `target/` 会互相等锁，也会看到对方半成品 crate 的陈旧 rlib。
3. **agent 只在自己的 worktree 里工作**，不许 `cd` 回主干仓库，不许 `git checkout main`。
4. **提交留给自己分支**：commit 到 `feat/<slug>`，不 rebase 到 main、不 push。
5. **Lead 合并**：`scripts/wt.sh merge <slug>` → 跑全量门禁 → 冲突由 Lead 解。
6. 合并顺序：先合"基础设施类"（core/db/store），再合"上层"（api/apps）。

## 给 agent 的 prompt 模板（固定前缀）

```text
你的工作目录是 /Users/hjx/roostbot-wt/<slug>（git worktree，分支 feat/<slug>）。
- 只在这个目录里改文件；不要碰 /Users/hjx/roostbot。
- 所有 cargo 命令前加：CARGO_TARGET_DIR=/Users/hjx/roostbot-wt/.target-<slug>
- 提交到当前分支即可，不要 merge/rebase/push。
- 汇报里给出：分支名、commit hash、改了哪些路径、测试数。
```

## 冲突处理约定

| 冲突文件 | 处理 |
|---|---|
| `Cargo.toml`（workspace） | Lead 手工合并；合并后跑 `cargo metadata` 让 lock 重新自洽 |
| `Cargo.lock` | **取任意一侧，然后跑一次 cargo**，由 cargo 重算；不要手工编辑 |
| 同一文件的两处改动 | Lead 判断语义，优先保留"更接近契约"的那份 |
| `docs/contracts/**` | 与代码不一致时以契约为准，改代码不改契约（除非同时更新 ADR） |

## 合并后的必做项

```bash
cd /Users/hjx/roostbot
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
git status --short          # 应为空；若非空，说明有 agent 漏提交
```

## 为什么不用 PR / CI

仓库还没有远端 CI，也不是多人协作；worktree + 本地门禁已经能拿到 90% 的收益。
等有第二个真人开发者或接上 GitHub Actions，再把"分支 + 门禁"映射成 PR 检查。
