//! Daytona provider：纯 `reqwest` 调 Daytona REST API。
//!
//! **Rust 侧没有官方/社区 Daytona SDK**（crates.io 搜不到），所以端点、请求体、
//! 鉴权头全部照 Python SDK 源码抄，逐条标注出处（`file:line`，SDK 版本 0.210.0，
//! 装在 `/Users/hjx/dsalpha/.venv/lib/python3.13/site-packages/`）。
//!
//! 两套 base URL，别混：
//! - **控制面**：`https://app.daytona.io/api`（`daytona/_sync/daytona.py:142`），
//!   负责 create/get/stop/archive/autostop/toolbox-proxy-url；
//! - **toolbox**：`{toolboxProxyUrl}/{sandboxId}/...`
//!   （`daytona/internal/toolbox_api_client_proxy.py:71-76`），负责 exec 与文件读写。
//!
//! 鉴权两边一样：`Authorization: Bearer <api_key>`
//! （`daytona/_sync/daytona.py:199`；toolbox 客户端复制同一份 default_headers，
//! 见 `daytona/_sync/daytona.py:805`）。
//!
//! 与 dsalpha 的差别：dsalpha 走 SDK 的 `sandbox.process.exec` 等对象方法；
//! 这里直接发 HTTP，因此**响应解析也归我们**（[`parse_exec_result`]、[`state_from_value`]）。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use roostbot_exec::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, SandboxFailureKind, SandboxHandle,
    SandboxProvider, SandboxProviderKind, SandboxSpec, SandboxState, classify_exec_error,
};
use roostbot_policy::SandboxPolicy;
use serde_json::{Map, Value, json};

use crate::DEFAULT_DAYTONA_BASE_URL;

/// toolbox exec 的默认超时是 10 秒（`ExecuteRequest.timeout` 的说明，见
/// `daytona_toolbox_api_client/models/execute_request.py:35`），我们自己按请求给。
const TOOLBOX_EXEC_GRACE_MS: u64 = 2_000;
const READY_POLL_INTERVAL: Duration = Duration::from_millis(500);

fn fatal(message: impl Into<String>) -> ExecError {
    ExecError::Sandbox {
        kind: SandboxFailureKind::Fatal,
        message: message.into(),
    }
}

// ---------------------------------------------------------------- 错误映射

