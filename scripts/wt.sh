#!/usr/bin/env bash
# Agent 工作树管理。
#
# 一个 agent 一个 worktree + 一个分支；Lead 在主干上合并。
# 目的：agent 之间不再抢同一个工作区（之前的 git add -A 卷文件、Cargo.lock
# 被并发提交、fmt --all 撞半成品模块，全是共享工作区导致的）。
#
# 用法：
#   scripts/wt.sh new <slug> [base]   建工作树 ../roostbot-wt/<slug>，分支 feat/<slug>
#   scripts/wt.sh list                列出所有工作树
#   scripts/wt.sh rm <slug>           删除工作树（保留分支）
#   scripts/wt.sh merge <slug>        从 trunk 合并该分支并跑全量门禁
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WT_ROOT="$(dirname "$REPO")/roostbot-wt"
TRUNK="${ROOSTBOT_TRUNK:-main}"

cmd="${1:-}"; slug="${2:-}"; base="${3:-$TRUNK}"

case "$cmd" in
  new)
    [ -n "$slug" ] || { echo "用法: wt.sh new <slug>" >&2; exit 1; }
    mkdir -p "$WT_ROOT"
    git -C "$REPO" worktree add "$WT_ROOT/$slug" -b "feat/$slug" "$base"
    echo "worktree: $WT_ROOT/$slug"
    echo "branch:   feat/$slug"
    echo
    echo "在这个目录里干活，提交后由 Lead 合并："
    echo "  cd $WT_ROOT/$slug"
    echo "  export CARGO_TARGET_DIR=$WT_ROOT/.target-$slug   # 独立 target，避免与其它 worktree 抢锁"
    ;;
  list)
    git -C "$REPO" worktree list
    ;;
  rm)
    [ -n "$slug" ] || { echo "用法: wt.sh rm <slug>" >&2; exit 1; }
    git -C "$REPO" worktree remove --force "$WT_ROOT/$slug"
    rm -rf "$WT_ROOT/.target-$slug"
    ;;
  merge)
    [ -n "$slug" ] || { echo "用法: wt.sh merge <slug>" >&2; exit 1; }
    git -C "$REPO" merge --no-ff "feat/$slug" -m "merge: feat/$slug"
    ;;
  *)
    sed -n '2,14p' "${BASH_SOURCE[0]}"
    exit 1
    ;;
esac
