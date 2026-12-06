//! **沙箱内** stdio MCP ↔ 控制面 exec/file 桥（issue #87）。
//!
//! # 为什么不是控制面 spawn
//!
//! issue 要求 `uvx aktools-mcp` 跑在**沙箱里**，控制面只做 exec 桥。控制面
//! **不** `Command::new` 任何 MCP 进程；所有进程都由 `ExecServer` 在沙箱执行面
//! 启动。
//!
//! # 现有能力与卡点
//!
//! `ExecServer` 只有**一次性** `exec`（`ExecRequest → ExecResult`，stdin 是
//! `/dev/null`，没有持久 stdio / session）。所以不能直接对着沙箱里的子进程写
//! stdin。这里的 v1 方案：
//!
//! 1. 控制面把 `daemon.py` + `server.json` 用 `write_file` 写进沙箱；
//! 2. `exec(["python3", daemon.py, "start"])` 在沙箱里拉起**常驻 daemon**，
//!    daemon 再 spawn `uvx …` 并持有它的 stdin/stdout；
//! 3. 控制面把 JSON-RPC 请求写到沙箱 `in/<id>.json`，daemon 转发给 MCP 子进程，
//!    把回复写到 `out/<id>.json`；控制面轮询 `read_file` 取回复。
//!
//! 这是 exec/file 桥，不是真正的 stdio 流：**卡点是 `ExecServer` 没有持久
//! stdin/stdout 会话**。要做成流式需要给 provider 加 `open_session` 一类能力
//! （docker `exec -i` / daytona 的流式 process API），不在本 issue 的现有面里。
//! 该限制写进 PR，不假装已经完成。
//!
//! 桥要求沙箱镜像里有 `python3`（roostbot-sandbox 镜像有；debian:bookworm-slim
//! 默认镜像没有）。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use roostbot_policy::SandboxPolicy;
use roostbot_ports::{ExecError, ExecRequest, ExecServer};
use roostbot_store::SnapshotToolDraft;
use serde_json::{Map, Value, json};
use thiserror::Error;
use tokio::sync::OnceCell;

/// 一次请求写文件 + 轮询回复的总超时（工具调用；发现用更短的）。
pub const BRIDGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// 轮询回复的间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(25);
/// 沙箱里的 spool 根（相对工作区）。
const SPOOL_REL: &str = ".roostbot/mcp-sidecar";
/// 每起一个 daemon 自增一次，用于给 spool 目录生成唯一后缀。
static BRIDGE_GENERATION: AtomicU64 = AtomicU64::new(0);
/// 存活探测（daemon ping）的超时。
const DAEMON_PING_TIMEOUT: Duration = Duration::from_millis(1_000);
/// 新 daemon 就绪（能消费 spool 请求）的最长等待。
const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("沙箱执行失败: {0}")]
    Exec(String),
    #[error("写沙箱文件失败: {0}")]
    Write(String),
    #[error("读沙箱文件失败: {0}")]
    Read(String),
    #[error("stdio MCP 回复超时")]
    Timeout,
    #[error("stdio MCP 返回了非法 JSON: {0}")]
    Json(String),
    #[error("stdio MCP 错误: {0}")]
    Rpc(String),
}

/// 一次沙箱内发现的结果：工具 + server 自报身份（P3 的缓存/观测用）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BridgeDiscovery {
    pub tools: Vec<SnapshotToolDraft>,
    /// `initialize.result.serverInfo.name`（server 自报，可空）。
    pub server_name: String,
    /// `initialize.result.serverInfo.version`（server 自报，可空）。
    pub server_version: String,
}

/// 控制面拿到的沙箱执行面（进程只能从这里起）。
#[derive(Clone)]
pub struct SidecarSandbox {
    pub exec: Arc<dyn ExecServer>,
    /// 沙箱里的工作区 cwd（spool 落在这里）。
    pub cwd: String,
}

impl std::fmt::Debug for SidecarSandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarSandbox")
            .field("cwd", &self.cwd)
            .finish_non_exhaustive()
    }
}

/// 沙箱内 daemon：持有 MCP 子进程的 stdin/stdout，轮询 spool 目录。
const DAEMON_PY: &str = r#"import json, os, queue, subprocess, sys, threading, time

BASE = os.path.dirname(os.path.abspath(__file__))
IN = os.path.join(BASE, "in")
OUT = os.path.join(BASE, "out")
SERVER = os.path.join(BASE, "server.json")
LOG = os.path.join(BASE, "daemon.log")
STOP = os.path.join(BASE, "stop")

def write_json(path, value):
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        json.dump(value, handle)
    os.replace(tmp, path)

def error_reply(request_id, message):
    return {"jsonrpc": "2.0", "id": request_id,
            "error": {"code": -32603, "message": message}}

def start():
    os.makedirs(IN, exist_ok=True)
    os.makedirs(OUT, exist_ok=True)
    log = open(LOG, "ab", buffering=0)
    proc = subprocess.Popen(
        [sys.executable, os.path.abspath(__file__), "run"],
        stdin=subprocess.DEVNULL, stdout=log, stderr=log,
        cwd=BASE, start_new_session=True)
    print(proc.pid)

