#!/usr/bin/env bash
# Postgres 集成冒烟：真库跑 0001–0007 迁移 + 连库端到端。
#
# 做的事：
#   1. 起一个一次性的 postgres:16-alpine 容器（名字带 $$，不碰别人的容器）；
#   2. 等正式 postmaster 起来（避开 initdb 临时实例，最多 30s）；
#   3. 启动 roostbot-server 触发 sqlx migrate（不另写迁移逻辑，测的就是线上路径）；
#   4. 断言迁移清单 / 索引 / 跨批次外键；
#   5. 连库打端到端：health、workspace、users、models、两个回合、SSE、runs 终态、
#      收件箱（steering / queue / interrupt / 幂等 / 撤销）、
#      runs 崩溃恢复（造过期/新鲜 running 行 → 启动清扫 → 线程可再起回合）；
#   6. 重启一次服务验证迁移幂等 + 崩溃恢复的启动清扫；
#   7. 无论成功失败都删容器、停服务、清临时目录。
#
# 退出码：0 = 全部断言通过；1 = 至少一条失败；2 = 环境/工具缺失。
#
# 端口：默认 55432（库）/ 18080（API），被占用时自动向后找 10 个；也可用
# `PG_PORT=… API_PORT=…` 显式指定。
#
# 注意：宿主机不一定有 psql，所有 SQL 都走 `docker exec $CONTAINER psql`。
#
# 已知失败（详见 docs/design/pg-smoke.md）：
#   - artifacts.workspace_id / threads.workspace_id 没有外键；
#   - GET /threads/{id} 丢 seq=0 的首条 item。

set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT"

PG_IMAGE=${PG_IMAGE:-postgres:16-alpine}
PG_USER=${PG_USER:-roost}
PG_PASSWORD=${PG_PASSWORD:-roost}
PG_DB=${PG_DB:-roostbot}
PG_PORT=${PG_PORT:-}
API_PORT=${API_PORT:-}
TOKEN=${TOKEN:-smoke}
AUTH="Authorization: Bearer $TOKEN"

CONTAINER="roostbot-pg-smoke-$$"
TMP_ROOT=${TMPDIR:-/tmp}
TMP_ROOT=${TMP_ROOT%/}
TMP_DIR=$(mktemp -d "$TMP_ROOT/roostbot-pg-smoke.XXXXXX")
DATA_DIR="$TMP_DIR/data"
LOG_DIR="$TMP_DIR/logs"
mkdir -p "$DATA_DIR" "$LOG_DIR"
SERVER_PID=""
KEEP_TMP=0

PASS=0
FAIL=0
WARN=0

color() { if [[ -t 1 ]]; then printf '\033[%sm%s\033[0m' "$1" "$2"; else printf '%s' "$2"; fi; }
pass() { PASS=$((PASS + 1)); printf '  %s %s\n' "$(color 32 PASS)" "$1"; }
fail() { FAIL=$((FAIL + 1)); printf '  %s %s\n' "$(color 31 FAIL)" "$1"; }
warn() { WARN=$((WARN + 1)); printf '  %s %s\n' "$(color 33 WARN)" "$1"; }
info() { printf '  %s %s\n' "$(color 36 INFO)" "$1"; }
section() { printf '\n%s\n' "$(color 1 "== $1")"; }

die() { printf '%s %s\n' "$(color 31 FATAL)" "$1" >&2; exit 2; }

cleanup() {
    local status=$?
    stop_server
    if docker inspect "$CONTAINER" >/dev/null 2>&1; then
        docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    fi
    if ((status != 0)) && [[ -s "$LOG_DIR/server.log" ]]; then
        printf '\n--- server.log 末尾 ---\n'
        tail -n 20 "$LOG_DIR/server.log" || true
    fi
    if ((KEEP_TMP)); then
        printf '\n临时目录保留: %s\n' "$TMP_DIR"
    else
        rm -rf "$TMP_DIR"
    fi
}
trap cleanup EXIT

need() { command -v "$1" >/dev/null 2>&1 || die "缺少命令：$1"; }
need docker
need cargo
need curl
need python3

# 宿主机端口是否已被占用（不依赖 nc：bash 的 /dev/tcp 在 macOS/Linux 都有）。
port_busy() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }

pick_port() {
    local port=$1 i
    for i in $(seq 0 9); do
        if ! port_busy "$port"; then printf '%s' "$port"; return 0; fi
        port=$((port + 1))
    done
    return 1
}

if [[ -z "$PG_PORT" ]]; then
    PG_PORT=$(pick_port 55432) || die "55432–55441 都被占用，无法起库"
else
    if port_busy "$PG_PORT"; then die "PG_PORT=$PG_PORT 已被占用"; fi
fi
if [[ -z "$API_PORT" ]]; then
    API_PORT=$(pick_port 18080) || die "18080–18089 都被占用，无法起服务"
else
    if port_busy "$API_PORT"; then die "API_PORT=$API_PORT 已被占用"; fi
fi

DATABASE_URL="postgres://${PG_USER}:${PG_PASSWORD}@127.0.0.1:${PG_PORT}/${PG_DB}"

# docker exec psql 的薄包装：只要值，不要表头。
sql() { docker exec "$CONTAINER" psql -U "$PG_USER" -d "$PG_DB" -tAq -v ON_ERROR_STOP=1 -c "$1"; }
# 允许失败的 SQL（用来验证约束真的会拒绝）。
sql_expect_error() { docker exec "$CONTAINER" psql -U "$PG_USER" -d "$PG_DB" -tAq -c "$1" 2>&1 || true; }
new_uuid() { python3 -c 'import uuid; print(uuid.uuid4())'; }

jget() { # jget <file> <dot.path>，数字段按数组下标处理
    python3 - "$1" "$2" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as fh:
    value = json.load(fh)
for part in sys.argv[2].split("."):
    value = value[int(part)] if part.isdigit() else value[part]
print(value)
PY
}

wait_ready() {
    local url="http://127.0.0.1:${API_PORT}/health/ready" i
    for i in $(seq 1 60); do
        if curl -sf --max-time 2 "$url" >"$TMP_DIR/ready.json" 2>/dev/null; then
            return 0
        fi
        sleep 0.5
    done
    return 1
}

start_server() { # start_server <logfile>
    local logfile=$1
    DATABASE_URL="$DATABASE_URL" \
        ROOSTBOT_ADDR="127.0.0.1:${API_PORT}" \
        ROOSTBOT_DATA_DIR="$DATA_DIR" \
        ROOSTBOT_SANDBOX_PROVIDER=none \
        ROOSTBOT_LOG=info \
        "$SERVER" >>"$logfile" 2>&1 &
    SERVER_PID=$!
    wait_ready
}

stop_server() {
    if [[ -n "${SERVER_PID:-}" ]]; then
        kill "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
        SERVER_PID=""
    fi
}

# ---------------------------------------------------------------- 0. 构建
section "0. 构建与起库"
cargo build -q -p roostbot-server || die "cargo build 失败"
TARGET_DIR=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
SERVER="$TARGET_DIR/debug/roostbot-server"
[[ -x "$SERVER" ]] || die "找不到服务端二进制：$SERVER"
"$SERVER" --dump-routes >/dev/null || die "--dump-routes 失败"
pass "roostbot-server 编译通过（--dump-routes）"

