#!/usr/bin/env bash
# 多实例帧总线（Redis Streams）本地端到端验证。
#
# 起两个 roostbot-server（默认 :8101 / :8102），共用同一个 PostgreSQL 与
# Redis 帧总线；在 A 上起一个**慢速**回合（本地假模型，约 4 秒），然后同时在
# A/B 订阅同一 run 的 `/events`，断言：
#
#   1. 两个实例收到的 seq 集合完全一致（跨实例实时扇出，而不是"B 自己跑的回合"）；
#   2. 在 B 上用 `?after=` / `Last-Event-ID` 续读，只回放游标之后的帧；
#   3. 从 A 读到一半断开、拿最后一条 id 去 B 重连，两段拼起来 = 完整 seq 集合
#      （不丢、不重）。
#
# 为什么要假模型：echo 模型一个回合 ~1ms，来不及在"跑完之前"订阅；慢速模型
# 让"实时扇出"和"断线重连"都变成确定性的（7 个 chunk × 0.6s）。假模型只实现
# OpenAI 兼容的 `/v1/chat/completions`（SSE），不联网、不需要 key。
#
# 用法:
#   DATABASE_URL=postgres://user@127.0.0.1:5432/roostbot scripts/frames-multi-instance.sh
#
# 可选环境变量:
#   ROOSTBOT_SERVER_BIN   二进制（默认 $CARGO_TARGET_DIR/debug/roostbot-server，
#                         未设 CARGO_TARGET_DIR 时用 <repo>/target/debug/roostbot-server）
#   ROOSTBOT_FRAMES_URL   Redis 连接串（默认 redis://127.0.0.1:6379）
#   FRAMES_A_PORT         实例 A 端口（默认 8101）
#   FRAMES_B_PORT         实例 B 端口（默认 8102）
#   FRAMES_MODEL_PORT     假模型端口（默认 18081）
#   FRAMES_SSE_TIMEOUT    SSE 最长等待秒数（默认 20）
#   FRAMES_KEEP_TMP=1     保留临时目录（日志 / SSE 原文 / 模型清单）
#
# 退出码：0 通过；1 断言失败；2 前置条件不满足（不会去动占用端口的进程）。
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
BIN="${ROOSTBOT_SERVER_BIN:-$TARGET_DIR/debug/roostbot-server}"
REDIS_URL="${ROOSTBOT_FRAMES_URL:-redis://127.0.0.1:6379}"
DB_URL="${DATABASE_URL:-}"
A_PORT="${FRAMES_A_PORT:-8101}"
B_PORT="${FRAMES_B_PORT:-8102}"
MODEL_PORT="${FRAMES_MODEL_PORT:-18081}"
SSE_TIMEOUT="${FRAMES_SSE_TIMEOUT:-20}"

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
need() {
  command -v "$1" >/dev/null 2>&1 || {
    printf '缺少命令 %s（本脚本要 curl / python3）\n' "$1" >&2
    exit 2
  }
}

need curl
need python3
[ -n "$DB_URL" ] || {
  printf '需要 DATABASE_URL（两个实例共用同一个库，迁移由 A 先跑）\n' >&2
  exit 2
}
[ -x "$BIN" ] || {
  printf '找不到可执行的 server 二进制: %s\n' "$BIN" >&2
  printf '先构建: cargo build -p roostbot-server   或设 ROOSTBOT_SERVER_BIN\n' >&2
  exit 2
}

# 0 = 端口已被占用。用 connect 而不是 lsof：Linux/macOS 行为一致，且不依赖 lsof。
port_busy() {
  python3 - "$1" <<'PY'
import socket, sys
sock = socket.socket()
sock.settimeout(0.3)
try:
    sock.connect(("127.0.0.1", int(sys.argv[1])))
except OSError:
    sys.exit(1)
sys.exit(0)
PY
}

for port in "$A_PORT" "$B_PORT" "$MODEL_PORT"; do
  if port_busy "$port"; then
    printf '端口 %s 已被占用；换 FRAMES_*_PORT 或先停掉占用者（脚本不会替你杀进程）\n' "$port" >&2
    exit 2
  fi
