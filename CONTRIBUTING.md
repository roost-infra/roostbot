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
