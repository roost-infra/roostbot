# roostbot-sandbox 镜像（issue #96 / #184）

`deploy/sandbox/Dockerfile` 是 PTC（`execute_code`）、桌面接管（#94）、浏览器
（#84）和交付技能（#184）共用的沙箱镜像。Docker provider 与 Daytona snapshot
使用同一份定义。

## 内容

| 层 | 内容 |
|---|---|
| Python | 3.12 venv（`/opt/roostbot/venv`）+ pandas / numpy / scipy / scikit-learn / matplotlib / plotly / yfinance / openpyxl / python-docx / pypdf / bs4 / lxml |
| Python 办公库 | python-pptx 1.0.2（就地改 deck、盘点形状图表）、reportlab 4.2.5（从零画 PDF/表单）、pdfplumber 0.11.4（抽文本与表格）、ironcalc 0.9.1（xlsx 首选重算引擎）、Pillow（读渲染出的图） |
| Python Web | fastapi 0.115.6 + uvicorn\[standard\] 0.34.0（interactive-dashboard 的 FastAPI tier：直接在沙箱里跑 8050，由 `get_preview_url` 暴露；受限出网档位不能临时 `pip install`）；requests 2.32.3 / httpx 0.28.1 |
| Office | LibreOffice 24.2 headless（writer/calc/impress/draw，不含 base/math）：`soffice --headless --convert-to pdf` 把 docx/xlsx/pptx 转 PDF，再用 poppler `pdftoppm` 渲成 PNG 复核版式；也是 xlsx 重算的回退引擎 |
| 字体 | DejaVu / Noto CJK / Liberation（Arial、Times、Courier 的度量替身）/ Carlito+Caladea（Calibri、Cambria 替身）/ WQY 正黑（reportlab 可嵌入的 CJK 轮廓字体） |
| 浏览器 | Playwright 1.64 + Chromium；Chrome 策略屏蔽云 metadata 与本机 agent 端口，禁用 WebRTC 非代理 UDP |
| 桌面 | Xvfb / xfce4 / x11vnc / noVNC / websockify / scrot |
| Node | Node 24 + npm/npx（从官方 `node:24` 镜像复制，不跑 `curl \| bash`） |
| Node 办公库 | 全局 `pptxgenjs@4.0.1`（pptx 技能的造 deck 路径）、`docx@9.16.2`（docx 技能造 Word）；`NODE_PATH=/usr/local/lib/node_modules` 让写到工作区的脚本也找得到它们 |
| 其它 | uv/uvx、poppler-utils（pdftoppm/pdfinfo）、pandoc、qpdf |
| 用户 | `workspace`（非 root），`WORKDIR=/home/workspace` |

**不装**：docker engine（issue #96 的非目标；需要时再加层）。

> 关于 LibreOffice：#96 当初把它列为非目标，理由是骨架阶段没有用到。交付技能
> （`assets/skills/{pptx,docx,xlsx,pdf}`）把「渲染成图再看一眼」当作验收步骤，
> `render.py` 走 `soffice --headless --convert-to pdf` + `pdftoppm`，
> `xlsx/scripts/recalc.py` 在 ironcalc 算不动时也回退到 headless soffice，因此
> #184 起改为**装**。装的是按组件拆开的 `libreoffice-{core,common,writer,calc,
> impress,draw}`，不是 `libreoffice` 元包——元包会额外拖进 base/math 与 Java 依赖。

## 本地构建 / 冒烟

```bash
docker buildx build --platform linux/amd64 -t roostbot-sandbox:dev deploy/sandbox
docker run --rm roostbot-sandbox:dev /usr/local/bin/roostbot-sandbox-smoke
```

冒烟脚本检查：默认用户/工作目录、Python 数据栈 import、Node 24、uv/uvx、
x11vnc/noVNC/websockify、Playwright Chromium 真起并截一张 PNG，以及
（#184）办公文档工具链：

- `python -c` 导入 python-pptx / reportlab / pdfplumber / ironcalc / Pillow，并打印版本；
- pdf 技能 SKILL.md 里写死的字体路径（DejaVu、Liberation、WQY 正黑）真实存在；
- `node` 真造一个 `.pptx`（pptxgenjs）和一个 `.docx`（docx），断言是 OOXML(zip)；
- python-docx 造 docx → `soffice --headless --convert-to pdf` → `pdfinfo` 读页数 →
  `pdftoppm` 出 PNG，断言 PDF 头与 PNG 头；
- ironcalc 真算 `=1+2` 与 `=SUM(A1,39)`，断言格式化结果是 `3` 和 `42`；
- （#184 之二）真起一个 uvicorn 服务在 `127.0.0.1:8050` 上，`curl /healthz`
  通了才算过——interactive-dashboard 的 FastAPI tier 靠这一条，光 import 不算数。

## CI 发布

`.github/workflows/sandbox-image.yml`：

- PR：构建 `linux/amd64`、打印镜像体积、跑镜像内冒烟（不 push）。
- main / 手动：push `ghcr.io/roost-infra/roostbot-sandbox:<sha>` 和 `:latest`，
  打印体积，然后对推上去的镜像再跑一次冒烟。

镜像体积只在这里量：开发机没有 docker daemon，本地量不了，CI 日志是唯一来源。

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

镜像大小与冷启动时间需要在 CI 构建后补到
`docs/design/sandbox-providers.md` 的「镜像与冷启动」一节（本机没有 docker
daemon，构建不了镜像，未填实测值）。`sandbox-image` job 的 "Image size" 步骤
会打印 `docker image inspect` 的字节数与 `docker images` 的可读值，照抄即可。

#184 的预估增量（按 packages.ubuntu.com 的 Installed Size 求和，未含 LibreOffice
额外拖入的 uno/ure 等共享库，故为下界）：

| 来源 | 未压缩增量 |
|---|---|
| LibreOffice 组件（core 144 MiB + common 46 MiB + writer 34 + calc 28 + impress 3 + draw 12 + uiconfig 24 + base-core 3） | ~300 MiB |
| 新字体（Liberation 4 + Carlito 2.6 + Caladea 0.3 + WQY 正黑 16） | ~23 MiB |
| Python 新库（python-pptx / reportlab / pdfplumber / ironcalc / Pillow / fastapi / uvicorn / requests / httpx 及其依赖） | ~65 MiB |
| Node 全局包（pptxgenjs ~5 MiB + docx ~20 MiB + 依赖） | ~30 MiB |

合计约 **+400 MiB 未压缩**（推送的压缩层小于此值）。构建时间主要花在 apt 装
LibreOffice 与 `playwright install --with-deps`，预计比上一版多 1–2 分钟。

**实测（CI，PR #227）**：整个镜像是 **1834 MiB**（未压缩，`docker image inspect`
= 1923565136 B），PR 构建 7 分 23 秒（含冒烟）。构建日志里 apt 那一层声明
"1785 MB of additional disk space"、venv 那层 72.4 MB——那是**安装体积**，
含临时文件与未去重的依赖，落到最终镜像里更小。v1（#96）当初没记录体积，
所以精确增量还需要在 v1 上跑一次同样的 job 才能给出。