/// HTTP 状态 + 响应体 → 失败分类。**不看裸数字文案**，只看状态码与几个已知措辞。
///
/// 与 dsalpha 的语义对齐（`providers/daytona.py:236-267`、`daytona_secrets.py:67-118`）：
/// - 404 → `Gone`（机器没了）；
/// - 429 / 5xx → `Transient`；
/// - 503 里的 "host recovers" → `HostUnavailable`（宿主在恢复，机器还在）；
/// - "host refused" / "host lost" → `HostLost`（换一台重建）；
/// - 其余 4xx → `Fatal`。
///
/// 顺序：**先判 404**（"不存在"最确定），再看宿主措辞，最后看状态码。
#[must_use]
pub fn classify_failure(status: u16, message: &str) -> SandboxFailureKind {
    if status == 404 {
        return SandboxFailureKind::Gone;
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("host recovers")
        || lower.contains("host is unavailable")
        || lower.contains("host unavailable")
    {
        return SandboxFailureKind::HostUnavailable;
    }
    if lower.contains("host refused")
        || lower.contains("host lost")
        || lower.contains("host is gone")
    {
        return SandboxFailureKind::HostLost;
    }
    match status {
        429 | 500..=599 => SandboxFailureKind::Transient,
        _ => SandboxFailureKind::Fatal,
    }
}

/// 一条非 2xx 响应 → 带分类的 `ExecError`。
#[must_use]
pub fn http_error(status: u16, body: &str) -> ExecError {
    ExecError::Sandbox {
        kind: classify_failure(status, body),
        message: format!("daytona HTTP {status}: {}", body.trim()),
    }
}

/// 传输层失败：连不上是 `HostUnavailable`（宿主/代理问题），其余算 `Transient`。
#[must_use]
pub fn transport_error(err: &reqwest::Error) -> ExecError {
    let kind = if err.is_connect() || err.is_timeout() {
        SandboxFailureKind::HostUnavailable
    } else {
        SandboxFailureKind::Transient
    };
    ExecError::Sandbox {
        kind,
        message: format!("daytona 传输失败: {err}"),
    }
}

// ---------------------------------------------------------------- 状态映射

/// Daytona 的沙箱状态（`daytona_api_client/models/sandbox_state.py:29-52`，25 个值）
/// → 我们的 5 个。
///
/// `paused` 视同 `Stopped`（可恢复）；`error`/`build_failed` 视同 `Gone`
/// （dsalpha 的 `recover_from_error` 先看 `recoverable`，这里不做恢复编排）。
#[must_use]
pub fn state_from_str(raw: &str) -> SandboxState {
    match raw.to_ascii_lowercase().as_str() {
        "creating" | "starting" | "restoring" | "resuming" | "pulling_snapshot"
        | "pending_build" | "building_snapshot" | "snapshotting" | "forking" | "resizing" => {
            SandboxState::Starting
        }
        "started" | "running" => SandboxState::Ready,
        "stopped" | "paused" | "pausing" | "stopping" | "destroying" => SandboxState::Stopped,
        "archived" | "archiving" => SandboxState::Archived,
        // destroyed / error / build_failed / unknown / 任何没见过的新状态。
        _ => SandboxState::Gone,
    }
}

/// `GET /sandbox/{id}` 的响应 → 状态（`state` 字段，见 `models/sandbox.py:59`）。
#[must_use]
pub fn state_from_value(value: &Value) -> SandboxState {
    value
        .get("state")
        .and_then(Value::as_str)
        .map_or(SandboxState::Gone, state_from_str)
}

/// `GET /sandbox/{name}` 的响应里取出 `(id, state)`；没有 id 就当没查到。
fn existing_sandbox(value: &Value) -> Option<(&str, SandboxState)> {
    let id = value.get("id").and_then(Value::as_str)?;
    Some((id, state_from_value(value)))
}

// ---------------------------------------------------------------- 请求体

/// Daytona 的沙箱名：与 docker 容器名同一套（`roostbot-ws-<12>`），方便两边日志对照。
#[must_use]
pub fn sandbox_name(workspace_id: &str) -> String {
    crate::docker::container_name(workspace_id)
}

/// `POST /sandbox` 的请求体（`CreateSandbox` 模型，字段见
/// `daytona_api_client/models/create_sandbox.py:37-54`）。
///
/// 注意单位：`memory` 是 **GB 整数**、`cpu` 是 **核数整数**、`autoStopInterval` 是分钟。
/// `sandbox`（snapshot）来自 `spec.image` 或 provider 的默认 snapshot。
pub fn create_body(
    spec: &SandboxSpec,
    default_snapshot: Option<&str>,
    target: Option<&str>,
) -> Result<Value, ExecError> {
    if spec.workspace_id.trim().is_empty() {
        return Err(fatal("workspace_id 为空"));
    }
    let mut env = Map::new();
    for (key, value) in &spec.env {
        if key.is_empty() || key.contains('\0') {
            return Err(fatal(format!("环境变量名非法: {key:?}")));
        }
        if value.contains('\0') {
            return Err(fatal(format!("环境变量值含 NUL: {key}")));
        }
        env.insert(key.clone(), Value::String(value.clone()));
    }

    let mut body = Map::new();
    body.insert("name".to_owned(), json!(sandbox_name(&spec.workspace_id)));
    body.insert(
        "labels".to_owned(),
        json!({ "roostbot.workspace_id": spec.workspace_id }),
    );
    if !env.is_empty() {
        body.insert("env".to_owned(), Value::Object(env));
    }
    if let Some(snapshot) = spec.image.as_deref().or(default_snapshot) {
        if snapshot.trim().is_empty() {
            return Err(fatal("snapshot 为空"));
        }
        body.insert("snapshot".to_owned(), json!(snapshot));
    }
    if let Some(cpus) = spec.cpus {
        if !(cpus.is_finite() && cpus > 0.0) {
            return Err(fatal(format!("cpus 必须是正数: {cpus}")));
        }
        // Daytona 只收整数核；1.5 → 2（宁可多给，不要少给）。
        let cores = u32::try_from(cpus.ceil() as i64).unwrap_or(1).max(1);
        body.insert("cpu".to_owned(), json!(cores));
    }
    if let Some(memory_mb) = spec.memory_mb {
        if memory_mb == 0 {
            return Err(fatal("memory_mb 必须是正数"));
        }
        body.insert("memory".to_owned(), json!(memory_mb.div_ceil(1024)));
    }
    if let Some(minutes) = spec.auto_stop_minutes {
        body.insert("autoStopInterval".to_owned(), json!(minutes));
    }
    if let Some(target) = target {
        body.insert("target".to_owned(), json!(target));
    }
    Ok(Value::Object(body))
}

// ---------------------------------------------------------------- shell 引用

/// 把 argv 变成一个 POSIX shell 命令串（Daytona 的 exec 只收字符串）。
///
/// **每个元素都单独引用**：这样容器里的 shell 重新解析后得到的 argv 与
/// `ExecRequest.command` 完全一致，`;`、`$(...)`、空格都只是字面量。
/// 不做这件事（直接 `join(" ")`）等于把 argv 语义降级成 shell 字符串，
/// 是注入面。
pub fn shell_join(argv: &[String]) -> Result<String, ExecError> {
    if argv.is_empty() {
        return Err(fatal("argv 为空：没有可执行的程序"));
    }
    let mut command = String::new();
    for (index, arg) in argv.iter().enumerate() {
        if arg.contains('\0') {
            return Err(fatal(format!("argv[{index}] 含 NUL 字节")));
        }
        if index > 0 {
            command.push(' ');
        }
        command.push_str(&shell_quote(arg));
    }
    Ok(command)
}

fn shell_quote(arg: &str) -> String {
    const SAFE: [char; 10] = ['-', '_', '.', '/', ':', '=', ',', '+', '@', '~'];
    if !arg.is_empty()
        && arg
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || SAFE.contains(&ch))
    {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', r"'\''"))
}

// ---------------------------------------------------------------- 响应解析

/// `POST /process/execute` 的响应（`ExecuteResponse`，见
/// `daytona_toolbox_api_client/models/execute_response.py:32-33`）。
///
/// 只有 `exitCode` 与 `result`：Daytona **不分开** stdout/stderr，
/// `result` 是两条流合并后的输出（dsalpha 的 `daytona_runtime.py:184-195` 同样处理）。
/// 如果将来 API 补了 `stderr` 字段，这里会用它。
#[must_use]
pub fn parse_exec_result(body: &Value, duration_ms: u64) -> ExecResult {
    let exit_code = body
        .get("exitCode")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())
        .unwrap_or(0);
    ExecResult {
        exit_code,
        stdout: body
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        stderr: body
            .get("stderr")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        duration_ms,
        denial: None,
    }
}