# 数据目录用 tmpfs：每次都是全新库，且不会留下 postgres 镜像声明的匿名 volume。
docker run -d --name "$CONTAINER" \
    --tmpfs /var/lib/postgresql/data:rw,size=512m \
    -e "POSTGRES_PASSWORD=${PG_PASSWORD}" -e "POSTGRES_USER=${PG_USER}" -e "POSTGRES_DB=${PG_DB}" \
    -p "127.0.0.1:${PG_PORT}:5432" "$PG_IMAGE" >/dev/null || die "docker run 失败"
# 不能只信 pg_isready：官方 entrypoint 会先起一个**临时** init 服务器（它也会
# 「ready to accept connections」），随即关闭再起正式实例。等正式实例起来再连，
# 否则会撞上 "the database system is shutting down"。
for _ in $(seq 1 30); do
    if docker logs "$CONTAINER" 2>&1 | awk '
        /PostgreSQL init process complete/ { initialized = 1 }
        initialized && /database system is ready to accept connections/ { ok = 1 }
        END { exit !ok }'; then
        break
    fi
    sleep 1
done
docker logs "$CONTAINER" 2>&1 | awk '
    /PostgreSQL init process complete/ { initialized = 1 }
    initialized && /database system is ready to accept connections/ { ok = 1 }
    END { exit !ok }' || die "postgres 30s 内未就绪"
PG_VERSION=$(sql "select version()")
pass "Postgres 已就绪：${PG_VERSION%%,*}（端口 ${PG_PORT}，容器 ${CONTAINER}）"

# ---------------------------------------------------------------- 1. 迁移
section "1. 迁移 0001–0007（由服务端启动触发）"
if start_server "$LOG_DIR/server.log"; then
    pass "服务端启动 + 迁移完成，/health/ready 可用"
else
    fail "服务端 30s 内未就绪（看 server.log）"
    exit 1
fi
if grep -q '"数据库就绪"' "$LOG_DIR/server.log"; then
    pass "日志出现「数据库就绪」"
else
    fail "日志没有「数据库就绪」"
fi

MIG_COUNT=$(sql "select count(*) from _sqlx_migrations where success")
MIG_VERSIONS=$(sql "select string_agg(version::text, ',' order by version) from _sqlx_migrations where success")
MIG_DETAIL=$(sql "select string_agg(version || '=' || description, ' | ' order by version) from _sqlx_migrations where success")
# 基线是 0001–0007；后续批次继续加（0008 approvals、0009 workspace fks…）。
# 这里只断言"基线七个都在、没有重复"，不假设总数——毕竟分支可能还没合。
MISSING=""
for v in 1 2 3 4 5 6 7; do
    if [[ ",$MIG_VERSIONS," != *",$v,"* ]]; then MISSING="$MISSING $v"; fi
done
if [[ -z "$MISSING" ]]; then
    pass "$MIG_COUNT 个迁移全部 apply（基线 1..7 齐全）：$MIG_DETAIL"
else
    fail "迁移清单缺少版本:${MISSING}（实际 count=$MIG_COUNT versions=${MIG_VERSIONS}）"
fi

TABLES=$(sql "select string_agg(tablename, ',' order by tablename) from pg_tables where schemaname='public' and tablename <> '_sqlx_migrations'")
# 基线表 + 后续批次（approvals/approval_rules）。用"必须都在"判定，
# 避免每加一张表就改一次脚本。
REQUIRED_TABLES="artifact_comments artifact_reads artifact_versions artifacts items jobs \
mcp_servers mcp_vault_secrets mcp_builtin_enabled runs threads user_api_keys user_preferences user_trading_permission \
users workspaces approvals approval_rules bots rooms room_members room_rounds dm_contacts \
dm_invites dm_messages dm_threads automations automation_executions automation_delivery_defaults \
market_cache skills share_links computers ssh_client_keys ssh_pairings command_jobs \
file_uploads file_grants chart_annotations workspace_events \
integration_accounts plugins page_plugins content_desk_state subagents \
portfolio_holdings watchlists watchlist_items thread_events thread_feedback thread_seen \
thread_wakeups thread_market_watch ptc_runs artifact_comment_messages artifact_comment_reads artifact_grants artifact_left_out mcp_tool_snapshots user_vault_secrets \
thread_inbox subagent_checkpoints"
# 唯一索引（含 9 个部分索引）：条件被改写会静默失效，逐条验。
for idx in runs_one_running_per_thread items_thread_seq workspaces_one_home_per_user             bots_name_per_user bots_one_chief_of_staff dm_contacts_pair dm_threads_pair             skills_user_scope_name skills_workspace_scope_name             mcp_servers_workspace_scope_name mcp_servers_user_scope_name             computers_kind_provider_ref computers_one_primary_per_user             share_links_one_per_thread approvals_one_pending_per_item             subagents_running_slot artifact_grants_by_target skills_user_scope_command skills_workspace_scope_command \
            thread_inbox_pending thread_inbox_claim_once thread_inbox_idempotency thread_inbox_steer_by_run \
            runs_retry_of_turn ; do
    if [[ -n "$(sql "select 1 from pg_indexes where schemaname='public' and indexname='${idx}'")" ]]; then
        pass "索引存在：$idx"
    else
        fail "索引缺失：$idx"
    fi
done

MISSING_TABLES=""
for t in $REQUIRED_TABLES; do
    if [[ ",$TABLES," != *",$t,"* ]]; then MISSING_TABLES="$MISSING_TABLES $t"; fi
done
if [[ -z "$MISSING_TABLES" ]]; then
    pass "业务表齐全（$(echo $REQUIRED_TABLES | wc -w | tr -d ' ') 张）"
else
    fail "缺少表：${MISSING_TABLES}（实际: ${TABLES}）"
    fail "表清单不符合预期：$TABLES"
fi

# 0033 删掉了死表 events：它从未接线（`RunRepo::append_event` 无调用方），
# run 内帧回放走进程内 `FrameBus`。这条断言挡住"迁移被回退"与"顺手重建"。
if [[ "$(sql "select to_regclass('events') is null")" == "t" ]]; then
    pass "events 表不存在（0033_drop_events 已删除；帧回放走 FrameBus）"
else
    fail "events 表仍然存在（0033_drop_events.sql 没生效，或被重新建表）"
fi

# 跨批次外键：逐条列出实际约束，别只信迁移文件里的注释。
section "1b. 跨批次外键"
fk_exists() { [[ "$(sql "select count(*) from pg_constraint where conname='$1' and contype='f'")" == "1" ]]; }
for fk in items_thread_id_fkey runs_thread_id_fkey artifacts_bound_thread_id_fkey mcp_servers_workspace_id_fkey; do
    if fk_exists "$fk"; then pass "外键存在：$fk"; else fail "外键缺失：$fk"; fi
done
if fk_exists "artifacts_workspace_id_fkey"; then
    pass "外键存在：artifacts_workspace_id_fkey"
else
    fail "外键缺失：artifacts.workspace_id → workspaces（0006 只存了裸 uuid）"
fi
if fk_exists "threads_workspace_id_fkey"; then
    pass "外键存在：threads_workspace_id_fkey"