done

TMP="$(mktemp -d "${TMPDIR:-/tmp}/roostbot-frames-multi.XXXXXX")"
A_PID=""
B_PID=""
MODEL_PID=""
THREAD_ID=""

cleanup() {
  status=$?
  trap - EXIT
  if [ -n "$THREAD_ID" ] && [ -n "$A_PID" ] && kill -0 "$A_PID" 2>/dev/null; then
    curl -sS -m 5 -X DELETE "http://127.0.0.1:$A_PORT/api/v1/threads/$THREAD_ID" \
      >/dev/null 2>&1 || true
  fi
  for pid in "$B_PID" "$A_PID" "$MODEL_PID"; do
    [ -n "$pid" ] && kill "$pid" 2>/dev/null || true
  done
  for pid in "$B_PID" "$A_PID" "$MODEL_PID"; do
    [ -n "$pid" ] && wait "$pid" 2>/dev/null || true
  done
  if [ "${FRAMES_KEEP_TMP:-0}" = "1" ]; then
    printf '临时目录保留在 %s\n' "$TMP"
  else
    rm -rf "$TMP"
  fi
  exit "$status"
}
trap cleanup EXIT

cat > "$TMP/slow_model.py" <<'PY'
"""OpenAI 兼容的慢速 SSE 假模型：7 个 chunk，每 0.6s 一个，不联网。"""
import json
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(__import__("sys").argv[1])
CHUNKS = ["慢速", "流式", "响应", "用于", "跨实例", "实时帧", "验证"]
DELAY = 0.6


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        try:
            request = json.loads(body or b"{}")
        except ValueError:
            request = {}
        model = request.get("model", "slow")
        if not request.get("stream"):
            payload = json.dumps({
                "id": "slow-1",
                "object": "chat.completion",
                "created": int(time.time()),
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "".join(CHUNKS)},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 10, "completion_tokens": len(CHUNKS),
                          "total_tokens": 10 + len(CHUNKS)},
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "keep-alive")
        self.end_headers()
        for piece in CHUNKS:
            chunk = {
                "id": "slow-1",
                "object": "chat.completion.chunk",
                "created": int(time.time()),
                "model": model,
                "choices": [{"index": 0, "delta": {"content": piece}, "finish_reason": None}],
            }
            self.wfile.write(b"data: " + json.dumps(chunk, ensure_ascii=False).encode() + b"\n\n")
            self.wfile.flush()
            time.sleep(DELAY)
        final = {
            "id": "slow-1",
            "object": "chat.completion.chunk",
            "created": int(time.time()),
            "model": model,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": len(CHUNKS),
                      "total_tokens": 10 + len(CHUNKS)},
        }
        self.wfile.write(b"data: " + json.dumps(final).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
PY

cat > "$TMP/models.json" <<JSON
{
  "default": "slow",
  "models": [
    {"key":"slow","display_name":"Slow (local fake)","provider":"slow","model_id":"slow",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
  ],
  "providers": {
    "slow": {"base_url":"http://127.0.0.1:$MODEL_PORT/v1","api_key_env":"ROOSTBOT_SLOW_API_KEY"}
  }
}
JSON

wait_port() {
  for _ in $(seq 1 80); do
    if port_busy "$1"; then return 0; fi
    sleep 0.25
  done
  return 1
}

wait_health() {
  for _ in $(seq 1 80); do
    if curl -fsS -m 1 "http://127.0.0.1:$1/health" >/dev/null 2>&1; then return 0; fi
    sleep 0.25
  done
  return 1
}

json_field() {
  python3 -c 'import json,sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1"
}

# SSE 的 id 行形如 `id: run:<run_id>#<seq>`；只留 seq，便于 diff。
sse_seqs() {
  sed -n 's/^id: run:[^#]*#//p' "$1" | tr -d '\r'
}

# 从 SSE 文件里取前 N 个**完整事件**（按空行分帧）。用 head -n 8 会依赖
# "一帧固定 4 行"，加一个 data 字段就可能截在半帧上，拿到的 seq 会偏少。
take_frames() {
  python3 - "$1" "$2" <<'PY'
import sys

src, count = sys.argv[1], int(sys.argv[2])
raw = open(src, encoding="utf-8").read()
blocks = [block.strip("\n") for block in raw.split("\n\n") if block.strip()]
sys.stdout.write("\n\n".join(blocks[:count]) + ("\n\n" if blocks else ""))
PY
}

printf '== 启动本地假模型 :%s\n' "$MODEL_PORT"
python3 "$TMP/slow_model.py" "$MODEL_PORT" >"$TMP/model.log" 2>&1 &
MODEL_PID=$!
wait_port "$MODEL_PORT" || fail "假模型没有监听 :$MODEL_PORT（看 $TMP/model.log）"

start_instance() {
  local port="$1" dir="$2" log="$3"
  mkdir -p "$dir"
  env \
    ROOSTBOT_ADDR="127.0.0.1:$port" \
    ROOSTBOT_ENV=dev \
    ROOSTBOT_DEV_NO_AUTH=1 \
    ROOSTBOT_LOG=info \
    DATABASE_URL="$DB_URL" \
    ROOSTBOT_DATA_DIR="$dir" \
    ROOSTBOT_FRAMES=redis \
    ROOSTBOT_FRAMES_URL="$REDIS_URL" \
    ROOSTBOT_MODELS_PATH="$TMP/models.json" \
    ROOSTBOT_SLOW_API_KEY=dummy \
    ROOSTBOT_MARKET_DISABLED=1 \
    "$BIN" >"$log" 2>&1 &
  echo $!
}

printf '== 启动实例 A :%s 与 B :%s（帧总线 redis://…）\n' "$A_PORT" "$B_PORT"
A_PID="$(start_instance "$A_PORT" "$TMP/data-a" "$TMP/a.log")"
B_PID="$(start_instance "$B_PORT" "$TMP/data-b" "$TMP/b.log")"
wait_health "$A_PORT" || fail "A 没有在 :$A_PORT 起来（看 $TMP/a.log）"
wait_health "$B_PORT" || fail "B 没有在 :$B_PORT 起来（看 $TMP/b.log）"
grep -q 'Redis 帧总线已连接' "$TMP/a.log" \
  || fail "A 没有用上 Redis 帧总线（ROOSTBOT_FRAMES=redis？看 $TMP/a.log）"
grep -q 'Redis 帧总线已连接' "$TMP/b.log" \
  || fail "B 没有用上 Redis 帧总线（ROOSTBOT_FRAMES=redis？看 $TMP/b.log）"
printf '   A pid=%s  B pid=%s（两边都确认连上 Redis 帧总线）\n' "$A_PID" "$B_PID"

A_URL="http://127.0.0.1:$A_PORT"
B_URL="http://127.0.0.1:$B_PORT"

### 1. 在 A 建线程、发消息，拿 run_id
THREAD_ID="$(curl -fsS -m 10 -X POST "$A_URL/api/v1/threads" \
  -H 'Content-Type: application/json' -d '{"title":"frames-multi-instance"}' | json_field id)"
RUN_JSON="$(curl -fsS -m 60 -X POST "$A_URL/api/v1/threads/$THREAD_ID/messages" \
  -H 'Content-Type: application/json' -d '{"message":"multi-instance frame bus"}')"
RUN_ID="$(printf '%s' "$RUN_JSON" | json_field run_id)"
printf '== A 起回合 thread=%s run=%s\n' "$THREAD_ID" "$RUN_ID"

# B 的 /events 会先按线程查 owner（DB）。它能订阅本身就要求两边共用一个库；
# 再显式读一次线程，失败时把"没共用 DATABASE_URL"这个前提说清楚。
curl -fsS -m 10 "$B_URL/api/v1/threads/$THREAD_ID" >/dev/null \
  || fail "B 读不到 A 建的线程：两个实例没有共用同一个 DATABASE_URL？"
printf '   B 能读到 A 建的线程（共用同一个 DB）\n'

### 2. 同时订阅 A/B（慢模型保证订阅发生在回合结束之前）
printf '== 同时在 A/B 订阅 /events（最多 %ss）\n' "$SSE_TIMEOUT"
SUB_START="$(python3 -c 'import time; print(time.time())')"
curl -sS -N -m "$SSE_TIMEOUT" "$A_URL/api/v1/threads/$THREAD_ID/events?run_id=$RUN_ID" \
  >"$TMP/a.sse" 2>"$TMP/a.curl.err" &
A_SSE_PID=$!
curl -sS -N -m "$SSE_TIMEOUT" "$B_URL/api/v1/threads/$THREAD_ID/events?run_id=$RUN_ID" \
  >"$TMP/b.sse" 2>"$TMP/b.curl.err" &
B_SSE_PID=$!
wait "$A_SSE_PID" || true
wait "$B_SSE_PID" || true
SUB_END="$(python3 -c 'import time; print(time.time())')"

sse_seqs "$TMP/a.sse" >"$TMP/a.ids"
sse_seqs "$TMP/b.sse" >"$TMP/b.ids"
FRAMES="$(wc -l <"$TMP/a.ids" | tr -d ' ')"
[ "$FRAMES" -ge 3 ] || fail "A 只收到 $FRAMES 帧（期望至少 turn_started/item/turn_completed）"
diff -u "$TMP/a.ids" "$TMP/b.ids" >/dev/null \
  || fail "A/B 的 seq 不一致:$(printf '\n'; diff -u "$TMP/a.ids" "$TMP/b.ids")"
python3 - "$TMP/a.ids" <<'PY' || fail "seq 不是从 1 起的连续整数"
import sys
ids = [int(line) for line in open(sys.argv[1]) if line.strip()]
assert ids == list(range(1, len(ids) + 1)), ids
PY
LIVE_SECONDS="$(python3 -c "print('%.1f' % ($SUB_END - $SUB_START))")"
# 只拿到回放的话，订阅会立刻结束；持续 >2s 说明确实在等慢模型的实时帧。
python3 - "$LIVE_SECONDS" <<'PY' || fail "订阅只持续了 ${LIVE_SECONDS}s（<2s）：A/B 可能只拿到回放，没有实时段"
import sys

assert float(sys.argv[1]) >= 2.0, sys.argv[1]
PY
printf '   A/B 各收到 %s 帧，seq 一致；订阅持续 %ss（慢模型约 4.2s → 实时段）\n' \
  "$FRAMES" "$LIVE_SECONDS"

### 3. 跨实例游标：B 用 ?after= 与 Last-Event-ID 续读
MID=$((FRAMES / 2))
[ "$MID" -ge 1 ] || fail "帧数太少（$FRAMES），无法验证游标"
tail -n +"$((MID + 1))" "$TMP/a.ids" >"$TMP/expected-tail.ids"
curl -sS -N -m "$SSE_TIMEOUT" "$B_URL/api/v1/threads/$THREAD_ID/events?run_id=$RUN_ID&after=$MID" \
  >"$TMP/b-after.sse" 2>/dev/null || true
sse_seqs "$TMP/b-after.sse" >"$TMP/b-after.ids"
diff -u "$TMP/expected-tail.ids" "$TMP/b-after.ids" >/dev/null \
  || fail "B 的 ?after=$MID 回放不对（期望 $MID 之后）"
curl -sS -N -m "$SSE_TIMEOUT" "$B_URL/api/v1/threads/$THREAD_ID/events?run_id=$RUN_ID" \
  -H "Last-Event-ID: run:$RUN_ID#$MID" >"$TMP/b-lei.sse" 2>/dev/null || true
sse_seqs "$TMP/b-lei.sse" >"$TMP/b-lei.ids"
diff -u "$TMP/expected-tail.ids" "$TMP/b-lei.ids" >/dev/null \
  || fail "B 的 Last-Event-ID #$MID 回放不对"
printf '   B 用 ?after=%s 与 Last-Event-ID #%s 都只回放 %s..%s\n' \
  "$MID" "$MID" "$((MID + 1))" "$FRAMES"

### 4. 断线重连（跨实例）：A 只读前 2 帧，拿最后 id 去 B 续读
take_frames "$TMP/a.sse" 2 >"$TMP/a.partial.sse"
sse_seqs "$TMP/a.partial.sse" >"$TMP/a.partial.ids"
PARTIAL="$(wc -l <"$TMP/a.partial.ids" | tr -d ' ')"
[ "$PARTIAL" = "2" ] || fail "截断读取应拿到 2 个完整帧，实际 $PARTIAL 帧"
LAST="$(tail -n 1 "$TMP/a.partial.ids")"
[ "$LAST" -lt "$FRAMES" ] || fail "截断读取已经读到末帧（$LAST），没形成断线场景"
curl -sS -N -m "$SSE_TIMEOUT" \
  "$B_URL/api/v1/threads/$THREAD_ID/events?run_id=$RUN_ID" \
  -H "Last-Event-ID: run:$RUN_ID#$LAST" >"$TMP/b-resume.sse" 2>/dev/null || true
sse_seqs "$TMP/b-resume.sse" >"$TMP/b-resume.ids"
cat "$TMP/a.partial.ids" "$TMP/b-resume.ids" >"$TMP/resume-union.ids"
sort -n "$TMP/resume-union.ids" >"$TMP/resume-union.sorted.ids"
sort -n "$TMP/a.ids" >"$TMP/a.sorted.ids"
diff -u "$TMP/a.sorted.ids" "$TMP/resume-union.sorted.ids" >/dev/null \
  || fail "断线重连后的 seq 并集与完整回放不一致（丢帧或重帧）"
UNIQUE="$(sort -n "$TMP/resume-union.ids" | uniq | wc -l | tr -d ' ')"
TOTAL="$(wc -l <"$TMP/resume-union.ids" | tr -d ' ')"
[ "$TOTAL" = "$UNIQUE" ] || fail "断线重连出现重复 seq（$TOTAL 条 / $UNIQUE 个唯一值）"
printf '   A 读到 #%s 断开，B 带 Last-Event-ID #%s 续读到 #%s；并集 = 1..%s，无重无漏\n' \
  "$PARTIAL" "$LAST" "$FRAMES" "$FRAMES"

### 5. 辅助证据：Redis 键与两边日志（run 只能由 A 接）
if command -v redis-cli >/dev/null 2>&1; then
  STREAM_LEN="$(redis-cli -u "$REDIS_URL" XLEN "rb:run:$RUN_ID" 2>/dev/null || echo '?')"
  [ "$STREAM_LEN" = "$FRAMES" ] \
    || fail "Redis XLEN rb:run:$RUN_ID = $STREAM_LEN，但 A 收到 $FRAMES 帧（帧没有全部落总线？）"
  printf '   Redis XLEN rb:run:%s = %s（与收到的帧数一致）\n' "$RUN_ID" "$STREAM_LEN"
else
  printf '   （没有 redis-cli，跳过 XLEN 断言；帧数一致性仍由 SSE diff 覆盖）\n'
fi
grep -q '接受回合' "$TMP/a.log" \
  || fail "A 的日志里没有「接受回合」：这个 run 不是 A 起的，测试前提被破坏"
if grep -q '接受回合' "$TMP/b.log"; then
  fail "B 的日志里出现了「接受回合」：这个 run 不是 A 跑的，测试前提被破坏"
fi
printf '   A 的日志有「接受回合」、B 没有：run 只在 A 上跑，B 是纯订阅方\n'

printf '\nPASS: 多实例帧总线验证通过（A=:%s B=:%s Redis=%s）\n' "$A_PORT" "$B_PORT" "$REDIS_URL"