/// toolbox 的 `/files` 响应（`daytona_toolbox_api_client/models/file_info.py:29-43`）→ 文件列表。
#[must_use]
pub fn parse_file_infos(value: &Value) -> Vec<FileInfo> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let path = item
                .get("path")
                .and_then(Value::as_str)
                .or_else(|| item.get("name").and_then(Value::as_str))?;
            Some(FileInfo {
                path: path.to_owned(),
                size: item.get("size").and_then(Value::as_u64).unwrap_or(0),
                is_dir: item.get("isDir").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

// ---------------------------------------------------------------- 客户端

/// Daytona 控制面 + toolbox 的极薄客户端。所有路径都在这里，测试用 `fake_http` 断言。
#[derive(Debug)]
pub struct DaytonaClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl DaytonaClient {
    #[must_use]
    pub fn new(api_key: impl Into<String>, base_url: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_default();
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key: api_key.into(),
        }
    }

    /// 控制面地址：`{base}/sandbox/...`。
    fn api(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    pub(crate) fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, url)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Accept", "application/json")
    }

    pub(crate) async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ExecError> {
        let response = request.send().await.map_err(|err| transport_error(&err))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let code = status.as_u16();
        let body = response.text().await.unwrap_or_default();
        Err(http_error(code, &body))
    }

    pub(crate) async fn send_json(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<Value, ExecError> {
        let response = self.send(request).await?;
        if response.status() == reqwest::StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        let text = response.text().await.map_err(|err| transport_error(&err))?;
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|err| ExecError::Sandbox {
            kind: SandboxFailureKind::Transient,
            message: format!("daytona 返回了无法解析的 JSON: {err}; body = {text}"),
        })
    }

    // 见 `daytona_api_client/api/sandbox_api.py:895-896`（POST /sandbox）。
    async fn create_sandbox(&self, body: Value) -> Result<Value, ExecError> {
        self.send_json(
            self.request(reqwest::Method::POST, &self.api("/sandbox"))
                .json(&body),
        )
        .await
    }

    // 见 `daytona_api_client/api/sandbox_api.py:4056-4057`（GET /sandbox/{sandboxIdOrName}）。
    async fn get_sandbox(&self, id: &str) -> Result<Value, ExecError> {
        self.send_json(self.request(reqwest::Method::GET, &self.api(&format!("/sandbox/{id}"))))
            .await
    }

    // 见 `daytona_api_client/api/sandbox_api.py:1762-1763`（DELETE /sandbox/{sandboxIdOrName}）。
    async fn delete_sandbox(&self, id: &str) -> Result<(), ExecError> {
        self.send(self.request(
            reqwest::Method::DELETE,
            &self.api(&format!("/sandbox/{id}")),
        ))
        .await
        .map(|_| ())
    }

    // 见 `daytona_api_client/api/sandbox_api.py:328-329`（POST /sandbox/{id}/archive）。
    async fn archive_sandbox(&self, id: &str) -> Result<(), ExecError> {
        self.send(self.request(
            reqwest::Method::POST,
            &self.api(&format!("/sandbox/{id}/archive")),
        ))
        .await
        .map(|_| ())
    }

    // 见 `daytona_api_client/api/sandbox_api.py:12848-12849`（POST /sandbox/{id}/stop）。
    async fn stop_sandbox(&self, id: &str) -> Result<(), ExecError> {
        self.send(self.request(
            reqwest::Method::POST,
            &self.api(&format!("/sandbox/{id}/stop")),
        ))
        .await
        .map(|_| ())
    }

    // 见 `daytona_api_client/api/sandbox_api.py:12557-12558`（POST /sandbox/{id}/start）。
    async fn start_sandbox(&self, id: &str) -> Result<(), ExecError> {
        self.send(self.request(
            reqwest::Method::POST,
            &self.api(&format!("/sandbox/{id}/start")),
        ))
        .await
        .map(|_| ())
    }

    // 见 `daytona_api_client/api/sandbox_api.py:11991-11992`（POST /sandbox/{id}/autostop/{interval}）。
    async fn set_autostop(&self, id: &str, minutes: u32) -> Result<(), ExecError> {
        self.send(self.request(
            reqwest::Method::POST,
            &self.api(&format!("/sandbox/{id}/autostop/{minutes}")),
        ))
        .await
        .map(|_| ())
    }

    // 见 `daytona_api_client/api/sandbox_api.py:7442-7443`（GET /sandbox/{id}/toolbox-proxy-url）。
    pub(crate) async fn toolbox_proxy_url(&self, id: &str) -> Result<String, ExecError> {
        let value = self
            .send_json(self.request(
                reqwest::Method::GET,
                &self.api(&format!("/sandbox/{id}/toolbox-proxy-url")),
            ))
            .await?;
        value
            .get("url")
            .and_then(Value::as_str)
            .map(|url| url.trim_end_matches('/').to_owned())
            .ok_or_else(|| ExecError::Sandbox {
                kind: SandboxFailureKind::Transient,
                message: format!("toolbox-proxy-url 响应缺 url 字段: {value}"),
            })
    }
}

/// 幂等动词的 404：机器已经没了，动作的目的已经达成，不算失败。
fn tolerate_gone(result: Result<(), ExecError>) -> Result<(), ExecError> {
    match result {
        Err(ExecError::Sandbox {
            kind: SandboxFailureKind::Gone,
            ..
        }) => Ok(()),
        other => other,
    }
}

// ---------------------------------------------------------------- provider

/// Daytona 托管的远端沙箱。
#[derive(Debug, Clone)]
pub struct DaytonaProvider {
    client: Arc<DaytonaClient>,
    snapshot: Option<String>,
    target: Option<String>,
}