else
    fail "外键缺失：threads.workspace_id → workspaces（0003 建列时 0004 还不存在）"
fi
if [[ "$(sql "select count(*) from pg_tables where schemaname='public' and tablename='approval_rules'")" == "0" ]]; then
    info "approval_rules 不在主干（0008 在 feat/batch3-approvals 分支），本次无法验证其 thread_id 外键"
fi

# issue #55：崩溃恢复依赖 `runs.heartbeat_at` 与部分索引（迁移 0046）。
if [[ "$(sql "select count(*) from information_schema.columns where table_name='runs' and column_name='heartbeat_at'")" == "1" ]]; then
    pass "runs.heartbeat_at 列存在（迁移 0046_run_heartbeat）"
else
    fail "runs 缺少 heartbeat_at 列（崩溃恢复没有租约可判）"
fi
if [[ -n "$(sql "select 1 from pg_indexes where schemaname='public' and indexname='runs_stale_running'")" ]]; then
    pass "索引存在：runs_stale_running（where status='running' 的清扫索引）"
else
    fail "索引缺失：runs_stale_running"
fi

# issue #198 / ADR 0031：评论锚点与投递（迁移 0050）。
# 三件都要验：锚点列在、投递状态的 check 约束在（三态之外写不进去）、队列索引在。
if [[ "$(sql "select count(*) from information_schema.columns where table_name='artifact_comments' and column_name='anchor'")" == "1" ]]; then
    pass "artifact_comments.anchor 列存在（迁移 0050_artifact_comment_anchor）"
else
    fail "artifact_comments 缺少 anchor 列（评论位置存不下来）"
fi
if [[ "$(sql "select count(*) from pg_constraint where conname='artifact_comments_delivery_check' and contype='c'")" == "1" ]]; then
    pass "约束存在：artifact_comments_delivery_check（只允许 note/queued/sent）"
else
    fail "artifact_comments 缺少 delivery 的 check 约束（投递状态可以写成任意值）"
fi
if [[ -n "$(sql "select 1 from pg_indexes where schemaname='public' and indexname='artifact_comments_queued'")" ]]; then
    pass "索引存在：artifact_comments_queued（下一次 send 取队列）"
else
    fail "索引缺失：artifact_comments_queued"
fi

# issue #239：creator 目的地要能记录"生成该制品的 agent 线程"（迁移 0090）。
if [[ "$(sql "select count(*) from information_schema.columns where table_name='artifacts' and column_name='origin_thread_id'")" == "1" ]]; then
    pass "artifacts.origin_thread_id 列存在（迁移 0090_artifact_origin_thread）"
else
    fail "artifacts 缺少 origin_thread_id 列（creator 目的地无从解析）"
fi
if [[ -n "$(sql "select 1 from pg_indexes where schemaname='public' and indexname='artifacts_by_origin_thread'")" ]]; then
    pass "索引存在：artifacts_by_origin_thread"
else
    fail "索引缺失：artifacts_by_origin_thread"
fi

# issue #122 / ADR 0023：retry 依赖 runs.retry_of_turn_id 的部分唯一索引。
if [[ "$(sql "select count(*) from information_schema.columns where table_name='runs' and column_name='retry_of_turn_id'")" == "1" ]]; then
    pass "runs.retry_of_turn_id 列存在（迁移 0048_run_retry）"
else
    fail "runs 缺少 retry_of_turn_id 列（retry 无法幂等）"
fi

# ---------------------------------------------------------------- 2. 只读接口
section "2. 端到端：health / workspaces / users / models"
if [[ "$(jget "$TMP_DIR/ready.json" status)" == "ready" && "$(jget "$TMP_DIR/ready.json" store)" == "postgres" ]]; then
    pass "/health/ready → $(cat "$TMP_DIR/ready.json")"
else
    fail "/health/ready 不是 postgres ready：$(cat "$TMP_DIR/ready.json")"
fi

WS_CODE=$(curl -s -o "$TMP_DIR/ws.json" -w '%{http_code}' -X POST "http://127.0.0.1:${API_PORT}/api/v1/workspaces" \
    -H "$AUTH" -H 'Content-Type: application/json' -d '{"name":"smoke"}')
WS_ID=$(jget "$TMP_DIR/ws.json" id 2>/dev/null || true)
if [[ "$WS_CODE" == "201" && -n "$WS_ID" && "$(jget "$TMP_DIR/ws.json" name)" == "smoke" ]]; then
    pass "POST /workspaces → ${WS_CODE}，id=${WS_ID}，root_path=$(jget "$TMP_DIR/ws.json" root_path)"
else
    fail "POST /workspaces → ${WS_CODE}：$(cat "$TMP_DIR/ws.json")"
fi

curl -s -o "$TMP_DIR/wslist.json" "http://127.0.0.1:${API_PORT}/api/v1/workspaces" -H "$AUTH"
if python3 - "$TMP_DIR/wslist.json" "$WS_ID" <<'PY'
import json, sys
items = json.load(open(sys.argv[1], encoding="utf-8"))["items"]
sys.exit(0 if any(item["id"] == sys.argv[2] for item in items) else 1)
PY
then pass "GET /workspaces 列表包含刚建的工作区"; else fail "GET /workspaces 列表里找不到 $WS_ID"; fi

curl -s -o "$TMP_DIR/me.json" "http://127.0.0.1:${API_PORT}/api/v1/users/me" -H "$AUTH"
if [[ "$(jget "$TMP_DIR/me.json" id)" == "user-${TOKEN}" ]]; then
    pass "GET /users/me → id=$(jget "$TMP_DIR/me.json" id)（0005 users 表已落库）"
else
    fail "GET /users/me 不符合预期：$(cat "$TMP_DIR/me.json")"
fi

curl -s -o "$TMP_DIR/models.json" "http://127.0.0.1:${API_PORT}/api/v1/models" -H "$AUTH"
if python3 - "$TMP_DIR/models.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
echo = next(m for m in data["catalog"] if m["key"] == "echo")
sys.exit(0 if data["default"] == "echo" and echo["available"] else 1)
PY
then pass "GET /models → default=echo，echo available=true（离线可跑）"; else fail "GET /models 不符合预期"; fi

HOME1=$(curl -s -X POST "http://127.0.0.1:${API_PORT}/api/v1/workspaces/home" -H "$AUTH" -H 'Content-Type: application/json' -d '{}')
HOME2=$(curl -s -X POST "http://127.0.0.1:${API_PORT}/api/v1/workspaces/home" -H "$AUTH" -H 'Content-Type: application/json' -d '{}')
if [[ "$(printf '%s' "$HOME1" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')" == \
      "$(printf '%s' "$HOME2" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')" ]]; then
    pass "POST /workspaces/home 两次 → 同一 id（workspaces_one_home_per_user 生效）"
else
    fail "POST /workspaces/home 两次返回了不同 id：$HOME1 / $HOME2"
fi

# ---------------------------------------------------------------- 3. 回合
section "3. 端到端：回合 / SSE / 历史 / runs 终态"
THREAD=$(new_uuid)
MSG_CODE=$(curl -s -o "$TMP_DIR/msg1.json" -D "$TMP_DIR/msg1.hdr" -w '%{http_code}' \
    -X POST "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}/messages" \
    -H "$AUTH" -H 'Content-Type: application/json' -d '{"message":"你好"}')
