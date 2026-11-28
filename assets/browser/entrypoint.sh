#!/usr/bin/env sh
# 浏览器沙箱的启动入口。
#
# 唯一的启动命令（与 README 里给 agent/运维看的那条等价）：
#
#   npx @playwright/mcp --port 8931 --host 127.0.0.1 --isolated \
#       --output-dir /workspace/.agents/browser
#
# 镜像里已经把这个包装在 /opt/browser-mcp，所以离线执行、不触网。
# 这里只把同样的参数按环境变量拼出来，并可选起一个回环 relay。
set -eu

port="${BROWSER_MCP_PORT:-8931}"
host="${BROWSER_MCP_HOST:-127.0.0.1}"
out="${BROWSER_MCP_OUTPUT_DIR:-/workspace/.agents/browser}"
mcp="/opt/browser-mcp/node_modules/.bin/playwright-mcp"

# 截图/下载落工作区，agent 的文件工具就能直接读到。
mkdir -p "$out"

# 可选 relay：MCP 只绑 127.0.0.1，容器外（控制面 / 人的观看页）够不到它。
# 打开后在本机 0.0.0.0:8932 上转发到回环的 MCP；它**没有鉴权**，所以只允许
# 平台把它映射到宿主回环（-p 127.0.0.1:18931:8932）或签发的 preview。
if [ "${BROWSER_MCP_RELAY:-0}" = "1" ]; then
  relay_port="${BROWSER_MCP_RELAY_PORT:-8932}"
  socat "TCP-LISTEN:${relay_port},fork,reuseaddr" "TCP:127.0.0.1:${port}" &
fi

# BROWSER_MCP_PROXY：控制面出口代理的地址（例如 http://host.docker.internal:9225）。
# 配了它就是**强制路径**——Chromium 的所有 HTTP(S) 都从代理出去，代理按
# `browser_policy` 逐目标判（见 docs/design/browser.md §4.3/§6）。不配则是本机
# 直连形态，只在控制面拦导航。
proxy_args=""
if [ -n "${BROWSER_MCP_PROXY:-}" ]; then
  proxy_args="--proxy-server=${BROWSER_MCP_PROXY}"
fi

# BROWSER_MCP_EXTRA_ARGS 是运维的逃生口（例如容器 seccomp 不允许 user namespace
# 时追加 `--no-sandbox`）。故意不加引号：按空白拆成多个参数。
# shellcheck disable=SC2086
exec "$mcp" --port "$port" --host "$host" --isolated --output-dir "$out" \
  $proxy_args ${BROWSER_MCP_EXTRA_ARGS:-}
