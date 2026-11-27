# 合并 runbook（agent 分支 → main）

一个分支只走一个入口，别手工 `git merge`：95ca449 手工合完留下 11G 的 `.target-p15-protocol`。

## 入口

```bash
./scripts/merge-branch.sh p15-protocol          # feat/p15-protocol → main
./scripts/merge-branch.sh p15-protocol --keep   # 保留工作树，排查用
```

脚本顺序固定：磁盘预检 → `merge --no-ff` → 生成物重算 → fmt/clippy/test → 提交 → 删工作树与 `.target-<slug>`。
退出码 2 = 有代码冲突要手工解；3 = 门禁失败（合并已提交，`git reset --hard ORIG_HEAD` 回滚）。

## 解冲突

- 只解冲突 hunk，**绝不整文件覆盖**：`git checkout --theirs <file>` 会把对方自动合并进来的新增一起删掉。
  例：整文件取一侧后 clippy 报某字段 unused，因为它在另一侧的新增里被引用了。
- 模块登记类冲突（`pub mod`、`modules()`、Stores 字段、store 导出）**两侧都保留**。
- 生成物一律不手解，交回脚本重算：`contract/implemented-routes.json`、`docs/progress.html`、
  `contract/coverage-budget.json`、`docs/batches/*.md`。例：手改 routes 条数 → `check-contract` 红。

## 迁移与依赖

- 新增迁移后必须 `cargo clean -p roostbot-db`：`sqlx::migrate!` 是编译期内嵌，不 clean 不重建。
  例：加了 `0008_*.sql`，测试仍报缺表。
- `Cargo.lock` 冲突：取一侧后 `cargo check` 重算，不手写 lock 段。例：手拼的 lock 会让 clippy 报版本不一致。

## 资源

- 合并后删 `.target-<slug>`（脚本已自动清，`--keep` 时手工删）——这台机器两次爆盘都是它留下的。
- 合并前剩余 < 8G 先清：脚本会直接失败；删无主的 `../roostbot-wt/.target-*` 最有效。
- 看数据卷而不是根卷：`df -h /System/Volumes/Data`（`df -h /` 是只读系统卷，永远显示很空）。

## 收尾

- 有迁移变化才跑 `scripts/pg-smoke.sh`；Docker 不可用时记一条待办（95ca449 无迁移变化，跳过）。
- 提交信息写测试数：`merge: feat/p15-protocol（tests 1214 passed / 0 failed, +16）`，下轮基线靠它。
- 删已合并分支只用 `git branch -d`（`-D` 会误删未合并的）；先 `git branch --merged main` 核对。
