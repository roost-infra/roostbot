//! MCP **stdio ↔ HTTP** 桥（issue #87）。
//!
//! 控制面的 MCP direct 面只会拨 streamable HTTP；uvx / Python 的 stdio server
//! 没有地址。这个模块把一个 stdio MCP 子进程拉起来，在 `127.0.0.1:<随机端口>`
//! 上开一个**回环 HTTP** 端点（`POST /mcp`），把 JSON-RPC 逐条转发到子进程的
//! stdin，并把 stdout 的回复按 `id` 送回去。
//!
//! 为什么桥在控制面而不是沙箱里（v1 取舍，见 docs）：
//! - 控制面已经有成熟的 HTTP MCP 客户端（`mcp_presets` / `mcp_direct`）；
//! - 沙箱内起桥还需要把端口从容器/远端映射回来（docker publish / daytona preview），
//!   那是 #85/#94 的传输层，不在本 issue 的最小闭环里；
//! - 因此 v1 的 a-share 桥跑在**控制面宿主**上，前置条件是宿主有 `uvx` 与外网。
//!   沙箱 sidecar 版本保留同一个 [`StdioBridge`]（把 command 换成沙箱 exec 即可）。
//!
//! 约束：
//! - 只绑 `127.0.0.1`，没有鉴权（回环 + 进程内工具面是边界）；
//! - 子进程 stderr 只留尾部用于诊断，stdout 只当协议；
//! - 子进程退出后所有在途请求明确失败（不挂到超时）。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// 单条 JSON-RPC 回复的等待上限（工具调用可能很慢；客户端有自己的更短超时）。
pub const BRIDGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// stderr 保留行数。
const STDERR_TAIL_LINES: usize = 40;

#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("无法启动 stdio MCP: {0}")]
    Spawn(String),
    #[error("stdio MCP 通道已关闭: {0}")]
    Closed(String),
    #[error("stdio MCP 在回复前退出")]
    Exited,
    #[error("stdio MCP 回复超时")]
    Timeout,
}

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

struct BridgeRequest {
    message: Value,
    /// 有 id 的请求要等回复；notification 为 `None`。
    id: Option<String>,
}

/// HTTP 侧调用柄。
#[derive(Clone)]
struct BridgeRpc {
    tx: mpsc::Sender<BridgeRequest>,
    pending: Pending,
}

impl BridgeRpc {
    async fn call(&self, message: Value, id: Option<String>) -> Result<Option<Value>, BridgeError> {
        let Some(id) = id else {
            self.tx
                .send(BridgeRequest { message, id: None })
                .await
                .map_err(|_| BridgeError::Closed("写通道已关闭".to_owned()))?;
            return Ok(None);
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        self.pending
            .lock()
            .map_err(|_| BridgeError::Closed("pending 锁中毒".to_owned()))?
            .insert(id.clone(), reply_tx);
        if self
            .tx
            .send(BridgeRequest {
                message,
                id: Some(id.clone()),
            })
            .await
            .is_err()
        {
            self.pending
                .lock()
                .map(|mut pending| pending.remove(&id))
                .ok();
            return Err(BridgeError::Closed("写通道已关闭".to_owned()));
        }
        match tokio::time::timeout(BRIDGE_REQUEST_TIMEOUT, reply_rx).await {
            Ok(Ok(reply)) => Ok(Some(reply)),
            Ok(Err(_)) => Err(BridgeError::Exited),
            Err(_) => {
                self.pending
                    .lock()
                    .map(|mut pending| pending.remove(&id))
                    .ok();
                Err(BridgeError::Timeout)
            }
        }
    }
}

/// 一个活着的 stdio MCP 桥。
pub struct StdioBridge {
    endpoint: String,
    child: Arc<Mutex<Option<Child>>>,
    shutdown: Option<oneshot::Sender<()>>,
    tasks: Vec<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

impl std::fmt::Debug for StdioBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdioBridge")
            .field("endpoint", &self.endpoint)
            .field("stderr_tail", &self.stderr_text())
            .finish_non_exhaustive()
    }
}

