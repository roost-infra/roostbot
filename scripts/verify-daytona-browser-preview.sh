#!/usr/bin/env bash
# 在**真实 Daytona 沙箱**里验证浏览器 preview relay 端口方案（issue #85）。
#
# 前置：
#   - 已有一个能跑 `assets/browser/entrypoint.sh` 的 Daytona snapshot
#     （浏览器镜像 /opt/browser-mcp + socat）；
#   - DAYTONA_API_KEY，以及 snapshot 名；
#   - 可选 DAYTONA_PREVIEW_URL：运维在 Daytona 控制台/API 为 relay 端口 8932
#     创建的 preview URL（带 token）。没有它就只能验证沙箱内 MCP/relay，
#     无法验证跨沙箱网络。
#
# 用法：
#   DAYTONA_API_KEY=... ROOSTBOT_DAYTONA_SNAPSHOT=... \
#     scripts/verify-daytona-browser-preview.sh [sandbox-name]
#
# 结果写到 $REPORT（默认 /tmp/daytona-browser-preview-report.md），
# 把结论抄进 docs/design/browser.md §9。
set -euo pipefail

API="${ROOSTBOT_DAYTONA_BASE_URL:-https://app.daytona.io/api}"
API="${API%/}"
: "${DAYTONA_API_KEY:?需要 DAYTONA_API_KEY}"
: "${ROOSTBOT_DAYTONA_SNAPSHOT:?需要 ROOSTBOT_DAYTONA_SNAPSHOT（含浏览器镜像的 snapshot）}"
NAME="${1:-roostbot-preview-verify-$$}"
REPORT="${REPORT:-/tmp/daytona-browser-preview-report.md}"
PREVIEW_URL="${DAYTONA_PREVIEW_URL:-}"

command -v curl >/dev/null || { echo "需要 curl" >&2; exit 1; }
command -v jq >/dev/null || { echo "需要 jq" >&2; exit 1; }

auth=(-H "Authorization: Bearer ${DAYTONA_API_KEY}" -H "Accept: application/json")
json=(-H "Content-Type: application/json")
sandbox_id=""

log() { printf '%s\n' "$*" | tee -a "$REPORT"; }
section() { printf '\n## %s\n\n' "$*" >> "$REPORT"; }

cleanup() {
  if [[ -n "$sandbox_id" ]]; then
    log "cleanup: DELETE /sandbox/$sandbox_id"
    curl -sS "${auth[@]}" -X DELETE "$API/sandbox/$sandbox_id" >/dev/null || true
  fi
}
trap cleanup EXIT

api_get() { curl -sS -f "${auth[@]}" "$API$1"; }
api_post() { curl -sS -f "${auth[@]}" "${json[@]}" -X POST -d "$2" "$API$1"; }

toolbox=""
run_remote() { # $1 = command, $2 = timeout seconds
  local body
  body="$(jq -nc --arg command "$1" --argjson timeout "${2:-60}" \
    '{command: $command, timeout: $timeout}')"
  curl -sS -f "${auth[@]}" "${json[@]}" -X POST -d "$body" \
    "$toolbox/$sandbox_id/process/execute" | jq -r '.result // .stdout // empty'
}

section "环境"
log "- date: $(date -u +%FT%TZ)"
log "- api: \`$API\`"
log "- snapshot: \`$ROOSTBOT_DAYTONA_SNAPSHOT\`"
log "- sandbox: \`$NAME\`"

section "1. 创建 Daytona 沙箱并等 Ready"
create_body="$(jq -nc --arg name "$NAME" --arg snapshot "$ROOSTBOT_DAYTONA_SNAPSHOT" \
  '{name: $name, snapshot: $snapshot, autoStopInterval: 10,
    labels: {"roostbot.verify": "issue-85"}}')"
created="$(api_post /sandbox "$create_body")"
sandbox_id="$(printf '%s' "$created" | jq -r '.id // empty')"
[[ -n "$sandbox_id" ]] || { log "创建失败：$created"; exit 1; }
log "sandbox id: \`$sandbox_id\`"

state=""
for _ in $(seq 1 150); do
  state="$(api_get "/sandbox/$sandbox_id" | jq -r '.state // .status // empty')"
  case "$state" in
    started|ready|active|running) break ;;
    error|failed|build_failed) log "沙箱失败：state=$state"; exit 1 ;;
  esac
  sleep 2