RUN1=$(jget "$TMP_DIR/msg1.json" run_id 2>/dev/null || true)
if [[ "$MSG_CODE" == "202" && -n "$RUN1" ]] && grep -qi "^content-location: /api/v1/runs/${RUN1}" "$TMP_DIR/msg1.hdr"; then
    pass "POST messages（第一轮）→ 202，run_id=${RUN1}，Content-Location 正确"
else
    fail "POST messages（第一轮）→ ${MSG_CODE}，body=$(cat "$TMP_DIR/msg1.json")"
fi

for _ in $(seq 1 40); do
    curl -s -o "$TMP_DIR/run1.json" "http://127.0.0.1:${API_PORT}/api/v1/runs/${RUN1}" -H "$AUTH"
    if [[ "$(jget "$TMP_DIR/run1.json" status 2>/dev/null || echo running)" == "completed" ]]; then break; fi
    sleep 0.25
done
if [[ "$(jget "$TMP_DIR/run1.json" status 2>/dev/null || echo '')" == "completed" ]]; then
    pass "runs 表终态：第一轮 status=completed（finished_at 非空）"
else
    fail "第一轮 run 没到 completed：$(cat "$TMP_DIR/run1.json" 2>/dev/null || echo '无响应')"
fi

# SSE 必须带 Bearer（契约把 events 也放在鉴权后面）。
curl -sN --max-time 8 "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}/events?run_id=${RUN1}" \
    -H "$AUTH" >"$TMP_DIR/sse.txt" 2>/dev/null || true
if grep -q '^event: turn_started' "$TMP_DIR/sse.txt" \
    && grep -q '^event: item_completed' "$TMP_DIR/sse.txt" \
    && grep -q '^event: turn_completed' "$TMP_DIR/sse.txt" \
    && grep -q "^id: run:${RUN1}#1" "$TMP_DIR/sse.txt"; then
    pass "SSE 回放帧完整：turn_started → item_completed → turn_completed（$(grep -c '^id: ' "$TMP_DIR/sse.txt") 帧）"
else
    fail "SSE 帧不完整（前 5 行：$(head -n 5 "$TMP_DIR/sse.txt" | tr '\n' ' ')）"
fi

MSG2_CODE=$(curl -s -o "$TMP_DIR/msg2.json" -w '%{http_code}' \
    -X POST "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}/messages" \
    -H "$AUTH" -H 'Content-Type: application/json' -d '{"message":"第二轮"}')
RUN2=$(jget "$TMP_DIR/msg2.json" run_id 2>/dev/null || true)
if [[ "$MSG2_CODE" == "202" && -n "$RUN2" ]]; then
    pass "POST messages（第二轮）→ 202，run_id=${RUN2}（线程已存在，复用）"
else
    fail "POST messages（第二轮）→ ${MSG2_CODE}：$(cat "$TMP_DIR/msg2.json")"
fi
for _ in $(seq 1 40); do
    curl -s -o "$TMP_DIR/run2.json" "http://127.0.0.1:${API_PORT}/api/v1/runs/${RUN2}" -H "$AUTH"
    if [[ "$(jget "$TMP_DIR/run2.json" status 2>/dev/null || echo running)" == "completed" ]]; then break; fi
    sleep 0.25
done

curl -s -o "$TMP_DIR/thread.json" "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}" -H "$AUTH"
if ITEM_REPORT=$(python3 - "$TMP_DIR/thread.json" <<'PY'
import json, sys

with open(sys.argv[1], encoding="utf-8") as fh:
    items = json.load(fh)["items"]
seqs = [item.get("seq") for item in items]
user = [i for i in items if i["type"] == "user_message"]
agent = [i for i in items if i["type"] == "agent_message"]
problems = []
if len(user) != 2:
    problems.append(f"user_message={len(user)}（期望 2，两轮各一条）")
if len(agent) != 2:
    problems.append(f"agent_message={len(agent)}（期望 2）")
if seqs and seqs != list(range(1, len(seqs) + 1)):
    problems.append(f"seq 不是从 1 开始且连续: {seqs}")
print(f"items={[(i['seq'], i['type']) for i in items]}" + ("" if not problems else "；" + "；".join(problems)))
sys.exit(1 if problems else 0)
PY
); then
    pass "GET /threads/{id} 两轮齐全、seq 从 1 连续：$ITEM_REPORT"
else
    fail "GET /threads/{id} 历史不完整：$ITEM_REPORT"
fi

# 条数**不写死**：除了「会话 system + 2 轮 user/agent」，每个回合还会追加一条
# `[System context update]` 时间戳（issue #188，同一分钟内的两轮会合并成一条）。
# 这里钉的是不变量：seq 从 1 连续无空洞 + 对话 item 恰好 4 条。
DB_ITEMS=$(sql "select count(*) || '/' || min(seq) || '/' || max(seq) from items where thread_id='${THREAD}'")
DB_CONV=$(sql "select count(*) from items where thread_id='${THREAD}' and kind <> 'system_message'")
DB_COUNT=${DB_ITEMS%%/*}
DB_REST=${DB_ITEMS#*/}
DB_MIN=${DB_REST%%/*}
DB_MAX=${DB_REST##*/}
if [[ "$DB_MIN" == "1" && "$DB_COUNT" == "$DB_MAX" && "$DB_CONV" == "4" ]]; then
    pass "items 表 seq 1..${DB_MAX} 无空洞；对话 item 4 条，其余是会话 system / 每回合时间戳"
else
    fail "items 表落库不符合预期（count/min/max = ${DB_ITEMS}，对话 item = ${DB_CONV}）"
fi

# 会话级头部只能一条：每回合的时间戳不能把 `skills_hash` 兜底比较带偏，
# 否则第二回合就会把整条稳定 system 再追加一次（issue #188）。
DB_HEADS=$(sql "select count(*) from items where thread_id='${THREAD}' and kind = 'system_message' and coalesce(payload->>'text','') not like '[System context update]%'")
if [[ "$DB_HEADS" == "1" ]]; then
    pass "会话级 system 只有一条，两轮都没有重复追加头部"
else
    fail "会话级 system 追加了 ${DB_HEADS} 条（应为 1）：兜底比较没有跳过每回合时间戳"
fi

THREAD_WS1=$(jget "$TMP_DIR/thread.json" thread.workspace_id)
curl -s -o "$TMP_DIR/thread2.json" "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}" -H "$AUTH"
THREAD_WS2=$(jget "$TMP_DIR/thread2.json" thread.workspace_id)
if [[ "$THREAD_WS1" == "$THREAD_WS2" ]]; then
    pass "thread.workspace_id 两次读取稳定：$THREAD_WS1"
else
    warn "thread.workspace_id 每次读取都变（$THREAD_WS1 → ${THREAD_WS2}）：列是 NULL，读侧用 WorkspaceId::now() 兜底"
fi
if [[ "$(sql "select count(*) from threads where id='${THREAD}' and workspace_id is null")" == "1" ]]; then
    warn "threads.workspace_id 落库为 NULL（POST /threads 接口还没做，ThreadRepo::upsert 不写该列）"
fi

