# Docker Compose 完整栈：实测与宿主端口

- 日期：2026-11-28
- 分支：`feat/compose-verify`（基于 `main` `d70f862`）
- 机器：macOS / Apple Silicon（arm64），宿主 8 GiB，Docker Desktop 29.9.3，
  Compose v5.7.1；Docker Linux VM **3.83 GiB / 8 CPU**
- 验证对象：`docker-compose.yml` + `deploy/Dockerfile.{server,web}` + nginx
- 结论：**完整栈能起**（postgres / redis / server / worker / web 五个容器全部 healthy）；
  迁移、`/health/ready`、`/api/v1/features`、echo 回合、SSE 回放都通过。
  首次构建在 3.8 GiB 的 Docker VM 里 **没有 OOM**，但宿主很吃紧，见 §2。

## 1. 起停与端口

```bash
cp .env.example .env      # 至少填 ROOSTBOT_DEEPSEEK_API_KEY；只验 echo 可以不填
docker compose up -d --wait
docker compose ps
docker compose logs -f server
docker compose down -v    # 连数据卷一起删
```

宿主端口全部可配，容器内端口固定：

| 变量 | 默认宿主端口 | 容器端口 | 用途 |
| --- | --- | --- | --- |
| `POSTGRES_HOST_PORT` | `5432` | `5432` | 宿主机访问 Postgres |
| `REDIS_HOST_PORT` | `16379` | `6379` | 宿主机访问 Redis（不占本机 6379） |
| `WEB_HOST_PORT` | `8080` | `80` | nginx：页面 + `/api/` 反代 |

本机已有 brew 的 Postgres/Redis/8080 时用：

```bash
POSTGRES_HOST_PORT=15432 WEB_HOST_PORT=18080 docker compose up -d --wait
```

只起数据面（宿主原生 server/web 连它联调）：

```bash
POSTGRES_HOST_PORT=15432 just up-data
```

`docker compose config` 会展开成 `127.0.0.1:15432->5432`、`127.0.0.1:16379->6379`、
`127.0.0.1:18080->80`；不设置变量时仍是 `5432 / 16379 / 8080`。

API 没有单独映射宿主端口，走 web 的 `/api/` 反代（`http://127.0.0.1:8080/api/v1/...`）；
探针在容器内执行：`docker compose exec server curl -fsS http://127.0.0.1:8000/health/ready`。

## 2. 首次构建：耗时与内存

实测（base image 已拉取、apt 层已缓存；`CARGO_BUILD_JOBS=2`、
`CARGO_PROFILE_RELEASE_LTO=thin`）：

| 镜像 | 耗时 | 大小 | 备注 |
| --- | --- | --- | --- |
| `roostbot-server` | **12m37s**（757s） | 234 MB | 编译 server + worker 两个二进制 |
| `roostbot-worker` | 缓存复用 | 234 MB | 与 server 同一 Dockerfile/构建参数，只重新导出 |
| `roostbot-web` | **5m17s**（317s） | 111 MB | pnpm 752 个包 + vite build |

base image：`rust:1.92-bookworm` 2.07 GB、`node:22-bookworm-slim` 349 MB、
`nginx:1.27-alpine` 77 MB；这台网络拉 rust 镜像约 4 分钟。
**从零（含拉 base image、apt、下载 crates/npm 包）到全栈可起约 20–25 分钟**；
依赖已有缓存时按 15–18 分钟算。README 里“5–10 分钟”在 8 GiB 机器上偏乐观。

内存实测：Docker VM 只有 **3.83 GiB**，`jobs=2 + thin LTO` 仍编译完成，未出现
OOM kill；宿主侧 swap 被其它进程占用较多（构建期间约 2.4–5.3 GiB），构建明显变慢。
**8 GiB 宿主机足够**，前提是给 Docker Desktop 至少 4 GiB；如果同时跑别的编译/IDE，
建议 `CARGO_BUILD_JOBS=1` 或 `CARGO_PROFILE_RELEASE_LTO=false` 换稳定。

构建参数（`.env` 可覆盖，compose 已透传）：

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `CARGO_BUILD_JOBS` | `2` | 8 GiB 机器避免把 Docker VM/宿主打爆 |
| `CARGO_PROFILE_RELEASE_LTO` | `thin` | 内存不够时设 `false`（更慢、产物略大） |
| `APT_MIRROR` | `deb.debian.org` | 国内网络被 403 时设 `mirrors.aliyun.com` |

## 3. 成功路径验证（本次实测）

`docker compose up -d --wait` 后五个服务全部 healthy。逐项：

### 3.1 健康与迁移

