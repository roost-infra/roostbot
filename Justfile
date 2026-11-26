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

serve:
    cargo run -p roostbot-server

worker:
    cargo run -p roostbot-worker

ci: fmt lint test
    @echo "ci ok"
