"""最小的 stdio MCP server，只用于测试 roostbot 沙箱 MCP 客户端。

暴露两个工具：

- ``echo(text)``  —— 原样返回 text（验证往返与解包）；
- ``big(n)``      —— 返回 n 个 ``x``（默认 300_000 字节，超过客户端 256 KiB
  上限，用来验证“大结果落盘只回路径”）。

协议：MCP 2024-11-05 / 2025-06-18 的 JSON-RPC over stdio（一行一条消息）。
stdout **只用于协议**；日志一律走 stderr（客户端会把非 JSON 的 stdout 行当噪声忽略）。
只用标准库，任何 python3 都能跑::

    python3 assets/mcp/demo_server.py
"""

from __future__ import annotations

import json
import sys
import threading

PROTOCOL_VERSIONS = ("2025-06-18", "2025-03-26", "2024-11-05")
SERVER_INFO = {"name": "demo", "version": "1.0.0", "title": "roostbot demo MCP server"}
#: big 工具一次最多造多少字节，防止测试误把内存吃光。
MAX_BIG_BYTES = 8 * 1024 * 1024

TOOLS = [
    {
        "name": "echo",
        "description": "Return the given text unchanged.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "text": {"type": "string", "description": "Text to echo back."}
            },
            "required": ["text"],
            "additionalProperties": False,
        },
    },
    {
        "name": "big",
        "description": "Return n copies of the letter x (default 300000).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "n": {
                    "type": "integer",
                    "description": "Number of bytes to return.",
                    "minimum": 0,
                    "maximum": MAX_BIG_BYTES,
                }
            },
            "additionalProperties": False,
        },
    },
]

_write_lock = threading.Lock()


def _log(message: str) -> None:
    print(f"[demo-server] {message}", file=sys.stderr, flush=True)


def _send(message: dict) -> None:
    line = json.dumps(message, ensure_ascii=False)
    with _write_lock:
        sys.stdout.write(line + "\n")
        sys.stdout.flush()


def _result(request_id, result: dict) -> None:
    _send({"jsonrpc": "2.0", "id": request_id, "result": result})


def _error(request_id, code: int, message: str) -> None:
    _send({"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}})


def _text_content(text: str) -> dict:
    return {"content": [{"type": "text", "text": text}]}


def _handle_tool_call(request_id, params: dict) -> None:
    name = params.get("name")
    arguments = params.get("arguments") or {}
    if not isinstance(arguments, dict):
        _error(request_id, -32602, "arguments must be an object")
        return
    if name == "echo":
        text = arguments.get("text", "")
        if not isinstance(text, str):
            _error(request_id, -32602, "echo.text must be a string")
            return
        _result(request_id, _text_content(text))
        return
    if name == "big":
        raw = arguments.get("n", 300_000)
        try:
            n = int(raw)
        except (TypeError, ValueError):
            _error(request_id, -32602, "big.n must be an integer")
            return
        if n < 0 or n > MAX_BIG_BYTES:
            _error(request_id, -32602, f"big.n must be between 0 and {MAX_BIG_BYTES}")
            return
        _result(request_id, _text_content("x" * n))
        return
    _error(request_id, -32602, f"unknown tool: {name!r}")


def handle(message: dict) -> None:
    method = message.get("method")
    request_id = message.get("id")
    params = message.get("params") or {}
    if method == "initialize":
        requested = params.get("protocolVersion")
        version = requested if requested in PROTOCOL_VERSIONS else PROTOCOL_VERSIONS[0]
        _result(
            request_id,
            {
                "protocolVersion": version,
                "capabilities": {"tools": {"listChanged": False}},
                "serverInfo": SERVER_INFO,
            },
        )
        return
    if method == "notifications/initialized":
        _log("client initialized")
        return
    if method == "ping":
        _result(request_id, {})
        return
    if method == "tools/list":
        _result(request_id, {"tools": TOOLS})
        return
    if method == "tools/call":
        _handle_tool_call(request_id, params)
        return
    if request_id is not None:
        _error(request_id, -32601, f"method not found: {method!r}")


def main() -> int:
    _log("ready (stdio)")
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except ValueError:
            _log(f"ignoring non-JSON line: {line[:120]!r}")
            continue
        if not isinstance(message, dict):
            continue
        try:
            handle(message)
        except Exception as exc:  # noqa: BLE001 - 测试 server 必须继续活着
            _log(f"handler crashed: {exc!r}")
            if isinstance(message, dict) and message.get("id") is not None:
                _error(message["id"], -32603, f"internal error: {exc}")
    _log("stdin closed; exiting")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
