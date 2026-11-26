#!/usr/bin/env bash
# 合并一个 agent 分支：自动处理"生成物冲突"，把真正的代码冲突留给人。
#
# 用法:
#   scripts/merge-branch.sh <slug>            # 合并 feat/<slug>
#   scripts/merge-branch.sh <slug> --keep     # 合并后保留工作树
#
# 它做的事（顺序固定）：
#   1. 要求主工作区干净
#   2. git merge --no-ff
#   3. 冲突文件里，**生成物**直接重算（不手解）：
#        contract/implemented-routes.json、docs/progress.html、
#        contract/coverage-budget.json、docs/batches/*.md
#      剩下的（.rs/.toml/.sql）如果还有冲突 → 打印清单并以 2 退出，交给人
#   4. 重生成路由清单 / 批次文档 / 进度看板
#   5. 门禁：fmt → clippy -D warnings → test --workspace
#   6. 提交合并，删除工作树与其 target（除非 --keep）
#
# 退出码：0 成功；2 有代码冲突要手工解；3 门禁失败（合并已提交，可 reset）

set -uo pipefail
cd "$(dirname "$0")/.."

SLUG="${1:-}"
KEEP="${2:-}"
[[ -n "$SLUG" ]] || { echo "用法: scripts/merge-branch.sh <slug> [--keep]"; exit 1; }
BRANCH="feat/$SLUG"
WT="../roostbot-wt/$SLUG"

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
die() { printf '\033[31m%s\033[0m\n' "$*" >&2; exit "${2:-1}"; }

git rev-parse --verify "$BRANCH" >/dev/null 2>&1 || die "分支不存在: $BRANCH"
[[ -z "$(git status --porcelain)" ]] || die "主工作区不干净，先 commit 或 stash"

say "合并 $BRANCH"
if ! git merge --no-ff "$BRANCH" -m "merge: $BRANCH"; then
  say "解析冲突"
  # 生成物：取 theirs 之后再重算（重算才是权威）
  for f in contract/implemented-routes.json contract/coverage-budget.json docs/progress.html; do
    if git ls-files -u -- "$f" | grep -q .; then
      git checkout --theirs -- "$f" 2>/dev/null || true
      git add -- "$f"
      echo "  生成物待重算: $f"
    fi
  done
  shopt -s nullglob
  for f in docs/batches/*.md; do
    if git ls-files -u -- "$f" | grep -q .; then
      git checkout --theirs -- "$f" 2>/dev/null || true
      git add -- "$f"
      echo "  生成物待重算: $f"
    fi
  done
  shopt -u nullglob

  LEFT="$(git diff --name-only --diff-filter=U || true)"
  if [[ -n "$LEFT" ]]; then
    say "需要手工解冲突（以下文件保留冲突标记）"
    echo "$LEFT" | sed 's/^/  /'
    cat <<'TIP'

提示：
  - 模块登记类冲突（pub mod / modules() / Stores 字段 / store 导出）→ 两侧都保留；
  - **不要**用某一侧整体覆盖文件：会丢掉对方自动合并的非冲突新增；
  - 生成物不要手解，全部交回本脚本重算。
TIP
    exit 2
  fi
fi

say "重生成"
CARGO_INCREMENTAL=0 cargo run -q -p roostbot-server -- --dump-routes 2>/dev/null \
  | python3 -c 'import json,sys; r=json.load(sys.stdin); json.dump(r, open("contract/implemented-routes.json","w"), ensure_ascii=False, indent=2); open("contract/implemented-routes.json","a").write("\n"); print("  routes:", len(r))' \
  || die "dump-routes 失败"
NODE_NO_WARNINGS=1 node scripts/gen-batch-docs.mjs >/dev/null || die "gen-batch-docs 失败"
NODE_NO_WARNINGS=1 node scripts/gen-progress.mjs || die "gen-progress 失败"

say "门禁"
CARGO_INCREMENTAL=0 cargo fmt --all || die "fmt 失败"
CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -- -D warnings 2>&1 | tail -3
[[ ${PIPESTATUS[0]} -eq 0 ]] || die "clippy 失败" 3
CARGO_INCREMENTAL=0 cargo test -q --workspace 2>&1 | grep -E "^test result" \
  | awk '{p+=$4; f+=$6} END {printf "  tests: %d passed, %d failed\n", p, f; exit (f>0)}' \
  || die "测试失败" 3

say "提交"
git add -A
if [[ -n "$(git status --porcelain)" ]]; then
  git commit -q --amend --no-edit 2>/dev/null || git commit -q -m "merge: $BRANCH"
fi

if [[ "$KEEP" != "--keep" ]]; then
  say "清理工作树"
  git worktree remove --force "$WT" 2>/dev/null || true
  rm -rf "../roostbot-wt/.target-$SLUG"
fi

say "完成: $(git log --oneline -1)"