# ---------------------------------------------------------------- 4. 并发 409
section "3b. 新模块落库：bots / automations / skills / share-links / market"
API="http://127.0.0.1:${API_PORT}/api/v1"

# bots：建一个 + 列表能查到（软删索引、user_id 归属）
BOT_CODE=$(curl -s -o "$TMP_DIR/bot.json" -w '%{http_code}' -X POST "$API/bots" \
    -H "$AUTH" -H 'Content-Type: application/json' \
    -d '{"name":"smoke-bot","role":"analyst","runtime":"native"}')
BOT_ID=$(jget "$TMP_DIR/bot.json" bot_id 2>/dev/null || true)
if [[ "$BOT_CODE" == "201" && -n "$BOT_ID" ]]; then
    pass "POST /bots → 201，id=$BOT_ID"
else
    fail "POST /bots → ${BOT_CODE}：$(cat "$TMP_DIR/bot.json")"
fi
curl -s -o "$TMP_DIR/bots.json" "$API/bots" -H "$AUTH"
if [[ -n "$(sql "select 1 from bots where name='smoke-bot' and deleted_at is null")" ]]; then
    pass "bots 表落库（deleted_at 为空）"
else
    fail "bots 表没有 smoke-bot 行"
fi

# #240 编辑审计：真实变化的 PATCH 只写一行 bot_versions（actor = 当前用户），
# 同值再 PATCH 不写。内存 store 的契约测试覆盖同一语义，这里验真库的写入路径。
PATCH_1=$(curl -s -o /dev/null -w '%{http_code}' -X PATCH "$API/bots/${BOT_ID}" \
    -H "$AUTH" -H 'Content-Type: application/json' -d '{"persona":"smoke-persona"}')
PATCH_2=$(curl -s -o /dev/null -w '%{http_code}' -X PATCH "$API/bots/${BOT_ID}" \
    -H "$AUTH" -H 'Content-Type: application/json' -d '{"persona":"smoke-persona"}')
VERSIONS=$(sql "select count(*) from bot_versions where bot_id='${BOT_ID}' and field='persona' and value=to_jsonb('smoke-persona'::text) and actor='user-${TOKEN}'")
if [[ "$PATCH_1" == "200" && "$PATCH_2" == "200" && "$VERSIONS" == "1" ]]; then
    pass "PATCH /bots 变化写一行 bot_versions（同值不重复写；两次均 200）"
else
    fail "PATCH /bots 审计口径不符（PATCH_1=${PATCH_1} PATCH_2=${PATCH_2} 期望 200/200；行数=${VERSIONS} 期望 1）"
fi

# automations：建一条 cron，next_run_at 必须被算出来
AUTO_CODE=$(curl -s -o "$TMP_DIR/auto.json" -w '%{http_code}' -X POST "$API/automations" \
    -H "$AUTH" -H 'Content-Type: application/json' \
    -d "{\"name\":\"nightly\",\"trigger_type\":\"cron\",\"cron_expression\":\"0 3 * * *\",\"timezone\":\"UTC\",\"instruction\":\"check\",\"thread_strategy\":\"continue\"}")
AUTO_ID=$(jget "$TMP_DIR/auto.json" automation_id 2>/dev/null || true)
NEXT_RUN=$(sql "select next_run_at from automations where id='${AUTO_ID:-00000000-0000-0000-0000-000000000000}'")
if [[ "$AUTO_CODE" == "201" && -n "$NEXT_RUN" ]]; then
    pass "POST /automations → 201，next_run_at=${NEXT_RUN}（cron 已算出下次时间）"
else
    fail "POST /automations → ${AUTO_CODE}：$(cat "$TMP_DIR/auto.json")"
fi

# skills：用户级技能落库（部分唯一索引 user+scope+name）
SKILL_CODE=$(curl -s -o "$TMP_DIR/skill.json" -w '%{http_code}' -X POST "$API/skills" \
    -H "$AUTH" -H 'Content-Type: application/json' \
    -d '{"name":"smoke-skill","content":"# smoke"}')
if [[ "$SKILL_CODE" == "201" ]] && [[ -n "$(sql "select 1 from skills where name='smoke-skill'")" ]]; then
    pass "POST /skills → 201 且落库"
else
    fail "POST /skills → ${SKILL_CODE}：$(cat "$TMP_DIR/skill.json")"
fi

# share-links：建分享 → 匿名可读 → 撤销后 404
HOME_ID=$(curl -s "$API/workspaces/home" -H "$AUTH" | python3 -c 'import json,sys;print(json.load(sys.stdin)["id"])')
LINK_CODE=$(curl -s -o "$TMP_DIR/link.json" -w '%{http_code}' -X POST "$API/workspaces/${HOME_ID}/share-links" \
    -H "$AUTH" -H 'Content-Type: application/json' -d "{\"thread_id\":\"${THREAD}\"}")
CODE=$(jget "$TMP_DIR/link.json" code 2>/dev/null || true)
PUB_CODE=$(curl -s -o /dev/null -w '%{http_code}' "$API/../public/shared/${CODE:-none}" 2>/dev/null || echo 000)
if [[ "$LINK_CODE" == "201" && -n "$(sql "select 1 from share_links where code='${CODE:-none}'")" ]]; then
    pass "POST /workspaces/{id}/share-links → 201，code=$CODE 落库"
else
    fail "POST share-links → ${LINK_CODE}：$(cat "$TMP_DIR/link.json")"
fi
PUB_CODE=$(curl -s -o "$TMP_DIR/pub.json" -w '%{http_code}' "$API/public/shared/${CODE:-none}")
if [[ "$PUB_CODE" == "200" ]]; then
    pass "匿名 GET /public/shared/{code} → 200（分享码可用）"
else
    fail "匿名访问分享 → ${PUB_CODE}：$(cat "$TMP_DIR/pub.json" 2>/dev/null)"
fi
curl -s -o /dev/null -X PATCH "$API/workspaces/${HOME_ID}/share-links/${CODE}" \
    -H "$AUTH" -H 'Content-Type: application/json' -d '{"revoked":true}'
REVOKED_CODE=$(curl -s -o /dev/null -w '%{http_code}' "$API/public/shared/${CODE}")
if [[ "$REVOKED_CODE" == "404" ]]; then
    pass "撤销分享后匿名访问 → 404（不是靠缓存过期）"
else
    fail "撤销后仍返回 $REVOKED_CODE"
fi

# market-data：原生源默认可用（多源链），状态里必须带 sources
MARKET_CODE=$(curl -s -o "$TMP_DIR/market.json" -w '%{http_code}' "$API/market-data/status")
if [[ "$MARKET_CODE" == "200" && "$(jget "$TMP_DIR/market.json" configured)" == "True" ]] \
    && python3 -c 'import json,sys; sys.exit(0 if len(json.load(open(sys.argv[1]))["sources"])>=1 else 1)' "$TMP_DIR/market.json"; then
    pass "GET /market-data/status → configured=true，sources=$(jget "$TMP_DIR/market.json" sources.0.source)"
else
    fail "GET /market-data/status → ${MARKET_CODE}：$(cat "$TMP_DIR/market.json")"
fi