impl DaytonaProvider {
    #[must_use]
    pub fn new(api_key: impl Into<String>, base_url: impl Into<String>) -> Self {
        let base_url = base_url.into();
        let base_url = if base_url.trim().is_empty() {
            DEFAULT_DAYTONA_BASE_URL.to_owned()
        } else {
            base_url
        };
        Self {
            client: Arc::new(DaytonaClient::new(api_key, base_url)),
            snapshot: None,
            target: None,
        }
    }

    /// 注入客户端（测试用：指向 `fake_http`）。
    #[must_use]
    pub fn with_client(client: Arc<DaytonaClient>) -> Self {
        Self {
            client,
            snapshot: None,
            target: None,
        }
    }

    /// 默认 snapshot（`spec.image` 优先）。
    #[must_use]
    pub fn with_snapshot(mut self, snapshot: Option<String>) -> Self {
        self.snapshot = snapshot;
        self
    }

    #[must_use]
    pub fn with_target(mut self, target: Option<String>) -> Self {
        self.target = target;
        self
    }

    /// 轮询到 `Ready`。`Gone` 立刻失败；超时按 `Transient`（机器可能还在起）。
    async fn wait_ready(&self, id: &str, timeout_ms: u64) -> Result<SandboxState, ExecError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        loop {
            let value = self.client.get_sandbox(id).await?;
            let state = state_from_value(&value);
            match state {
                SandboxState::Ready => return Ok(state),
                SandboxState::Gone => {
                    return Err(ExecError::Sandbox {
                        kind: SandboxFailureKind::Gone,
                        message: format!("sandbox {id} 启动后不可用（state = {value}）"),
                    });
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(ExecError::Sandbox {
                    kind: SandboxFailureKind::Transient,
                    message: format!(
                        "等 sandbox {id} 就绪超时（{timeout_ms} ms，最后状态 {state:?}）"
                    ),
                });
            }
            tokio::time::sleep(READY_POLL_INTERVAL).await;
        }
    }
}

#[async_trait::async_trait]
impl SandboxProvider for DaytonaProvider {
    fn kind(&self) -> SandboxProviderKind {
        SandboxProviderKind::Daytona
    }

    /// 与 `create` 同一套命名（`roostbot-ws-<12>`），不先查也能停机/查状态。
    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(sandbox_name(workspace_id), SandboxProviderKind::Daytona)
    }

    /// 预览：**不实现**（显式 `None`）。
    ///
    /// Daytona 的预览地址在 Python SDK 的 `get_preview_url` 里，属于本仓库
    /// `docs/design/sandbox-providers.md` §5 明确不迁的能力（没有 Rust 端点抄写目标、
    /// 也没有前端 iframe 契约）。返回 `None` → HTTP 501 `preview_unsupported`，
    /// 而不是拼一个 `https://<port>-<id>.proxy.daytona.work` 猜出来的地址。
    fn preview(&self) -> Option<std::sync::Arc<dyn roostbot_exec::PreviewProvider>> {
        None
    }

    /// 幂等：同名沙箱已存在就复用/唤醒，不再开第二台（与 docker 的固定容器名一致）。
    ///
    /// 这也是 `stop` 的"可恢复"落地的地方：`stop` 之后同一个 workspace 再 `create`，
    /// 会走 `POST /sandbox/{id}/start` 把它叫醒（归档的走 restore → restoring）。
    /// trait 里没有单独的 `start`/`resume` 动词，恢复语义由 `create` 承担。
    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        let body = create_body(&spec, self.snapshot.as_deref(), self.target.as_deref())?;
        let name = sandbox_name(&spec.workspace_id);

        // 先按名字查（API 的 `sandboxIdOrName` 两用，见 sandbox_api.py:4056）。
        let existing = match self.client.get_sandbox(&name).await {
            Ok(value) => Some(value),
            // 404 = 没有同名沙箱，正常新建。
            Err(ExecError::Sandbox {
                kind: SandboxFailureKind::Gone,
                ..
            }) => None,
            Err(err) => return Err(err),
        };
        if let Some((id, state)) = existing.as_ref().and_then(existing_sandbox) {
            let handle = SandboxHandle::new(id.to_owned(), SandboxProviderKind::Daytona);
            match state {
                SandboxState::Ready => return Ok(handle),
                // 睡着/归档：叫醒它，文件还在。
                SandboxState::Stopped | SandboxState::Archived => {
                    self.client.start_sandbox(id).await?;
                    self.wait_ready(id, spec.ready_timeout_ms).await?;
                    return Ok(handle);
                }
                // 正在起（可能是上一次 create 的余波）：等它。
                SandboxState::Starting => {
                    self.wait_ready(id, spec.ready_timeout_ms).await?;
                    return Ok(handle);
                }
                // 已经销毁：名字可以复用，继续新建。
                SandboxState::Gone => {}
            }
        }

        let value = self.client.create_sandbox(body).await?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| ExecError::Sandbox {
                kind: SandboxFailureKind::Transient,
                message: format!("create 响应缺 id: {value}"),
            })?
            .to_owned();
        let handle = SandboxHandle::new(id.clone(), SandboxProviderKind::Daytona);
        // create 返回 `starting` 是常态：等它真的能跑工具再交出去。
        if state_from_value(&value) == SandboxState::Ready {
            return Ok(handle);
        }
        self.wait_ready(&id, spec.ready_timeout_ms).await?;
        Ok(handle)
    }

    async fn state(&self, handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        match self.client.get_sandbox(&handle.id).await {
            Ok(value) => Ok(state_from_value(&value)),
            // 机器不存在是**状态**，不是错误：调用方要能据此决定重建。
            Err(ExecError::Sandbox {
                kind: SandboxFailureKind::Gone,
                ..
            }) => Ok(SandboxState::Gone),
            Err(err) => Err(err),
        }
    }

    /// 停：可恢复（`POST /sandbox/{id}/stop`）。已经没了也算停好（幂等）。
    async fn stop(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        tolerate_gone(self.client.stop_sandbox(&handle.id).await)
    }

    /// 归档：释放计算，只剩备份（`POST /sandbox/{id}/archive`）。
    async fn archive(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        tolerate_gone(self.client.archive_sandbox(&handle.id).await)
    }

    /// 销毁（`DELETE /sandbox/{id}`）。已经没了也算删好（幂等）。
    async fn remove(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        tolerate_gone(self.client.delete_sandbox(&handle.id).await)
    }

    async fn set_auto_stop(&self, handle: &SandboxHandle, minutes: u32) -> Result<(), ExecError> {
        self.client.set_autostop(&handle.id, minutes).await
    }

    async fn metadata(&self, handle: &SandboxHandle) -> Result<Value, ExecError> {
        self.client.get_sandbox(&handle.id).await
    }

    fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
        // 我们的错误在构造时就带了 kind（[`classify_failure`]），这里只补
        // 超时这类没有 HTTP 状态的失败。
        match err {
            ExecError::Timeout(_) => SandboxFailureKind::Transient,
            other => classify_exec_error(other),
        }
    }

    async fn exec_server(&self, handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError> {
        Ok(Arc::new(DaytonaExecServer {
            client: Arc::clone(&self.client),
            sandbox_id: handle.id.clone(),
            toolbox: Mutex::new(None),
        }))
    }
}

