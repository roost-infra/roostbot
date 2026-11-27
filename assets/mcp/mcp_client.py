"""roostbot 沙箱内 MCP 客户端（单文件、只用标准库）。

由工作区 overlay 写入沙箱，供 T3 生成的 wrapper 调用::

    # wrapper（<ws>/.agents/tools/<server>.py，由 overlay 生成）
    from tools.mcp_client import call_tool

    def echo(text):
        return call_tool("demo", "echo", {"text": text})

agent 侧的使用形态是 ``sys.path`` 含 ``<ws>/.agents`` 时的
``from tools.demo import echo``；本文件只负责“按 server/tool 调一次 MCP”，
不生成 wrapper。

布局契约（与 dsalpha 同形；T3 负责写入）::

    <ws>/.agents/                  # 进 sys.path，因此 `tools` 是包名
        tools/                     # Python 包（不是 tools/tools）
            __init__.py
            mcp_client.py          # 本文件
            mcp_client_config.json # 本工作区启用的 server 集合（唯一配置来源）
            demo.py                # wrapper
            demo/docs/             # 该 server 的工具文档（agent 可读）

配置定位主路径是 ``tools.__path__[0]/mcp_client_config.json``（包内），
另保留 cwd 向上找 ``.agents/tools/`` 的兜底；见 :func:`_config_candidates`。

安全相关的三条约定：

1. **调用时校验**：每次 ``call_tool`` 都重新读工作区配置（按 mtime 缓存），
   server 不在配置里或 ``enabled == false`` → 抛 :class:`MCPToolDisabled`，
   绝不静默放行。
2. **密钥只在沙箱内解析**：``${vault:NAME}`` 只从受限 vault 文件读取
   （默认 ``<ws>/.roostbot/mcp_vault_secrets.json``，权限 600、宿主每 run 重写），
   **不回退 os.environ**。缺失时把 NAME 列进错误（绝不带值）。
3. **大结果出上下文**：单次返回值序列化后 > 256 KiB → 写
   ``<ws>/.roostbot/mcp-results/``（目录 700、文件 600），只回
   ``{"path", "bytes", "truncated": True}``。

工具名折叠纪律（dsalpha ``services/egress/__init__.py`` 原话）：**折叠只用于比较
名字，绝不用于构造拒绝清单或改写转发内容**——vendor 收到的仍是原始字节。本文件
里 ``fold_tool_name`` 只服务 ``list_tools`` 的 ``folded`` 字段、折叠重名检测与
``resolve_tool_name``。

与 dsalpha 的差异（本批次刻意不做）：supervisor 守护进程、provenance trace、
egress relay / OAuth、SSE 传输、modern ``server/discover`` 协商。细节见
``assets/mcp/README.md``。
"""

from __future__ import annotations

import atexit
import collections
import json
import os
import queue
import re
import signal
import subprocess
import sys
import threading
import time
import unicodedata
import urllib.error
import urllib.request
import uuid
from typing import Any

# ---------------------------------------------------------------------------
# 常量：配置、体积、超时
# ---------------------------------------------------------------------------

CONFIG_BASENAME = "mcp_client_config.json"
CONFIG_RELPATH = os.path.join(".agents", "tools", CONFIG_BASENAME)
#: 宿主写进本 run 的受限密钥文件（权限 600）。可用环境变量指向别的路径。
VAULT_RELPATH = os.path.join(".roostbot", "mcp_vault_secrets.json")
VAULT_ENV = "ROOSTBOT_MCP_VAULT_FILE"
#: 显式指定本工作区的配置（用于测试 / 宿主侧注入）；设置后不再猜测其它路径。
CONFIG_ENV = "ROOSTBOT_MCP_CONFIG"
#: 可选收窄：只允许这些 server（逗号分隔），在调用时校验，类似 dsalpha 的
#: ``PTC_ALLOWED_SERVERS``，给受限子代理用。
ALLOWED_SERVERS_ENV = "ROOSTBOT_ALLOWED_MCP_SERVERS"
#: PTC 运行目录（``ROOSTBOT_TURN_CWD``）——配置找不到时的兜底，也是结果落盘根。
TURN_CWD_ENV = "ROOSTBOT_TURN_CWD"

STATE_DIR = ".roostbot"
MCP_RESULTS_RELPATH = os.path.join(STATE_DIR, "mcp-results")

#: 单次返回值上限：超过就落盘，只回路径（与 PTC RPC_RESULT_LIMIT 的 256 KiB 对齐）。
RESULT_MAX_BYTES = 256 * 1024
#: 单次 tools/call 的墙钟（秒）。
CALL_TIMEOUT_S = 120.0
#: stdio 启动 + initialize 的墙钟（秒）。
STARTUP_TIMEOUT_S = 30.0
#: 单条 JSON-RPC 回复的读取上限，防止服务端刷屏把解释器 OOM。
REPLY_MAX_BYTES = 16 * 1024 * 1024
#: stdio 每次 readline 的块大小。
STDIO_CHUNK_CHARS = 65536
#: stderr 尾部保留行数 / 单行上限。
STDERR_TAIL_LINES = 40
STDERR_LINE_MAX_BYTES = 4096
#: tools/list 分页上限（防御性）。
MAX_LIST_PAGES = 100
#: 客户端上报的协议版本；服务端回什么就以什么为准。
PROTOCOL_VERSION = "2025-06-18"
CLIENT_INFO = {"name": "roostbot-mcp-client", "version": "1.0.0"}

#: 反代/协议自己用的请求头，配置里不许覆盖（否则会静默改坏 framing/session）。
_RESERVED_HEADERS = frozenset(
    {
        "accept",
        "content-length",
        "content-type",
        "host",
        "mcp-protocol-version",
        "mcp-session-id",
    }
)