```text
GET /health          -> {"status":"ok","service":"roostbot","version":"0.1.0"}
GET /health/ready    -> {"status":"ready","store":"postgres"}
_sqlx_migrations     -> 45 行，version 1..45，success 全为 true
public 表数量         -> 72
docker compose restart server 后 -> 45 行不变，日志只有
  relation "_sqlx_migrations" already exists, skipping
```

迁移由 `apps/server` 启动时 `sqlx::migrate!` 自动执行，不需要手工跑 SQL。

### 3.2 features 与模型目录（经 nginx）

```bash
curl -fsS http://127.0.0.1:18080/api/v1/features   # 29 个 feature
curl -fsS http://127.0.0.1:18080/api/v1/models
```

`deploy/models.json` 现在带一个 **Echo (dev)**（`provider: local`），
没有 DeepSeek key 时 `echo.available=true`、`deepseek-chat.available=false`（诚实返回不可用）。
默认模型仍是 `deepseek-chat`，要免 key 验证就显式选 `echo`。

### 3.3 echo 回合

```bash
BASE=http://127.0.0.1:18080
WS=$(curl -fsS -X POST "$BASE/api/v1/workspaces" \
  -H 'content-type: application/json' -d '{"name":"compose-smoke"}' | jq -r .id)
TH=$(curl -fsS -X POST "$BASE/api/v1/threads" \
  -H 'content-type: application/json' \
  -d "{\"workspace_id\":\"$WS\",\"title\":\"compose echo smoke\"}" | jq -r .id)
curl -fsS -D /tmp/h -X POST "$BASE/api/v1/threads/$TH/messages" \
  -H 'content-type: application/json' -d '{"message":"你好 compose","model":"echo"}'
# 202 + content-location: /api/v1/runs/<run_id>
curl -fsS "$BASE/api/v1/runs/<run_id>"           # status: completed
curl -fsS "$BASE/api/v1/threads/$TH" | jq      # items 里出现「收到：你好 compose」
```

注意：`POST /threads` 的 `model` 字段当前不会落库（PG store 的 create 忽略 settings），
所以**首条消息要带 `"model":"echo"`**；不带时走默认 `deepseek-chat`，无 key 会在
准入阶段返回 `400 model_unavailable`（日志 `key_missing`）。

### 3.4 SSE（nginx 反代）

```bash
curl -N -sS "$BASE/api/v1/threads/$TH/events?run_id=<run_id>&after=0"
```

回放 5 帧：`turn_started` / `item_started` / `item_delta` / `item_completed` /
`turn_completed`；响应头有 `Content-Type: text/event-stream`、`cache-control: no-cache`、
`X-Accel-Buffering: no`，nginx 没有把流缓冲到结束。

### 3.5 worker

worker 正常启动并处理 `command_job_watch` / `automation_sweep` 等任务。
但 `wakeup_sweep` 在本机 PG 上每 5 秒报一次**既有**错误（与 compose 无关）：

```text
唤醒到期认领失败: ... column reference "id" is ambiguous
```

它只影响定时唤醒，不影响 server 健康与普通 echo 回合；本 PR 未改应用层 SQL，
留作单独修复。

## 4. 失败模式与替代路径

| 现象 | 原因 | 处理 |
| --- | --- | --- |
| `load metadata ... DeadlineExceeded` / 拉镜像超时 | Docker Hub 在部分网络不可达 | 先 `docker pull rust:1.92-bookworm` / `debian:bookworm-slim` 预热，再 build；或重试 |
| `apt-get ... 403 Forbidden` / TLS handshake 失败 | Docker Desktop 代理拦截 `deb.debian.org` | `APT_MIRROR=mirrors.aliyun.com docker compose build`（`.env` 里也可设） |
| `couldn't read crates/.../assets/mcp/mcp_client.py` | 构建上下文漏了 `assets/` | 已在 `deploy/Dockerfile.server` 加 `COPY assets ./assets` |
| `pnpm install` 某个 tarball 超时 | npm registry 抖动 | pnpm 自动重试；反复失败时改 npm 镜像后重跑 |
| build 被 OOM kill | 宿主/Docker VM 内存不足 | `CARGO_BUILD_JOBS=1`、`CARGO_PROFILE_RELEASE_LTO=false`；或先在本机构建再走 prebuilt（未实现） |
| 端口已被占用 | brew Postgres/Redis 或别的 demo | `POSTGRES_HOST_PORT=15432 WEB_HOST_PORT=18080`，Redis 默认已避开 6379 |
| 无模型 key | 默认 `deepseek-chat` 不可用 | 显式用 `echo`；或 `.env` 填 `ROOSTBOT_DEEPSEEK_API_KEY` |

构建失败时先看 `docker compose build --progress=plain server` 的完整输出；
`docker compose config` 只校验展开，不替代 build/run。

## 5. 清理

```bash
docker compose down -v
```

本次实测结束后已执行；容器、网络、`pgdata` / `roostbot-data` 卷均删除。
