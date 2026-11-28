# syntax=docker/dockerfile:1
#
# 浏览器沙箱镜像：无头 Chromium + Playwright MCP（HTTP 模式）。
# 配方与设计见 `docs/design/browser.md`，端口方案见本目录 README。
#
# 构建：docker build -t roostbot-browser:0.0.86 assets/browser
# 本批只要求"能看懂、可执行"，不要求在本机跑通（不接真沙箱）。

FROM node:20-bookworm-slim

# 钉住 MCP 版本：镜像与配置里的 URL/端口是一对，别让 `latest` 在构建时漂移。
ARG PLAYWRIGHT_MCP_VERSION=0.0.86

ENV PLAYWRIGHT_MCP_VERSION=${PLAYWRIGHT_MCP_VERSION} \
    BROWSER_MCP_PORT=8931 \
    BROWSER_MCP_HOST=127.0.0.1 \
    BROWSER_MCP_OUTPUT_DIR=/workspace/.agents/browser \
    # Playwright 把浏览器与下载缓存放这里，非 root 用户也要能写。
    PLAYWRIGHT_BROWSERS_PATH=/ms-playwright

# curl 只用于健康检查；socat 是可选的回环 relay（见 entrypoint.sh）。
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl socat \
 && rm -rf /var/lib/apt/lists/*

# 装在 /opt/browser-mcp 而不是 -g：这样 `npx @playwright/mcp` 在镜像里能**离线**
# 解析到这个包（全局安装的 bin 不在 npx 的查找路径里）。
RUN mkdir -p /opt/browser-mcp /ms-playwright \
 && npm install --prefix /opt/browser-mcp --no-audit --no-fund \
      "@playwright/mcp@${PLAYWRIGHT_MCP_VERSION}" \
 # `install-browser` 是 @playwright/mcp 对 Playwright `install` 的转发：
 # 把 Chromium 与它的系统库一起装进镜像（--with-deps 会再跑一次 apt）。
 && /opt/browser-mcp/node_modules/.bin/playwright-mcp install-browser --with-deps chromium \
 && rm -rf /root/.npm

# 以非 root 运行：Chromium 的 user-namespace sandbox 才站得住，不必习惯性
# `--no-sandbox`（真需要时由 BROWSER_MCP_EXTRA_ARGS 追加，见 README）。
RUN useradd --create-home --uid 10001 browser \
 && mkdir -p "${BROWSER_MCP_OUTPUT_DIR}" \
 && chown -R browser:browser /workspace /opt/browser-mcp /ms-playwright

COPY --chmod=0755 entrypoint.sh /usr/local/bin/browser-entrypoint

USER browser
WORKDIR /workspace

# 8931 = MCP（只绑回环）；8932 = 可选 relay。EXPOSE 只是文档，不改变绑定。
EXPOSE 8931 8932

# 只要端口在应答就算活着：GET / 可能是 404（MCP 只认 POST /mcp），
# 所以不加 `-f`——连接被拒才是失败。
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD curl -s -o /dev/null --max-time 4 "http://127.0.0.1:${BROWSER_MCP_PORT}/" || exit 1

ENTRYPOINT ["/usr/local/bin/browser-entrypoint"]
