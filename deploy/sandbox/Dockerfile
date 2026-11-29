# syntax=docker/dockerfile:1.7
# roostbot-sandbox：PTC / 桌面 / 浏览器共用的沙箱镜像（issue #96）。
#
# 设计取舍：
# - 自建 recipe（v1），不派生公共镜像；配方与版本钉死在这里，CI 构建可复现。
# - 桌面（xvfb/xfce4/x11vnc/novnc）一次装齐，供 #94 的接管使用。
# - Playwright 与 Chromium 同镜像安装，供 #84 的浏览器工具使用。
# - 办公文档工具链（#184）：LibreOffice headless + Node 的 pptxgenjs/docx +
#   Python 的 python-pptx/reportlab/pdfplumber/ironcalc。交付技能要用
#   `soffice --headless --convert-to pdf` 把产物渲染成图再复核版式，#96 当初把它
#   列为非目标的理由（用不上）已不成立。
# - 不装 docker engine（issue #96 的非目标；需要时再加层）。
#
# 构建（amd64，Daytona 必需）：
#   docker buildx build --platform linux/amd64 -t roostbot-sandbox:dev deploy/sandbox
# 冒烟：
#   docker run --rm roostbot-sandbox:dev /usr/local/bin/roostbot-sandbox-smoke

# Node 24 从官方镜像复制二进制，避免 curl | bash 的供应链面。
FROM node:24-bookworm-slim AS node

FROM ubuntu:24.04

ARG DEBIAN_FRONTEND=noninteractive
ENV LANG=C.UTF-8 \
    LC_ALL=C.UTF-8 \
    TZ=UTC \
    PLAYWRIGHT_BROWSERS_PATH=/ms-playwright \
    VIRTUAL_ENV=/opt/roostbot/venv \
    PATH=/opt/roostbot/venv/bin:$PATH

