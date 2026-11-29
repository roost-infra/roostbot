# Contributing

## 分支

从 `main` 拉分支，一个 PR 只做一件事：

| 前缀 | 用途 |
|---|---|
| `feat/` | 新功能、接口对齐 |
| `fix/` | 缺陷修复 |
| `docs/` | 文档与 ADR |
| `chore/` | 构建、依赖、工具链 |
| `refactor/` | 不改行为的内聚调整 |

## 提交

- 单行标题用 Conventional Commits 风格：`type(scope): summary`（type = feat/fix/docs/chore/refactor/test）。
- 正文写**为什么**，不写“改了什么”（diff 已经说明了）。
- 迁移、契约、生成文件与代码同提交，不留“稍后补”。

## PR

- 标题：`type(scope): summary`。
- 填模板：改了什么 / 怎么验证 / 风险与回滚。
- 必须过 CI（`rust` / `contract` / `deny` / `web`；`pg` 在 runner 允许时跑）。
- 合并方式：**Squash merge**，合并后删分支。
- 契约变更（`contract/**`）与迁移（`crates/roostbot-db/migrations/**`）需要显式 review。

## CodeRabbit

仓库用 CodeRabbit 做 PR 自动评审，配置在 `.coderabbit.yaml`（zh-CN、chill、路径过滤与 Rust/TS 定向规则）。
评论分两档，处理方式不同：

- **major**：必须修。确实不成立或本轮不修的，必须在该 review thread 里回复**代码/契约证据**，
  并由 reviewer 明确同意后才能合。不能只写“已知”“后续处理”。
- **amber（Minor）**：逐条 triage，三选一并回复：修 / 解释为什么不是问题 / 明确拒绝并说明取舍。
  不许留未读，也不许用一条“都看了”覆盖多条。

操作约定：

- 回复发在**对应 review thread** 里（GitHub 的 Reply），不要另起顶层评论；每条发现单独回。
- 让 CodeRabbit 重审：`@coderabbitai review`（增量）或 `@coderabbitai full review`（全量）；
  命令必须独占一行/一条评论。
- 让它解释：直接在 thread 里追问，例如 `@coderabbitai 这个分支在 X 场景下会怎样？`。
- 让它生成修复：`@coderabbitai fix comments`（`fix` 是别名）。它会改当前分支并提交，
  仍需人 review；不要在别人正在 rebase 的分支上用它。
- 修完由**作者**回复并 resolve thread；不要把别人的 thread 直接 resolve。
- 合 PR 前在 GitHub 的“Unresolved threads”过滤里确认没有未处理项。**CI 绿不等于 review 已处理。**
- 配置变更走独立 PR，并先用 `@coderabbitai configuration`（整条评论只有这个命令）确认渲染结果。

## 本地验证（开发默认）

```bash
cargo fmt --all
cargo check --workspace --all-targets
cargo test -p <affected-crate>          # 只跑受影响 crate，全量留给 CI
cargo run -q -p roostbot-server -- --dump-routes > /tmp/r.json \
  && diff -u contract/implemented-routes.json /tmp/r.json
```

前端：

```bash
pnpm --dir apps/web typecheck
pnpm --dir apps/web test -- --run <相关测试>
```

## 合并批次（本仓的工作方式）

多个并行分支用 `scripts/merge-branch.sh <slug>` 合并：脚本会跑快门禁、
重新生成路由、清理 `.target-<slug>`。**不要**手工 `git merge` 后直接 push。

## 不做的

- 本仓当前**没有 CD**：部署不从这里触发。
- 不提交 `target/`、`.target-*`、`node_modules/`、`.env*`（见 `.gitignore`）。