done
log "state: \`$state\`"
[[ "$state" =~ ^(started|ready|active|running)$ ]] || { log "等待 Ready 超时"; exit 1; }

toolbox="$(api_get "/sandbox/$sandbox_id/toolbox-proxy-url" | jq -r '.url')"
toolbox="${toolbox%/}"
log "toolbox: \`$toolbox/$sandbox_id\`"

section "2. 沙箱内启动 Playwright MCP + relay（8932 → 8931）"
# entrypoint 用 setsid 甩到后台；BROWSER_MCP_RELAY=1 起 socat。
run_remote "setsid env BROWSER_MCP_RELAY=1 nohup /opt/browser/entrypoint.sh \
  >/tmp/browser-mcp.log 2>&1 </dev/null & echo started" 30 >/dev/null || true

ready=0
for _ in $(seq 1 60); do
  if run_remote "curl -sf -o /dev/null http://127.0.0.1:8931/mcp" 10 >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 1
done
if [[ "$ready" -ne 1 ]]; then
  log "MCP 未在 60s 内就绪；logs:"
  run_remote "tail -50 /tmp/browser-mcp.log" 10 >> "$REPORT" || true
  exit 1
fi
log "MCP 127.0.0.1:8931 已在沙箱内就绪"
run_remote "ss -ltn 2>/dev/null | grep -E ':8931|:8932' || netstat -ltn 2>/dev/null | grep -E ':8931|:8932'" 10 >> "$REPORT" || true

section "3. 沙箱内 MCP 握手（initialize + tools/list）"
mcp_headers=(-H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream')
init='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"verify-85","version":"0"}}}'
# 用 curl 写响应头；session id 供后续 tools/list 使用。
init_raw="$(run_remote "curl -sS -D - -X POST http://127.0.0.1:8931/mcp \
  -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
  --data '$init'" 30)"
printf '%s\n' "$init_raw" >> "$REPORT"
session="$(printf '%s' "$init_raw" | awk 'BEGIN{IGNORECASE=1} /^mcp-session-id:/{gsub("\r",""); print $2}' | tail -1)"
if [[ -n "$session" ]]; then
  log "session: \`$session\`"
  run_remote "curl -sS -X POST http://127.0.0.1:8931/mcp \
    -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
    -H 'Mcp-Session-Id: $session' --data '{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}' \
    >/dev/null; curl -sS -X POST http://127.0.0.1:8931/mcp \
    -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
    -H 'Mcp-Session-Id: $session' \
    --data '{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}'" 60 >> "$REPORT"
else
  log "WARN: initialize 没给 Mcp-Session-Id，跳过 tools/list"
fi

section "4. 跨沙箱 preview（可选）"
if [[ -z "$PREVIEW_URL" ]]; then
  log "SKIP: 未设置 DAYTONA_PREVIEW_URL。"
  log "需要先在 Daytona 控制台/API 为沙箱 \`$sandbox_id\` 的 **8932** 端口创建"
  log "preview（带 token），再用同一个 URL 重跑本脚本。"
  log "结论：沙箱内 MCP/relay 已验证；**跨沙箱可达性未验证**。"
else
  log "preview: \`${PREVIEW_URL%%\?*}\`"
  start_ms="$(date +%s%3N)"
  preview_raw="$(curl -sS -D - -X POST "$PREVIEW_URL" \
    -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
    --data "$init" 2>&1 || true)"
  end_ms="$(date +%s%3N)"
  printf '%s\n' "$preview_raw" >> "$REPORT"
  log "- 从控制面主机经 preview 握手：$(printf '%s' "$preview_raw" | head -1)"
  log "- RTT: $((end_ms - start_ms)) ms"
  if printf '%s' "$preview_raw" | grep -q '"result"'; then
    log "结论：**preview relay 可达**（MCP initialize 成功）。"
  else
    log "结论：preview relay **不可达/未授权**（见上方原始响应）。"
  fi
fi

section "5. 清理"
log "沙箱会在脚本退出时删除（trap cleanup）。"
log ""
log "把本文件（$REPORT）的结论与日志抄进 docs/design/browser.md §9。"