section "4. 收件箱：同线程第二个回合（T9，不再 409）"
# 直接造一个 running 的 run = 第一轮还在跑；随后的 POST 进收件箱并 202。
HELD_RUN=$(new_uuid)
if sql "insert into runs (id, thread_id, status) values ('$HELD_RUN', '$THREAD', 'running')" >/dev/null; then
    STEER_CODE=$(curl -s -o "$TMP_DIR/steer.json" -w '%{http_code}' \
        -X POST "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}/messages" \
        -H "$AUTH" -H 'Content-Type: application/json' -d '{"message":"插话"}')
    STEER_ID=$(jget "$TMP_DIR/steer.json" inbox_id 2>/dev/null || true)
    STEER_DISP=$(jget "$TMP_DIR/steer.json" disposition 2>/dev/null || true)
    if [[ "$STEER_CODE" == "202" && "$STEER_DISP" == "steered" && -n "$STEER_ID" ]]; then
        pass "running 时 POST → 202 steered，inbox_id=$STEER_ID"
    else
        fail "running 时 POST → ${STEER_CODE}（期望 202 steered）：$(cat "$TMP_DIR/steer.json")"
    fi
    if [[ "$(sql "select count(*) from thread_inbox where id='${STEER_ID:-00000000-0000-0000-0000-000000000000}' and thread_id='${THREAD}' and kind='steer' and status='pending' and run_id='${HELD_RUN}'")" == "1" ]]; then
        pass "steer 落库（thread_inbox pending，绑定 run_id=${HELD_RUN}）"
    else
        fail "thread_inbox 没有绑定该 run 的 steer 行"
    fi

    # mode=queue：同一 running run，存着等下一个回合边界。
    QUEUE_CODE=$(curl -s -o "$TMP_DIR/queue.json" -w '%{http_code}' \
        -X POST "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}/messages" \
        -H "$AUTH" -H 'Content-Type: application/json' -d '{"message":"排队","mode":"queue"}')
    if [[ "$QUEUE_CODE" == "202" && "$(jget "$TMP_DIR/queue.json" disposition 2>/dev/null || true)" == "queued" ]]; then
        pass "mode=queue → 202 queued"
    else
        fail "mode=queue → ${QUEUE_CODE}：$(cat "$TMP_DIR/queue.json")"
    fi

    # 幂等：同一 Idempotency-Key 重放返回同一 inbox_id，不产生第二条。
    IDEM_A=$(curl -s -o "$TMP_DIR/idem-a.json" -w '%{http_code}' \
        -X POST "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}/messages" \
        -H "$AUTH" -H 'Content-Type: application/json' -H 'Idempotency-Key: smoke-key-1' \
        -d '{"message":"只来一次"}')
    IDEM_B=$(curl -s -o "$TMP_DIR/idem-b.json" -w '%{http_code}' \
        -X POST "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}/messages" \
        -H "$AUTH" -H 'Content-Type: application/json' -H 'Idempotency-Key: smoke-key-1' \
        -d '{"message":"只来一次"}')
    IDEM_A_ID=$(jget "$TMP_DIR/idem-a.json" inbox_id 2>/dev/null || true)
    IDEM_B_ID=$(jget "$TMP_DIR/idem-b.json" inbox_id 2>/dev/null || true)
    if [[ "$IDEM_A" == "202" && "$IDEM_B" == "202" && -n "$IDEM_A_ID" && "$IDEM_A_ID" == "$IDEM_B_ID" ]]; then
        pass "Idempotency-Key 重放 → 同一 inbox_id=$IDEM_A_ID"
    else
        fail "幂等重放 → $IDEM_A/${IDEM_B}（inbox_id=$IDEM_A_ID/${IDEM_B_ID}）"
    fi
    if [[ "$(sql "select count(*) from thread_inbox where thread_id='${THREAD}' and idempotency_key='smoke-key-1'")" == "1" ]]; then
        pass "幂等键在库里只有一行"
    else
        fail "幂等键落库行数不是 1"
    fi

    # GET /inbox：当前 3 条 pending（steer + queue + 幂等那条）。
    INBOX_CODE=$(curl -s -o "$TMP_DIR/inbox.json" -w '%{http_code}' \
        "$API/threads/${THREAD}/inbox" -H "$AUTH")
    INBOX_COUNT=$(python3 -c 'import json,sys;print(len(json.load(open(sys.argv[1]))["items"]))' "$TMP_DIR/inbox.json" 2>/dev/null || echo -1)
    if [[ "$INBOX_CODE" == "200" && "$INBOX_COUNT" == "3" ]]; then
        pass "GET /threads/{id}/inbox → 200，3 条 pending"
    else
        fail "GET inbox → $INBOX_CODE count=${INBOX_COUNT}：$(cat "$TMP_DIR/inbox.json" 2>/dev/null)"
    fi

    # 撤销一条 pending：DELETE 204，之后列表只剩 2 条。
    CANCEL_CODE=$(curl -s -o /dev/null -w '%{http_code}' -X DELETE \
        "$API/threads/${THREAD}/inbox/${IDEM_A_ID}" -H "$AUTH")
    if [[ "$CANCEL_CODE" == "204" ]]; then
        pass "DELETE /threads/{id}/inbox/{item} → 204"
    else
        fail "DELETE inbox item → $CANCEL_CODE"
    fi
    if [[ "$(sql "select count(*) from thread_inbox where id='${IDEM_A_ID}' and status='cancelled'")" == "1" ]]; then
        pass "撤销在库里落成 cancelled"
    else
        fail "撤销后 thread_inbox 状态不是 cancelled"
    fi

    # mode=interrupt：先写收件箱，再取消在飞 run（这里 run 是手工造的，取消登记
    # 不在进程里；202 与落库仍然必须成立）。
    INT_CODE=$(curl -s -o "$TMP_DIR/interrupt.json" -w '%{http_code}' \
        -X POST "${API}/threads/${THREAD}/messages" \
        -H "$AUTH" -H 'Content-Type: application/json' -d '{"message":"别算了","mode":"interrupt"}')
    if [[ "$INT_CODE" == "202" && "$(jget "$TMP_DIR/interrupt.json" disposition 2>/dev/null || true)" == "interrupted" ]]; then
        pass "mode=interrupt → 202 interrupted"
    else
        fail "mode=interrupt → ${INT_CODE}：$(cat "$TMP_DIR/interrupt.json" 2>/dev/null)"
    fi
    if [[ "$(sql "select count(*) from thread_inbox where thread_id='${THREAD}' and status='pending'")" == "3" ]]; then
        pass "收件箱 pending=3（steer + queue + interrupt）"
    else
        fail "收件箱 pending 数不是 3"
    fi

    sql "delete from thread_inbox where thread_id='$THREAD'" >/dev/null
    sql "delete from runs where id='$HELD_RUN'" >/dev/null
else
    fail "无法造 running run（${HELD_RUN}），跳过收件箱检查"
fi

# 契约级：部分唯一索引本身必须在库里生效（应用层吞掉是另一回事）。
HOLD2=$(new_uuid)
sql "insert into runs (id, thread_id, status) values ('$HOLD2', '$THREAD', 'running')" >/dev/null
DUP_ERR=$(sql_expect_error "insert into runs (id, thread_id, status) values ('$(new_uuid)', '$THREAD', 'running')")
if grep -q 'runs_one_running_per_thread' <<<"$DUP_ERR"; then
    pass "数据库层 runs_one_running_per_thread 拒绝第二个 running（23505）"