impl StdioBridge {
    /// 拉起 `command args…`（继承宿主环境，再叠加 `env`），返回回环端点。
    pub async fn start(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Self, BridgeError> {
        if command.trim().is_empty() {
            return Err(BridgeError::Spawn("command 为空".to_owned()));
        }
        let mut child = Command::new(command)
            .args(args)
            .envs(env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| BridgeError::Spawn(format!("{command}: {err}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| BridgeError::Spawn("stdin 不可用".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| BridgeError::Spawn("stdout 不可用".to_owned()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| BridgeError::Spawn("stderr 不可用".to_owned()))?;

        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        let (tx, rx) = mpsc::channel::<BridgeRequest>(64);

        // stdout → 按 id 唤醒等待者。
        let reader_pending = Arc::clone(&pending);
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(message) = serde_json::from_str::<Value>(line) else {
                    tracing::debug!(line = %line.chars().take(200).collect::<String>(), "stdio MCP 非 JSON 输出");
                    continue;
                };
                // 服务端发来的 request/notification（有 method）：本桥不实现 sampling，
                // 直接忽略；控制面不依赖服务端主动请求。
                if message.get("method").is_some() {
                    continue;
                }
                let Some(id) = message.get("id") else {
                    continue;
                };
                let key = id.to_string();
                if let Some(sender) = reader_pending
                    .lock()
                    .ok()
                    .and_then(|mut pending| pending.remove(&key))
                {
                    let _ = sender.send(message);
                }
            }
            // EOF：让所有在途请求立即失败。
            if let Ok(mut pending) = reader_pending.lock() {
                pending.clear();
            }
        });

        // stderr → 有界尾部（诊断）。
        let err_tail = Arc::clone(&stderr_tail);
        let stderr_reader = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(mut tail) = err_tail.lock() {
                    tail.push_back(line.chars().take(500).collect());
                    while tail.len() > STDERR_TAIL_LINES {
                        tail.pop_front();
                    }
                }
            }
        });

        // 写通道 → child stdin。
        let writer_pending = Arc::clone(&pending);
        let writer = tokio::spawn(async move {
            let mut stdin = stdin;
            let mut rx = rx;
            while let Some(request) = rx.recv().await {
                let line = match serde_json::to_string(&request.message) {
                    Ok(line) => line,
                    Err(err) => {
                        tracing::warn!(error = %err, "stdio MCP 请求无法序列化");
                        continue;
                    }
                };
                if let Err(err) = stdin.write_all(format!("{line}\n").as_bytes()).await {
                    if let Some(id) = &request.id {
                        writer_pending.lock().ok().map(|mut p| p.remove(id));
                    }
                    tracing::warn!(error = %err, "写 stdio MCP stdin 失败");
                    break;
                }
                let _ = stdin.flush().await;
            }
        });

        // 回环 HTTP。
        let rpc = BridgeRpc {
            tx,
            pending: Arc::clone(&pending),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| BridgeError::Spawn(format!("绑定回环端口失败: {err}")))?;
        let port = listener
            .local_addr()
            .map_err(|err| BridgeError::Spawn(format!("读取端口失败: {err}")))?
            .port();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let app = Router::new()
            .route("/mcp", post(handle_mcp))
            .with_state(rpc.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        Ok(Self {
            endpoint: format!("http://127.0.0.1:{port}/mcp"),
            child: Arc::new(Mutex::new(Some(child))),
            shutdown: Some(shutdown_tx),
            tasks: vec![reader, stderr_reader, writer, server],
            stderr_tail,
        })
    }

    /// 控制面要拨的地址（`http://127.0.0.1:<port>/mcp`）。
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// stderr 尾部（诊断用）。
    #[must_use]
    pub fn stderr_text(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|tail| tail.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }

    /// 主动停止：关 HTTP、杀子进程。
    pub fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Ok(mut child) = self.child.lock()
            && let Some(child) = child.as_mut()
        {
            let _ = child.start_kill();
        }
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

