//! 浏览器运行时：**一个 trait，两种实现**（沙箱真实现 / 测试假实现）。
//!
//! 设计见 `docs/design/browser.md`。本模块只回答"怎么驱动浏览器"：
//!
//! - 真实现 [`SandboxBrowserRuntime`] 走沙箱 exec 起/复用 `@playwright/mcp`
//!   （入口与参数见 `assets/browser/`），再用 [`crate::mcp_direct`] 已有的
//!   streamable HTTP 会话发 `tools/call`；
//! - 假实现 [`test_support::FakeBrowserRuntime`] 不碰网络 / 不碰沙箱，供路由与
//!   仲裁测试注入。
//!
//! # 为什么 trait 里没有 start / stop
//!
//! 前端的 `start` 只是 `browser-view` 请求体上的一个布尔位（"没开就开"），
//! 不是一个独立生命周期：MCP 自己会按需拉起 Chromium，`browser_navigate` 一调
//! 就有页面。所以 `view` 的 `ctx.start` 承担"允许拉起"的语义，别的方法只要被
//! 调用就默认可以把浏览器拉起来（调用方已经表达了"我要操作它"）。
//!
//! # 观看通道
//!
//! `view` 在浏览器确实在跑时回答 [`BrowserView::Running`]，`url` 是**相对路径**
//! 的 WS 帧流地址（`/ws/v1/sandbox/{workspace_id}/browser?ticket=…`，见
//! [`crate::browser_stream`]）：票据绑工作区与用户，5 分钟有效，只在内存里签发。
//! 前端按当前页面的 origin 解析它。帧本身由 [`crate::browser_frames`] 抓取并
//! 与 REST 截图兜底共享缓存。

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use roostbot_core::WorkspaceId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::browser_mcp::BrowserMcpConfig;
use crate::state::AppState;

/// 能力开关的 key（`routes/features.rs` 的静态清单）。
pub const BROWSER_FEATURE: &str = "browser";

/// 强制打开浏览器 MCP 注册的环境变量（feature 静态为 `false` 时的逃生口）。
///
/// 与 `ROOSTBOT_BROWSER_MCP_URL` 是两个问题：那个回答"端点在哪儿"，这个回答
/// "要不要把端点接到工具面"。未配置端点时它什么也打开不了。
pub const BROWSER_ENABLED_ENV: &str = "ROOSTBOT_BROWSER_ENABLED";

/// 浏览器 MCP 在工具面里的 server 名（`browser__<tool>` 的前半）。
pub const BROWSER_MCP_SERVER_NAME: &str = "browser";

/// 沙箱镜像里 Playwright MCP 的启动入口（见 `assets/browser/Dockerfile`）。
pub const BROWSER_ENTRYPOINT: &str = "/usr/local/bin/browser-entrypoint";

/// 探活超时：`initialize` 一次握手，够本地回环应答了。
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// 拉起浏览器后等端点应答的上限。
const START_TIMEOUT: Duration = Duration::from_secs(20);

/// 拉起后的轮询间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 发一次 MCP `tools/call` 的墙钟（与 `mcp_direct::CALL_TIMEOUT` 同量级）。
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

// ------------------------------------------------------------------ 请求上下文

/// 一次浏览器操作的身份：哪个工作区、谁在调、允不允许顺手把浏览器拉起来。
///
/// 归属校验在路由层已经做过（`workspace_for`）；运行时再做一次是因为"能拿到
/// 工作区 id"不等于"这个用户拥有它"——运行时不接受未经校验的 id。
#[derive(Debug, Clone)]
pub struct BrowserCtx {
    /// 浏览器落在哪个工作区的沙箱里。
    pub workspace_id: WorkspaceId,
    /// 发起者（工作区所有者；共享工作区里是当前用户）。
    pub user_id: String,
    /// `true` = 允许在这次调用里拉起浏览器（前端 `browser-view` 的 `start`）。
    pub start: bool,
}

impl BrowserCtx {
    /// 构造一个上下文。
    #[must_use]
    pub fn new(workspace_id: WorkspaceId, user_id: impl Into<String>, start: bool) -> Self {
        Self {
            workspace_id,
            user_id: user_id.into(),
            start,
        }
    }
}

