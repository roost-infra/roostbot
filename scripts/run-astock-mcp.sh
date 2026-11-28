#!/usr/bin/env bash
# 起本地 astock-data-mcp（A 股 47 工具 / 6 域的 Python MCP sidecar）。
#
# 用法:
#   scripts/run-astock-mcp.sh                         # 前台起在 127.0.0.1:50052
#   ASTOCK_MCP_PORT=50056 scripts/run-astock-mcp.sh   # 换端口
#   ASTOCK_MCP_DIR=~/src/astock-data-mcp scripts/run-astock-mcp.sh
#   ASTOCK_MCP_HOST=0.0.0.0 scripts/run-astock-mcp.sh # 故意暴露到局域网
#   ASTOCK_MCP_PYTHON=/tmp/astock-venv/bin/python scripts/run-astock-mcp.sh
#       # 用临时 venv 的解释器（依赖装在那里，不污染系统 python）
#
# 起来之后，在**另一个** shell 里让 roostbot 接上它（预设见
# assets/mcp/astock-data.json，说明见 docs/integrations/astock-data-mcp.md）:
#
#   export ROOSTBOT_ASTOCK_MCP_URL=http://127.0.0.1:50052/mcp
#
# 不设这个环境变量 = 这个预设**不注册**（能力关闭，不是故障）。
#
# 本脚本只检查依赖、不替用户装（pip install 装到哪个 python 是用户的决定）。
# 缺依赖时以 3 退出；确实想跳过检查就 ASTOCK_MCP_SKIP_DEPS=1。
set -euo pipefail

DIR="${ASTOCK_MCP_DIR:-/Users/hjx/project/astock-data-mcp}"
PORT="${ASTOCK_MCP_PORT:-50052}"
HOST="${ASTOCK_MCP_HOST:-127.0.0.1}"
PYTHON="${ASTOCK_MCP_PYTHON:-python3}"

if [ ! -f "$DIR/server.py" ]; then
  echo "找不到 $DIR/server.py；用 ASTOCK_MCP_DIR 指向 astock-data-mcp 仓库" >&2
  exit 1
fi

command -v "$PYTHON" >/dev/null 2>&1 || {
  echo "找不到 Python 解释器: $PYTHON（用 ASTOCK_MCP_PYTHON 指定）" >&2
  exit 1
}

if [ "${ASTOCK_MCP_SKIP_DEPS:-0}" != "1" ]; then
  # 只做 import 探测，不 import 本体（import server.py 会拉网络/落缓存）。
  if ! "$PYTHON" - "$DIR" <<'PY'
import importlib.util
import sys

missing = [
    module
    for module in ("requests", "pandas", "numpy", "lxml", "mootdx")
    if importlib.util.find_spec(module) is None
]
if missing:
    repo = sys.argv[1]
    print("缺依赖: " + ", ".join(missing), file=sys.stderr)
    print(f"装法:  python3 -m pip install -r {repo}/requirements.txt", file=sys.stderr)
    print("只想跑不依赖 mootdx/lxml 的工具？本仓暂无子集模式，先装依赖。", file=sys.stderr)
    print("确认环境已就绪但探测不准时: ASTOCK_MCP_SKIP_DEPS=1", file=sys.stderr)
    sys.exit(3)
PY
  then
    exit 3
  fi
fi

cd "$DIR"
echo "astock-data-mcp → http://$HOST:$PORT/mcp  （/health /tools /metrics 同端口）"
echo "解释器: $PYTHON"
exec "$PYTHON" server.py --host "$HOST" --port "$PORT"
