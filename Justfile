set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# 完整版：Postgres + Redis + server + worker + web（需要 .env 里的模型 key）。
up:
    docker compose up -d --wait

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

serve:
    cargo run -p roostbot-server

worker:
    cargo run -p roostbot-worker

ci: fmt lint test
    @echo "ci ok"