# 基础工具 + 数据栈的系统依赖 + 桌面栈 + 文档工具 + 办公文档工具链。
# - LibreOffice 按组件拆开装：交付技能的 render.py 只用
#   `soffice --headless --convert-to pdf` 的 writer/calc/impress/draw 四个过滤器，
#   装 `libreoffice` 元包会多带 base/math/Java 依赖（>200MB）而无用武之地。
# - 字体：DejaVu（已有）+ Noto CJK（已有）之外，Liberation 是 Arial/Times/Courier 的
#   度量兼容替身（pdf 技能直接引用 /usr/share/fonts/truetype/liberation 的路径），
#   Carlito/Caladea 是 Calibri/Cambria 的替身——Word 文档默认字体就是这两个，
#   缺了它们 soffice 会用错字宽，渲染出来的 PDF 分页与原件不符，而「渲染后查看」
#   正是这套技能的验收方式。WQY 正黑是 reportlab 唯一能嵌入的 CJK 轮廓字体
#   （Noto CJK 是 CFF 轮廓，reportlab 拒绝）。
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates curl git jq less nano unzip zip \
      python3 python3-dev python3-pip python3-venv \
      build-essential pkg-config \
      xvfb xfce4 xfce4-terminal dbus-x11 x11vnc novnc websockify scrot \
      fonts-dejavu-core fonts-noto-cjk fonts-liberation \
      fonts-crosextra-carlito fonts-crosextra-caladea fonts-wqy-zenhei \
      poppler-utils pandoc qpdf \
      libreoffice-core libreoffice-common \
      libreoffice-writer libreoffice-calc libreoffice-impress libreoffice-draw \
      libnss3 libatk1.0-0t64 libatk-bridge2.0-0t64 libcups2t64 libdrm2 \
      libxkbcommon0 libxcomposite1 libxdamage1 libxfixes3 libxrandr2 \
      libgbm1 libasound2t64 libpango-1.0-0 libcairo2 \
 && rm -rf /var/lib/apt/lists/*

# Node 24 + npm/npx（插件 MCP 需要 npx 时用；版本与 node:24 一致）。
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
RUN ln -sf ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
 && ln -sf ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx \
 && node --version | grep -q '^v24\.'

# Node 办公文档库（#184）：pptx 技能的 pptxgenjs 造版式、docx 技能的 docx 造 Word。
# 全局装 + NODE_PATH：技能脚本是写到 /home/workspace 下再执行的，`require()` 会从
# 脚本所在目录逐级向上找 node_modules，并不搜全局目录（只有 `node -e` 会），
# 不设 NODE_PATH 就会出现「命令行能 require、脚本里不能」的假通过。
ENV NODE_PATH=/usr/local/lib/node_modules
RUN npm install -g --no-audit --no-fund pptxgenjs@4.0.1 docx@9.16.2 \
 && npm cache clean --force

# Python 数据栈 + 办公文档库 + Playwright + uv。全部钉版本，升级时同步 bump 并记录镜像大小。
# 办公文档库（#184）逐个对应交付技能：
#   python-pptx  → pptx/scripts 的 extract.py / check.py 就地改 deck、盘点形状与图表
#   reportlab    → pdf 技能从零画 PDF（含 AcroForm 表单），
#                  check-deck/render 之外所有「造 PDF」的路径都走它
#   pdfplumber   → pdf 技能的抽文本/表格（extract.py 默认引擎）
#   ironcalc     → xlsx/scripts/recalc.py 的首选引擎：亚秒级重算 365 个函数，
#                  失败才回退到 headless soffice（有 manylinux cp312 wheel，不编译）
#   Pillow       → 渲染后的图要量尺寸/裁切/拼图，check-*.py 也用它读像素
#   fastapi + uvicorn[standard] → interactive-dashboard 技能的 FastAPI tier：
#                  server/main.py + start.sh 直接在沙箱里跑在 8050 端口，
#                  再经 get_preview_url 暴露；npm install 走不通的档位靠它
#   requests + httpx → 技能里写死可用（HTTP 拿数据/探活）；requests 本已是
#                  yfinance 的传递依赖，这里显式钉版本，避免随风飘
RUN python3 -m venv "$VIRTUAL_ENV" \
 && "$VIRTUAL_ENV/bin/pip" install --no-cache-dir --upgrade pip==24.3.1 \
 && "$VIRTUAL_ENV/bin/pip" install --no-cache-dir \
      pandas==2.2.3 numpy==2.1.3 scipy==1.14.1 scikit-learn==1.5.2 \
      matplotlib==3.9.2 plotly==5.24.1 openpyxl==3.1.5 python-docx==1.1.2 \
      pypdf==5.1.0 beautifulsoup4==4.12.3 lxml==5.3.0 yfinance==0.2.50 \
      python-pptx==1.0.2 reportlab==4.2.5 pdfplumber==0.11.4 \
      ironcalc==0.9.1 pillow==10.4.0 \
      fastapi==0.115.6 "uvicorn[standard]==0.34.0" \
      requests==2.32.3 httpx==0.28.1 \
      playwright==1.64.0 uv==0.5.11 \
 && "$VIRTUAL_ENV/bin/playwright" install --with-deps chromium \
 && rm -rf /var/lib/apt/lists/* /tmp/* \
 && chmod -R a+rX /ms-playwright

# Chromium/Chrome 企业策略：禁止访问云 metadata 与本机 agent 端口，禁用 WebRTC
# 非代理 UDP（与 dsalpha 的 Chrome 策略同义）。Playwright 的 chromium 读
# /etc/chromium/policies；系统 Chrome 读 /etc/opt/chrome/policies。
COPY roostbot-chrome-policy.json /tmp/roostbot-chrome-policy.json
RUN mkdir -p /etc/chromium/policies/managed /etc/opt/chrome/policies/managed \
 && install -m 0644 /tmp/roostbot-chrome-policy.json /etc/chromium/policies/managed/roostbot.json \
 && install -m 0644 /tmp/roostbot-chrome-policy.json /etc/opt/chrome/policies/managed/roostbot.json \
 && rm -f /tmp/roostbot-chrome-policy.json

# 非 root 用户：与 dsalpha / Daytona 的默认约定一致。
RUN useradd --create-home --shell /bin/bash workspace \
 && mkdir -p /home/workspace \
 && chown -R workspace:workspace /home/workspace "$VIRTUAL_ENV" /ms-playwright

COPY roostbot-sandbox-smoke /usr/local/bin/roostbot-sandbox-smoke
RUN chmod 0755 /usr/local/bin/roostbot-sandbox-smoke

USER workspace
WORKDIR /home/workspace

# Docker provider 会用 `sleep infinity` 覆盖 CMD；Daytona 从快照起机器时也需要
# 一个不会立刻退出的默认进程。
CMD ["sleep", "infinity"]