def run():
    with open(SERVER, "r", encoding="utf-8") as handle:
        cfg = json.load(handle)
    env = os.environ.copy()
    env.update(cfg.get("env") or {})
    env.setdefault("HOME", cfg.get("cwd") or BASE)
    stderr = open(os.path.join(BASE, "server.log"), "ab", buffering=0)
    proc = subprocess.Popen(
        [cfg["command"]] + list(cfg.get("args") or []),
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr,
        text=True, bufsize=1, cwd=cfg.get("cwd") or BASE, env=env)
    os.makedirs(IN, exist_ok=True)
    os.makedirs(OUT, exist_ok=True)

    replies = queue.Queue()

    def read_stdout():
        try:
            for line in proc.stdout:
                replies.put(line)
        finally:
            replies.put(None)

    def watchdog():
        # 控制面替换/放弃这个 daemon 时写 `stop`。主循环可能正卡在 MCP 回复上，
        # 独立线程保证能退出（并带走子进程）。
        while True:
            if os.path.exists(STOP):
                try: os.kill(proc.pid, 9)
                except OSError: pass
                os._exit(0)
            time.sleep(0.5)

    threading.Thread(target=read_stdout, daemon=True).start()
    threading.Thread(target=watchdog, daemon=True).start()

    def service_pings():
        # 等待 MCP 回复期间也要回存活探测：daemon 串行处理业务请求，如果只在
        # 主循环顶部回 ping，长调用（最长 120s）会被误判成 daemon 已退出。
        try:
            names = sorted(n for n in os.listdir(IN) if n.endswith(".json"))
        except OSError:
            return
        for name in names:
            path = os.path.join(IN, name)
            try:
                with open(path, "r", encoding="utf-8") as handle:
                    message = json.load(handle)
            except (OSError, ValueError):
                continue
            if message.get("method") != "roostbot/ping":
                continue
            write_json(os.path.join(OUT, name),
                       {"jsonrpc": "2.0", "id": message.get("id"),
                        "result": {"alive": True, "pid": os.getpid()}})
            try: os.unlink(path)
            except OSError: pass

    while True:
        service_pings()
        try:
            names = sorted(n for n in os.listdir(IN) if n.endswith(".json"))
        except OSError:
            names = []
        for name in names:
            path = os.path.join(IN, name)
            try:
                with open(path, "r", encoding="utf-8") as handle:
                    message = json.load(handle)
            except (OSError, ValueError):
                try: os.unlink(path)
                except OSError: pass
                continue
            if message.get("method") == "roostbot/ping":
                write_json(os.path.join(OUT, name),
                           {"jsonrpc": "2.0", "id": message.get("id"),
                            "result": {"alive": True, "pid": os.getpid()}})
                try: os.unlink(path)
                except OSError: pass
                continue
            request_id = message.get("id")
            try:
                proc.stdin.write(json.dumps(message) + "\n")
                proc.stdin.flush()
            except (BrokenPipeError, OSError, ValueError) as exc:
                if request_id is not None:
                    write_json(os.path.join(OUT, name), error_reply(request_id, str(exc)))
                try: os.unlink(path)
                except OSError: pass
                continue
            if request_id is None:
                try: os.unlink(path)
                except OSError: pass
                continue
            reply = None
            deadline = time.time() + 120
            while time.time() < deadline:
                service_pings()
                try:
                    line = replies.get(timeout=0.05)
                except queue.Empty:
                    continue
                if line is None:
                    reply = error_reply(request_id, "stdio server exited")
                    break
                try:
                    candidate = json.loads(line)
                except ValueError:
                    continue
                if candidate.get("method") is not None:
                    continue  # server-initiated request/notification: 本桥不支持
                if candidate.get("id") == request_id:
                    reply = candidate
                    break
            if reply is None:
                reply = error_reply(request_id, "stdio server reply timeout")
            write_json(os.path.join(OUT, name), reply)
            try: os.unlink(path)
            except OSError: pass
        if proc.poll() is not None:
            # 子进程退出：把剩余请求统一回错，然后退出（控制面下一回合会重启）。
            for name in os.listdir(IN) if os.path.isdir(IN) else []:
                if not name.endswith(".json"):
                    continue
                path = os.path.join(IN, name)
                try:
                    with open(path, "r", encoding="utf-8") as handle:
                        message = json.load(handle)
                except (OSError, ValueError):
                    continue
                if message.get("id") is not None:
                    write_json(os.path.join(OUT, name),
                               error_reply(message.get("id"), "stdio server exited"))
                try: os.unlink(path)
                except OSError: pass
            return
        time.sleep(0.02)

if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "start":
        start()
    elif len(sys.argv) > 1 and sys.argv[1] == "run":
        run()
    else:
        raise SystemExit("usage: daemon.py start|run")"#;

/// 一个跑在沙箱里的 stdio MCP 桥。
pub struct SandboxStdioBridge {
    exec: Arc<dyn ExecServer>,
    base: String,
    seq: AtomicU64,
    initialized: OnceCell<()>,
    /// `initialize` 回包里的 `serverInfo`（一次进程生命周期内固定）。
    server_info: OnceCell<(String, String)>,
}