else
    fail "部分唯一索引没拦住第二个 running：$DUP_ERR"
fi
sql "delete from runs where id='$HOLD2'" >/dev/null

# ---------------------------------------------------------------- 5. 崩溃恢复
section "4c. runs 崩溃恢复（issue #55）：造过期 running 行"
# 两条行，重启后由启动清扫判定：
#   - STALE_RUN：心跳是 2 小时前 → 必须收口成 failed/interrupted 并补一条历史 item；
#   - FRESH_RUN：心跳是现在 → **不能**误杀，线程仍忙（POST 只能进收件箱）。
# 线程 2 先正常跑一轮，这样它有一个可复用的 turn。
THREAD2=$(new_uuid)
MSG3_CODE=$(curl -s -o "$TMP_DIR/msg3.json" -w '%{http_code}' \
    -X POST "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD2}/messages" \
    -H "$AUTH" -H 'Content-Type: application/json' -d '{"message":"心跳新鲜"}')
RUN3=$(jget "$TMP_DIR/msg3.json" run_id 2>/dev/null || true)
if [[ "$MSG3_CODE" == "202" && -n "$RUN3" ]]; then
    pass "建第二个线程 → 202 run_id=${RUN3}（用于放一条心跳新鲜的 running 行）"
else
    fail "建第二个线程 → ${MSG3_CODE}：$(cat "$TMP_DIR/msg3.json" 2>/dev/null)"
fi
for _ in $(seq 1 40); do
    curl -s -o "$TMP_DIR/run3.json" "http://127.0.0.1:${API_PORT}/api/v1/runs/${RUN3}" -H "$AUTH"
    if [[ "$(jget "$TMP_DIR/run3.json" status 2>/dev/null || echo running)" == "completed" ]]; then break; fi
    sleep 0.25
done
TURN1=$(sql "select turn_id from runs where thread_id='$THREAD' and turn_id is not null order by started_at desc limit 1")
TURN2=$(sql "select turn_id from runs where thread_id='$THREAD2' and turn_id is not null order by started_at desc limit 1")
STALE_RUN=$(new_uuid)
FRESH_RUN=$(new_uuid)
if [[ -n "$TURN1" && -n "$TURN2" ]] \
    && sql "insert into runs (id, thread_id, turn_id, status, heartbeat_at) \
            values ('$STALE_RUN', '$THREAD', '$TURN1', 'running', now() - interval '2 hours')" >/dev/null \
    && sql "insert into runs (id, thread_id, turn_id, status, heartbeat_at) \
            values ('$FRESH_RUN', '$THREAD2', '$TURN2', 'running', now())" >/dev/null; then
    pass "造出过期（heartbeat_at=-2h）与新鲜（heartbeat_at=now）两条 running 行"
else
    fail "无法造 running 行（turn1=${TURN1:-无} turn2=${TURN2:-无}）"
fi

# 清扫跑之前（只有重启/定时任务会扫）：线程仍然被占着。T9 之后这个形状是
# 「202 steered 进没人消费的收件箱」而不是 409，两者都是"回合起不来"。
BUSY_CODE=$(curl -s -o "$TMP_DIR/busy.json" -w '%{http_code}' \
    -X POST "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}/messages" \
    -H "$AUTH" -H 'Content-Type: application/json' -d '{"message":"清扫前"}')
if [[ "$BUSY_CODE" == "202" && "$(jget "$TMP_DIR/busy.json" disposition 2>/dev/null || true)" == "steered" ]]; then
    pass "清扫前：running 行仍占着槽位（POST → 202 steered，收件箱没有消费者）"
else
    fail "清扫前的忙线程语义变了：${BUSY_CODE} $(cat "$TMP_DIR/busy.json" 2>/dev/null)"
fi
sql "delete from thread_inbox where thread_id='$THREAD'" >/dev/null

# ---------------------------------------------------------------- 5. 幂等
section "5. 迁移幂等：重启服务"
stop_server
sleep 0.5
if start_server "$LOG_DIR/server-2.log"; then
    IDEMP_COUNT=$(sql "select count(*) from _sqlx_migrations")
    IDEMP_VER=$(sql "select string_agg(version::text, ',' order by version) from _sqlx_migrations")
    if [[ "$IDEMP_COUNT" == "$MIG_COUNT" && "$IDEMP_VER" == "$MIG_VERSIONS" ]] \
        && grep -q '"数据库就绪"' "$LOG_DIR/server-2.log" \
        && ! grep -q '迁移失败' "$LOG_DIR/server-2.log"; then
        pass "重启后仍是 $MIG_COUNT 条迁移记录、没有重复 apply、没有「迁移失败」"
    else
        fail "重启后迁移状态异常：count=$IDEMP_COUNT versions=$IDEMP_VER"
    fi
else
    fail "重启后 30s 内未就绪（看 server-2.log）"
fi

# ---------------------------------------------------------------- 5b. 崩溃恢复验证
section "5b. 崩溃恢复：启动清扫收口过期行、放行线程"
STALE_STATE=$(sql "select status || '/' || coalesce(error, '') || '/' || (finished_at is not null)::text from runs where id='$STALE_RUN'")
if [[ "$STALE_STATE" == "failed/interrupted/true" ]]; then
    pass "过期 running 行被收口：status=failed，error=interrupted，finished_at 非空"
else
    fail "过期 running 行没有被收口（实际 ${STALE_STATE:-行不存在}）"
fi
STALE_ITEMS=$(sql "select count(*) || '/' || coalesce(min(kind), '') from items where thread_id='$THREAD' and run_id='$STALE_RUN'")
if [[ "$STALE_ITEMS" == "1/error" ]]; then
    pass "历史里补了且只补了一条 error item（线程历史自解释）"
else
    fail "清扫写的历史 item 不符合预期（count/kind = ${STALE_ITEMS}）：expected 1/error"
fi
if [[ "$(sql "select error from runs where id='$STALE_RUN'")" == "interrupted" ]]; then
    pass "runs.error=interrupted（与自动化执行的 failure_reason 同口径）"
else
    fail "runs.error 不是 interrupted"
fi

# 清扫之后同一线程必须能真的开新回合：202 + run_id（而不是进收件箱）。
NEW_CODE=$(curl -s -o "$TMP_DIR/after-reap.json" -w '%{http_code}' \
    -X POST "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}/messages" \
    -H "$AUTH" -H 'Content-Type: application/json' -d '{"message":"清扫之后重试"}')
NEW_RUN=$(jget "$TMP_DIR/after-reap.json" run_id 2>/dev/null || true)
if [[ "$NEW_CODE" == "202" && -n "$NEW_RUN" ]]; then
    pass "清扫后线程可再起回合：POST → 202 run_id=$NEW_RUN"
else
    fail "清扫后线程仍起不了回合：${NEW_CODE} $(cat "$TMP_DIR/after-reap.json" 2>/dev/null)"
fi

# 心跳新鲜的行不能被误杀：仍是 running，线程仍忙（POST 只能 steered）。
FRESH_STATE=$(sql "select status from runs where id='$FRESH_RUN'")
if [[ "$FRESH_STATE" == "running" ]]; then
    pass "心跳新鲜的 running 行没有被误杀（租约保护生效）"
