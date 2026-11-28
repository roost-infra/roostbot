"""roostbot 沙箱 MCP 客户端测试（只用标准库 unittest）。

运行::

    python3 -m unittest discover assets/mcp/tests -v
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ASSET_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ASSET_DIR))

import mcp_client  # noqa: E402  (路径先插入，再 import 被测模块)

DEMO_SERVER = str(ASSET_DIR / "demo_server.py")
ENV_KEYS = (
    mcp_client.CONFIG_ENV,
    mcp_client.VAULT_ENV,
    mcp_client.ALLOWED_SERVERS_ENV,
    mcp_client.TURN_CWD_ENV,
)

# 高负载（并行 cargo test / 共享 CI runner）下，Python 子进程从 fork 到回复
# initialize 可能远超生产默认的 30s（#83：压测下 demo server 的 initialize
# 实测 30s+）。这条测试关心的是协议正确性，不是“多快算超时”，所以在测试
# 进程里放宽启动预算；生产默认值保持不变。
TEST_STARTUP_TIMEOUT_S = 180.0
mcp_client.STARTUP_TIMEOUT_S = TEST_STARTUP_TIMEOUT_S
# 外层 subprocess 的墙钟必须比内层启动预算更长，否则会先被外层 kill 掉，
# 看不到真正的 MCPTimeoutError / 子进程输出。
SUBPROCESS_TIMEOUT_S = TEST_STARTUP_TIMEOUT_S + 60.0
# HTTP 测试 server 的 listen socket 就绪等待上限（正常第一次 connect 就成功）。
SERVER_READY_TIMEOUT_S = 30.0


def wait_for_port(host: str, port: int, timeout: float) -> None:
    """显式等 TCP server 可连（不用固定 sleep）。

    每次 connect 自带短超时，失败立即重试直到 deadline；`create_connection`
    会释放 GIL，不会饿死正在启动的 server 线程。
    """
    deadline = time.monotonic() + timeout
    while True:
        try:
            with socket.create_connection((host, port), timeout=0.25):
                return
        except OSError:
            if time.monotonic() >= deadline:
                raise


class WorkspaceCase(unittest.TestCase):
    """一段真实的工作区目录：<ws>/.agents/tools/** + <ws>/.roostbot/vault。"""

    def setUp(self) -> None:
        self.ws = tempfile.mkdtemp(prefix="roostbot-mcp-ws-")
        self.addCleanup(shutil.rmtree, self.ws, ignore_errors=True)
        self.agents = os.path.join(self.ws, ".agents")
        self.tools = os.path.join(self.agents, "tools")
        os.makedirs(self.tools)
        os.makedirs(os.path.join(self.ws, ".roostbot"))
        self._saved_env = {key: os.environ.get(key) for key in ENV_KEYS}
        for key in ENV_KEYS:
            os.environ.pop(key, None)
        os.environ[mcp_client.TURN_CWD_ENV] = self.ws
        mcp_client.reset()
        self.addCleanup(self._restore)

    def _restore(self) -> None:
        mcp_client.reset()
        for key, value in self._saved_env.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value

    # -- 夹具 --------------------------------------------------------------

    def write_config(self, servers: dict) -> str:
        path = os.path.join(self.tools, mcp_client.CONFIG_BASENAME)
        with open(path, "w", encoding="utf-8") as handle:
            json.dump({"servers": servers}, handle)
        return path

    def write_vault(self, secrets: dict) -> str:
        path = os.path.join(self.ws, ".roostbot", "mcp_vault_secrets.json")
        with open(path, "w", encoding="utf-8") as handle:
            json.dump(secrets, handle)
        os.chmod(path, 0o600)
        return path

    def demo_entry(self, *, enabled: bool = True, env: dict | None = None) -> dict:
        return {
            "transport": "stdio",
            "command": sys.executable,
            "args": [DEMO_SERVER],
            "env": env or {},
            "enabled": enabled,
        }


# ---------------------------------------------------------------------------
# 1–2：stdio 往返 + tools/list
# ---------------------------------------------------------------------------


class StdioToolTests(WorkspaceCase):
    def setUp(self) -> None:
        super().setUp()
        self.write_config({"demo": self.demo_entry()})

    def test_tools_list_returns_echo_and_big_with_folded_names(self) -> None:
        tools = mcp_client.list_tools("demo")
        names = {tool["name"]: tool["folded"] for tool in tools}
        self.assertEqual(names.get("echo"), "echo")
        self.assertEqual(names.get("big"), "big")
        self.assertEqual(len(tools), 2)

    def test_echo_roundtrip(self) -> None:
        self.assertEqual(mcp_client.call_tool("demo", "echo", {"text": "hi"}), "hi")
        # 同名函数是可复用的：第二次调用命中同一个子进程，不重新 initialize。
        self.assertEqual(mcp_client.call_tool("demo", "echo", {"text": "again"}), "again")
        self.assertEqual(mcp_client.running_servers(), ["demo"])

    def test_unknown_tool_is_a_protocol_error(self) -> None:
        with self.assertRaises(mcp_client.MCPToolError):
            mcp_client.call_tool("demo", "does-not-exist", {})


# ---------------------------------------------------------------------------
# 3：调用时校验（disabled / 不在配置里）
# ---------------------------------------------------------------------------


class DisabledServerTests(WorkspaceCase):
    def test_disabled_server_raises_mcp_tool_disabled(self) -> None:
        self.write_config({"demo": self.demo_entry(enabled=False)})
        with self.assertRaises(mcp_client.MCPToolDisabled) as caught:
            mcp_client.call_tool("demo", "echo", {"text": "hi"})
        self.assertIn("disabled", str(caught.exception))
        self.assertIn("demo", str(caught.exception))

    def test_server_absent_from_config_raises_instead_of_silently_passing(self) -> None:
        self.write_config({"demo": self.demo_entry()})
        with self.assertRaises(mcp_client.MCPToolDisabled):
            mcp_client.call_tool("other", "echo", {"text": "hi"})

    def test_allowed_servers_env_narrows_at_call_time(self) -> None:
        self.write_config({"demo": self.demo_entry()})
        os.environ[mcp_client.ALLOWED_SERVERS_ENV] = "another"
        with self.assertRaises(mcp_client.MCPToolDisabled):
            mcp_client.call_tool("demo", "echo", {"text": "hi"})


# ---------------------------------------------------------------------------
# 4：结果体积上限 → .roostbot/mcp-results/
# ---------------------------------------------------------------------------


class LargeResultTests(WorkspaceCase):
    def setUp(self) -> None:
        super().setUp()
        self.write_config({"demo": self.demo_entry()})

    def test_large_result_spills_to_file_and_returns_descriptor(self) -> None:
        descriptor = mcp_client.call_tool("demo", "big", {"n": 300_000})
        self.assertEqual(set(descriptor), {"path", "bytes", "truncated"})
        self.assertTrue(descriptor["truncated"])
        self.assertGreater(descriptor["bytes"], mcp_client.RESULT_MAX_BYTES)
        path = descriptor["path"]
        self.assertTrue(os.path.isfile(path))
        results_dir = os.path.join(self.ws, ".roostbot", "mcp-results")
        self.assertEqual(os.path.realpath(os.path.dirname(path)), os.path.realpath(results_dir))
        self.assertEqual(os.path.getsize(path), descriptor["bytes"])
        mode = stat.S_IMODE(os.stat(path).st_mode)
        self.assertEqual(mode, 0o600, f"result file must be 0600, got {mode:o}")
        with open(path, "r", encoding="utf-8") as handle:
            self.assertEqual(json.load(handle), "x" * 300_000)
        mcp_client.close_all()

    def test_small_result_stays_inline(self) -> None:
        self.assertEqual(mcp_client.call_tool("demo", "big", {"n": 10}), "x" * 10)


# ---------------------------------------------------------------------------
# 5：超时（启动之外的单次调用 120s 上限；测试用短超时）
# ---------------------------------------------------------------------------

SLOW_SERVER = r'''
import json, sys, time

def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": message["id"],
              "result": {"protocolVersion": "2025-06-18", "capabilities": {},
                         "serverInfo": {"name": "slow"}}})
    elif method == "tools/call":
        time.sleep(600)
'''


class TimeoutTests(WorkspaceCase):
    def setUp(self) -> None:
        super().setUp()
        slow_path = os.path.join(self.ws, "slow_server.py")
        with open(slow_path, "w", encoding="utf-8") as handle:
            handle.write(SLOW_SERVER)
        self.write_config(
            {
                "slow": {
                    "transport": "stdio",
                    "command": sys.executable,
                    "args": [slow_path],
                    "enabled": True,
                }
            }
        )

    def test_call_timeout_raises_and_kills_the_process(self) -> None:
        with self.assertRaises(mcp_client.MCPTimeoutError):
            mcp_client.call_tool("slow", "work", {}, timeout=0.5)
        # 超时后进程必须被杀掉并遗忘，下一次调用才会重新拉起干净进程。
        self.assertEqual(mcp_client.running_servers(), [])

    def test_client_still_works_after_a_timeout(self) -> None:
        with self.assertRaises(mcp_client.MCPTimeoutError):
            mcp_client.call_tool("slow", "work", {}, timeout=0.3)
        self.write_config({"demo": self.demo_entry()})
        self.assertEqual(mcp_client.call_tool("demo", "echo", {"text": "ok"}), "ok")


# ---------------------------------------------------------------------------
# 6：折叠一致性（向量与 T1 / roostbot_core::mcp::fold_tool_name 一致）
# ---------------------------------------------------------------------------


class FoldToolNameTests(unittest.TestCase):
    def test_dsalpha_vectors(self) -> None:
        fold = mcp_client.fold_tool_name
        # NFKC + strip + casefold；分隔符保留，所以下划线/连字符不是同一个工具。
        self.assertEqual(fold("Get Stock Data"), "get stock data")
        self.assertEqual(fold("GET_STOCK_DATA"), "get_stock_data")
        self.assertEqual(fold("get_stock_data"), "get_stock_data")
        self.assertNotEqual(fold("get_stock_data"), fold("get-stock-data"))
        self.assertEqual(fold("\uff47\uff45\uff54"), "get")  # 全角 get
        self.assertEqual(fold("  padded  "), "padded")
        self.assertEqual(fold(""), "")
        self.assertEqual(fold(None), "")
        self.assertEqual(fold("MCP::Server/Tool"), "mcp::server/tool")

    def test_shared_cross_language_vectors(self) -> None:
        """读 T1/main 的 assets/mcp/fold_vectors.json（Rust/Python 共用同一份）。

        合并后仓库里就有这份文件；尚未合入时用同一 schema 的内联镜像兜底，
        让两边在 CI 上都不依赖对方先落地。三段都断言：vectors 逐条、
        equal 折叠后相等、distinct 折叠后不等（不是原始字符串不等）。
        """
        vectors_path = ASSET_DIR / "fold_vectors.json"
        if vectors_path.is_file():
            data = json.loads(vectors_path.read_text(encoding="utf-8"))
        else:
            data = {
                "vectors": [
                    {"input": "Get Stock Data", "folded": "get stock data"},
                    {"input": "GET_STOCK_DATA", "folded": "get_stock_data"},
                    {"input": "get-stock-data", "folded": "get-stock-data"},
                    {"input": "  padded  ", "folded": "padded"},
                    {"input": "\uff47\uff45\uff54", "folded": "get"},
                    {"input": " Stra\u00dfe ", "folded": "strasse"},
                    {"input": "STRASSE", "folded": "strasse"},
                    {"input": "\u03a3\u038a\u03a3\u03a5\u03a6\u039f\u03a3", "folded": "\u03c3\u03af\u03c3\u03c5\u03c6\u03bf\u03c3"},
                    {"input": "\u03c2", "folded": "\u03c3"},
                    {"input": "", "folded": ""},
                ],
                "equal": [
                    ["Stra\u00dfe", "Strasse"],
                    ["\u03a3\u038a\u03a3\u03a5\u03a6\u039f\u03a3", "\u03c3\u03af\u03c3\u03c5\u03c6\u03bf\u03c3"],
                    ["  padded  ", "padded"],
                ],
                "distinct": [
                    ["get_stock_data", "get-stock-data"],
                    ["a.b", "ab"],
                    ["Get Stock Data", "get_stock_data"],
                    ["Stra\u00dfe", "strase"],
                ],
            }
        self.assertEqual(data.get("pipeline", "nfkc → strip → casefold"), "nfkc → strip → casefold")
        for vector in data["vectors"]:
            self.assertEqual(
                mcp_client.fold_tool_name(vector["input"]), vector["folded"], vector
            )
        for left, right in data.get("equal", []):
            self.assertEqual(
                mcp_client.fold_tool_name(left),
                mcp_client.fold_tool_name(right),
                f"{left!r} 与 {right!r} 应折叠成同一个工具",
            )
        for left, right in data["distinct"]:
            self.assertNotEqual(
                mcp_client.fold_tool_name(left),
                mcp_client.fold_tool_name(right),
                f"{left!r} 与 {right!r} 不应折叠成同一个工具",
            )

    def test_folded_index_marks_collisions(self) -> None:
        index = mcp_client._folded_index(
            [{"name": "GET"}, {"name": "get"}, {"name": "get-stock"}]
        )
        self.assertEqual(index["get"], ["GET", "get"])
        self.assertEqual(index["get-stock"], ["get-stock"])


# ---------------------------------------------------------------------------
# 密钥：只从受限文件解析，缺失时只报 NAME
# ---------------------------------------------------------------------------


class VaultTests(WorkspaceCase):
    def test_vault_refs_resolve_for_untrusted_server(self) -> None:
        self.write_vault({"DEMO_KEY": "sekret-value"})
        self.write_config(
            {"demo": self.demo_entry(env={"DEMO_KEY": "${vault:DEMO_KEY}"})}
        )
        cfg = mcp_client._server_cfg("demo")
        env = mcp_client._build_proc_env(cfg)
        self.assertEqual(env["DEMO_KEY"], "sekret-value")

    def test_missing_secret_is_named_but_never_leaked(self) -> None:
        self.write_vault({"OTHER": "do-not-print"})
        self.write_config(
            {"demo": self.demo_entry(env={"DEMO_KEY": "${vault:DEMO_KEY}"})}
        )
        cfg = mcp_client._server_cfg("demo")
        with self.assertRaises(mcp_client.MCPConfigError) as caught:
            mcp_client._build_proc_env(cfg)
        message = str(caught.exception)
        self.assertIn("DEMO_KEY", message)
        self.assertNotIn("do-not-print", message)

    def test_no_fallback_to_os_environ(self) -> None:
        os.environ["DEMO_KEY"] = "from-process-env"
        self.addCleanup(os.environ.pop, "DEMO_KEY", None)
        self.write_config(
            {"demo": self.demo_entry(env={"DEMO_KEY": "${vault:DEMO_KEY}"})}
        )
        cfg = mcp_client._server_cfg("demo")
        with self.assertRaises(mcp_client.MCPConfigError):
            mcp_client._build_proc_env(cfg)


# ---------------------------------------------------------------------------
# 明确不做：沙箱里没有通用 `vault` 模块（只有 ${vault:NAME} 引用）
# ---------------------------------------------------------------------------


class NoGenericVaultModuleTests(WorkspaceCase):
    def test_import_vault_fails_in_the_sandbox_layout(self) -> None:
        """我们**不**给 `from vault import get`：一段被注入的代码不能把用户
        全部密钥读进上下文。沙箱里只允许 `${vault:NAME}` 引用受限文件。

        用与其它用例相同的工作区布局（`.agents/tools` + `.roostbot`）跑一个
        隔离子进程，确认 `import vault` 是 ModuleNotFoundError。
        """
        # 把客户端放进包布局里，模拟 T3 overlay 写进沙箱后的 sys.path。
        shutil.copy(ASSET_DIR / "mcp_client.py", os.path.join(self.tools, "mcp_client.py"))
        self.assertFalse(os.path.exists(os.path.join(self.tools, "vault.py")))
        self.assertFalse(os.path.exists(os.path.join(self.agents, "vault.py")))

        code = (
            "import sys, os;"
            "sys.path[:] = [p for p in sys.path if p not in ('', os.getcwd())];"
            "import vault"
        )
        proc = subprocess.run(
            [sys.executable, "-I", "-c", code],
            cwd=self.ws,
            capture_output=True,
            text=True,
            timeout=SUBPROCESS_TIMEOUT_S,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("ModuleNotFoundError", proc.stderr)
        self.assertIn("vault", proc.stderr)


# ---------------------------------------------------------------------------
# http transport：headers / session / JSON + SSE 两种回复
# ---------------------------------------------------------------------------


class _MCPHttpHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args) -> None:  # noqa: D401 - 静音
        return

    def _send(self, status: int, body: bytes, content_type: str, headers=None) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        if body:
            self.wfile.write(body)

    def do_POST(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler 约定
        length = int(self.headers.get("Content-Length") or 0)
        message = json.loads(self.rfile.read(length) or b"{}")
        self.server.seen.append({k.lower(): v for k, v in self.headers.items()})
        method = message.get("method")
        if method == "initialize":
            body = json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": {"name": "http-demo"},
                    },
                }
            ).encode()
            self._send(
                200, body, "application/json", {"Mcp-Session-Id": "test-session"}
            )
            return
        if method == "notifications/initialized":
            self._send(202, b"", "application/json")
            return
        if method == "tools/list":
            body = json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {"tools": [{"name": "echo", "inputSchema": {}}]},
                }
            ).encode()
            self._send(200, body, "application/json")
            return
        if method == "tools/call":
            if self.headers.get("Mcp-Session-Id") != "test-session":
                self._send(400, b"missing session", "text/plain")
                return
            if self.headers.get("X-Test-Token") != "s3cret":
                self._send(401, b"bad token", "text/plain")
                return
            name = (message.get("params") or {}).get("name")
            reply = json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {"content": [{"type": "text", "text": "http-" + str(name)}]},
                }
            )
            self._send(
                200, ("data: " + reply + "\n\n").encode(), "text/event-stream"
            )
            return
        self._send(404, b"unknown", "text/plain")


class HttpTransportTests(WorkspaceCase):
    def setUp(self) -> None:
        super().setUp()
        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), _MCPHttpHandler)
        self.httpd.daemon_threads = True
        self.httpd.seen = []
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.addCleanup(self.httpd.server_close)
        self.thread.start()
        # shutdown() 等的是 serve_forever 置位的内部事件；线程没起来就登记
        # 会让清理阶段永远阻塞，所以放在 start() 成功之后。
        self.addCleanup(self.httpd.shutdown)
        wait_for_port("127.0.0.1", self.httpd.server_address[1], SERVER_READY_TIMEOUT_S)
        self.write_vault({"HTTP_TOKEN": "s3cret"})
        self.write_config(
            {
                "remote": {
                    "transport": "http",
                    "url": f"http://127.0.0.1:{self.httpd.server_address[1]}/mcp",
                    "headers": {"X-Test-Token": "${vault:HTTP_TOKEN}"},
                    "enabled": True,
                }
            }
        )

    def test_http_tools_list_and_call_with_session_and_headers(self) -> None:
        self.assertEqual(
            [tool["name"] for tool in mcp_client.list_tools("remote")], ["echo"]
        )
        self.assertEqual(
            mcp_client.call_tool("remote", "echo", {"text": "hi"}), "http-echo"
        )
        seen = self.httpd.seen
        self.assertTrue(any(headers.get("x-test-token") == "s3cret" for headers in seen))
        self.assertTrue(any(headers.get("mcp-session-id") == "test-session" for headers in seen))
        self.assertTrue(any(headers.get("mcp-protocol-version") for headers in seen))

    def test_http_bad_secret_is_a_clear_error(self) -> None:
        self.write_vault({"HTTP_TOKEN": "wrong"})
        mcp_client.reset()
        with self.assertRaises(mcp_client.MCPToolError) as caught:
            mcp_client.call_tool("remote", "echo", {"text": "hi"})
        self.assertIn("401", str(caught.exception))


# ---------------------------------------------------------------------------
# 端到端：T3 overlay 形态 + 验收命令
# ---------------------------------------------------------------------------

WRAPPER = '''"""Auto-generated wrapper (T3 overlay shape)."""

from tools.mcp_client import call_tool


def echo(text):
    """Return the given text unchanged."""
    return call_tool("demo", "echo", {"text": text})
'''


class OverlayAcceptanceTests(WorkspaceCase):
    def test_acceptance_command_prints_hi(self) -> None:
        # 1) config + 受限 vault（宿主在真实 run 里写）。
        self.write_config({"demo": self.demo_entry()})
        self.write_vault({"DEMO_KEY": "sekret"})
        # 2) overlay：客户端 + 空 __init__ + wrapper（T3 的产物形态）。
        shutil.copyfile(str(ASSET_DIR / "mcp_client.py"), os.path.join(self.tools, "mcp_client.py"))
        with open(os.path.join(self.tools, "__init__.py"), "w", encoding="utf-8") as handle:
            handle.write('"""Tool wrappers for the MCP servers this workspace enabled."""\n')
        with open(os.path.join(self.tools, "demo.py"), "w", encoding="utf-8") as handle:
            handle.write(WRAPPER)
        # 3) 验收命令（与 Lead 给的完全一致：sys.path 只加 <ws>/.agents）。
        # 子进程是新解释器，测试模块里放宽的 STARTUP_TIMEOUT_S 不会自动传过去，
        # 所以在 import wrapper 之前显式覆盖（call_tool 运行时读模块全局）。
        code = (
            "import sys; "
            f"sys.path.insert(0, {self.agents!r}); "
            "import tools.mcp_client as client; "
            f"client.STARTUP_TIMEOUT_S = {TEST_STARTUP_TIMEOUT_S!r}; "
            "from tools.demo import echo; print(echo('hi'))"
        )
        env = {k: v for k, v in os.environ.items() if k not in ENV_KEYS}
        env[mcp_client.TURN_CWD_ENV] = self.ws
        result = subprocess.run(
            [sys.executable, "-c", code],
            cwd=self.ws,
            env=env,
            capture_output=True,
            text=True,
            timeout=SUBPROCESS_TIMEOUT_S,
        )
        self.assertEqual(
            result.stdout.strip(),
            "hi",
            f"stdout={result.stdout!r} stderr={result.stderr!r}",
        )
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