impl std::fmt::Debug for SandboxStdioBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxStdioBridge")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl SandboxStdioBridge {
    /// 把 daemon 与 server 配置写进沙箱，并 `exec` 拉起 daemon。
    ///
    /// `command`/`args`/`env` 来自包清单；进程由 `exec` 在沙箱里 spawn。
    pub async fn start(
        sandbox: &SidecarSandbox,
        key: &str,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Self, BridgeError> {
        // 每次启动用**独立的 spool 目录**：替换失效进程时，新 daemon 不能和
        // 旧 daemon / 旧回合遗留的 `in/*.json` 抢同一个目录。
        let generation = BRIDGE_GENERATION.fetch_add(1, Ordering::Relaxed);
        let base = format!(
            "{}/{}/{}-{}-{}",
            sandbox.cwd.trim_end_matches('/'),
            SPOOL_REL,
            sanitize(key),
            std::process::id(),
            generation
        );
        let policy = SandboxPolicy::DangerFullAccess;
        sandbox
            .exec
            .write_file(&format!("{base}/daemon.py"), DAEMON_PY, &policy)
            .await
            .map_err(|err| BridgeError::Write(err.to_string()))?;
        let mut env_obj = Map::new();
        for (key, value) in env {
            env_obj.insert(key.clone(), Value::String(value.clone()));
        }
        let config = json!({
            "command": command,
            "args": args,
            "env": env_obj,
            "cwd": sandbox.cwd,
        });
        sandbox
            .exec
            .write_file(
                &format!("{base}/server.json"),
                &serde_json::to_string(&config).unwrap_or_default(),
                &policy,
            )
            .await
            .map_err(|err| BridgeError::Write(err.to_string()))?;
        let result = sandbox
            .exec
            .exec(ExecRequest {
                command: vec![
                    "python3".to_owned(),
                    format!("{base}/daemon.py"),
                    "start".to_owned(),
                ],
                cwd: Some(sandbox.cwd.clone()),
                env: Vec::new(),
                timeout_ms: 15_000,
                policy: SandboxPolicy::DangerFullAccess,
            })
            .await
            .map_err(|err| BridgeError::Exec(err.to_string()))?;
        if result.exit_code != 0 {
            return Err(BridgeError::Exec(format!(
                "daemon start exit {}: {}",
                result.exit_code,
                result.stderr.trim()
            )));
        }
        Ok(Self {
            exec: Arc::clone(&sandbox.exec),
            base,
            seq: AtomicU64::new(0),
            initialized: OnceCell::new(),
            server_info: OnceCell::new(),
        })
    }

    /// daemon 还活着吗（能消费 spool 请求）。
    ///
    /// 用 ping 而不是标记文件：daemon 被异常终止（SIGKILL）时不会留下"看起来
    /// 还活"的残留，缓存命中时据此决定是否替换。daemon 在等 MCP 回复的长调用
    /// 期间也会服务 ping（见 `service_pings`），不会把"忙"误判成"已退出"。
    pub async fn is_alive(&self) -> bool {
        self.ping(DAEMON_PING_TIMEOUT).await
    }

    /// 让 daemon 主动退出（`stop` 由独立 watchdog 线程处理，不依赖主循环）。
    ///
    /// 用于替换失效缓存、以及启动就绪超时后的清理：避免留下一个没人用的
    /// daemon 和它的 MCP 子进程。
    /// 让 daemon 主动退出（一次性发现用完就停，不留下没人用的子进程）。
    pub async fn stop(&self) {
        self.request_stop().await;
    }

    async fn request_stop(&self) {
        let _ = self
            .exec
            .write_file(
                &format!("{}/stop", self.base),
                "1",
                &SandboxPolicy::DangerFullAccess,
            )
            .await;
    }

    /// 发一次 `roostbot/ping`（daemon 直接回，不经过 MCP 子进程）。
    async fn ping(&self, timeout: Duration) -> bool {
        self.request(
            json!({"jsonrpc": "2.0", "id": 0, "method": "roostbot/ping", "params": {}}),
            timeout,
        )
        .await
        .is_ok()
    }

    /// 启动后等待 daemon 就绪；返回 false = 超时。
    ///
    /// `start` 只保证 exec 成功返回；spool 目录由 daemon 自己建，所以**第一次
    /// 写请求之前**必须等它开始消费（缓存复用与一次性发现都要）。
    pub async fn wait_ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.ping(Duration::from_millis(300)).await {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// 测试用：ping 回复里的 daemon PID（用来模拟异常终止）。
    #[cfg(test)]
    async fn daemon_pid(&self) -> Option<u32> {
        let reply = self
            .request(
                json!({"jsonrpc": "2.0", "id": 0, "method": "roostbot/ping", "params": {}}),
                DAEMON_PING_TIMEOUT,
            )
            .await
            .ok()?;
        reply
            .get("result")?
            .get("pid")?
            .as_u64()
            .map(|pid| pid as u32)
    }

    fn next_name(&self) -> String {
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        format!("q-{n:08}-{}", std::process::id())
    }

    async fn write_request(&self, name: &str, message: &Value) -> Result<(), BridgeError> {
        self.exec
            .write_file(
                &format!("{}/in/{name}.json", self.base),
                &serde_json::to_string(message)
                    .map_err(|err| BridgeError::Json(err.to_string()))?,
                &SandboxPolicy::DangerFullAccess,
            )
            .await
            .map_err(|err| BridgeError::Write(err.to_string()))
    }

    async fn await_reply(&self, name: &str, timeout: Duration) -> Result<Value, BridgeError> {
        let path = format!("{}/out/{name}.json", self.base);
        let deadline = Instant::now() + timeout;
        loop {
            match self
                .exec
                .read_file(&path, &SandboxPolicy::DangerFullAccess)
                .await
            {
                Ok(text) => {
                    return serde_json::from_str(&text)
                        .map_err(|err| BridgeError::Json(err.to_string()));
                }
                Err(_) if Instant::now() < deadline => {
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
                Err(err) => {
                    return Err(match err {
                        ExecError::Timeout(_) => BridgeError::Timeout,
                        other => BridgeError::Read(other.to_string()),
                    });
                }
            }
        }
    }

    /// 发一条带 id 的 JSON-RPC 并等回复。
    pub async fn request(&self, message: Value, timeout: Duration) -> Result<Value, BridgeError> {
        let name = self.next_name();
        self.write_request(&name, &message).await?;
        self.await_reply(&name, timeout).await
    }

    /// 发一条 notification（不等回复）。
    pub async fn notify(&self, message: Value) -> Result<(), BridgeError> {
        let name = self.next_name();
        self.write_request(&name, &message).await
    }

    /// `initialize` + `notifications/initialized` + `tools/list`。
    ///
    /// 只初始化一次（同一沙箱进程内）；后续回合直接 `tools/list`。
    pub async fn tools_list(
        &self,
        timeout: Duration,
    ) -> Result<Vec<SnapshotToolDraft>, BridgeError> {
        self.tools_list_with_startup(timeout, timeout).await
    }

    /// 同 [`Self::tools_list`]，但首次 `initialize` 用更长的 `startup` 超时。
    ///
    /// `uvx` / `npx` 首次启动要下载依赖，比本机进程慢得多；`startup` 只作用于
    /// 初始化握手，成功后不再使用。**失败不标记为已初始化**，后续调用可以重试。
    pub async fn tools_list_with_startup(
        &self,
        timeout: Duration,
        startup: Duration,
    ) -> Result<Vec<SnapshotToolDraft>, BridgeError> {
        Ok(self.discover_with_startup(timeout, startup).await?.tools)
    }

    /// 完整发现：`initialize` + `tools/list`（按 `nextCursor` 翻页），带上
    /// `annotations.readOnlyHint` 与 server 自报身份（issue #256）。
    ///
    /// 工具数 / schema 字符上限与 HTTP 发现共用同一组常量：一个异常 server
    /// 不能把缓存和 prompt 撑爆。
    pub async fn discover_with_startup(
        &self,
        timeout: Duration,
        startup: Duration,
    ) -> Result<BridgeDiscovery, BridgeError> {
        // 并发发现共享一次成功的握手；失败时 OnceCell 保持为空，可以重试。
        self.initialized
            .get_or_try_init(|| async {
                let init = self
                    .request(
                        json!({
                            "jsonrpc": "2.0", "id": 1, "method": "initialize",
                            "params": {
                                "protocolVersion": "2025-06-18",
                                "capabilities": {},
                                "clientInfo": {"name": "roostbot-sidecar", "version": "1.0.0"}
                            }
                        }),
                        startup,
                    )
                    .await?;
                if let Some(error) = init.get("error") {
                    return Err(BridgeError::Rpc(format!("initialize 失败: {error}")));
                }
                let result = init.get("result");
                let name = result
                    .and_then(|result| result.get("serverInfo"))
                    .and_then(|info| info.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let version = result
                    .and_then(|result| result.get("serverInfo"))
                    .and_then(|info| info.get("version"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let _ = self.server_info.set((name, version));
                self.notify(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                    .await
            })
            .await?;

        let (server_name, server_version) = self.server_info.get().cloned().unwrap_or_default();
        let mut cursor: Option<String> = None;
        let mut drafts: Vec<SnapshotToolDraft> = Vec::new();
        let mut schema_chars = 0_usize;
        for page in 0..8_u64 {
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }));
            let reply = self
                .request(
                    json!({"jsonrpc": "2.0", "id": 2 + page, "method": "tools/list", "params": params}),
                    timeout,
                )
                .await?;
            if let Some(error) = reply.get("error") {
                return Err(BridgeError::Rpc(error.to_string()));
            }
            let result = reply
                .get("result")
                .ok_or_else(|| BridgeError::Rpc("tools/list 回复缺 result".to_owned()))?;
            let tools = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| BridgeError::Rpc("tools/list 回复缺 result.tools".to_owned()))?;
            for tool in tools {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if name.trim().is_empty() {
                    continue;
                }
                if drafts.len() >= crate::mcp_oauth::MAX_DISCOVERY_TOOLS {
                    tracing::warn!(
                        cap = crate::mcp_oauth::MAX_DISCOVERY_TOOLS,
                        "沙箱 stdio tools/list 超过工具数上限；其余条目不再缓存"
                    );
                    return Ok(BridgeDiscovery {
                        tools: drafts,
                        server_name,
                        server_version,
                    });
                }
                let entry_chars = serde_json::to_string(tool).map_or(0, |raw| raw.len());
                if schema_chars.saturating_add(entry_chars)
                    > crate::mcp_oauth::MAX_DISCOVERY_SCHEMA_CHARS
                {
                    tracing::warn!(
                        cap = crate::mcp_oauth::MAX_DISCOVERY_SCHEMA_CHARS,
                        "沙箱 stdio tools/list 超过 schema 字符上限；其余条目不再缓存"
                    );
                    return Ok(BridgeDiscovery {
                        tools: drafts,
                        server_name,
                        server_version,
                    });
                }
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let schema = tool
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"}));
                let read_only = tool
                    .get("annotations")
                    .and_then(|annotations| annotations.get("readOnlyHint"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                schema_chars = schema_chars.saturating_add(entry_chars);
                drafts.push(
                    SnapshotToolDraft::new(name, description, schema).with_read_only(read_only),
                );
            }
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok(BridgeDiscovery {
            tools: drafts,
            server_name,
            server_version,
        })
    }

    /// 调一个远端工具，返回文本（与 `PresetMcpTool` 同一解包口径）。
    pub async fn call_tool(
        &self,
        remote_name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<String, BridgeError> {
        let reply = self
            .request(
                json!({
                    "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": {"name": remote_name, "arguments": arguments}
                }),
                timeout,
            )
            .await?;
        if let Some(error) = reply.get("error") {
            return Err(BridgeError::Rpc(error.to_string()));
        }
        let result = reply
            .get("result")
            .cloned()
            .ok_or_else(|| BridgeError::Rpc("tools/call 回复缺 result".to_owned()))?;
        Ok(unwrap_content(&result))
    }
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// 与 `assets/mcp/mcp_client.py` / `PresetMcpTool` 同口径：structuredContent →
/// 单个 text 块 → 原样 JSON。
fn unwrap_content(result: &Value) -> String {
    if let Some(structured) = result.get("structuredContent") {
        return structured.to_string();
    }
    if let Some(content) = result.get("content").and_then(Value::as_array)
        && content.len() == 1
        && content[0].get("type").and_then(Value::as_str) == Some("text")
    {
        return content[0]
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
    }
    result.to_string()
}

/// 工具执行体：工具面在控制面，执行经 sandbox bridge。
#[derive(Debug)]
pub struct SandboxMcpTool {
    server: String,
    spec: ToolSpec,
    bridge: Arc<SandboxStdioBridge>,
    remote_name: String,
    requires_approval: bool,
}

impl SandboxMcpTool {
    #[must_use]
    pub fn new(
        server: &str,
        spec: ToolSpec,
        bridge: Arc<SandboxStdioBridge>,
        remote_name: impl Into<String>,
        requires_approval: bool,
    ) -> Self {
        Self {
            server: server.to_owned(),
            spec,
            bridge,
            remote_name: remote_name.into(),
            requires_approval,
        }
    }
}

#[async_trait]
impl Tool for SandboxMcpTool {
    fn mcp_server_name(&self) -> Option<&str> {
        Some(&self.server)
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn requires_approval(&self) -> bool {
        self.requires_approval
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        crate::mcp_args::validate_mcp_arguments(&self.spec.name, &self.spec.parameters, &args)?;
        let text = self
            .bridge
            .call_tool(&self.remote_name, args, BRIDGE_REQUEST_TIMEOUT)
            .await
            .map_err(|err| ToolError::Failed(format!("sandbox MCP: {err}")))?;
        Ok(ToolOutput::text(text))
    }
}

/// 按（工作区 cwd + pack/server）复用桥；同一沙箱进程只起一个 daemon。
pub struct StdioBridgeManager {
    bridges: Mutex<BTreeMap<String, Arc<SandboxStdioBridge>>>,
    /// 串行化"检查缓存 + 启动"：同一 key 被并发回合请求时也只起一个 daemon。
    starts: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for StdioBridgeManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdioBridgeManager").finish_non_exhaustive()
    }
}

impl Default for StdioBridgeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl StdioBridgeManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            bridges: Mutex::new(BTreeMap::new()),
            starts: tokio::sync::Mutex::new(()),
        }
    }

    /// 已有且存活就复用；否则在沙箱里启动。**不持锁跨 await**。
    ///
    /// 缓存命中时要先确认 daemon 还活着：进程退出后 spool 目录没人消费，
    /// 继续复用缓存桥会让这个 server 在进程生命周期内一直失败。失效条目只
    /// 驱逐当前 key，不影响其他进程。
    pub async fn get_or_start(
        &self,
        sandbox: &SidecarSandbox,
        key: &str,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Arc<SandboxStdioBridge>, BridgeError> {
        let map_key = format!("{}::{key}", sandbox.cwd);
        if let Some(bridge) = self.reusable(&map_key).await {
            return Ok(bridge);
        }
        // 同一个 key 的启动串行化：两个并发回合不能各起一个 daemon。
        let _starting = self.starts.lock().await;
        if let Some(bridge) = self.reusable(&map_key).await {
            return Ok(bridge);
        }
        // 缓存里可能躺着一条失效的桥：先让它的 daemon 退出（`stop` 由独立
        // watchdog 线程处理，不依赖主循环），再从缓存里移除。
        let stale = self
            .bridges
            .lock()
            .ok()
            .and_then(|bridges| bridges.get(&map_key).cloned());
        if let Some(stale) = &stale {
            stale.request_stop().await;
        }
        if let Ok(mut bridges) = self.bridges.lock() {
            bridges.remove(&map_key);
        }
        let bridge = Arc::new(SandboxStdioBridge::start(sandbox, key, command, args, env).await?);
        // 在释放启动锁之前确认 daemon 已经能消费请求：否则并发回合会看到"缓存
        // 里有桥但 is_alive=false"，再起一个 daemon（旧 daemon 不会被停掉）。
        if !bridge.wait_ready(DAEMON_READY_TIMEOUT).await {
            bridge.request_stop().await;
            return Err(BridgeError::Exec(format!(
                "sandbox stdio daemon 在 {DAEMON_READY_TIMEOUT:?} 内未就绪（ping 超时）"
            )));
        }
        if let Ok(mut bridges) = self.bridges.lock() {
            bridges.insert(map_key, Arc::clone(&bridge));
        }
        Ok(bridge)
    }

    /// 缓存命中且 daemon 还活着才复用。
    async fn reusable(&self, map_key: &str) -> Option<Arc<SandboxStdioBridge>> {
        let bridge = self.bridges.lock().ok()?.get(map_key).cloned()?;
        bridge.is_alive().await.then_some(bridge)
    }

    /// 抛弃本进程里的缓存（沙箱重建后调用）。
    pub fn clear(&self) {
        if let Ok(mut bridges) = self.bridges.lock() {
            bridges.clear();
        }
    }
}

#[must_use]
pub fn global_bridge_manager() -> &'static StdioBridgeManager {
    static MANAGER: std::sync::OnceLock<StdioBridgeManager> = std::sync::OnceLock::new();
    MANAGER.get_or_init(StdioBridgeManager::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_policy::ExecPolicy;
    use roostbot_sandbox::local::LocalExecServer;

    fn fake_aktools() -> &'static str {
        r#"import json, os, sys
marker = os.path.join(os.environ.get("HOME", "."), "fake-aktools.started")
open(marker, "w").write("started")
def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": request_id,
              "result": {"protocolVersion": "2025-06-18", "capabilities": {},
                         "serverInfo": {"name": "fake-aktools"}}})
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": request_id,
              "result": {"tools": [{
                  "name": "get_quote",
                  "description": "Get a quote (fake).",
                  "inputSchema": {"type": "object",
                                  "properties": {"symbol": {"type": "string"}},
                                  "required": ["symbol"]}}]}})
    elif method == "tools/call":
        arguments = (message.get("params") or {}).get("arguments") or {}
        send({"jsonrpc": "2.0", "id": request_id,
              "result": {"content": [{"type": "text", "text": json.dumps(
                  {"symbol": arguments.get("symbol"), "price": 1688.0})}]}})
"#
    }

    fn local_sandbox(dir: &std::path::Path) -> SidecarSandbox {
        SidecarSandbox {
            exec: Arc::new(LocalExecServer::new(
                ExecPolicy::default(),
                dir.to_path_buf(),
            )),
            cwd: dir.to_string_lossy().into_owned(),
        }
    }

    async fn stop_fake_two(bridge: &SandboxStdioBridge, daemon_pid: u32, dir: tempfile::TempDir) {
        let server_pid = std::fs::read_to_string(dir.path().join("started.log"))
            .expect("fake server PID")
            .trim()
            .parse::<u32>()
            .expect("single fake server PID");
        let pids = format!("{daemon_pid},{server_pid}");
        bridge.request_stop().await;
        // The watchdog checks stop every 500 ms. Orphaned processes can remain as zombies
        // until reaped, so check their state rather than just their PID's existence.
        let stopped = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let output = tokio::process::Command::new("ps")
                    .args(["-o", "stat=", "-p", &pids])
                    .kill_on_drop(true)
                    .output()
                    .await?;
                if matches!(output.status.code(), Some(0 | 1))
                    && output.stderr.is_empty()
                    && String::from_utf8_lossy(&output.stdout)
                        .split_whitespace()
                        .all(|state| state.starts_with('Z'))
                {
                    return Ok::<_, std::io::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        if !matches!(stopped, Ok(Ok(()))) {
            let path = dir.keep();
            panic!(
                "could not confirm daemon and fake server exit (PIDs {pids}): {stopped:?}; stop file kept at {path:?}"
            );
        }
    }

    #[tokio::test]
    async fn mcp_process_is_started_through_the_exec_server() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake_aktools.py");
        std::fs::write(&script, fake_aktools()).expect("write fake server");
        let sandbox = local_sandbox(dir.path());

        let bridge = SandboxStdioBridge::start(
            &sandbox,
            "a-share/aktools",
            "python3",
            &[script.to_string_lossy().into_owned()],
            &BTreeMap::new(),
        )
        .await
        .expect("daemon 在 sandbox exec 里启动");

        let tools = bridge
            .tools_list(Duration::from_secs(5))
            .await
            .expect("tools/list 经沙箱 daemon");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "get_quote");

        let text = bridge
            .call_tool(
                "get_quote",
                json!({"symbol": "600519.SH"}),
                Duration::from_secs(5),
            )
            .await
            .expect("tools/call 经沙箱 daemon");
        assert!(
            text.contains("1688") && text.contains("600519.SH"),
            "{text}"
        );

        // 进程是 exec 面（daemon 的 run 子进程）启动的：假 server 写下的标记存在。
        assert!(
            dir.path().join("fake-aktools.started").is_file(),
            "MCP 进程必须由沙箱 exec 启动"
        );
    }

    #[tokio::test]
    async fn attach_registers_a_share_get_quote_from_sandbox() {
        use roostbot_agent::tool::ToolRegistry;
        use roostbot_core::{RunId, ThreadId};

        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake_aktools.py");
        std::fs::write(&script, fake_aktools()).expect("write fake server");

        let mut servers = BTreeMap::new();
        servers.insert(
            "aktools".to_owned(),
            crate::mcp_presets::PackServer {
                transport: "stdio".to_owned(),
                command: Some("python3".to_owned()),
                args: vec![script.to_string_lossy().into_owned()],
                env: BTreeMap::new(),
                url: None,
                url_env: None,
                default_url: None,
                process: None,
                expose: Vec::new(),
                placement: None,
                sandbox: None,
            },
        );
        let pack = crate::mcp_presets::McpPackPreset {
            name: "a-share".to_owned(),
            description: None,
            enabled: false,
            requires: Vec::new(),
            reason: Some("test sidecar".to_owned()),
            tool_exposure_mode: None,
            startup_timeout_secs: None,
            servers,
        };
        let sandbox = local_sandbox(dir.path());
        let manager = StdioBridgeManager::new();
        let registry = crate::mcp_presets::attach_sidecar_packs_with(
            ToolRegistry::new(),
            std::slice::from_ref(&pack),
            &sandbox,
            &manager,
            Some(("python3", &[script.to_string_lossy().into_owned()])),
            false,
            Duration::from_secs(5),
        )
        .await;

        let tool = registry
            .get("a-share__get_quote")
            .expect("工具面必须有 a-share__get_quote");
        let ctx = roostbot_agent::tool::ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: true,
        };
        let output = tool
            .call(&ctx, json!({"symbol": "600519.SH"}))
            .await
            .expect("get_quote 可调用");
        assert!(
            output.content.contains("1688") && output.content.contains("600519.SH"),
            "get_quote 结果 = {}",
            output.content
        );
    }

    /// 两个 tool 的假 server：启动时在脚本目录记一行 `started`，用来断言
    /// `process` 共享只起一个进程。
    fn fake_two_tools() -> &'static str {
        r#"import json, os, sys, time
