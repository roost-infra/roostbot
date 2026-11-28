# syntax=docker/dockerfile:1.7
# roostbot-sandbox：PTC / 桌面 / 浏览器共用的沙箱镜像（issue #96）。
#
# 设计取舍：
# - 自建 recipe（v1），不派生公共镜像；配方与版本钉死在这里，CI 构建可复现。
# - 桌面（xvfb/xfce4/x11vnc/novnc）一次装齐，供 #94 的接管使用。
# - Playwright 与 Chromium 同镜像安装，供 #84 的浏览器工具使用。
# - 不装 docker engine / libreoffice（issue #96 的非目标；需要时再加层）。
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

# 基础工具 + 数据栈的系统依赖 + 桌面栈 + 文档工具。
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates curl git jq less nano unzip zip \
      python3 python3-dev python3-pip python3-venv \
      build-essential pkg-config \
      xvfb xfce4 xfce4-terminal dbus-x11 x11vnc novnc websockify scrot \
      fonts-dejavu-core fonts-noto-cjk \
      poppler-utils pandoc qpdf \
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

# Python 数据栈 + Playwright + uv。全部钉版本，升级时同步 bump 并记录镜像大小。
RUN python3 -m venv "$VIRTUAL_ENV" \
 && "$VIRTUAL_ENV/bin/pip" install --no-cache-dir --upgrade pip==24.3.1 \
 && "$VIRTUAL_ENV/bin/pip" install --no-cache-dir \
      pandas==2.2.3 numpy==2.1.3 scipy==1.14.1 scikit-learn==1.5.2 \
      matplotlib==3.9.2 plotly==5.24.1 openpyxl==3.1.5 python-docx==1.1.2 \
      pypdf==5.1.0 beautifulsoup4==4.12.3 lxml==5.3.0 yfinance==0.2.50 \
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
RUN useradd --create-home --uid 1000 --shell /bin/bash workspace \
 && mkdir -p /home/workspace \
 && chown -R workspace:workspace /home/workspace "$VIRTUAL_ENV" /ms-playwright

COPY roostbot-sandbox-smoke /usr/local/bin/roostbot-sandbox-smoke
RUN chmod 0755 /usr/local/bin/roostbot-sandbox-smoke

USER workspace
WORKDIR /home/workspace

# Docker provider 会用 `sleep infinity` 覆盖 CMD；Daytona 从快照起机器时也需要
# 一个不会立刻退出的默认进程。
CMD ["sleep", "infinity"]
