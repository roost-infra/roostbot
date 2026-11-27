#!/usr/bin/env bash
# 合并一个 agent 分支：自动处理"生成物冲突"，把真正的代码冲突留给人。
#
# 用法:
#   scripts/merge-branch.sh <slug>            # 合并 feat/<slug>
#   scripts/merge-branch.sh <slug> --keep     # 合并后保留工作树
#
# 它做的事（顺序固定）：
#   1. 磁盘预检：剩余 < 8G 直接失败（构建缓存会瞬间吃掉几 G）
#   2. 要求主工作区干净
#   3. git merge --no-ff
#   4. 冲突文件里，**生成物**直接重算（不手解）：
#        contract/implemented-routes.json、docs/progress.html、
#        contract/coverage-budget.json、docs/batches/*.md
#      剩下的（.rs/.toml/.sql）如果还有冲突 → 打印清单并以 2 退出，交给人
#   5. 重生成路由清单 / 批次文档 / 进度看板
#   6. 门禁：fmt → clippy -D warnings → test --workspace
#   7. 提交合并，删除工作树、它的 target 以及无主的 .target-*（除非 --keep）
#
# 退出码：0 成功；2 有代码冲突要手工解；3 门禁失败（合并已提交，可 reset）

set -uo pipefail
cd "$(dirname "$0")/.."

SLUG=""
KEEP=""
FULL=""
for arg in "$@"; do
  case "$arg" in
    --keep) KEEP="--keep" ;;
    --full) FULL="--full" ;;
    *) [[ -z "$SLUG" ]] && SLUG="$arg" ;;
  esac
done
[[ -n "$SLUG" ]] || { echo "用法: scripts/merge-branch.sh <slug> [--keep] [--full]"; exit 1; }
# 只允许安全字符：下面会用 $SLUG 拼 rm -rf 的路径
[[ "$SLUG" =~ ^[A-Za-z0-9._-]+$ ]] || { echo "slug 非法: $SLUG"; exit 1; }
BRANCH="feat/$SLUG"
WT="../roostbot-wt/$SLUG"

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
die() { printf '\033[31m%s\033[0m\n' "$*" >&2; exit "${2:-1}"; }

MIN_FREE_GB="${MERGE_MIN_FREE_GB:-8}"
free_gb() { df -Pk . 2>/dev/null | awk 'NR==2 {printf "%d", $4/1024/1024}'; }

# 合并成功后：工作树已删，顺手删它的构建缓存（wt.sh new 让你 export 的那个
# CARGO_TARGET_DIR=$WT_ROOT/.target-$slug）。这台机器两次爆盘都是只删了工作树、
# .target-<slug> 留在 ../roostbot-wt/ 造成的。
cleanup_after_merge() {
  git worktree remove --force "$WT" 2>/dev/null || true
  rm -rf "../roostbot-wt/.target-$SLUG"
  # 再扫一遍：目录已不在的 .target-* 都是无主缓存
  local d s
  shopt -s nullglob
  for d in ../roostbot-wt/.target-*; do
    s="${d##*/.target-}"
    [[ -d "../roostbot-wt/$s" ]] && continue
    rm -rf "$d"
    echo "  清理无主缓存: $(basename "$d")"
  done
  shopt -u nullglob
}

FREE_GB="$(free_gb)"
[[ -n "$FREE_GB" && "$FREE_GB" -ge "$MIN_FREE_GB" ]] \
  || die "磁盘只剩 ${FREE_GB:-?}G（< ${MIN_FREE_GB}G）。先清 ../roostbot-wt/.target-* 再合并"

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

say "门禁（快）"
# 开发阶段默认**不全量**：全量 clippy/test 一次要 5–10 分钟，而合并不该是瓶颈。
# 默认做三件便宜的事：
#   1) fmt（不编译）
#   2) cargo check --workspace --all-targets（跨 crate API 破坏在这里就会红）
#   3) 只跑**改动 crate** 的单元测试
# 要发版/合大改动时用 --full 跑全量 clippy + workspace 测试。
CARGO_INCREMENTAL=0 cargo fmt --all || die "fmt 失败"

# 改动文件 → 受影响 crate（crates/<dir> → roostbot-<dir>；apps/* 单独映射）
# 注意：`cargo test <名字>` 是**测试名过滤**，不是选包——必须拼成 `-p <pkg>`。
# 合并已经发生：用合并提交的父差集算受影响 crate（main...branch 此时为空，会退化成只测 api）。
PKG_FLAGS=$(git diff --name-only HEAD^1 HEAD -- crates apps 2>/dev/null \
  | awk -F/ '{ if ($1=="crates") print ($2 ~ /^roostbot-/ ? $2 : "roostbot-"$2); else if ($1=="apps" && $2=="server") print "roostbot-server"; else if ($1=="apps" && $2=="worker") print "roostbot-worker" }' \
  | sort -u | awk '{printf "-p %s ", $0}')
[[ -n "$PKG_FLAGS" ]] || PKG_FLAGS="-p roostbot-api"

if [[ "$FULL" == "--full" ]]; then
  CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -- -D warnings 2>&1 | tail -3
  [[ ${PIPESTATUS[0]} -eq 0 ]] || die "clippy 失败" 3
  CARGO_INCREMENTAL=0 cargo test -q --workspace 2>&1 | grep -E "^test result" \
    | awk '{p+=$4; f+=$6} END {printf "  tests: %d passed, %d failed\n", p, f; exit (f>0)}' \
    || die "全量测试失败" 3
else
  echo "  受影响 crate: $PKG_FLAGS"
  CARGO_INCREMENTAL=0 cargo check -q --workspace --all-targets 2>&1 | tail -5
  [[ ${PIPESTATUS[0]} -eq 0 ]] || die "cargo check 失败（跨 crate 破坏）" 3
  # shellcheck disable=SC2086
  CARGO_INCREMENTAL=0 cargo test -q $PKG_FLAGS 2>&1 | grep -E "^test result" \
    | awk '{p+=$4; f+=$6} END {printf "  tests: %d passed, %d failed\n", p, f; exit (f>0)}' \
    || die "改动 crate 的测试失败" 3
fi

say "提交"
git add -A
if [[ -n "$(git status --porcelain)" ]]; then
  git commit -q --amend --no-edit 2>/dev/null || git commit -q -m "merge: $BRANCH"
fi

if [[ "$KEEP" != "--keep" ]]; then
  say "清理工作树与构建缓存"
  cleanup_after_merge
  df -h .. | awk 'NR==2 {printf "  磁盘剩余: %s\n", $4}'
fi

say "完成: $(git log --oneline -1)"