BASE = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(BASE, "started.log"), "a", encoding="utf-8") as handle:
    handle.write(f"{os.getpid()}\n")
retry_init = os.environ.get("ROOSTBOT_TEST_RETRY_INIT") == "1"
init_attempts = 0
initialized = False
TOOLS = [
    {"name": "alpha", "description": "A" * 200,
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "beta", "description": "Beta tool.",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "gamma", "description": "Gamma tool.",
     "inputSchema": {"type": "object", "properties": {}}},
]
def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        init_attempts += 1
        if retry_init and init_attempts != 2:
            send({"jsonrpc": "2.0", "id": request_id,
                  "error": {"code": -32603, "message": "unexpected initialize attempt"}})
            continue
        if retry_init:
            time.sleep(0.2)
        send({"jsonrpc": "2.0", "id": request_id, "result": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "serverInfo": {"name": "fake-two"}}})
    elif method == "notifications/initialized":
        initialized = True
    elif method == "tools/list":
        if initialized:
            send({"jsonrpc": "2.0", "id": request_id, "result": {"tools": TOOLS}})
        else:
            send({"jsonrpc": "2.0", "id": request_id,
                  "error": {"code": -32603, "message": "tools/list before handshake"}})
    elif method == "tools/call":
        params = message.get("params") or {}
        name = params.get("name")
        arguments = params.get("arguments") or {}
        if name == "slow":
            time.sleep(float(arguments.get("seconds", 1)))
        send({"jsonrpc": "2.0", "id": request_id,
              "result": {"content": [{"type": "text", "text": "ok"}]}})
        if name == "die":
            time.sleep(0.05)
            os._exit(0)
