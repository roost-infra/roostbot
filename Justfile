set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# 完整版：Postgres + Redis + server + worker + web（需要 .env 里的模型 key）。
# 宿主已占用 5432/8080 时：POSTGRES_HOST_PORT=15432 WEB_HOST_PORT=18080 just up
up:
    docker compose up -d --wait

# 只校验 compose 展开（端口变量、健康检查、build args）。
config:
    docker compose config

# 只起数据面（宿主原生 server/web 连它联调）。
up-data:
    docker compose up -d --wait postgres redis

# 只看日志：just logs [service]
logs service="":
    docker compose logs -f {{service}}

ps:
    docker compose ps

down:
    docker compose down

# 连数据卷一起删（下次从空库开始）。
reset:
    docker compose down -v

check:
    cargo c

fmt:
    cargo f

lint:
    cargo l

test:
    cargo t

# 需要数据库
test-db:
    cargo t -- --include-ignored

# 重新导出已实现路由并跑契约校验
contract:
    cargo run -q -p roostbot-server -- --dump-routes > contract/implemented-routes.json
    NODE_NO_WARNINGS=1 node scripts/check-contract.mjs

contract-check:
    NODE_NO_WARNINGS=1 node scripts/check-contract.mjs

# 离网回放三条关键链路（普通回合 / 工具调用 / 审批中断），不需要 API key。
replay:
    cargo test -p roostbot-providers --test transcript_replay

# 重新录制 contract/transcripts（引擎行为 fixture，不联网）。
record-transcripts:
    cargo test -p roostbot-providers --test transcript_replay regenerate_transcripts -- --ignored

serve:
    cargo run -p roostbot-server

worker:
    cargo run -p roostbot-worker

ci: fmt lint test
    @echo "ci ok"