/// 一台 Daytona 沙箱里的执行器。
///
/// toolbox 的 base URL 每个沙箱不同，第一次用的时候取一次并缓存
/// （dsalpha 也是在 `Sandbox.__init__` 里取一次，见 `daytona/_sync/sandbox.py:213-215`）。
#[derive(Debug)]
pub struct DaytonaExecServer {
    client: Arc<DaytonaClient>,
    sandbox_id: String,
    toolbox: Mutex<Option<String>>,
}

impl DaytonaExecServer {
    #[must_use]
    pub fn new(client: Arc<DaytonaClient>, sandbox_id: impl Into<String>) -> Self {
        Self {
            client,
            sandbox_id: sandbox_id.into(),
            toolbox: Mutex::new(None),
        }
    }

    /// `{toolboxProxyUrl}/{sandboxId}`。
    ///
    /// 拼法照 `daytona/internal/toolbox_api_client_proxy.py:71-76`：资源路径前面加 `/{sandboxId}`，
    /// host 换成 toolbox proxy。
    async fn toolbox_base(&self) -> Result<String, ExecError> {
        if let Some(url) = self.toolbox.lock().ok().and_then(|guard| guard.clone()) {
            return Ok(url);
        }
        let url = self.client.toolbox_proxy_url(&self.sandbox_id).await?;
        if let Ok(mut guard) = self.toolbox.lock() {
            *guard = Some(url.clone());
        }
        Ok(url)
    }

    fn toolbox_url(&self, base: &str, path: &str) -> String {
        format!("{base}/{}{path}", self.sandbox_id)
    }
}

#[async_trait::async_trait]
impl ExecServer for DaytonaExecServer {
    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        let base = self.toolbox_base().await?;
        let command = shell_join(&request.command)?;

        let mut body = Map::new();
        body.insert("command".to_owned(), Value::String(command));
        body.insert(
            "timeout".to_owned(),
            json!(request.timeout_ms.div_ceil(1000).max(1)),
        );
        if let Some(cwd) = request.cwd.as_deref() {
            if cwd.is_empty() {
                return Err(fatal("cwd 为空"));
            }
            body.insert("cwd".to_owned(), json!(cwd));
        }
        if !request.env.is_empty() {
            let mut envs = Map::new();
            for (key, value) in &request.env {
                if key.is_empty() || key.contains('\0') {
                    return Err(fatal(format!("环境变量名非法: {key:?}")));
                }
                envs.insert(key.clone(), Value::String(value.clone()));
            }
            body.insert("envs".to_owned(), Value::Object(envs));
        }

        // 见 `daytona_toolbox_api_client/api/process_api.py:1962-1963`（POST /process/execute）。
        let url = self.toolbox_url(&base, "/process/execute");
        let started = Instant::now();
        let response = self
            .client
            .request(reqwest::Method::POST, &url)
            .json(&body)
            .send();
        // 比服务端的 timeout 多留一点：先让 Daytona 自己判 408，我们只兜底。
        let budget = Duration::from_millis(request.timeout_ms + TOOLBOX_EXEC_GRACE_MS);
        let response = match tokio::time::timeout(budget, response).await {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => return Err(transport_error(&err)),
            Err(_) => return Err(ExecError::Timeout(request.timeout_ms)),
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        let status = response.status();
        if !status.is_success() {
            let code = status.as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(http_error(code, &body));
        }
        let text = response.text().await.map_err(|err| transport_error(&err))?;
        let value: Value = serde_json::from_str(&text).map_err(|err| ExecError::Sandbox {
            kind: SandboxFailureKind::Transient,
            message: format!("process/execute 返回了无法解析的 JSON: {err}; body = {text}"),
        })?;
        Ok(parse_exec_result(&value, duration_ms))
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        let base = self.toolbox_base().await?;
        // 见 `daytona_toolbox_api_client/api/file_system_api.py:871-872`（GET /files/download）。
        let url = self.toolbox_url(&base, "/files/download");
        let response = self
            .client
            .send(
                self.client
                    .request(reqwest::Method::GET, &url)
                    .query(&[("path", path)]),
            )
            .await?;
        response.text().await.map_err(|err| transport_error(&err))
    }