"#
    }

    /// 包清单的 `process` 共享 / `expose` 白名单 / `tool_exposure_mode` 都生效。
    #[tokio::test]
    async fn pack_manifest_process_expose_and_exposure_mode_are_applied() {
        use roostbot_agent::tool::ToolRegistry;

        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake_two.py");
        std::fs::write(&script, fake_two_tools()).expect("write fake server");
        let args = vec![script.to_string_lossy().into_owned()];

        let server = |expose: &[&str]| crate::mcp_presets::PackServer {
            transport: "stdio".to_owned(),
            command: Some("python3".to_owned()),
            args: args.clone(),
            env: BTreeMap::new(),
            url: None,
            url_env: None,
            default_url: None,
            process: Some("shared".to_owned()),
            expose: expose.iter().copied().map(str::to_owned).collect(),
            placement: None,
            sandbox: None,
        };
        let pack = crate::mcp_presets::McpPackPreset {
            name: "demo".to_owned(),
            description: None,
            enabled: false,
            requires: Vec::new(),
            reason: Some("test".to_owned()),
            tool_exposure_mode: Some("summary".to_owned()),
            startup_timeout_secs: Some(5),
            servers: BTreeMap::from([
                ("s1".to_owned(), server(&["alpha"])),
                ("s2".to_owned(), server(&["beta"])),
            ]),
        };
        let sandbox = local_sandbox(dir.path());
        let manager = StdioBridgeManager::new();
        let registry = crate::mcp_presets::attach_sidecar_packs_with(
            ToolRegistry::new(),
            std::slice::from_ref(&pack),
            &sandbox,
            &manager,
            Some(("python3", args.as_slice())),
            false,
            Duration::from_secs(5),
        )
        .await;

        let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
        assert_eq!(
            names,
            vec!["demo__alpha", "demo__beta"],
            "只注册 expose 的工具"
        );
        assert!(
            registry.get("demo__gamma").is_none(),
            "expose 之外的 gamma 不能注册"
        );
        let description = registry
            .get("demo__alpha")
            .expect("alpha 已注册")
            .spec()
            .description;
        assert!(
            description.ends_with('…'),
            "summary 应压成一行: {description}"
        );
        assert_eq!(
            description.chars().count(),
            crate::mcp_presets::SUMMARY_DESCRIPTION_CHARS + 1
        );
        let starts =
            std::fs::read_to_string(dir.path().join("started.log")).expect("fake server 启动标记");
        assert_eq!(
            starts.lines().count(),
            1,
            "同一 process 下的两个条目必须共享一个进程"
        );
    }

    /// 共享进程退出后，缓存桥必须在下一回合被替换，而不是永久返回死桥。
    #[tokio::test]
    async fn dead_shared_process_is_restarted_on_the_next_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake_two.py");
        std::fs::write(&script, fake_two_tools()).expect("write fake server");
        let args = vec![script.to_string_lossy().into_owned()];
        let sandbox = local_sandbox(dir.path());
        let manager = StdioBridgeManager::new();

        let first = manager
            .get_or_start(
                &sandbox,
                "demo/process:shared",
                "python3",
                &args,
                &BTreeMap::new(),
            )
            .await
            .expect("首次启动");
        first
            .tools_list(Duration::from_secs(5))
            .await
            .expect("首次 tools/list");
        let reused = manager
            .get_or_start(
                &sandbox,
                "demo/process:shared",
                "python3",
                &args,
                &BTreeMap::new(),
            )
            .await
            .expect("复用");
        assert!(Arc::ptr_eq(&first, &reused), "存活时复用同一个桥");

        // 让 MCP 子进程退出：daemon 随之结束，spool 不再有人消费。
        first
            .call_tool("die", json!({}), Duration::from_secs(5))
            .await
            .expect("die 回包");
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(!first.is_alive().await, "子进程退出后旧桥必须判定为失效");

        let restarted = manager
            .get_or_start(
                &sandbox,
                "demo/process:shared",
                "python3",
                &args,
                &BTreeMap::new(),
            )
            .await
            .expect("重新启动");
        assert!(
            !Arc::ptr_eq(&first, &restarted),
            "下一回合必须替换失效的缓存桥"
        );
        restarted
            .tools_list(Duration::from_secs(5))
            .await
            .expect("新进程 tools/list");
        let starts =
            std::fs::read_to_string(dir.path().join("started.log")).expect("fake server 启动标记");
        assert_eq!(
            starts.lines().count(),
            2,
            "失效后必须能起第二个进程（不能复用死桥）"
        );
    }

    /// daemon 被 SIGKILL（异常终止、来不及清理任何标记）也必须能被下一回合替换。
    #[tokio::test]
    async fn killed_daemon_is_replaced_without_a_cleanup_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake_two.py");
        std::fs::write(&script, fake_two_tools()).expect("write fake server");
        let args = vec![script.to_string_lossy().into_owned()];
        let sandbox = local_sandbox(dir.path());
        let manager = StdioBridgeManager::new();

        let first = manager
            .get_or_start(
                &sandbox,
                "demo/process:shared",
                "python3",
                &args,
                &BTreeMap::new(),
            )
            .await
            .expect("首次启动");
        first
            .tools_list(Duration::from_secs(5))
            .await
            .expect("首次 tools/list");
        let pid = first.daemon_pid().await.expect("ping 要带 daemon pid");
        let pid = pid.to_string();
        let killed = std::process::Command::new("kill")
            .args(["-9", pid.as_str()])
            .status()
            .expect("kill 命令可用");
        assert!(killed.success(), "SIGKILL daemon 失败: {killed:?}");
        // 异常终止不会留下"已退出"标记，只能靠 ping 超时发现。
        assert!(
            !first.is_alive().await,
            "被 SIGKILL 的 daemon 必须判定为失效"
        );

        let restarted = manager
            .get_or_start(
                &sandbox,
                "demo/process:shared",
                "python3",
                &args,
                &BTreeMap::new(),
            )
            .await
            .expect("替换被 kill 的 daemon");
        assert!(!Arc::ptr_eq(&first, &restarted));
        restarted
            .tools_list(Duration::from_secs(5))
            .await
            .expect("新 daemon tools/list");
    }

    /// 同一 key 的并发冷启动只能起一个 daemon（启动锁 + 就绪等待）。
    #[tokio::test]
    async fn concurrent_cold_start_starts_one_daemon() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake_two.py");
        std::fs::write(&script, fake_two_tools()).expect("write fake server");
        let args = vec![script.to_string_lossy().into_owned()];
        let sandbox = local_sandbox(dir.path());
        let manager = StdioBridgeManager::new();
        let env = BTreeMap::new();

        let (left, right) = tokio::join!(
            manager.get_or_start(&sandbox, "demo/process:shared", "python3", &args, &env),
            manager.get_or_start(&sandbox, "demo/process:shared", "python3", &args, &env),
        );
        let left = left.expect("并发启动 #1");
        let right = right.expect("并发启动 #2");
        assert!(Arc::ptr_eq(&left, &right), "并发冷启动必须复用同一个桥");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let starts =
            std::fs::read_to_string(dir.path().join("started.log")).expect("fake server 启动标记");
        assert_eq!(
            starts.lines().count(),
            1,
            "同一 key 的并发冷启动只能起一个 daemon"
        );
    }

    #[tokio::test]
    async fn concurrent_discovery_shares_successful_handshake_after_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake_two.py");
        std::fs::write(&script, fake_two_tools()).expect("write fake server");
        let bridge = SandboxStdioBridge::start(
            &local_sandbox(dir.path()),
            "demo/retry",
            "python3",
            &[script.to_string_lossy().into_owned()],
            &BTreeMap::from([("ROOSTBOT_TEST_RETRY_INIT".to_owned(), "1".to_owned())]),
        )
        .await
        .expect("start daemon");
        let daemon_pid = bridge.daemon_pid().await.expect("daemon PID");
        let timeout = Duration::from_secs(5);
        let first = bridge.tools_list(timeout).await;
        let (left, right) = tokio::join!(bridge.tools_list(timeout), bridge.tools_list(timeout));
        stop_fake_two(&bridge, daemon_pid, dir).await;
        assert!(matches!(first, Err(BridgeError::Rpc(_))));
        assert_eq!(left.expect("first concurrent discovery").len(), 3);
        assert_eq!(right.expect("second concurrent discovery").len(), 3);
    }

    /// daemon 串行处理业务请求，但在等 MCP 长调用回复期间也必须回 ping；
    /// 否则"忙"会被误判成"已退出"，健康的桥会被替换掉。
    #[tokio::test]
    async fn busy_daemon_answers_pings_during_a_long_call() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake_two.py");
        std::fs::write(&script, fake_two_tools()).expect("write fake server");
        let args = vec![script.to_string_lossy().into_owned()];
        let sandbox = local_sandbox(dir.path());
        let manager = StdioBridgeManager::new();
        let bridge = manager
            .get_or_start(
                &sandbox,
                "demo/process:shared",
                "python3",
                &args,
                &BTreeMap::new(),
            )
            .await
            .expect("启动");
        bridge
            .tools_list(Duration::from_secs(5))
            .await
            .expect("tools/list");
        let daemon_pid = bridge.daemon_pid().await.expect("daemon PID");

        let caller = Arc::clone(&bridge);
        let call = tokio::spawn(async move {
            caller
                .call_tool("slow", json!({"seconds": 2}), Duration::from_secs(10))
                .await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let alive = bridge.is_alive().await;
        let result = call.await;
        stop_fake_two(&bridge, daemon_pid, dir).await;
        assert!(
            alive,
            "长调用进行中 daemon 仍必须回应 ping（不能把忙误判为死）"
        );
        assert!(result.expect("join").is_ok(), "慢调用最终要回包");
    }
}