impl Drop for StdioBridge {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock()
            && let Some(child) = child.as_mut()
        {
            let _ = child.start_kill();
        }
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn handle_mcp(State(rpc): State<BridgeRpc>, Json(body): Json<Value>) -> Response {
    let id = body.get("id").map(Value::to_string);
    match rpc.call(body, id).await {
        Ok(Some(reply)) => (StatusCode::OK, Json(reply)).into_response(),
        Ok(None) => StatusCode::ACCEPTED.into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

/// 按 key 复用桥（同一 pack/server 只起一个子进程）。
#[derive(Debug, Default)]
pub struct StdioBridgeManager {
    bridges: Mutex<BTreeMap<String, Arc<StdioBridge>>>,
}

impl StdioBridgeManager {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 已有就复用；否则启动。**不持有锁跨 await**。
    pub async fn get_or_start(
        &self,
        key: &str,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Arc<StdioBridge>, BridgeError> {
        if let Some(bridge) = self
            .bridges
            .lock()
            .ok()
            .and_then(|bridges| bridges.get(key).cloned())
        {
            return Ok(bridge);
        }
        let bridge = Arc::new(StdioBridge::start(command, args, env).await?);
        if let Ok(mut bridges) = self.bridges.lock() {
            if let Some(existing) = bridges.get(key) {
                return Ok(Arc::clone(existing));
            }
            bridges.insert(key.to_owned(), Arc::clone(&bridge));
        }
        Ok(bridge)
    }

    /// 停掉全部桥（测试/关停用）。
    pub fn stop_all(&self) {
        let bridges: Vec<Arc<StdioBridge>> = self
            .bridges
            .lock()
            .map(|mut bridges| std::mem::take(&mut *bridges).into_values().collect())
            .unwrap_or_default();
        for bridge in bridges {
            if let Ok(bridge) = Arc::try_unwrap(bridge) {
                bridge.stop();
            }
        }
    }
}

/// 进程级共享 manager（生产：同一 pack/server 跨回合复用子进程）。
#[must_use]
pub fn global_bridge_manager() -> &'static StdioBridgeManager {
    static MANAGER: std::sync::OnceLock<StdioBridgeManager> = std::sync::OnceLock::new();
    MANAGER.get_or_init(StdioBridgeManager::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_oauth::McpToolDiscovery;

    /// 用 `assets/mcp/demo_server.py` 做端到端：initialize + tools/list + echo。
    #[tokio::test]
    async fn bridges_stdio_mcp_over_loopback_http() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let server = repo.join("assets/mcp/demo_server.py");
        let bridge = StdioBridge::start(
            "python3",
            &[server.to_string_lossy().into_owned()],
            &BTreeMap::new(),
        )
        .await
        .expect("启动 demo server");

        let discovery = crate::mcp_oauth::HttpMcpDiscovery::with_timeout(Duration::from_secs(5));
        let tools = discovery
            .discover(bridge.endpoint(), "")
            .await
            .expect("tools/list 经桥可用");
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert!(names.contains(&"echo"), "tools/list = {names:?}");

        // 直接走控制面的 direct HTTP 调用路径（与预设工具同一出口）。
        let result = crate::mcp_direct::call_http_tool_raw(
            bridge.endpoint(),
            "echo",
            json!({ "text": "hi-from-bridge" }),
            Duration::from_secs(5),
        )
        .await
        .expect("tools/call 经桥可用");
        assert!(result.to_string().contains("hi-from-bridge"), "{result}");

        bridge.stop();
    }

    /// issue #87 验收：a-share 包的 stdio server 经桥接后，工具面出现
    /// `a-share__get_quote`，调用返回真实数据（这里用假 aktools，不下载 uvx）。
    #[tokio::test]
    async fn a_share_pack_registers_get_quote_end_to_end() {
        use roostbot_core::{RunId, ThreadId};

        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake_aktools.py");
        std::fs::write(
            &script,
            r#"import json, sys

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
        symbol = arguments.get("symbol")
        send({"jsonrpc": "2.0", "id": request_id,
              "result": {"content": [{"type": "text", "text": json.dumps(
                  {"symbol": symbol, "price": 1688.0})}]}})
"#,
        )
        .expect("write fake server");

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
            },
        );
        let pack = crate::mcp_presets::McpPackPreset {
            name: "a-share".to_owned(),
            description: None,
            enabled: false,
            requires: Vec::new(),
            reason: Some("test sidecar".to_owned()),
            servers,
        };
        let manager = StdioBridgeManager::new();
        let args = vec![script.to_string_lossy().into_owned()];
        let registry = crate::mcp_presets::attach_sidecar_packs_with(
            roostbot_agent::tool::ToolRegistry::new(),
            std::slice::from_ref(&pack),
            &manager,
            Some(("python3", &args)),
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
            .call(&ctx, json!({ "symbol": "600519.SH" }))
            .await
            .expect("get_quote 可调用");
        assert!(
            output.content.contains("1688") && output.content.contains("600519.SH"),
            "get_quote 结果 = {}",
            output.content
        );
        manager.stop_all();
    }
}