    async fn write_file(
        &self,
        path: &str,
        contents: &str,
        policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        if !policy.allows_write(path) {
            return Err(ExecError::Denied(format!("当前沙箱策略不允许写 {path}")));
        }
        let base = self.toolbox_base().await?;
        // 见 `daytona_toolbox_api_client/api/file_system_api.py:3461-3462`
        // （POST /files/upload-v2，query `path`，multipart 字段名 `file`）。
        let url = self.toolbox_url(&base, "/files/upload-v2");
        let form = reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(contents.as_bytes().to_vec()).file_name("contents"),
        );
        self.client
            .send(
                self.client
                    .request(reqwest::Method::POST, &url)
                    .query(&[("path", path)])
                    .multipart(form),
            )
            .await
            .map(|_| ())
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        let base = self.toolbox_base().await?;
        // 见 `daytona_toolbox_api_client/api/file_system_api.py:1997-1998`（GET /files）。
        let url = self.toolbox_url(&base, "/files");
        let value = self
            .client
            .send_json(
                self.client
                    .request(reqwest::Method::GET, &url)
                    .query(&[("path", path), ("depth", "1")]),
            )
            .await?;
        Ok(parse_file_infos(&value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_http::{FakeHttpServer, FakeResponse, RecordedRequest};

    fn spec() -> SandboxSpec {
        SandboxSpec {
            workspace_id: "ws-0123456789abcdef".to_owned(),
            image: Some("roostbot/snap:1".to_owned()),
            cpus: Some(1.5),
            memory_mb: Some(1536),
            env: vec![("A".to_owned(), "1".to_owned())],
            mounts: Vec::new(),
            auto_stop_minutes: Some(15),
            ready_timeout_ms: 5_000,
        }
    }

    fn provider(server: &FakeHttpServer) -> DaytonaProvider {
        DaytonaProvider::new("secret-key", server.base_url())
    }

    /// toolbox 的 base URL 只能等端口定下来才知道，因此从请求的 Host 头派生。
    fn toolbox_url(request: &RecordedRequest) -> String {
        let host = request.header("host").unwrap_or("127.0.0.1");
        format!("http://{host}/toolbox")
    }

    #[test]
    fn create_body_uses_documented_field_names_and_units() {
        let body = create_body(&spec(), None, Some("us-east-1")).unwrap();
        assert_eq!(body["name"], "roostbot-ws-ws-012345678");
        assert_eq!(body["snapshot"], "roostbot/snap:1");
        assert_eq!(body["env"]["A"], "1");
        // cpu 只收整数核：1.5 → 2。
        assert_eq!(body["cpu"], 2);
        // memory 只收 GB：1536 MiB → 2 GB。
        assert_eq!(body["memory"], 2);
        assert_eq!(body["autoStopInterval"], 15);
        assert_eq!(body["target"], "us-east-1");
        assert_eq!(
            body["labels"]["roostbot.workspace_id"],
            json!(spec().workspace_id)
        );
    }

    #[test]
    fn create_body_prefers_spec_image_and_rejects_bad_env() {
        let mut spec = spec();
        spec.image = None;
        let body = create_body(&spec, Some("default-snap"), None).unwrap();
        assert_eq!(body["snapshot"], "default-snap");

        let mut bad = spec;
        bad.env = vec![(String::new(), "x".to_owned())];
        assert!(create_body(&bad, None, None).is_err());
    }

    #[test]
    fn state_strings_map_to_five_states() {
        for (raw, want) in [
            ("started", SandboxState::Ready),
            ("running", SandboxState::Ready),
            ("starting", SandboxState::Starting),
            ("restoring", SandboxState::Starting),
            ("paused", SandboxState::Stopped),
            ("stopped", SandboxState::Stopped),
            ("archived", SandboxState::Archived),
            ("archiving", SandboxState::Archived),
            ("destroyed", SandboxState::Gone),
            ("build_failed", SandboxState::Gone),
            ("something-new", SandboxState::Gone),
        ] {
            assert_eq!(state_from_str(raw), want, "state = {raw}");
        }
    }

    #[test]
    fn shell_join_keeps_argv_semantics() {
        let argv = |parts: &[&str]| parts.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            shell_join(&argv(&["sh", "-c", "echo hi; rm -rf /"])).unwrap(),
            "sh -c 'echo hi; rm -rf /'"
        );
        assert_eq!(
            shell_join(&argv(&["echo", "it's"])).unwrap(),
            r"echo 'it'\''s'"
        );
        assert_eq!(shell_join(&argv(&["echo", ""])).unwrap(), "echo ''");
        // 干净的 argv 不加引号，读起来就是原命令。
        assert_eq!(
            shell_join(&argv(&["git", "status", "--short"])).unwrap(),
            "git status --short"
        );
        assert!(shell_join(&[]).is_err());
    }

    #[test]
    fn exec_result_parses_exit_code_and_streams() {
        let result = parse_exec_result(&json!({"exitCode": 7, "result": "out"}), 12);
        assert_eq!(result.exit_code, 7);
        assert_eq!(result.stdout, "out");
        assert_eq!(result.stderr, "");
        assert_eq!(result.duration_ms, 12);

        // 缺 exitCode 视为成功（SDK 的 Option 语义），不报错。
        let result = parse_exec_result(&json!({"result": "ok"}), 1);
        assert_eq!(result.exit_code, 0);

        // API 目前没有 stderr；若将来有了，就照实映射。
        let result = parse_exec_result(
            &json!({"exitCode": 1, "result": "both", "stderr": "err"}),
            1,
        );
        assert_eq!(result.stderr, "err");
    }

    #[test]
    fn file_infos_parse_the_toolbox_shape() {
        let files = parse_file_infos(&json!([
            {"name": "a.txt", "path": "/w/a.txt", "size": 3, "isDir": false},
            {"name": "src", "isDir": true, "size": 0},
            {"bogus": true}
        ]));
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "/w/a.txt");
        assert!(!files[0].is_dir);
        assert!(files[1].is_dir);
    }

