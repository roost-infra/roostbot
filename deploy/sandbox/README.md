# roostbot-sandbox 镜像（issue #96）

`deploy/sandbox/Dockerfile` 是 PTC（`execute_code`）、桌面接管（#94）和浏览器
（#84）共用的沙箱镜像。Docker provider 与 Daytona snapshot 使用同一份定义。

## 内容

| 层 | 内容 |
|---|---|
| Python | 3.12 venv（`/opt/roostbot/venv`）+ pandas / numpy / scipy / scikit-learn / matplotlib / plotly / yfinance / openpyxl / python-docx / pypdf / bs4 / lxml |
| 浏览器 | Playwright 1.64 + Chromium；Chrome 策略屏蔽云 metadata 与本机 agent 端口，禁用 WebRTC 非代理 UDP |
| 桌面 | Xvfb / xfce4 / x11vnc / noVNC / websockify / scrot |
| Node | Node 24 + npm/npx（从官方 `node:24` 镜像复制，不跑 `curl \| bash`） |
| 其它 | uv/uvx、poppler-utils、pandoc、qpdf |
| 用户 | `workspace`（uid 1000），`WORKDIR=/home/workspace` |

**不装**：docker engine、libreoffice（issue #96 的非目标；需要时再加层）。

## 本地构建 / 冒烟

```bash
docker buildx build --platform linux/amd64 -t roostbot-sandbox:dev deploy/sandbox
docker run --rm roostbot-sandbox:dev /usr/local/bin/roostbot-sandbox-smoke
```

冒烟脚本检查：默认用户/工作目录、Python 数据栈 import、Node 24、uv/uvx、
x11vnc/noVNC/websockify、Playwright Chromium 真起并截一张 PNG。

## CI 发布

`.github/workflows/sandbox-image.yml`：

- PR：构建 `linux/amd64` 并跑镜像内冒烟（不 push）。
- main / 手动：push `ghcr.io/roost-infra/roostbot-sandbox:<sha>` 和 `:latest`，
  然后对推上去的镜像再跑一次冒烟。

arm64 不在 CI 里做（QEMU 慢）；需要时手动
`docker buildx build --platform linux/arm64 ...`。

## Docker provider 挂载点

镜像的工作区在 `/home/workspace`，而旧镜像约定是 `/workspace`。用
`ROOSTBOT_DOCKER_WORKSPACE_MOUNT` 覆盖（默认仍是 `/workspace`，兼容既有部署）：

```bash
ROOSTBOT_DOCKER_WORKSPACE_MOUNT=/home/workspace \
ROOSTBOT_SANDBOX_PROVIDER=docker \
ROOSTBOT_DOCKER_IMAGE=ghcr.io/roost-infra/roostbot-sandbox:<sha> \
  cargo run -p roostbot-server
```

## Daytona snapshot

镜像 push 之后，用 `deploy/sandbox/daytona-snapshot.sh` 创建快照并等 active：

```bash
DAYTONA_API_KEY=... \
ROOSTBOT_DAYTONA_BASE_URL=https://app.daytona.io/api \
IMAGE=ghcr.io/roost-infra/roostbot-sandbox:<sha> \
  deploy/sandbox/daytona-snapshot.sh
# 输出 snapshot 名，例如 roostbot-sandbox-1a2b3c4d5e6f
```

然后：

```bash
ROOSTBOT_DAYTONA_SNAPSHOT=roostbot-sandbox-1a2b3c4d5e6f
```

> 说明：脚本按 issue #96 描述的 REST 形状（`POST /snapshots` + 轮询
> `GET /snapshots/{name}`）编写，**未用真实 Daytona 账号验证**（本机/CI 没有
> 凭据）。首次在有账号的环境里跑时，如端点/字段名不同，以此脚本为唯一改动点。
> tier 资源与按 hash 命名在 `roostbot-sandbox` 的 `snapshot` 模块里（#97）。

## 记录

镜像大小与冷启动时间需要在第一次 CI 构建后补到
`docs/design/sandbox-providers.md` 的「镜像与冷启动」一节（本 PR 无法在本机构建
镜像，未填实测值）。