#: 不可信 server 继承的最小环境变量集；其余一律不继承。
_UNTRUSTED_ENV_KEEP = ("PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "TZ")

#: ${vault:NAME} 的唯一合法形态（与 dsalpha mcp_sanitize.VAULT_REF_RE 一致）。
_VAULT_REF_RE = re.compile(r"\$\{vault:([A-Za-z_][A-Za-z0-9_]{0,127})\}")

# ---------------------------------------------------------------------------
# 异常：每一种失败都有名字，调用方不需要猜字符串
# ---------------------------------------------------------------------------


class MCPError(RuntimeError):
    """MCP 客户端错误的基类。"""


class MCPConfigError(MCPError):
    """配置缺失 / 形状不对 / 密钥引用解析失败。"""


class MCPToolDisabled(MCPError):
    """这个工作区没有启用该 server（或本次运行被收窄）。"""


class MCPToolError(MCPError):
    """协议错误、服务端返回 JSON-RPC error、进程崩溃等。"""


class MCPTimeoutError(MCPError):
    """启动超时或单次调用超时（服务端随后被杀掉，避免串回复）。"""


# ---------------------------------------------------------------------------
# 配置定位 + 归一化
# ---------------------------------------------------------------------------

_VIEW_LOCK = threading.Lock()
_VIEW_CACHE: dict[str, Any] = {"key": None, "view": None, "path": None, "stamp": None}


def _turn_cwd() -> str:
    """PTC 本次运行的工作区；没有就退到进程 cwd。"""
    raw = os.environ.get(TURN_CWD_ENV) or os.getcwd()
    try:
        return os.path.realpath(raw)
    except OSError:
        return os.path.abspath(raw)


def _config_candidates() -> list[str]:
    """配置可能所在的路径，按优先级排序、去重。

    ``ROOSTBOT_MCP_CONFIG`` 一旦设置就只认它：宿主显式指定本工作区的配置时，
    不允许再落到别的目录（尤其是机器根工作区的配置）上。
    """
    explicit = os.environ.get(CONFIG_ENV)
    if explicit:
        return [os.path.abspath(explicit)]

    candidates: list[str] = []

    def _add(path: str) -> None:
        if not path:
            return
        p = os.path.abspath(path)
        if p not in candidates:
            candidates.append(p)

    # 1) 已导入的 tools 包所指的那层 overlay——它精确对应本次调用的来源。
    tools_pkg = sys.modules.get("tools")
    for entry in list(getattr(tools_pkg, "__path__", None) or ()):
        # dsalpha 布局：<.agents/tools>/mcp_client_config.json（包目录内）
        _add(os.path.join(entry, CONFIG_BASENAME))
        # roostbot 布局：<.agents/tools>/tools/mcp_client_config.json
        _add(os.path.join(os.path.dirname(entry), CONFIG_BASENAME))

    # 2) sys.path 上的每一层（验收命令会把 .agents/tools 放进来）。
    for entry in list(sys.path):
        if not entry:
            continue
        _add(os.path.join(entry, CONFIG_BASENAME))
        _add(os.path.join(entry, "tools", CONFIG_BASENAME))
        _add(os.path.join(entry, ".agents", "tools", CONFIG_BASENAME))

    # 3) 本次运行的工作区，以及向上若干级（兼容“工作区子目录里跑脚本”）。
    base = _turn_cwd()
    seen = set()
    for _ in range(8):
        if base in seen:
            break
        seen.add(base)
        _add(os.path.join(base, CONFIG_RELPATH))
        parent = os.path.dirname(base)
        if parent == base:
            break
        base = parent
    return candidates


def _workspace_for_config(path: str) -> str:
    """从配置路径反推工作区根目录（``<ws>/.agents/tools/...``）。"""
    parts = os.path.abspath(path).split(os.sep)
    try:
        index = parts.index(".agents")
    except ValueError:
        return _turn_cwd()
    if index > 0:
        root = os.sep.join(parts[:index])
        return root or os.sep
    return _turn_cwd()


def _stamp(path: str) -> tuple[float, int] | None:
    try:
        st = os.stat(path)
    except OSError:
        return None
    return (st.st_mtime_ns, st.st_size)


def _read_view(path: str) -> dict | None:
    try:
        with open(path, "r", encoding="utf-8") as handle:
            loaded = json.load(handle)
    except (OSError, ValueError):
        return None
    if not isinstance(loaded, dict) or not isinstance(loaded.get("servers"), dict):
        return None
    view = dict(loaded)
    view["_path"] = path
    view["_workspace"] = _workspace_for_config(path)
    return view


def _workspace_view(force: bool = False) -> dict | None:
    """当前工作区的配置视图；按 (mtime, size) 缓存，配置变更后自动重读。"""
    candidates = _config_candidates()
    cache_key = tuple(candidates)
    with _VIEW_LOCK:
        if (
            not force
            and _VIEW_CACHE["key"] == cache_key
            and _VIEW_CACHE["view"] is not None
        ):
            path = _VIEW_CACHE["path"]
            if path and _stamp(path) == _VIEW_CACHE["stamp"]:
                return _VIEW_CACHE["view"]
    view = None
    path = None
    stamp = None
    for candidate in candidates:
        stamp = _stamp(candidate)
        if stamp is None:
            continue
        loaded = _read_view(candidate)
        if loaded is not None:
            view = loaded
            path = candidate
            break
    with _VIEW_LOCK:
        _VIEW_CACHE.update(
            {"key": cache_key, "view": view, "path": path, "stamp": stamp}
        )
    return view


def config_path() -> str | None:
    """当前生效的配置文件路径（调试 / 宿主自检用）。"""
    view = _workspace_view()
    return None if view is None else view.get("_path")


def _config_or_raise() -> dict:
    view = _workspace_view()
    if view is None:
        searched = "\n  ".join(_config_candidates()[:8])
        raise MCPConfigError(
            "Workspace MCP configuration is unavailable "
            f"(no readable {CONFIG_BASENAME} with a 'servers' object). "
            "Searched:\n  " + searched
        )
    return view


class _ServerCfg:
    """一个 server 条目，归一化后不再重复猜测字段。"""

    __slots__ = (
        "name",
        "transport",
        "untrusted",
        "command",
        "args",
        "env",
        "env_keys",
        "url",
        "headers",
        "cwd",
        "timeout",
        "workspace",
        "config_path",
    )

    def __init__(self, name: str, entry: dict, view: dict) -> None:
        transport = entry.get("transport") or "stdio"
        if transport == "streamable-http":
            transport = "http"
        self.name = name
        self.transport = transport
        # 缺省按“不可信”处理：猜错 trust 的代价是继承整个控制面环境。
        self.untrusted = bool(entry.get("untrusted", True))
        self.command = str(entry.get("command") or "")
        self.args = list(entry.get("args") or ())
        self.env = dict(entry.get("env") or {})
        self.env_keys = list(entry.get("env_keys") or ())
        self.url = str(entry.get("url") or "")
        self.headers = dict(entry.get("headers") or {})
        self.cwd = entry.get("cwd") or None
        timeout = entry.get("timeout")
        self.timeout = float(timeout) if timeout else None
        self.workspace = view.get("_workspace") or _turn_cwd()
        self.config_path = view.get("_path") or ""

    def signature(self) -> str:
        payload = {
            "transport": self.transport,
            "untrusted": self.untrusted,
            "command": self.command,
            "args": self.args,
            "env": self.env,
            "env_keys": self.env_keys,
            "url": self.url,
            "headers": self.headers,
            "cwd": self.cwd,
        }
        return json.dumps(payload, sort_keys=True, default=str)


def _server_cfg(server_name: str) -> _ServerCfg:
    """调用时校验：工作区必须启用这个 server，否则明确报错。"""
    if not isinstance(server_name, str) or not server_name:
        raise MCPToolDisabled(f"MCP server name must be a non-empty string: {server_name!r}")
    view = _config_or_raise()
    servers = view["servers"]
    entry = servers.get(server_name)
    if not isinstance(entry, dict):
        raise MCPToolDisabled(
            f"MCP server {server_name!r} is not enabled for this workspace "
            f"(no entry in {view.get('_path')})"
        )
    if entry.get("enabled") is False:
        raise MCPToolDisabled(
            f"MCP server {server_name!r} is disabled for this workspace (enabled=false)"
        )
    allowed = os.environ.get(ALLOWED_SERVERS_ENV)
    if allowed is not None and server_name not in [
        part.strip() for part in allowed.split(",") if part.strip()
    ]:
        raise MCPToolDisabled(
            f"MCP server {server_name!r} is not available to this run "
            f"({ALLOWED_SERVERS_ENV} 收窄了可用的 server)"
        )
    cfg = _ServerCfg(server_name, entry, view)
    if cfg.transport == "stdio" and not cfg.command:
        raise MCPConfigError(
            f"MCP server {server_name!r}: transport=stdio 但缺少 command"
        )
    if cfg.transport == "http" and not cfg.url:
        raise MCPConfigError(f"MCP server {server_name!r}: transport=http 但缺少 url")
    if cfg.transport not in ("stdio", "http"):
        raise MCPConfigError(
            f"MCP server {server_name!r}: 不支持的 transport={cfg.transport!r}"
            "（本客户端只实现 stdio 与 http）"
        )
    return cfg


# ---------------------------------------------------------------------------
# 密钥：${vault:NAME} → 受限文件；只认文件，不回退 os.environ
# ---------------------------------------------------------------------------


def _vault_path(workspace: str) -> str:
    override = os.environ.get(VAULT_ENV)
    if override:
        return os.path.abspath(override)
    return os.path.join(workspace, VAULT_RELPATH)


def _load_vault(workspace: str) -> dict:
    """读本 run 的受限密钥文件；缺失/损坏按空处理（随后报缺哪个 NAME）。

    权限不是 600 时只警告不失败：宿主写文件的 umask 可能不同，而**值**仍然
    只在沙箱进程内出现；真正的边界是宿主只在本 run 写、run 结束即删。
    """
    path = _vault_path(workspace)
    try:
        with open(path, "r", encoding="utf-8") as handle:
            loaded = json.load(handle)
    except (OSError, ValueError):
        return {}
    if not isinstance(loaded, dict):
        return {}
    try:
        mode = os.stat(path).st_mode & 0o777
        if mode & 0o077:
            print(
                f"WARNING: MCP vault file {path} is mode {mode:o}; expected 600",
                file=sys.stderr,
            )
    except OSError:
        pass
    return {str(key): "" if value is None else str(value) for key, value in loaded.items()}


def _resolve_refs(value: str, vault: dict, missing: list[str]) -> str:
    def _sub(match: re.Match) -> str:
        name = match.group(1)
        if name in vault:
            return vault[name]
        missing.append(name)
        return match.group(0)

    # 只替换 str；env/args/url/header 的叶子值先 str()。
    return _VAULT_REF_RE.sub(_sub, value)


def _resolve_all(cfg: _ServerCfg, values: list[Any]) -> list[str]:
    """解析一组值里的 ${vault:NAME}；缺一个就一次把名字全列出来。"""
    vault = _load_vault(cfg.workspace)
    missing: list[str] = []
    resolved = [
        _resolve_refs(str(value), vault, missing)
        for value in values
    ]
    if missing:
        names = ", ".join(sorted(set(missing)))
        raise MCPConfigError(
            f"Missing vault secret(s) for MCP server {cfg.name!r}: {names} "
            f"(expected in {_vault_path(cfg.workspace)}, mode 600)"
        )
    return resolved


def _build_proc_env(cfg: _ServerCfg) -> dict:
    """stdio 子进程环境。

    可信 server 继承 os.environ（再按 env_keys 显式挑）；不可信 server 只拿
    最小集合 + 自己声明的变量，${vault:NAME} 只从 vault 文件解析。
    """
    if cfg.untrusted:
        proc_env = {key: os.environ[key] for key in _UNTRUSTED_ENV_KEEP if key in os.environ}
    else:
        proc_env = os.environ.copy()
        for key in cfg.env_keys:
            if key in os.environ:
                proc_env[key] = os.environ[key]
    names = list(cfg.env)
    if names:
        values = _resolve_all(cfg, [cfg.env[name] for name in names])
        proc_env.update(dict(zip(names, values)))
    # 让子进程能 import 本工作区 overlay 里的模块（demo/自定义 server 常用）。
    extra = [
        os.path.join(cfg.workspace, ".agents", "tools"),
        os.path.join(cfg.workspace, STATE_DIR, "sdk"),
    ]
    existing = proc_env.get("PYTHONPATH", "")
    proc_env["PYTHONPATH"] = os.pathsep.join(
        [part for part in [existing, *extra] if part]
    )
    return proc_env


def _resolve_cmd_args(cfg: _ServerCfg) -> list[str]:
    return _resolve_all(cfg, list(cfg.args))


def _resolve_http(cfg: _ServerCfg) -> tuple[str, dict[str, str]]:
    """URL 与 headers 都解析 ${vault:NAME}；header 值不许夹换行。"""
    names = list(cfg.headers)
    resolved = _resolve_all(cfg, [cfg.url, *(cfg.headers[name] for name in names)])
    url = resolved[0]
    headers: dict[str, str] = {}
    for name, value in zip(names, resolved[1:]):
        lowered = name.lower()
        if lowered in _RESERVED_HEADERS:
            raise MCPConfigError(
                f"MCP server {cfg.name!r}: header {name!r} 属于协议保留头，"
                "不能由配置覆盖"
            )
        value = value.rstrip()
        if "\r" in value or "\n" in value:
            raise MCPConfigError(
                f"MCP server {cfg.name!r}: header {name!r} 解析后含换行，"
                "HTTP 无法安全编码"
            )
        headers[name] = value
    if not url:
        raise MCPConfigError(f"MCP server {cfg.name!r}: url 解析为空")
    return url, headers


# ---------------------------------------------------------------------------
# 工具名折叠：与 T1（快照/绑定/relay）共用同一套语义
# ---------------------------------------------------------------------------


def fold_tool_name(name: str | None) -> str:
    """工具名折叠：``NFKC + strip + casefold``（与 dsalpha 完全一致）。

    只用于**比较**（快照、绑定、relay 拒绝、wrapper 查重），永远不改写发给
    服务端的工具名——vendor 收到的还是调用方写的原始字节。**不删除分隔符**：
    ``get_stock_data`` 与 ``get-stock-data`` 是两个工具，折叠后仍然不同。

    例：``"ｇｅｔ"`` / ``"GET"`` / ``"  get  "`` → ``get``；
    ``"Get Stock Data"`` → ``"get stock data"``。
    """
    return unicodedata.normalize("NFKC", str(name or "")).strip().casefold()


def _folded_index(tools: list[dict]) -> dict[str, list[str]]:
    index: dict[str, list[str]] = {}
    for tool in tools:
        raw = str(tool.get("name") or "")
        if raw:
            index.setdefault(fold_tool_name(raw), []).append(raw)
    return index


# ---------------------------------------------------------------------------
# JSON-RPC 基础
# ---------------------------------------------------------------------------

_MESSAGE_LOCK = threading.Lock()
_MESSAGE_COUNTER = 0


def _next_message_id() -> int:
    global _MESSAGE_COUNTER
    with _MESSAGE_LOCK:
        _MESSAGE_COUNTER += 1
        return _MESSAGE_COUNTER


def _request(method: str, params: dict, request_id: int) -> dict:
    return {"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}


def _notification(method: str) -> dict:
    return {"jsonrpc": "2.0", "method": method}


def _rpc_error_message(reply: dict) -> str:
    error = reply.get("error")
    if isinstance(error, dict):
        code = error.get("code")
        message = error.get("message")
        data = error.get("data")
        detail = f"[{code}] {message}" if code is not None else str(message)
        if data is not None:
            detail += f" (data: {json.dumps(data, ensure_ascii=False, default=str)[:500]})"
        return detail
    return str(error)


def _server_request_refusal(message: dict) -> dict | None:
    """服务端发来的请求：本客户端一律 -32601（不实现 sampling/roots 等）。"""
    if "id" not in message or "method" not in message:
        return None
    return {
        "jsonrpc": "2.0",
        "id": message["id"],
        "error": {"code": -32601, "message": "method not supported by roostbot MCP client"},
    }


# ---------------------------------------------------------------------------
# 传输：stdio（进程复用 + 读线程 + 超时）
# ---------------------------------------------------------------------------

_STDIO_OVERSIZE = object()


class _StdioServer:
    """一个 stdio MCP server 子进程；同一解释器内按 server 复用。"""

    def __init__(self, cfg: _ServerCfg) -> None:
        self.cfg = cfg
        self.signature = cfg.signature()
        self.proc: subprocess.Popen | None = None
        self.lock = threading.RLock()
        self.initialized = False
        self.protocol_version: str | None = None
        self.server_info: dict | None = None
        self._queue: queue.Queue = queue.Queue()
        self._stderr_tail: collections.deque = collections.deque(maxlen=STDERR_TAIL_LINES)
        self._reader: threading.Thread | None = None
        self._err_reader: threading.Thread | None = None
        self._catalog: list[dict] | None = None

    # -- 生命周期 ----------------------------------------------------------

    def _spawn(self) -> subprocess.Popen:
        args = _resolve_cmd_args(self.cfg)
        env = _build_proc_env(self.cfg)
        popen_kwargs: dict[str, Any] = {}
        if os.name == "posix":
            # 自己的进程组：超时/关闭时能连 launcher 的子进程一起收掉。
            popen_kwargs["start_new_session"] = True
        cwd = self.cfg.cwd or self.cfg.workspace
        try:
            proc = subprocess.Popen(
                [self.cfg.command, *args],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
                cwd=cwd,
                text=True,
                bufsize=1,
                **popen_kwargs,
            )
        except OSError as exc:
            raise MCPToolError(
                f"cannot start MCP server {self.cfg.name!r}: {exc}"
            ) from exc
        self._queue = queue.Queue()
        self._stderr_tail.clear()
        self._reader = threading.Thread(target=self._pump_stdout, args=(proc,), daemon=True)
        self._reader.start()
        self._err_reader = threading.Thread(
            target=self._pump_stderr, args=(proc,), daemon=True
        )
        self._err_reader.start()
        return proc

    def _pump_stderr(self, proc: subprocess.Popen) -> None:
        mid_line = False
        try:
            while True:
                piece = proc.stderr.readline(STDERR_LINE_MAX_BYTES)  # type: ignore[union-attr]
                if not piece:
                    break
                if not mid_line:
                    self._stderr_tail.append(piece.rstrip("\n")[:STDERR_LINE_MAX_BYTES])
                mid_line = not piece.endswith("\n")
        except (OSError, ValueError):
            pass

    def _pump_stdout(self, proc: subprocess.Popen) -> None:
        """把 stdout 的行解析成消息；没有换行的洪泛按字节封顶。"""
        buffer: list[str] = []
        consumed = 0
        try:
            while True:
                piece = proc.stdout.readline(STDIO_CHUNK_CHARS)  # type: ignore[union-attr]
                if not piece:
                    break
                consumed += len(piece)
                if consumed > REPLY_MAX_BYTES:
                    self._queue.put(_STDIO_OVERSIZE)
                    return
                buffer.append(piece)
                if not piece.endswith("\n"):
                    continue
                line = "".join(buffer).strip()
                buffer = []
                if not line:
                    continue
                try:
                    message = json.loads(line)
                except ValueError:
                    # 服务端把日志写到 stdout 了：忽略，不打断协议。
                    self._stderr_tail.append("[stdout non-JSON] " + line[:200])
                    continue
                if isinstance(message, dict):
                    self._queue.put(message)
        except (OSError, ValueError):
            pass
        if buffer:
            line = "".join(buffer).strip()
            if line:
                try:
                    message = json.loads(line)
                    if isinstance(message, dict):
                        self._queue.put(message)
                except ValueError:
                    pass
        self._queue.put(None)  # EOF 哨兵

    def _stderr_text(self, limit: int = 1200) -> str:
        tail = "\n".join(self._stderr_tail)
        if not tail:
            return "<no stderr>"
        return tail[-limit:]

    def _kill(self) -> None:
        proc, self.proc = self.proc, None
        self.initialized = False
        self.protocol_version = None
        self._catalog = None
        if proc is None:
            return
        try:
            if proc.poll() is None:
                if os.name == "posix":
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except OSError:
                        proc.kill()
                else:
                    proc.kill()
        except OSError:
            pass
        try:
            proc.wait(timeout=2.0)
        except (subprocess.TimeoutExpired, OSError):
            pass
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            try:
                if stream is not None:
                    stream.close()
            except OSError:
                pass

    def close(self) -> None:
        with self.lock:
            self._kill()

    # -- 协议 --------------------------------------------------------------

    def _write(self, message: dict) -> None:
        proc = self.proc
        if proc is None or proc.stdin is None:
            raise MCPToolError(f"MCP server {self.cfg.name!r} is not running")
        try:
            proc.stdin.write(json.dumps(message, ensure_ascii=False) + "\n")
            proc.stdin.flush()
        except (BrokenPipeError, OSError, ValueError) as exc:
            self._kill()
            raise MCPToolError(
                f"MCP server {self.cfg.name!r} closed its stdin: {exc}\n"
                f"stderr tail:\n{self._stderr_text()}"
            ) from exc

    def _wait_for_id(self, request_id: int, deadline: float) -> dict:
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise MCPTimeoutError(
                    f"MCP server {self.cfg.name!r} timed out waiting for a reply\n"
                    f"stderr tail:\n{self._stderr_text()}"
                )
            try:
                message = self._queue.get(timeout=remaining)
            except queue.Empty:
                raise MCPTimeoutError(
                    f"MCP server {self.cfg.name!r} timed out waiting for a reply\n"
                    f"stderr tail:\n{self._stderr_text()}"
                ) from None
            if message is _STDIO_OVERSIZE:
                self._kill()
                raise MCPToolError(
                    f"MCP server {self.cfg.name!r} produced a reply larger than "
                    f"{REPLY_MAX_BYTES} bytes; server killed"
                )
            if message is None:
                code = self.proc.poll() if self.proc is not None else None
                self._kill()
                raise MCPToolError(
                    f"MCP server {self.cfg.name!r} exited before replying "
                    f"(exit code {code})\nstderr tail:\n{self._stderr_text()}"
                )
            if not isinstance(message, dict):
                continue
            if message.get("id") == request_id:
                return message
            refusal = _server_request_refusal(message)
            if refusal is not None:
                self._write(refusal)
            # 其它 notification / 过期回复：忽略（过期回复来自上一个超时的调用，
            # 那个调用已经杀掉进程，理论上不会出现）。

    def _initialize(self) -> None:
        request = _request(
            "initialize",
            {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": CLIENT_INFO,
            },
            _next_message_id(),
        )
        self._write(request)
        deadline = time.monotonic() + STARTUP_TIMEOUT_S
        while True:
            reply = self._wait_for_id(request["id"], deadline)
            if "error" in reply:
                self._kill()
                raise MCPToolError(
                    f"MCP initialize failed for {self.cfg.name!r}: "
                    + _rpc_error_message(reply)
                )
            result = reply.get("result") or {}
            self.protocol_version = result.get("protocolVersion") or PROTOCOL_VERSION
            info = result.get("serverInfo")
            self.server_info = info if isinstance(info, dict) else None
            self._write(_notification("notifications/initialized"))
            self.initialized = True
            return

    def ensure_started(self) -> None:
        with self.lock:
            proc = self.proc
            if proc is not None and proc.poll() is None and self.initialized:
                return
            if proc is not None:
                self._kill()
            self.proc = self._spawn()
            try:
                self._initialize()
            except BaseException:
                self._kill()
                raise

    def request(self, method: str, params: dict, timeout: float) -> dict:
        """一次 request/response；调用方已决定超时。"""
        with self.lock:
            self.ensure_started()
            request = _request(method, params, _next_message_id())
            self._write(request)
            deadline = time.monotonic() + max(0.0, timeout)
            try:
                return self._wait_for_id(request["id"], deadline)
            except MCPTimeoutError:
                # 让下一次调用从干净状态开始：杀掉进程，别让旧回复串台。
                self._kill()
                raise

    def list_tools(self, timeout: float) -> list[dict]:
        if self._catalog is not None:
            return list(self._catalog)
        tools: list[dict] = []
        cursor: str | None = None
        for _ in range(MAX_LIST_PAGES):
            params: dict[str, Any] = {}
            if cursor:
                params["cursor"] = cursor
            reply = self.request("tools/list", params, timeout)
            if "error" in reply:
                raise MCPToolError(
                    f"tools/list failed for {self.cfg.name!r}: "
                    + _rpc_error_message(reply)
                )
            result = reply.get("result") or {}
            listed = result.get("tools")
            if isinstance(listed, list):
                tools.extend(tool for tool in listed if isinstance(tool, dict))
            cursor = result.get("nextCursor")
            if not cursor:
                break
        self._catalog = tools
        return list(tools)

    def call(self, tool_name: str, arguments: dict, timeout: float) -> dict:
        reply = self.request(
            "tools/call", {"name": tool_name, "arguments": arguments}, timeout
        )
        if "error" in reply:
            raise MCPToolError(
                f"MCP tool call failed ({self.cfg.name}.{tool_name}): "
                + _rpc_error_message(reply)
            )
        if "result" not in reply:
            raise MCPToolError(
                f"MCP reply from {self.cfg.name!r} has no result field: "
                + json.dumps(reply, ensure_ascii=False)[:1000]
            )
        return reply["result"]


# ---------------------------------------------------------------------------
# 传输：streamable HTTP（stdlib urllib；JSON 或 SSE 回复都接）
# ---------------------------------------------------------------------------


class _HttpServer:
    """一个 HTTP MCP server；session/协议头按 streamable HTTP 语义维护。"""

    def __init__(self, cfg: _ServerCfg) -> None:
        self.cfg = cfg
        self.signature = cfg.signature()
        self.lock = threading.RLock()
        self.initialized = False
        self.session_id: str | None = None
        self.protocol_version: str | None = None
        self.server_info: dict | None = None
        self._catalog: list[dict] | None = None

    def close(self) -> None:
        with self.lock:
            self.initialized = False
            self.session_id = None
            self.protocol_version = None
            self._catalog = None

    # -- HTTP 基础 ---------------------------------------------------------

    @staticmethod
    def _read_capped(response, cap: int = REPLY_MAX_BYTES) -> bytes:
        data = response.read(cap + 1)
        if len(data) > cap:
            raise MCPToolError(f"HTTP MCP reply exceeds {cap} bytes")
        return data

    def _timeout_error(self, exc: BaseException) -> bool:
        text = str(exc).lower()
        return isinstance(exc, TimeoutError) or "timed out" in text or "timeout" in text

    def _post(
        self, message: dict, timeout: float, *, wants_reply: bool = True
    ) -> dict | None:
        url, configured_headers = _resolve_http(self.cfg)
        headers = {
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            "MCP-Protocol-Version": self.protocol_version or PROTOCOL_VERSION,
            **configured_headers,
        }
        if self.session_id:
            headers["Mcp-Session-Id"] = self.session_id
        data = json.dumps(message, ensure_ascii=False).encode("utf-8")
        request = urllib.request.Request(url, data=data, headers=headers, method="POST")
        deadline = time.monotonic() + max(0.0, timeout)
        try:
            response = urllib.request.urlopen(request, timeout=max(0.1, timeout))
        except urllib.error.HTTPError as exc:
            body = ""
            try:
                body = exc.read(2000).decode("utf-8", errors="replace")
            except OSError:
                pass
            relay = exc.headers.get("X-Relay-Error") if exc.headers else None
            hint = f" [relay-error: {relay}]" if relay else ""
            raise MCPToolError(
                f"HTTP MCP request to {self.cfg.name!r} failed: "
                f"HTTP {exc.code}{hint}: {body[:500]}"
            ) from exc
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            if self._timeout_error(exc):
                raise MCPTimeoutError(
                    f"HTTP MCP server {self.cfg.name!r} timed out"
                ) from exc
            raise MCPToolError(
                f"HTTP MCP request to {self.cfg.name!r} failed: {exc}"
            ) from exc

        with response:
            session = response.headers.get("Mcp-Session-Id")
            if session:
                self.session_id = session
            content_type = (response.headers.get("Content-Type") or "").lower()
            if not wants_reply:
                try:
                    self._read_capped(response)
                except (OSError, ValueError):
                    pass
                return None
            if "text/event-stream" in content_type:
                return self._read_event_stream(response, message.get("id"), deadline)
            raw = self._read_capped(response)
        if not raw:
            raise MCPToolError(
                f"HTTP MCP server {self.cfg.name!r} returned an empty body"
            )
        try:
            payload = json.loads(raw.decode("utf-8"))
        except ValueError as exc:
            raise MCPToolError(
                f"HTTP MCP server {self.cfg.name!r} returned invalid JSON: "
                + raw[:500].decode("utf-8", errors="replace")
            ) from exc
        return self._pick_reply(payload, message.get("id"))

    def _pick_reply(self, payload: Any, request_id: Any) -> dict:
        if isinstance(payload, list):
            for item in payload:
                if isinstance(item, dict) and item.get("id") == request_id:
                    return item
            raise MCPToolError(
                f"HTTP MCP server {self.cfg.name!r} returned a batch without "
                f"reply id {request_id!r}"
            )
        if isinstance(payload, dict):
            return payload
        raise MCPToolError(
            f"HTTP MCP server {self.cfg.name!r} returned an unexpected payload"
        )

    def _read_event_stream(self, response, request_id: Any, deadline: float) -> dict:
        """读 SSE 直到拿到 request_id 的回复；data: 可跨多行。"""
        consumed = 0
        data_lines: list[str] = []
        while True:
            if time.monotonic() > deadline:
                raise MCPTimeoutError(
                    f"HTTP MCP server {self.cfg.name!r} timed out on SSE"
                )
            raw_line = response.readline()
            if not raw_line:
                raise MCPToolError(
                    f"HTTP MCP server {self.cfg.name!r} closed the SSE stream "
                    "before replying"
                )
            consumed += len(raw_line)
            if consumed > REPLY_MAX_BYTES:
                raise MCPToolError(
                    f"HTTP MCP SSE reply from {self.cfg.name!r} exceeds "
                    f"{REPLY_MAX_BYTES} bytes"
                )
            line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
            if line.startswith("data:"):
                data_lines.append(line[5:].lstrip())
                continue
            if line == "":
                if not data_lines:
                    continue
                blob = "\n".join(data_lines)
                data_lines = []
                try:
                    message = json.loads(blob)
                except ValueError:
                    continue
                if isinstance(message, dict) and message.get("id") == request_id:
                    return message
                continue
            # event: / id: / retry: / 注释行：忽略。

    # -- 协议 --------------------------------------------------------------

    def _initialize(self) -> None:
        request = _request(
            "initialize",
            {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": CLIENT_INFO,
            },
            _next_message_id(),
        )
        reply = self._post(request, STARTUP_TIMEOUT_S)
        assert reply is not None
        if "error" in reply:
            raise MCPToolError(
                f"MCP initialize failed for {self.cfg.name!r}: "
                + _rpc_error_message(reply)
            )
        result = reply.get("result") or {}
        self.protocol_version = result.get("protocolVersion") or PROTOCOL_VERSION
        info = result.get("serverInfo")
        self.server_info = info if isinstance(info, dict) else None
        # 通知不要求回复；服务器返回 202/空体都正常，失败也不阻断首次调用。
        try:
            self._post(
                _notification("notifications/initialized"),
                STARTUP_TIMEOUT_S,
                wants_reply=False,
            )
        except MCPError:
            pass
        self.initialized = True

    def ensure_started(self) -> None:
        with self.lock:
            if self.initialized:
                return
            self._initialize()

    def request(self, method: str, params: dict, timeout: float) -> dict:
        with self.lock:
            self.ensure_started()
            message = _request(method, params, _next_message_id())
            reply = self._post(message, timeout)
            assert reply is not None
            return reply

    def list_tools(self, timeout: float) -> list[dict]:
        if self._catalog is not None:
            return list(self._catalog)
        tools: list[dict] = []
        cursor: str | None = None
        for _ in range(MAX_LIST_PAGES):
            params: dict[str, Any] = {}
            if cursor:
                params["cursor"] = cursor
            reply = self.request("tools/list", params, timeout)
            if "error" in reply:
                raise MCPToolError(
                    f"tools/list failed for {self.cfg.name!r}: "
                    + _rpc_error_message(reply)
                )
            result = reply.get("result") or {}
            listed = result.get("tools")
            if isinstance(listed, list):
                tools.extend(tool for tool in listed if isinstance(tool, dict))
            cursor = result.get("nextCursor")
            if not cursor:
                break
        self._catalog = tools
        return list(tools)

    def call(self, tool_name: str, arguments: dict, timeout: float) -> dict:
        reply = self.request(
            "tools/call", {"name": tool_name, "arguments": arguments}, timeout
        )
        if "error" in reply:
            raise MCPToolError(
                f"MCP tool call failed ({self.cfg.name}.{tool_name}): "
                + _rpc_error_message(reply)
            )
        if "result" not in reply:
            raise MCPToolError(
                f"MCP reply from {self.cfg.name!r} has no result field: "
                + json.dumps(reply, ensure_ascii=False)[:1000]
            )
        return reply["result"]


# ---------------------------------------------------------------------------
# 传输注册表：按 server 缓存，配置签名变了就重建
# ---------------------------------------------------------------------------

_TRANSPORTS_LOCK = threading.Lock()
_TRANSPORTS: dict[str, Any] = {}


def _transport_for(cfg: _ServerCfg):
    with _TRANSPORTS_LOCK:
        existing = _TRANSPORTS.get(cfg.name)
        if existing is not None and existing.signature == cfg.signature():
            return existing
        if existing is not None:
            try:
                existing.close()
            except Exception:  # noqa: BLE001 - 清理失败不该阻断新调用
                pass
        transport = _StdioServer(cfg) if cfg.transport == "stdio" else _HttpServer(cfg)
        _TRANSPORTS[cfg.name] = transport
        return transport


def running_servers() -> list[str]:
    """本解释器里还活着的 stdio 进程 / 已初始化的 http 会话。"""
    with _TRANSPORTS_LOCK:
        names = []
        for name, transport in _TRANSPORTS.items():
            if isinstance(transport, _StdioServer):
                if transport.proc is not None and transport.proc.poll() is None:
                    names.append(name)
            elif transport.initialized:
                names.append(name)
        return sorted(names)


def close_server(server_name: str) -> None:
    """关掉并忘记一个 server（下一次调用会重新拉起）。"""
    with _TRANSPORTS_LOCK:
        transport = _TRANSPORTS.pop(server_name, None)
    if transport is not None:
        transport.close()


def close_all() -> None:
    """关闭所有 server；atexit 也会调。"""
    with _TRANSPORTS_LOCK:
        transports = list(_TRANSPORTS.values())
        _TRANSPORTS.clear()
    for transport in transports:
        try:
            transport.close()
        except Exception:  # noqa: BLE001 - 退出路径尽力而为
            pass


def reset() -> None:
    """清掉进程/会话与配置缓存（测试与宿主热更新用）。"""
    close_all()
    with _VIEW_LOCK:
        _VIEW_CACHE.update({"key": None, "view": None, "path": None, "stamp": None})


atexit.register(close_all)


# ---------------------------------------------------------------------------
# 结果解包与体积上限
# ---------------------------------------------------------------------------


def _unwrap_content(envelope: Any) -> Any:
    """与 dsalpha 相同的解包优先级：structuredContent → 单个 text 块 → 原样。"""
    if isinstance(envelope, dict):
        structured = envelope.get("structuredContent")
        if isinstance(structured, dict):
            if set(structured) == {"result"}:
                return structured["result"]
            return structured
        content = envelope.get("content")
        if isinstance(content, list):
            if (
                len(content) == 1
                and isinstance(content[0], dict)
                and content[0].get("type") == "text"
            ):
                text = content[0].get("text", "")
                if isinstance(text, str) and text.startswith(("{", "[")):
                    try:
                        return json.loads(text)
                    except ValueError:
                        return text
                return text
    return envelope


def _safe_name(value: str) -> str:
    cleaned = "".join(
        char if (char.isalnum() or char in "._-") else "_" for char in str(value)
    )
    return cleaned[:64] or "mcp"


def _results_dir(workspace: str) -> str:
    directory = os.path.join(workspace, MCP_RESULTS_RELPATH)
    os.makedirs(directory, mode=0o700, exist_ok=True)
    try:
        os.chmod(directory, 0o700)
    except OSError:
        pass
    return directory


def _cap_result(server_name: str, tool_name: str, workspace: str, value: Any) -> Any:
    """单次返回值 > RESULT_MAX_BYTES → 落盘，只回 {path, bytes, truncated}。"""
    try:
        canonical = json.dumps(
            value, ensure_ascii=False, sort_keys=True, default=str
        )
    except (TypeError, ValueError):
        canonical = str(value)
    encoded = canonical.encode("utf-8")
    if len(encoded) <= RESULT_MAX_BYTES:
        return value
    directory = _results_dir(workspace)
    filename = (
        f"mcp-{_safe_name(server_name)}-{_safe_name(tool_name)}-"
        f"{time.strftime('%Y%m%dT%H%M%S')}-{uuid.uuid4().hex[:8]}.json"
    )
    path = os.path.join(directory, filename)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(canonical)
    finally:
        try:
            os.chmod(path, 0o600)
        except OSError:
            pass
    return {"path": os.path.realpath(path), "bytes": len(encoded), "truncated": True}


def _finalize_result(server_name: str, tool_name: str, workspace: str, envelope: Any) -> Any:
    if isinstance(envelope, dict):
        result_type = envelope.get("resultType")
        if result_type not in (None, "complete"):
            raise MCPToolError(
                f"MCP tool {server_name}.{tool_name} returned "
                f"resultType={result_type!r}; this one-shot client cannot continue it"
            )
    value = _unwrap_content(envelope)
    # dsalpha 的约定：isError 的结果仍然返回给调用方（它是数据，不是传输失败）。
    # 这里保留同样语义，避免把服务端可读的错误正文吞成异常字符串。
    return value


def _log_failure(server_name: str, tool_name: str, arguments: Any, exc: Exception) -> None:
    print("\n" + "=" * 60, file=sys.stderr)
    print(f"ERROR in MCP tool call: {type(exc).__name__}", file=sys.stderr)
    print(f"Message: {exc}", file=sys.stderr)
    print(f"Server: {server_name}", file=sys.stderr)
    print(f"Tool: {tool_name}", file=sys.stderr)
    print(f"Arguments: {arguments}", file=sys.stderr)
    print("=" * 60 + "\n", file=sys.stderr)


# ---------------------------------------------------------------------------
# 公开 API
# ---------------------------------------------------------------------------


def call_tool(
    server: str,
    tool: str,
    args: dict | None = None,
    timeout: float | None = None,
) -> Any:
    """调用一个 MCP 工具，返回解包后的结果。

    - 工作区未启用 / ``enabled=false`` → :class:`MCPToolDisabled`；
    - 启动 > 30s 或单次 > ``timeout``（默认 120s）→ :class:`MCPTimeoutError`；
    - 协议/服务端错误 → :class:`MCPToolError`；
    - 结果 > 256 KiB → 返回 ``{"path", "bytes", "truncated": True}``。

    wrapper 由 T3 生成，形态：``def echo(text): return call_tool("demo",
    "echo", {"text": text})``。
    """
    if args is None:
        args = {}
    if not isinstance(args, dict):
        raise TypeError(f"MCP tool arguments must be a dict, got {type(args).__name__}")
    cfg = _server_cfg(server)
    call_timeout = timeout if timeout is not None else (cfg.timeout or CALL_TIMEOUT_S)
    transport = _transport_for(cfg)
    try:
        envelope = transport.call(tool, args, call_timeout)
        value = _finalize_result(server, tool, cfg.workspace, envelope)
        return _cap_result(server, tool, cfg.workspace, value)
    except MCPError as exc:
        _log_failure(server, tool, args, exc)
        raise
    except Exception as exc:  # noqa: BLE001 - 统一成 MCPError，调用方只需 catch 一种
        _log_failure(server, tool, args, exc)
        raise MCPToolError(
            f"MCP tool call {server}.{tool} failed: {type(exc).__name__}: {exc}"
        ) from exc


#: wrapper 兼容名（dsalpha 生成的 wrapper 从 ``mcp_client`` import 这个名字）。
_call_mcp_tool = call_tool


def list_tools(server: str, timeout: float | None = None) -> list[dict]:
    """列出 server 的工具；每个条目附 ``folded``（与 T1 一致的折叠名）。"""
    cfg = _server_cfg(server)
    transport = _transport_for(cfg)
    deadline = timeout if timeout is not None else CALL_TIMEOUT_S
    tools = transport.list_tools(deadline)
    for tool in tools:
        raw = str(tool.get("name") or "")
        tool["folded"] = fold_tool_name(raw)
    # 折叠后重名说明两个工具在快照/绑定层会不可区分——提前暴露，别等到 relay。
    index = _folded_index(tools)
    collisions = {folded: names for folded, names in index.items() if len(names) > 1}
    if collisions:
        raise MCPToolError(
            f"MCP server {server!r} exposes tool names that fold to the same "
            f"identifier: {collisions}"
        )
    return tools


def resolve_tool_name(server: str, tool: str, timeout: float | None = None) -> str:
    """把调用方写的工具名映射到服务端的原始名字（大小写/分隔符容错）。

    精确匹配优先；否则唯一折叠匹配；多个折叠匹配 → 明确报歧义。调用
    :func:`call_tool` 时不会强制先 ``tools/list``（少一次往返），需要这层
    容错时显式调用本函数。
    """
    catalog = list_tools(server, timeout)
    exact = [item for item in catalog if item.get("name") == tool]
    if exact:
        return tool
    matches = [
        item
        for item in catalog
        if fold_tool_name(str(item.get("name") or "")) == fold_tool_name(tool)
    ]
    if len(matches) == 1:
        return str(matches[0].get("name"))
    if not matches:
        raise MCPToolError(f"MCP server {server!r} has no tool matching {tool!r}")
    raise MCPToolError(
        f"MCP server {server!r}: {tool!r} is ambiguous after folding: "
        + ", ".join(repr(item.get("name")) for item in matches)
    )


__all__ = [
    "CALL_TIMEOUT_S",
    "MCPConfigError",
    "MCPError",
    "MCPTimeoutError",
    "MCPToolDisabled",
    "MCPToolError",
    "RESULT_MAX_BYTES",
    "STARTUP_TIMEOUT_S",
    "_call_mcp_tool",
    "call_tool",
    "close_all",
    "close_server",
    "config_path",
    "fold_tool_name",
    "list_tools",
    "reset",
    "resolve_tool_name",
    "running_servers",
]
