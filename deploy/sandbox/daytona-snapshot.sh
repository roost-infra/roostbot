#!/usr/bin/env bash
# 从已 push 的 roostbot-sandbox 镜像创建 Daytona snapshot 并等 active（issue #96）。
#
# 用法：
#   DAYTONA_API_KEY=... IMAGE=ghcr.io/roost-infra/roostbot-sandbox:<sha> \
#     deploy/sandbox/daytona-snapshot.sh [snapshot-name]
#
# 名字默认由镜像摘要派生：roostbot-sandbox-<sha256 前 12 位>，同一镜像重复执行幂等。
# 需要 curl + jq。
#
# 注意：请求形状按 issue #96 的 REST 计划（POST /snapshots、GET /snapshots/{name}）
# 编写，尚未用真实 Daytona 账号验证；端点不同时只改这个脚本。
set -euo pipefail

API="${ROOSTBOT_DAYTONA_BASE_URL:-https://app.daytona.io/api}"
API="${API%/}"
: "${DAYTONA_API_KEY:?需要 DAYTONA_API_KEY}"
: "${IMAGE:?需要 IMAGE（已 push 的镜像，例如 ghcr.io/roost-infra/roostbot-sandbox:<sha>）}"

auth=(-H "Authorization: Bearer ${DAYTONA_API_KEY}" -H "Accept: application/json")

sha() {
  if command -v sha256sum >/dev/null; then sha256sum | cut -d' ' -f1; else shasum -a 256 | cut -d' ' -f1; fi
}
DIGEST="$(printf '%s' "$IMAGE" | sha)"
NAME="${1:-roostbot-sandbox-${DIGEST:0:12}}"

echo "[daytona-snapshot] image=$IMAGE name=$NAME api=$API"

payload="$(jq -nc --arg name "$NAME" --arg image "$IMAGE" '{name: $name, image: $image}')"
status="$(curl -sS -o /tmp/daytona-snapshot-create.json -w '%{http_code}' \
  "${auth[@]}" -H 'Content-Type: application/json' -X POST \
  --data "$payload" "$API/snapshots")"
case "$status" in
  2*) echo "[daytona-snapshot] created" ;;
  409) echo "[daytona-snapshot] 已存在，复用" ;;
  *) cat /tmp/daytona-snapshot-create.json >&2; echo "创建失败 HTTP $status" >&2; exit 1 ;;
esac

deadline=$(( $(date +%s) + 1800 ))
while :; do
  body="$(curl -sS "${auth[@]}" "$API/snapshots/$NAME")" || true
  state="$(printf '%s' "$body" | jq -r '.state // .status // empty' 2>/dev/null || true)"
  case "$state" in
    active|ready|started|available) echo "[daytona-snapshot] state=$state"; break ;;
    error|failed|build_failed)
      printf '%s\n' "$body" >&2; echo "[daytona-snapshot] 快照构建失败: $state" >&2; exit 1 ;;
  esac
  if (( $(date +%s) >= deadline )); then
    printf '%s\n' "$body" >&2; echo "[daytona-snapshot] 等待 active 超时（state=${state:-unknown}）" >&2; exit 1
  fi
  echo "[daytona-snapshot] state=${state:-unknown}，2s 后重试"
  sleep 2
done

printf '%s\n' "$NAME"
