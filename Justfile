set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

up:
    docker compose up -d --wait

down:
    docker compose down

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