// ------------------------------------------------------------------ 观看答案

/// 前端 `BrowserViewAnswer`（`apps/web/.../api/sandbox.ts`）的服务端形状。
///
/// 序列化后与前端类型逐字段一致：`{"state":"running","url":"…"}` 或
/// `{"state":"idle"}` —— **单位变体不带任何多余字段**。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BrowserView {
    /// 浏览器在跑，`url` 是观看通道的短时地址（本批由假实现覆盖）。
    Running {
        /// 帧流地址；真实现本批**不会**返回这个变体（没有帧流）。
        url: String,
    },
    /// 没开。前端会提示"打开"。
    Idle,
    /// 机器内存不足，拒绝打开。
    LowMemory,
    /// 曾经在跑，现在已经停了。
    Stopped,
    /// 前端 / 镜像版本太旧。
    Outdated,
    /// 这个部署没有可观看的浏览器。
    Unavailable,
}

impl Default for BrowserView {
    /// 没有状态就是"没开"（`idle`），不是"不可用"。
    fn default() -> Self {
        Self::Idle
    }
}

// ------------------------------------------------------------------ 角色

/// 这次调用是"看"还是"动"。
///
/// 只读（`View`）不该被人的接管挡掉：看和动分开（设计文档 §3 规则 2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlRole {
    /// 观看者：只读，不抢控制。
    View,
    /// 操作者：拿控制 / 改页面。
    Control,
}

// ------------------------------------------------------------------ 错误

/// 浏览器运行时的稳定错误分类。
///
/// `code()` 是路由层映射 HTTP 码的依据；**不把底层错误文本当码**。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrowserError {
    /// 这个部署/工作区没有浏览器（没端点、没沙箱、起不来）。
    #[error("浏览器不可用: {0}")]
    Unavailable(String),
    /// 网络 / 协议层失败。
    #[error("transport: {0}")]
    Transport(String),
    /// MCP 服务端回了 JSON-RPC error。
    #[error("server_error: {0}")]
    ServerError(String),
    /// 浏览器没在跑（导航前的确定性回答，不是一次失败）。
    #[error("浏览器没在跑")]
    NotRunning,
    /// 地址不是网页地址（scheme 不对 / 解析不了）。
    #[error("地址不可用: {0}")]
    BadAddress(String),
    /// 做过了但没成功（页面打不开、截图里没有图）。
    #[error("操作失败: {0}")]
    Failed(String),
}

impl BrowserError {
    /// 稳定的机器可读码。
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "browser_unavailable",
            Self::Transport(_) => "browser_transport",
            Self::ServerError(_) => "browser_server_error",
            Self::NotRunning => "browser_not_running",
            Self::BadAddress(_) => "browser_bad_address",
            Self::Failed(_) => "browser_failed",
        }
    }

    /// 是不是"这个部署没有浏览器"（路由据此回 501，而不是 503）。
    #[must_use]
    pub const fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

/// `McpDirectError` → 浏览器错误：只保留分类，不把内部文案当码。
fn mcp_error(err: &crate::mcp_direct::McpDirectError) -> BrowserError {
    match err {
        crate::mcp_direct::McpDirectError::Transport(message) => {
            BrowserError::Transport(message.clone())
        }
        crate::mcp_direct::McpDirectError::ServerError(message) => {
            BrowserError::ServerError(message.clone())
        }
        other => BrowserError::Failed(other.to_string()),
    }
}

// ------------------------------------------------------------------ trait

/// 驱动一台工作区里的浏览器。
///
/// 实现必须是 `Send + Sync`：一个 `Arc<dyn BrowserRuntime>` 会被多个请求克隆。
///
/// 用 [`async_trait`] 而不是原生 `async fn`：`AppState` 里存的是
/// `Arc<dyn BrowserRuntime>`，而原生 `async fn` 的 trait 不是 dyn-compatible
/// （对象安全要求返回装箱 future）。
#[async_trait]
pub trait BrowserRuntime: Send + Sync + std::fmt::Debug {
    /// 启动（`ctx.start`）并返回观看信息；不支持观看时返回 [`BrowserView::Unavailable`]。
    async fn view(&self, ctx: &BrowserCtx) -> Result<BrowserView, BrowserError>;