else
    fail "心跳新鲜的 running 行被误杀了（实际 ${FRESH_STATE:-行不存在}）"
fi
FRESH_CODE=$(curl -s -o "$TMP_DIR/fresh-busy.json" -w '%{http_code}' \
    -X POST "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD2}/messages" \
    -H "$AUTH" -H 'Content-Type: application/json' -d '{"message":"线程仍忙"}')
if [[ "$FRESH_CODE" == "202" && "$(jget "$TMP_DIR/fresh-busy.json" disposition 2>/dev/null || true)" == "steered" ]]; then
    pass "未过租约的线程仍忙：POST → 202 steered（没有误开第二个 run）"
else
    fail "未过租约的线程被放行了：${FRESH_CODE} $(cat "$TMP_DIR/fresh-busy.json" 2>/dev/null)"
fi

# 清掉手工造的行，避免污染后续（收件箱同理）。
sql "delete from thread_inbox where thread_id in ('$THREAD', '$THREAD2')" >/dev/null
sql "delete from runs where id='$FRESH_RUN'" >/dev/null

# ------------------------------------------------ 8. 评论锚点与排队投递（#198）
# 这两段 SQL（队列读取 / 原子领取）只在真实 PG 上才被执行：内存实现走的是另一套
# 过滤逻辑，所以契约测试覆盖不到它们。这里各走一遍 HTTP 面。
section "5c. 评论锚点与排队投递（issue #198）"
ART=$(new_uuid)
if sql "insert into artifacts (id, workspace_id, path, name) values ('$ART', '$WS_ID', 'reports/anchor.md', 'anchor.md')" >/dev/null; then
    pass "造一条制品行（${ART}）"
else
    fail "无法造制品行（锚点/队列的 e2e 无法继续）"
fi

ANCHOR='{"kind":"block","lines":"7","label":"需求","quote":"光模块需求翻倍"}'
C_CODE=$(curl -s -o "$TMP_DIR/comment.json" -w '%{http_code}'     -X POST "http://127.0.0.1:${API_PORT}/api/v1/artifacts/${ART}/comments"     -H "$AUTH" -H 'Content-Type: application/json'     -d "{\"body\":\"这一行改成 2027\",\"anchor\":${ANCHOR},\"delivery\":\"queued\",\"thread_id\":\"${THREAD}\"}")
CID=$(jget "$TMP_DIR/comment.json" id 2>/dev/null || true)
if [[ "$C_CODE" == "201" && -n "$CID" ]] \
    && [[ "$(jget "$TMP_DIR/comment.json" anchor.lines 2>/dev/null || true)" == "7" ]] \
    && [[ "$(jget "$TMP_DIR/comment.json" delivery 2>/dev/null || true)" == "queued" ]]; then
    pass "POST 评论（anchor=block/7 + queued）→ 201，锚点原样回，投递=queued"
else
    fail "POST 评论失败：${C_CODE} $(cat "$TMP_DIR/comment.json" 2>/dev/null)"
fi

BAD_CODE=$(curl -s -o "$TMP_DIR/comment-bad.json" -w '%{http_code}'     -X POST "http://127.0.0.1:${API_PORT}/api/v1/artifacts/${ART}/comments"     -H "$AUTH" -H 'Content-Type: application/json'     -d '{"body":"坏的锚点","anchor":{"kind":"cells","ranges":[]}}')
if [[ "$BAD_CODE" == "400" ]] \
    && [[ "$(jget "$TMP_DIR/comment-bad.json" detail.code 2>/dev/null || true)" == "invalid_anchor" ]]; then
    pass "非法锚点（cells 空 ranges）→ 400 invalid_anchor"
else
    fail "非法锚点没有被拒：${BAD_CODE} $(cat "$TMP_DIR/comment-bad.json" 2>/dev/null)"
fi

# 队列读取：`ArtifactRepo::queued_comments` 的 join / 口径在真实 PG 上过一遍。
Q_CODE=$(curl -s -o "$TMP_DIR/queued.json" -w '%{http_code}'     "http://127.0.0.1:${API_PORT}/api/v1/artifacts/threads/${THREAD}/queued-comments" -H "$AUTH")
if [[ "$Q_CODE" == "200" ]] \
    && [[ "$(jget "$TMP_DIR/queued.json" comments.0.id 2>/dev/null || true)" == "$CID" ]] \
    && [[ "$(jget "$TMP_DIR/queued.json" comments.0.anchor.kind 2>/dev/null || true)" == "block" ]]; then
    pass "GET queued-comments → 200，排队的那条带锚点"
else
    fail "GET queued-comments 不符合预期：${Q_CODE} $(cat "$TMP_DIR/queued.json" 2>/dev/null)"
fi

# 原子领取：起一个回合（provider 之后可能失败，但领取发生在起跑时）。
CLAIM_CODE=$(curl -s -o "$TMP_DIR/claim-msg.json" -w '%{http_code}'     -X POST "http://127.0.0.1:${API_PORT}/api/v1/threads/${THREAD}/messages"     -H "$AUTH" -H 'Content-Type: application/json' -d '{"message":"按评论改"}')
CLAIMED=""
for _ in $(seq 1 40); do
    CLAIMED=$(sql "select delivery || '/' || (select count(*) from artifact_comment_reads where comment_id='$CID') from artifact_comments where id='$CID'")
    if [[ "$CLAIMED" == sent/* ]]; then break; fi
    sleep 0.25
done
if [[ "$CLAIM_CODE" == "202" && "$CLAIMED" == "sent/1" ]]; then
    pass "下一次 send 领走排队评论：delivery=sent、已读标记已写"
else
    fail "排队评论没有被领取：POST=${CLAIM_CODE} 行=${CLAIMED:-不存在}"
fi
Q2_CODE=$(curl -s -o "$TMP_DIR/queued2.json" -w '%{http_code}'     "http://127.0.0.1:${API_PORT}/api/v1/artifacts/threads/${THREAD}/queued-comments" -H "$AUTH")
if [[ "$Q2_CODE" == "200" ]] && [[ "$(python3 -c 'import json,sys;print(len(json.load(open(sys.argv[1]))["comments"]))' "$TMP_DIR/queued2.json" 2>/dev/null || true)" == "0" ]]; then
    pass "送过的评论不再出现在队列里"
else
    fail "送过的评论还在队列里：${Q2_CODE} $(cat "$TMP_DIR/queued2.json" 2>/dev/null)"
fi

# 清掉这一节造的行（制品删了评论跟着级联）。
sql "delete from artifacts where id='$ART'" >/dev/null

# ---------------------------------------------------------------- 6. 结论
section "结论"
printf '  PASS=%d  FAIL=%d  WARN=%d\n' "$PASS" "$FAIL" "$WARN"
printf '  库端口=%s  API 端口=%s  容器=%s（已清理）\n' "$PG_PORT" "$API_PORT" "$CONTAINER"
if ((FAIL > 0)); then
    printf '\n%s\n' "$(color 31 '冒烟失败：上面的 FAIL 就是当前主干的真实缺陷，详见 docs/design/pg-smoke.md')"
    exit 1
fi
printf '\n%s\n' "$(color 32 '冒烟通过')"