    #[tokio::test]
    async fn create_sends_bearer_auth_and_the_documented_body() {
        let server = FakeHttpServer::start(|request| {
            if request.method == "POST" && request.path_only() == "/sandbox" {
                FakeResponse::json(
                    201,
                    r#"{"id":"sb-1","state":"started","toolboxProxyUrl":"http://x/toolbox"}"#,
                )
            } else {
                FakeResponse::json(404, r#"{"message":"unexpected"}"#)
            }
        })
        .await
        .unwrap();

        let handle = provider(&server).create(spec()).await.unwrap();
        assert_eq!(handle.id, "sb-1");
        assert_eq!(handle.provider, SandboxProviderKind::Daytona);

        let request = server.last_request().unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path_only(), "/sandbox");
        assert_eq!(request.header("authorization"), Some("Bearer secret-key"));
        let body = request.json();
        assert_eq!(body["snapshot"], "roostbot/snap:1");
        assert_eq!(body["cpu"], 2);
        assert_eq!(body["memory"], 2);
        assert_eq!(body["autoStopInterval"], 15);
    }

    #[tokio::test]
    async fn exec_uses_the_toolbox_exec_endpoint_and_parses_the_result() {
        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("POST", "/toolbox/sb-1/process/execute") => {
                        FakeResponse::json(200, r#"{"exitCode":7,"result":"partial output"}"#)
                    }
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let handle = SandboxHandle::new("sb-1", SandboxProviderKind::Daytona);
        let exec = provider(&server).exec_server(&handle).await.unwrap();
        let result = exec
            .exec(ExecRequest {
                command: vec!["/bin/sh".to_owned(), "-c".to_owned(), "echo out".to_owned()],
                cwd: Some("/workspace".to_owned()),
                env: vec![("K".to_owned(), "v".to_owned())],
                timeout_ms: 1_500,
                policy: SandboxPolicy::DangerFullAccess,
            })
            .await
            .unwrap();
        assert_eq!(result.exit_code, 7);
        assert_eq!(result.stdout, "partial output");
        assert_eq!(result.stderr, "");

        let requests = server.requests();
        let exec_request = requests
            .iter()
            .find(|request| request.path_only() == "/toolbox/sb-1/process/execute")
            .unwrap();
        assert_eq!(exec_request.method, "POST");
        assert_eq!(
            exec_request.header("authorization"),
            Some("Bearer secret-key")
        );
        let body = exec_request.json();
        assert_eq!(body["command"], "/bin/sh -c 'echo out'");
        assert_eq!(body["cwd"], "/workspace");
        assert_eq!(body["envs"]["K"], "v");
        // 1500ms → 2 秒（向上取整，最小 1）。
        assert_eq!(body["timeout"], 2);
    }

    #[tokio::test]
    async fn exec_reports_a_gone_sandbox_from_the_toolbox_404() {
        let server = FakeHttpServer::start(|request| {
            if request.path_only() == "/sandbox/gone/toolbox-proxy-url" {
                FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
            } else {
                FakeResponse::json(404, r#"{"message":"sandbox not found"}"#)
            }
        })
        .await
        .unwrap();

        let handle = SandboxHandle::new("gone", SandboxProviderKind::Daytona);
        let provider = provider(&server);
        let exec = provider.exec_server(&handle).await.unwrap();
        let err = exec
            .exec(ExecRequest {
                command: vec!["true".to_owned()],
                cwd: None,
                env: Vec::new(),
                timeout_ms: 1_000,
                policy: SandboxPolicy::DangerFullAccess,
            })
            .await
            .unwrap_err();
        assert_eq!(provider.classify_error(&err), SandboxFailureKind::Gone);
    }

    #[tokio::test]
    async fn state_answers_gone_for_404_and_metadata_keeps_the_error() {
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/alive" => FakeResponse::json(200, r#"{"id":"alive","state":"stopped"}"#),
            _ => FakeResponse::json(404, r#"{"message":"sandbox not found"}"#),
        })
        .await
        .unwrap();
        let provider = provider(&server);

        let alive = SandboxHandle::new("alive", SandboxProviderKind::Daytona);
        assert_eq!(provider.state(&alive).await.unwrap(), SandboxState::Stopped);
        assert_eq!(provider.metadata(&alive).await.unwrap()["state"], "stopped");

        let gone = SandboxHandle::new("gone", SandboxProviderKind::Daytona);
        assert_eq!(provider.state(&gone).await.unwrap(), SandboxState::Gone);
        let err = provider.metadata(&gone).await.unwrap_err();
        assert_eq!(provider.classify_error(&err), SandboxFailureKind::Gone);
    }

    #[tokio::test]
    async fn server_errors_are_transient_and_unreachable_hosts_are_host_unavailable() {
        let server = FakeHttpServer::start(|_| FakeResponse::json(500, r#"{"message":"boom"}"#))
            .await
            .unwrap();
        let provider = provider(&server);
        let handle = SandboxHandle::new("sb-1", SandboxProviderKind::Daytona);
        let err = provider.metadata(&handle).await.unwrap_err();
        assert_eq!(provider.classify_error(&err), SandboxFailureKind::Transient);

        // 端口 1 上没有服务：连接被拒 → HostUnavailable。
        let offline = DaytonaProvider::new("key", "http://127.0.0.1:1");
        let err = offline.state(&handle).await.unwrap_err();
        assert_eq!(
            offline.classify_error(&err),
            SandboxFailureKind::HostUnavailable
        );
    }

    #[tokio::test]
    async fn host_refused_start_becomes_host_lost() {
        let server = FakeHttpServer::start(|_| {
            FakeResponse::json(
                503,
                r#"{"message":"refused by host: the host refused to start the sandbox"}"#,
            )
        })
        .await
        .unwrap();
        let provider = provider(&server);
        let err = provider.create(spec()).await.unwrap_err();
        assert_eq!(provider.classify_error(&err), SandboxFailureKind::HostLost);

        // 同一类 503，但措辞是"host recovers"（dsalpha 的 HostUnavailable 语义）。
        assert_eq!(
            classify_failure(503, "the sandbox cannot start while its host recovers"),
            SandboxFailureKind::HostUnavailable
        );
        assert_eq!(
            classify_failure(429, "rate limited"),
            SandboxFailureKind::Transient
        );
        assert_eq!(
            classify_failure(400, "bad request"),
            SandboxFailureKind::Fatal
        );
    }

    #[tokio::test]
    async fn archive_stop_autostop_and_remove_hit_documented_endpoints() {
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/sb-1" if request.method == "DELETE" => FakeResponse::json(200, "{}"),
            path if path.starts_with("/sandbox/sb-1") => FakeResponse::json(200, "{}"),
            _ => FakeResponse::json(404, "{}"),
        })
        .await
        .unwrap();
        let provider = provider(&server);
        let handle = SandboxHandle::new("sb-1", SandboxProviderKind::Daytona);

        provider.stop(&handle).await.unwrap();
        provider.archive(&handle).await.unwrap();
        provider.set_auto_stop(&handle, 30).await.unwrap();
        provider.remove(&handle).await.unwrap();

        let calls: Vec<(String, String)> = server
            .requests()
            .into_iter()
            .map(|request| (request.method.clone(), request.path_only().to_owned()))
            .collect();
        assert_eq!(
            calls,
            vec![
                ("POST".to_owned(), "/sandbox/sb-1/stop".to_owned()),
                ("POST".to_owned(), "/sandbox/sb-1/archive".to_owned()),
                ("POST".to_owned(), "/sandbox/sb-1/autostop/30".to_owned()),
                ("DELETE".to_owned(), "/sandbox/sb-1".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn remove_and_stop_are_idempotent_when_the_sandbox_is_already_gone() {
        let server = FakeHttpServer::start(|_| FakeResponse::json(404, r#"{"message":"gone"}"#))
            .await
            .unwrap();
        let provider = provider(&server);
        let handle = SandboxHandle::new("sb-1", SandboxProviderKind::Daytona);
        assert!(provider.stop(&handle).await.is_ok());
        assert!(provider.remove(&handle).await.is_ok());
        // archive 同理（它也可能被重复调用）。
        assert!(provider.archive(&handle).await.is_ok());
        // 但 set_auto_stop 不是幂等动词：机器不在要报 Gone。
        let err = provider.set_auto_stop(&handle, 5).await.unwrap_err();
        assert_eq!(provider.classify_error(&err), SandboxFailureKind::Gone);
    }

    #[tokio::test]
    async fn create_resumes_a_stopped_sandbox_instead_of_opening_a_second_one() {
        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    // 第一次按名字查到：停着的旧沙箱。
                    ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                        FakeResponse::json(200, r#"{"id":"sb-old","state":"stopped"}"#)
                    }
                    ("POST", "/sandbox/sb-old/start") => FakeResponse::json(200, "{}"),
                    ("GET", "/sandbox/sb-old") => {
                        FakeResponse::json(200, r#"{"id":"sb-old","state":"started"}"#)
                    }
                    _ => FakeResponse::json(404, "{}"),
                },
            )
            .await
            .unwrap();

        let handle = provider(&server).create(spec()).await.unwrap();
        assert_eq!(handle.id, "sb-old", "应复用同名沙箱，而不是新建");
        let calls: Vec<(String, String)> = server
            .requests()
            .iter()
            .map(|request| (request.method.clone(), request.path_only().to_owned()))
            .collect();
        assert_eq!(
            calls,
            vec![
                (
                    "GET".to_owned(),
                    "/sandbox/roostbot-ws-ws-012345678".to_owned()
                ),
                ("POST".to_owned(), "/sandbox/sb-old/start".to_owned()),
                ("GET".to_owned(), "/sandbox/sb-old".to_owned()),
            ],
            "create 必须：按名字查 → start → 等就绪，不能 POST /sandbox"
        );
    }

    #[tokio::test]
    async fn create_waits_for_starting_sandboxes() {
        let server = FakeHttpServer::start(|request| {
            if request.method == "POST" && request.path_only() == "/sandbox" {
                FakeResponse::json(201, r#"{"id":"sb-2","state":"starting"}"#)
            } else if request.path_only() == "/sandbox/sb-2" {
                FakeResponse::json(200, r#"{"id":"sb-2","state":"started"}"#)
            } else {
                FakeResponse::json(404, "{}")
            }
        })
        .await
        .unwrap();
        let handle = provider(&server).create(spec()).await.unwrap();
        assert_eq!(handle.id, "sb-2");
        assert!(
            server
                .requests()
                .iter()
                .any(|request| request.path_only() == "/sandbox/sb-2"),
            "create 必须轮询 GET /sandbox/{{id}} 直到 started"
        );
    }
}