    /// 请求 / 释放页面控制权。`role` 区分只读观看与动手操作。
    async fn control(&self, ctx: &BrowserCtx, role: ControlRole) -> Result<(), BrowserError>;

    /// 把页面导航到一个**已经过出口策略校验**的地址。
    async fn navigate(&self, ctx: &BrowserCtx, url: &str) -> Result<(), BrowserError>;

    /// 抓一帧 PNG/JPEG 字节（WS 帧流与 REST 截图兜底共用）。
    async fn screenshot(&self, ctx: &BrowserCtx) -> Result<Vec<u8>, BrowserError>;

    /// 执行帧流上行的一组 `tools/call`（鼠标 / 键盘，见 [`crate::browser_input`]）。
    ///
    /// 传的是**已校验过的**调用序列（工具名固定、参数已归一），运行时只负责
    /// 串行发出并检查 `isError`；空切片是合法的 no-op（例如 `keyUp`）。
    async fn send_input(
        &self,
        ctx: &BrowserCtx,
        calls: &[(&'static str, Value)],
    ) -> Result<(), BrowserError>;
}

// ------------------------------------------------------------------ 真实现

/// 沙箱里的 Playwright MCP。
///
/// # 为什么持有一份**不含浏览器运行时**的 [`AppState`] 快照
///
/// 运行时需要读工作区、拿沙箱执行器；但 `Arc<dyn BrowserRuntime>` 又存在
/// `AppState` 里。若运行时持有真正的 `AppState`，两者互为强引用 → 永远不释放
/// （Arc 环）。所以构造方（`AppStateBuilder::build`）先在 `browser: None` 时
/// clone 一份状态交给运行时，再把它挂到外层状态上——**内层永远拿不到自己**。
#[derive(Debug)]
pub struct SandboxBrowserRuntime {
    state: AppState,
    config: Arc<BrowserMcpConfig>,
}

impl SandboxBrowserRuntime {
    /// 用一份"还没有浏览器运行时"的状态 + 已验证的端点构造。
    #[must_use]
    pub fn new(state: AppState, config: Arc<BrowserMcpConfig>) -> Self {
        Self { state, config }
    }

    /// 控制面要拨的 MCP 端点。
    fn endpoint(&self) -> &str {
        self.config.endpoint()
    }

    /// 端点是否在应答（`initialize` 成功 = MCP 进程活着）。
    async fn endpoint_up(&self) -> bool {
        crate::mcp_direct::probe_http_endpoint(self.endpoint(), Vec::new(), PROBE_TIMEOUT)
            .await
            .is_ok()
    }

    /// 通过沙箱 exec 起一个 `@playwright/mcp`，然后等端点应答。
    ///
    /// 入口脚本自己会 `exec playwright-mcp --port … --host 127.0.0.1 --isolated`；
    /// 这里只负责把它放到后台并等端口。已经起过（端口占着）时，脚本会因 bind
    /// 失败退出——所以**先探活再起**，重复调用幂等。
    async fn start_mcp(&self, ctx: &BrowserCtx) -> Result<(), BrowserError> {
        let workspace = self
            .state
            .stores
            .workspace
            .get(ctx.workspace_id)
            .await
            .map_err(|err| BrowserError::Unavailable(format!("读工作区失败: {err}")))?
            .ok_or_else(|| BrowserError::Unavailable("工作区不存在".to_owned()))?;
        if workspace.owner_id != ctx.user_id {
            return Err(BrowserError::Unavailable("工作区不属于当前用户".to_owned()));
        }
        let (server, cwd) = crate::sandbox::exec_for_workspace(
            &self.state,
            ctx.workspace_id,
            &workspace.owner_id,
            &workspace.dir_name,
        )
        .await
        .map_err(|err| {
            BrowserError::Unavailable(format!("这个部署没有可用的沙箱执行面: {}", err.detail()))
        })?;
        // 后台起、日志落 /tmp：exec 会话结束后进程还得活着，所以 setsid + 重定向。
        let command =
            format!("setsid {BROWSER_ENTRYPOINT} >/tmp/browser-mcp.log 2>&1 </dev/null &");
        let mut env = vec![
            (
                "BROWSER_MCP_PORT".to_owned(),
                self.config.port().to_string(),
            ),
            ("BROWSER_MCP_HOST".to_owned(), "127.0.0.1".to_owned()),
        ];
        // 出口代理是**强制路径**：沙箱里的 Chromium 必须以 `--proxy-server` 指向
        // 它（`assets/browser/entrypoint.sh` 把它翻成 Playwright MCP 的参数）。
        // 没配代理时是"本机直连"形态：导航仍判策略，页面自发的请求拦不住。
        if let Some(proxy) = self.state.browser_egress.sandbox_proxy_url() {
            env.push(("BROWSER_MCP_PROXY".to_owned(), proxy.to_owned()));
        }
        let request = roostbot_ports::ExecRequest {
            command: vec!["sh".to_owned(), "-c".to_owned(), command],
            cwd: Some(cwd),
            env,
            timeout_ms: 10_000,
            // 启动脚本要写工作区里的 `.agents/browser`；隔离边界是容器本身。
            policy: roostbot_policy::SandboxPolicy::DangerFullAccess,
        };
        let result = server
            .exec(request)
            .await
            .map_err(|err| BrowserError::Unavailable(format!("起浏览器失败: {err}")))?;
        if result.exit_code != 0 {
            return Err(BrowserError::Unavailable(format!(
                "起浏览器失败（exit {}）: {}",
                result.exit_code,
                result.stderr.trim()
            )));
        }
        let deadline = Instant::now() + START_TIMEOUT;
        while Instant::now() < deadline {
            if self.endpoint_up().await {
                return Ok(());
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        Err(BrowserError::Unavailable(
            "浏览器 MCP 在超时内没有应答".to_owned(),
        ))
    }

    /// 浏览器必须已经在跑；不在就起。
    async fn ensure_running(&self, ctx: &BrowserCtx) -> Result<(), BrowserError> {
        if self.endpoint_up().await {
            return Ok(());
        }
        self.start_mcp(ctx).await
    }

    /// 一次 `tools/call`，返回原始 `result` 信封。
    async fn call_tool(&self, tool: &str, arguments: Value) -> Result<Value, BrowserError> {
        crate::mcp_direct::call_http_tool_raw(self.endpoint(), tool, arguments, CALL_TIMEOUT)
            .await
            .map_err(|err| mcp_error(&err))
    }
}

#[async_trait]
impl BrowserRuntime for SandboxBrowserRuntime {
    async fn view(&self, ctx: &BrowserCtx) -> Result<BrowserView, BrowserError> {
        if !self.endpoint_up().await {
            if !ctx.start {
                return Ok(BrowserView::Idle);
            }
            self.start_mcp(ctx).await?;
        }
        // 浏览器在跑：签一张短期观看票。URL 是**相对路径**（主机由反代 /
        // 浏览器按当前页面补），令牌里绑定了工作区与用户，URL 本身只有令牌。
        let expires_at = chrono::Utc::now().timestamp()
            + i64::try_from(crate::browser_stream::STREAM_TICKET_TTL_SECS).unwrap_or(300);
        let ticket = crate::browser_stream::encode_ticket(
            self.state.secrets.as_ref(),
            ctx.workspace_id,
            &ctx.user_id,
            expires_at,
        );
        Ok(BrowserView::Running {
            url: crate::browser_stream::stream_path(ctx.workspace_id, &ticket, None),
        })
    }

    async fn control(&self, ctx: &BrowserCtx, role: ControlRole) -> Result<(), BrowserError> {
        // Playwright MCP 没有"控制权"这个概念：独占是控制面的 ControlLease 实现的
        // （见 `browser_lease.rs`）。这里只保证浏览器是活的——人接管时页面得能看。
        tracing::debug!(workspace_id = %ctx.workspace_id, ?role, "浏览器控制权由 ControlLease 仲裁");
        self.ensure_running(ctx).await
    }

    async fn navigate(&self, ctx: &BrowserCtx, url: &str) -> Result<(), BrowserError> {
        self.ensure_running(ctx).await?;
        let result = self
            .call_tool("browser_navigate", json!({ "url": url }))
            .await?;
        // MCP 的业务失败用 `isError` 表达；它仍然是一个 HTTP 200 的 result。
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(BrowserError::Failed(render_error_text(&result)));
        }
        Ok(())
    }

    async fn screenshot(&self, ctx: &BrowserCtx) -> Result<Vec<u8>, BrowserError> {
        // 轮询兜底不该顺手把浏览器拉起来：`start` 没给时，端点没起就是
        // "没开"（路由回 idle），而不是一次静默启动。
        if !ctx.start && !self.endpoint_up().await {
            return Err(BrowserError::NotRunning);
        }
        self.ensure_running(ctx).await?;
        // JPEG 而不是 MCP 的默认 PNG：帧流按 ≤2fps 推，同样的画质 JPEG 小一个
        // 量级（前端 `browserStream.ts` 也按 `data:image/jpeg` 画）。MCP 忽略
        // `type` 时退回 PNG，帧缓存按图片头认 mime，不猜。
        let result = self
            .call_tool(
                "browser_take_screenshot",
                json!({ "type": "jpeg", "quality": 70 }),
            )
            .await?;
        image_bytes(&result)
    }

    async fn send_input(
        &self,
        ctx: &BrowserCtx,
        calls: &[(&'static str, Value)],
    ) -> Result<(), BrowserError> {
        if calls.is_empty() {
            return Ok(());
        }
        self.ensure_running(ctx).await?;
        // 串行：同一连接同一时刻只有一条 `tools/call` 在路上（见 `browser_input`
        // 模块文档的映射损失）。慢页面不会因为乱序输入而点错位置。
        for (tool, arguments) in calls {
            let result = self.call_tool(tool, arguments.clone()).await?;
            if result.get("isError").and_then(Value::as_bool) == Some(true) {
                return Err(BrowserError::Failed(render_error_text(&result)));
            }
        }
        Ok(())
    }
}

/// MCP 结果里的图片块 → 字节。Playwright 返回 `content: [{type:"image", data:"…"}]`。
fn image_bytes(result: &Value) -> Result<Vec<u8>, BrowserError> {
    let blocks = result
        .get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        if let Some(data) = block.get("data").and_then(Value::as_str) {
            return base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|err| BrowserError::Failed(format!("截图不是合法 base64: {err}")));
        }
    }
    Err(BrowserError::Failed("MCP 结果里没有图片内容".to_owned()))
}

/// `isError: true` 的结果正文（优先 `content[].text`，否则原样 JSON）。
fn render_error_text(result: &Value) -> String {
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        result.to_string()
    } else {
        text
    }
}

// ------------------------------------------------------------------ 注册判定

/// 浏览器内置 MCP server 应不应该接进线程的工具面。
///
/// 两个条件同时成立才注册：
/// 1. 部署配了 `ROOSTBOT_BROWSER_MCP_URL`（[`BrowserMcpConfig`]）；
/// 2. 能力开关 `browser` 被打开（静态 `false`；`PUT /features/browser` 的进程内
///    覆盖），或者运维用 [`BROWSER_ENABLED_ENV`] 强制。
///
/// 纯函数：测试不碰进程环境与全局覆盖表。端点存在但开关关着时**不注册**——
/// 这正是"能力关闭"的默认形态。
#[must_use]
pub fn browser_mcp_entry(
    config: Option<&BrowserMcpConfig>,
    feature_enabled: bool,
    env_forced: bool,
) -> Option<crate::BuiltinMcpServer> {
    let config = config?;
    if !(feature_enabled || env_forced) {
        return None;
    }
    Some(crate::mcp_surface::BuiltinMcpServer::browser(config))
}

/// [`browser_mcp_entry`] 的部署版：读当前状态的端点、能力开关与进程环境。
///
/// 每次判定都读一遍开关表（而不是在 `build()` 里算一次）：`PUT /features/browser`
/// 是进程内覆盖，改了就该影响**下一回合**的工具面，不需要重启。
#[must_use]
pub fn browser_mcp_entry_for(state: &AppState) -> Option<crate::BuiltinMcpServer> {
    browser_mcp_entry(
        state.browser_mcp.as_deref(),
        crate::routes::features::effective(BROWSER_FEATURE),
        browser_force_enabled(),
    )
}

/// [`BROWSER_ENABLED_ENV`] 是不是真值（`1` / `true` / `yes` / `on`）。
#[must_use]
pub fn browser_force_enabled() -> bool {
    force_enabled(std::env::var_os(BROWSER_ENABLED_ENV).as_deref())
}

/// 可注入环境的真值判定。
///
/// 不在测试里写进程环境：edition 2024 的 `set_var` 是 `unsafe`，而本仓库
/// `unsafe_code = "forbid"`（测试并行也会互相踩）。
fn force_enabled(raw: Option<&std::ffi::OsStr>) -> bool {
    raw.and_then(std::ffi::OsStr::to_str)
        .map(str::trim)
        .is_some_and(|value| {
            value.eq_ignore_ascii_case("1")
                || value.eq_ignore_ascii_case("true")
                || value.eq_ignore_ascii_case("yes")
                || value.eq_ignore_ascii_case("on")
        })
}

// ------------------------------------------------------------------ 假实现

#[cfg(test)]
pub(crate) mod test_support {
    //! 路由 / 仲裁测试共用的假浏览器：记录调用、可配置观看答案、可整体不可用。

    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;

    use super::{BrowserCtx, BrowserError, BrowserRuntime, BrowserView, ControlRole};

    /// 一个 640x480 的 PNG 头（后面没有像素数据：帧缓存只解析尺寸）。
    pub fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
        bytes
    }

    /// 不碰网络、不碰沙箱的浏览器。
    #[derive(Debug)]
    pub struct FakeBrowserRuntime {
        /// 置 true 时四个方法都回 `Unavailable`（模拟没配沙箱 / 端点的部署）。
        unavailable: bool,
        view: Mutex<BrowserView>,
        control_calls: AtomicUsize,
        roles: Mutex<Vec<ControlRole>>,
        navigations: Mutex<Vec<String>>,
        inputs: Mutex<Vec<(String, serde_json::Value)>>,
        screenshot_calls: AtomicUsize,
        screenshot: Vec<u8>,
    }

    impl FakeBrowserRuntime {
        /// 一台会成功、按 `view` 回答的浏览器。
        pub fn new(view: BrowserView) -> Arc<Self> {
            Self::build(view, false)
        }

        /// 一台在跑的浏览器（观看答案 `running`）。
        pub fn running(url: &str) -> Arc<Self> {
            Self::new(BrowserView::Running {
                url: url.to_owned(),
            })
        }

        /// 一台没开的浏览器。
        pub fn idle() -> Arc<Self> {
            Self::new(BrowserView::Idle)
        }

        /// 这个部署没有浏览器：所有调用都 `Unavailable`。
        pub fn unavailable() -> Arc<Self> {
            Self::build(BrowserView::Unavailable, true)
        }

        fn build(view: BrowserView, unavailable: bool) -> Arc<Self> {
            Arc::new(Self {
                unavailable,
                view: Mutex::new(view),
                control_calls: AtomicUsize::new(0),
                roles: Mutex::new(Vec::new()),
                navigations: Mutex::new(Vec::new()),
                inputs: Mutex::new(Vec::new()),
                screenshot_calls: AtomicUsize::new(0),
                screenshot: png_header(640, 480),
            })
        }

        /// 被导航过的地址（按顺序）。
        pub fn navigations(&self) -> Vec<String> {
            self.navigations
                .lock()
                .expect("fake 浏览器锁未被毒化")
                .clone()
        }

        /// 被发过的输入 `tools/call`（按顺序）。
        pub fn inputs(&self) -> Vec<(String, serde_json::Value)> {
            self.inputs.lock().expect("fake 浏览器锁未被毒化").clone()
        }

        /// `control` 被调了几次、分别是什么角色。
        pub fn control_calls(&self) -> Vec<ControlRole> {
            self.roles.lock().expect("fake 浏览器锁未被毒化").clone()
        }

        /// `screenshot` 被调了几次。
        pub fn screenshot_calls(&self) -> usize {
            self.screenshot_calls.load(Ordering::SeqCst)
        }

        fn unavailable_error() -> BrowserError {
            BrowserError::Unavailable("fake: 没有浏览器".to_owned())
        }
    }

    #[async_trait]
    impl BrowserRuntime for FakeBrowserRuntime {
        async fn view(&self, _ctx: &BrowserCtx) -> Result<BrowserView, BrowserError> {
            if self.unavailable {
                return Err(Self::unavailable_error());
            }
            Ok(self.view.lock().expect("fake 浏览器锁未被毒化").clone())
        }

        async fn control(&self, _ctx: &BrowserCtx, role: ControlRole) -> Result<(), BrowserError> {
            if self.unavailable {
                return Err(Self::unavailable_error());
            }
            self.control_calls.fetch_add(1, Ordering::SeqCst);
            self.roles.lock().expect("fake 浏览器锁未被毒化").push(role);
            Ok(())
        }

        async fn navigate(&self, _ctx: &BrowserCtx, url: &str) -> Result<(), BrowserError> {
            if self.unavailable {
                return Err(Self::unavailable_error());
            }
            self.navigations
                .lock()
                .expect("fake 浏览器锁未被毒化")
                .push(url.to_owned());
            Ok(())
        }

        async fn screenshot(&self, _ctx: &BrowserCtx) -> Result<Vec<u8>, BrowserError> {
            if self.unavailable {
                return Err(Self::unavailable_error());
            }
            self.screenshot_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.screenshot.clone())
        }

        async fn send_input(
            &self,
            _ctx: &BrowserCtx,
            calls: &[(&'static str, serde_json::Value)],
        ) -> Result<(), BrowserError> {
            if self.unavailable {
                return Err(Self::unavailable_error());
            }
            let mut inputs = self.inputs.lock().expect("fake 浏览器锁未被毒化");
            for (tool, arguments) in calls {
                inputs.push(((*tool).to_owned(), arguments.clone()));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::FakeBrowserRuntime;
    use super::*;

    fn ctx() -> BrowserCtx {
        BrowserCtx::new(WorkspaceId::now(), "user-alice", false)
    }

    /// 观看答案的 JSON 与前端 `BrowserViewAnswer` 逐字段一致：running 带 url，
    /// 其余变体只有 state（不多带一个 `url: null`）。
    #[test]
    fn the_view_answer_matches_the_frontend_union() {
        let running = serde_json::to_value(BrowserView::Running {
            url: "wss://view.example.com/b/tok".to_owned(),
        })
        .expect("序列化 running");
        assert_eq!(
            running,
            json!({"state": "running", "url": "wss://view.example.com/b/tok"})
        );
        for (view, state) in [
            (BrowserView::Idle, "idle"),
            (BrowserView::LowMemory, "low_memory"),
            (BrowserView::Stopped, "stopped"),
            (BrowserView::Outdated, "outdated"),
            (BrowserView::Unavailable, "unavailable"),
        ] {
            assert_eq!(
                serde_json::to_value(&view).expect("序列化"),
                json!({ "state": state })
            );
        }
        // 反序列化同一份形状（契约测试 / 前端回放用）。
        let parsed: BrowserView =
            serde_json::from_value(json!({"state":"running","url":"x"})).expect("解析 running");
        assert_eq!(
            parsed,
            BrowserView::Running {
                url: "x".to_owned()
            }
        );
    }

    /// 假浏览器：四个方法成功路径都真的做事。
    #[tokio::test]
    async fn the_fake_runs_every_operation() {
        let fake = FakeBrowserRuntime::running("wss://view.example.com/b/tok");
        assert_eq!(
            fake.view(&ctx()).await.expect("view"),
            BrowserView::Running {
                url: "wss://view.example.com/b/tok".to_owned()
            }
        );
        fake.control(&ctx(), ControlRole::Control)
            .await
            .expect("control");
        assert_eq!(fake.control_calls(), vec![ControlRole::Control]);
        fake.navigate(&ctx(), "https://example.com")
            .await
            .expect("navigate");
        assert_eq!(fake.navigations(), vec!["https://example.com".to_owned()]);
        assert_eq!(
            fake.screenshot(&ctx()).await.expect("screenshot"),
            super::test_support::png_header(640, 480)
        );
        assert_eq!(fake.screenshot_calls(), 1);
        fake.send_input(
            &ctx(),
            &[("browser_mouse_down", json!({ "button": "left" }))],
        )
        .await
        .expect("send_input");
        assert_eq!(
            fake.inputs(),
            vec![("browser_mouse_down".to_owned(), json!({ "button": "left" }))]
        );
    }

    /// 假浏览器：不可用部署四个方法都回 `Unavailable`，且什么都没做。
    #[tokio::test]
    async fn the_fake_is_unavailable_everywhere() {
        let fake = FakeBrowserRuntime::unavailable();
        for error in [
            fake.view(&ctx()).await.expect_err("view"),
            fake.control(&ctx(), ControlRole::View)
                .await
                .expect_err("control"),
            fake.navigate(&ctx(), "https://example.com")
                .await
                .expect_err("navigate"),
            fake.screenshot(&ctx()).await.expect_err("screenshot"),
            fake.send_input(&ctx(), &[("browser_mouse_down", json!({}))])
                .await
                .expect_err("send_input"),
        ] {
            assert!(error.is_unavailable(), "{error}");
            assert_eq!(error.code(), "browser_unavailable");
        }
        assert!(fake.navigations().is_empty());
        assert!(fake.control_calls().is_empty());
        assert_eq!(fake.screenshot_calls(), 0);
    }

    /// 注册判定：端点 + 开关，缺一不注册。
    #[test]
    fn registration_needs_an_endpoint_and_a_switch() {
        let config = BrowserMcpConfig::parse("http://127.0.0.1:8931/mcp").expect("端点合法");
        assert!(
            browser_mcp_entry(None, true, true).is_none(),
            "没有端点就没有可注册的"
        );
        assert!(
            browser_mcp_entry(Some(&config), false, false).is_none(),
            "开关关着"
        );
        let entry = browser_mcp_entry(Some(&config), true, false).expect("feature 打开");
        assert_eq!(entry.name, BROWSER_MCP_SERVER_NAME);
        assert_eq!(entry.url.as_deref(), Some("http://127.0.0.1:8931/mcp"));
        assert_eq!(entry.transport, roostbot_store::McpTransport::Http);
        assert!(entry.enabled);
        // env 强制是独立逃生口：feature 不开也能注册。
        assert!(browser_mcp_entry(Some(&config), false, true).is_some());
    }

    /// env 真值只认常见写法；大小写与空白不影响。
    #[test]
    fn the_force_flag_accepts_the_usual_spellings() {
        for value in ["1", "true", "TRUE", "yes", "On", " 1 "] {
            assert!(force_enabled(Some(std::ffi::OsStr::new(value))), "{value}");
        }
        for value in ["", "0", "false", "no", "off", "2"] {
            assert!(!force_enabled(Some(std::ffi::OsStr::new(value))), "{value}");
        }
        assert!(!force_enabled(None));
        // 本进程没设这个变量：真实读取器也回 false。
        if std::env::var_os(BROWSER_ENABLED_ENV).is_none() {
            assert!(!browser_force_enabled());
        }
    }

    /// 截图解析：Playwright 的 image 块 → 字节；没有图就是失败。
    #[test]
    fn screenshots_come_out_of_image_content_blocks() {
        let bytes = b"png-bytes";
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let result = json!({
            "content": [
                {"type": "text", "text": "Took a screenshot"},
                {"type": "image", "data": encoded, "mimeType": "image/png"},
            ]
        });
        assert_eq!(image_bytes(&result).expect("截图"), bytes);

        let no_image = json!({"content": [{"type": "text", "text": "no image"}]});
        assert!(matches!(
            image_bytes(&no_image),
            Err(BrowserError::Failed(_))
        ));
        let bad_base64 = json!({"content": [{"type": "image", "data": "@@@"}]});
        assert!(matches!(
            image_bytes(&bad_base64),
            Err(BrowserError::Failed(_))
        ));
    }
}
