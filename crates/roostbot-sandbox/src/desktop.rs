//! 桌面能力：`DesktopRuntime` 与三个 provider 的落地（Daytona 真实现，docker / local 诚实不可用）。
//!
//! 与 [`crate::SandboxProvider`] 的关系和 `ExecServer` 一样：主接口只回答机器生命周期，
//! **能力 trait 单独一层**（`docs/design/sandbox-providers.md` 的约定）。控制面拿
//! `Arc<dyn DesktopRuntime>`，不因为某个 provider 没有桌面就去伪造黑图 / 空 URL。
//!
//! # Daytona 的端点
//!
//! | 动作 | 端点 | 出处 |
//! |---|---|---|
//! | 状态 | `GET  {toolbox}/{id}/computeruse/status` | `daytona_toolbox_api_client/api/computer_use_api.py:2525` |
//! | 启动 | `POST {toolbox}/{id}/computeruse/start` | 同上 `:6757` |
//! | 截图 | `GET  {toolbox}/{id}/computeruse/screenshot/compressed?format=png` | 同上 `:8272` |
//! | 预览 | `GET  {api}/sandbox/{id}/ports/{port}/signed-preview-url` | 控制面 `sandbox_api.py`（**不在 toolbox**） |
//!
//! **没有** `/computeruse/preview` 这个 toolbox 路由（`daytona_toolbox_api_client`
//! 0.148.0 / 0.234.0 都没有）：桌面预览走 Daytona 的端口预览，端口由
//! `ROOSTBOT_DAYTONA_DESKTOP_PORT` 配置（默认 6080 = noVNC）。
//!
//! dsalpha 走 SDK 的 `sandbox.computer_use.{start,get_status,screenshot.take_compressed}`
//! （`providers/daytona_runtime.py:322-334`）；这里直接发 HTTP，因为 Rust 侧没有 SDK。
//! 截图响应是 `{"screenshot": "<base64>", "sizeBytes": ...}`（模型
//! `models/screenshot_response.py`），**解 base64 之后是 PNG**，不是原始字节。
//!
//! # docker / local
//!
//! 两者都返回 [`DesktopError::Unavailable`]：docker 的镜像里没有 Xvfb/x11vnc，
//! local 更是没有隔离的桌面。**不伪造一张黑图**——前端按 `desktop_unavailable`
//! 隐藏入口（契约 §3.3）。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use roostbot_ports::{
    ExecError, PreviewUrl, SandboxFailureKind, SandboxHandle, SandboxProviderKind,
};
use serde_json::Value;
use thiserror::Error;

use crate::daytona::DaytonaClient;
use crate::{NO_PROVIDER, SandboxSettings};

/// 桌面的可观测状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopStatus {
    /// 桌面进程是否已经在跑（Daytona 的 `status == "active"`）。
    pub active: bool,
    /// 供应商原样回报的状态串。`None` = 还没起来 / 供应商没给。
    pub detail: Option<String>,
}

impl DesktopStatus {
    /// 已经在跑。
    #[must_use]
    pub fn active() -> Self {
        Self {
            active: true,
            detail: Some("active".to_owned()),
        }
    }

    /// 还没起来。
    #[must_use]
    pub fn inactive() -> Self {
        Self {
            active: false,
            detail: None,
        }
    }
}

/// 鼠标键。Daytona 的 `mouse/click` 只认这三个字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    /// Daytona 的 `MouseClickRequest.button` 取值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }

    /// 严格解析；未知字符串返回 `None`（由调用方翻成 400，不静默按 left 处理）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "middle" => Some(Self::Middle),
            _ => None,
        }
    }
}

/// 一条要注入到远程桌面的输入。
///
/// 协议层的 `mouse down/up` 由 API 层折叠成 [`Self::MouseClick`]：Daytona 的
/// computer_use 只有 `mouse/click`，没有单独的 button-down/up 端点；这里不
/// 发明一个供应商不支持的形状。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopInput {
    /// 把光标移动到 `(x, y)`。
    MouseMove { x: u32, y: u32 },
    /// 在 `(x, y)` 点一下（`double` 只对 click 有意义）。
    MouseClick {
        x: u32,
        y: u32,
        button: MouseButton,
        double: bool,
    },
    /// 逐字输入。`delay_ms` 是 Daytona 的 `delay`（毫秒 / 键）。
    Type { text: String, delay_ms: Option<u32> },
    /// 按一个键（可带修饰键）。
    KeyPress { key: String, modifiers: Vec<String> },
    /// 一个原子热键组合，例如 `ctrl+c`。
    KeyCombo { keys: String },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DesktopError {
    /// 这个 provider 没有桌面能力（docker / local）。
    ///
    /// 控制面据此回 501 `desktop_unavailable`：**能力不存在**，不是"暂时失败"。
    #[error("桌面不可用: {0}")]
    Unavailable(String),
    /// 供应商说沙箱没了（404）。上层可以据此提示重建机器。
    #[error("沙箱不存在: {0}")]
    Gone(String),
    /// 其它失败（传输 / 5xx / 响应形状不对）。
    #[error("桌面操作失败: {0}")]
    Failed(String),
}

impl DesktopError {
    /// 这个错误是不是"没有桌面能力"（而不是一次失败）。
    #[must_use]
    pub const fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

/// 机器桌面的能力接口。
///
/// 三个方法都按 `SandboxHandle` 定位机器：控制面只认这一层，不关心 provider。
#[async_trait]
pub trait DesktopRuntime: Send + Sync {
    /// 确保桌面已经起来（幂等）。
    async fn start(&self, handle: &SandboxHandle) -> Result<(), DesktopError>;
    /// 读一次状态。
    async fn status(&self, handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError>;
    /// 取一张截图。返回**PNG 字节**（不是 base64 字符串）。
    async fn screenshot(&self, handle: &SandboxHandle) -> Result<Vec<u8>, DesktopError>;
    /// 注入一条键鼠输入。
    ///
    /// 只有持有 control 会话的连接才会调用；权限判定在 API 层，provider 只负责
    /// 把输入送到正确的端点。
    async fn input(&self, handle: &SandboxHandle, input: &DesktopInput)
    -> Result<(), DesktopError>;

    /// 这个 provider 支持的桌面传输（issue #97 P0）。
    ///
    /// 空 = 没有桌面能力，前端应隐藏入口。**声明必须与 [`Self::preview`] 一致**：
    /// 拿不到预览 URL 的 provider 不能声明 `novnc`（#146）。
    fn transports(&self) -> &'static [&'static str] {
        &[]
    }

    /// 桌面预览 URL。默认 `None` = 这个 provider 不支持（控制面回 501）。
    ///
    /// `Ok(None)` 与 [`DesktopError::Unavailable`] 都表示"没有预览"：不能
    /// 返回伪造的 URL。
    async fn preview(&self, _handle: &SandboxHandle) -> Result<Option<PreviewUrl>, DesktopError> {
        Ok(None)
    }

    /// 桌面心跳。默认就是读一次 status；有的供应商需要额外探活时再覆盖。
    async fn heartbeat(&self, handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError> {
        self.status(handle).await
    }
}

/// PNG 魔数：Daytona 的截图解码后必须是它，否则按失败报（不把 JSON / HTML 当图片）。
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// desktop snapshot 里 noVNC 的默认端口。
pub const DEFAULT_DESKTOP_PORT: u16 = 6080;

/// 覆盖桌面端口的变量名；空白 = 关闭桌面预览（`transports()` 返回空）。
pub const DESKTOP_PORT_ENV: &str = "ROOSTBOT_DAYTONA_DESKTOP_PORT";

// ---------------------------------------------------------------- Daytona

/// Daytona 的桌面实现：`computeruse/*` 走 toolbox，预览走控制面的端口预览。
///
/// toolbox 的 base URL 每个沙箱不同，第一次用的时候取一次并缓存
/// （与 [`crate::daytona::DaytonaExecServer`] 同一套拼法，见
/// `daytona/internal/toolbox_api_client_proxy.py:71-76`）。预览是控制面端点，
/// 直接用 [`DaytonaClient`] 的 base URL，不需要 toolbox。
#[derive(Debug)]
pub struct DaytonaDesktopRuntime {
    client: Arc<DaytonaClient>,
    toolbox: Mutex<Option<String>>,
    /// 桌面 VNC 端口。`None` = 不声明桌面能力（上游没有端口可预览）。
    desktop_port: Option<u16>,
}

impl DaytonaDesktopRuntime {
    #[must_use]
    pub fn new(client: Arc<DaytonaClient>) -> Self {
        Self {
            client,
            toolbox: Mutex::new(None),
            desktop_port: Some(DEFAULT_DESKTOP_PORT),
        }
    }

    /// 覆盖桌面端口；`None` 表示这个部署不启用桌面预览。
    #[must_use]
    pub fn with_desktop_port(mut self, port: Option<u16>) -> Self {
        self.desktop_port = port.filter(|port| *port > 0);
        self
    }

    /// `{toolboxProxyUrl}/{sandboxId}`。
    async fn toolbox_base(&self, sandbox_id: &str) -> Result<String, DesktopError> {
        if let Some(url) = self.toolbox.lock().ok().and_then(|guard| guard.clone()) {
            return Ok(url);
        }
        let url = self
            .client
            .toolbox_proxy_url(sandbox_id)
            .await
            .map_err(map_exec_error)?;
        if let Ok(mut guard) = self.toolbox.lock() {
            *guard = Some(url.clone());
        }
        Ok(url)
    }

    fn toolbox_url(base: &str, sandbox_id: &str, path: &str) -> String {
        format!("{base}/{sandbox_id}{path}")
    }

    async fn fetch_status(&self, handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError> {
        let base = self.toolbox_base(&handle.id).await?;
        let url = Self::toolbox_url(&base, &handle.id, "/computeruse/status");
        match self
            .client
            .send_json(self.client.request(reqwest::Method::GET, &url))
            .await
        {
            Ok(value) => Ok(status_from_value(&value)),
            // toolbox 对「沙箱没了」和「这条 computeruse 路由不存在」都回 404。
            // 控制面还能读到沙箱 → snapshot 没有桌面，不是机器丢了。
            Err(err) if is_gone_error(&err) => self.gone_or_no_desktop(handle, err).await,
            Err(err) => Err(map_exec_error(err)),
        }
    }

    async fn gone_or_no_desktop(
        &self,
        handle: &SandboxHandle,
        err: ExecError,
    ) -> Result<DesktopStatus, DesktopError> {
        match self.client.get_sandbox(&handle.id).await {
            Ok(_) => Err(DesktopError::Unavailable(MISSING_COMPUTERUSE.to_owned())),
            Err(_) => Err(map_exec_error(err)),
        }
    }
}

/// `daytonaio/sandbox:0.9.0` 这类纯执行镜像没有 X/VNC，computeruse 路由 404。
const MISSING_COMPUTERUSE: &str = "Daytona snapshot 没有 computeruse 桌面（GET /computeruse/status 返回 404，沙箱本身还在）。接管需要带 X/VNC 的 desktop snapshot；daytonaio/sandbox:0.9.0 这类纯执行镜像没有桌面。";

fn is_gone_error(err: &ExecError) -> bool {
    matches!(
        err,
        ExecError::Sandbox {
            kind: SandboxFailureKind::Gone,
            ..
        }
    )
}

/// `GET /computeruse/status` 的响应 → [`DesktopStatus`]。
///
/// 模型 `ComputerUseStatusResponse` 只有一个 `status` 字段
/// （`daytona_toolbox_api_client/models/computer_use_status_response.py`）。
#[must_use]
pub fn status_from_value(value: &Value) -> DesktopStatus {
    let detail = value
        .get("status")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    DesktopStatus {
        active: detail.as_deref() == Some("active"),
        detail,
    }
}

/// `GET /computeruse/screenshot/compressed` 的响应 → PNG 字节。
///
/// 响应是 `{"screenshot": "<base64>"}`（`ScreenshotResponse`）。空字符串与解码
/// 失败都按失败报：把 `[]` 当截图返回会让前端画出损坏的 `<img>`。
pub fn decode_screenshot(value: &Value) -> Result<Vec<u8>, DesktopError> {
    let encoded = value
        .get("screenshot")
        .and_then(Value::as_str)
        .filter(|raw| !raw.trim().is_empty())
        .ok_or_else(|| DesktopError::Failed("截图响应缺 screenshot 字段（或为空）".to_owned()))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|err| DesktopError::Failed(format!("截图不是合法 base64: {err}")))?;
    if !bytes.starts_with(&PNG_MAGIC) {
        return Err(DesktopError::Failed(format!(
            "截图解码后不是 PNG（{} 字节，头 {:?}）",
            bytes.len(),
            &bytes[..bytes.len().min(8)]
        )));
    }
    Ok(bytes)
}

fn map_exec_error(err: ExecError) -> DesktopError {
    match err {
        ExecError::Sandbox {
            kind: SandboxFailureKind::Gone,
            message,
        } => DesktopError::Gone(message),
        other => DesktopError::Failed(other.to_string()),
    }
}

/// `GET /sandbox/{id}/ports/{port}/signed-preview-url` 的响应 → 预览 URL。
///
/// Daytona 的端口预览返回 `{url, token, expiresAt?}`（`PortPreviewUrl`；字段名
/// 同时接受 snake_case 的 `expires_at`）。缺 `url` 视为失败，不猜。**用签名 URL 而不是标准 preview URL**：后者需要
/// `x-daytona-preview-token` 头，而前端 iframe / noVNC 无法设置自定义头；
/// 签名 URL 把 token 嵌进地址，浏览器直接打开即可（#146）。
/// 这里只回答"哪个 URL、什么时候过期"（[`PreviewUrl`] 的契约）。
pub fn preview_from_value(value: &Value) -> Result<PreviewUrl, DesktopError> {
    let url = value
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| DesktopError::Failed(format!("preview 响应缺少 url: {value}")))?;
    let expires_at = value
        .get("expiresAt")
        .or_else(|| value.get("expires_at"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    Ok(PreviewUrl {
        url: url.to_owned(),
        expires_at,
    })
}

#[async_trait]
impl DesktopRuntime for DaytonaDesktopRuntime {
    fn transports(&self) -> &'static [&'static str] {
        // 与 preview() 对齐：只有配置了桌面端口（能去要端口预览 URL）才声明
        // `novnc`。没有端口时预览必然 Unavailable，不能再对前端说"支持桌面"。
        if self.desktop_port.is_some() {
            &["novnc"]
        } else {
            &[]
        }
    }

    async fn start(&self, handle: &SandboxHandle) -> Result<(), DesktopError> {
        // dsalpha 的 `start_desktop` 先读状态：已经在跑就不重复启动
        // （`providers/daytona_runtime.py:322-329`）。
        if self.fetch_status(handle).await?.active {
            return Ok(());
        }
        let base = self.toolbox_base(&handle.id).await?;
        let url = Self::toolbox_url(&base, &handle.id, "/computeruse/start");
        self.client
            .send(self.client.request(reqwest::Method::POST, &url))
            .await
            .map_err(map_exec_error)?;
        Ok(())
    }

    async fn status(&self, handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError> {
        self.fetch_status(handle).await
    }

    async fn screenshot(&self, handle: &SandboxHandle) -> Result<Vec<u8>, DesktopError> {
        let base = self.toolbox_base(&handle.id).await?;
        let url = Self::toolbox_url(&base, &handle.id, "/computeruse/screenshot/compressed");
        // `format` 是 query 参数（`computer_use_api.py` 的 `_take_compressed_screenshot_serialize`）。
        // 我们固定要 PNG：前端把它塞进 `<img src="data:image/png">`，JPEG 会让缓存头
        // 与 `<img>` 的 MIME 对不上。
        let value = self
            .client
            .send_json(
                self.client
                    .request(reqwest::Method::GET, &url)
                    .query(&[("format", "png")]),
            )
            .await
            .map_err(map_exec_error)?;
        decode_screenshot(&value)
    }

    async fn input(
        &self,
        handle: &SandboxHandle,
        input: &DesktopInput,
    ) -> Result<(), DesktopError> {
        let (path, body) = match input {
            DesktopInput::MouseMove { x, y } => (
                "/computeruse/mouse/move",
                serde_json::json!({ "x": x, "y": y }),
            ),
            DesktopInput::MouseClick {
                x,
                y,
                button,
                double,
            } => (
                "/computeruse/mouse/click",
                serde_json::json!({
                    "x": x,
                    "y": y,
                    "button": button.as_str(),
                    "double": double,
                }),
            ),
            DesktopInput::Type { text, delay_ms } => {
                let mut body = serde_json::json!({ "text": text });
                if let Some(delay) = delay_ms {
                    body["delay"] = serde_json::json!(delay);
                }
                ("/computeruse/keyboard/type", body)
            }
            DesktopInput::KeyPress { key, modifiers } => (
                "/computeruse/keyboard/key",
                serde_json::json!({ "key": key, "modifiers": modifiers }),
            ),
            DesktopInput::KeyCombo { keys } => (
                "/computeruse/keyboard/hotkey",
                serde_json::json!({ "keys": keys }),
            ),
        };
        let base = self.toolbox_base(&handle.id).await?;
        let url = Self::toolbox_url(&base, &handle.id, path);
        self.client
            .send(self.client.request(reqwest::Method::POST, &url).json(&body))
            .await
            .map_err(map_exec_error)?;
        Ok(())
    }

    async fn preview(&self, handle: &SandboxHandle) -> Result<Option<PreviewUrl>, DesktopError> {
        // `transports()` 只在有端口时声明 novnc；这里保持同一契约。
        let Some(port) = self.desktop_port else {
            return Err(DesktopError::Unavailable(format!(
                "没有配置 Daytona 桌面端口（{DESKTOP_PORT_ENV}），无法生成桌面预览"
            )));
        };
        // 控制面端点，不是 toolbox：`/computeruse/preview` 在 toolbox SDK 里不存在。
        let value = self
            .client
            .signed_preview_url(&handle.id, port)
            .await
            .map_err(map_exec_error)?;
        match value {
            Some(value) => preview_from_value(&value).map(Some),
            // 404 / 501：这个端口没有预览能力。不伪造 URL。
            None => Err(DesktopError::Unavailable(format!(
                "Daytona 端口预览不可用（GET /sandbox/{}/ports/{port}/signed-preview-url 返回 404/501）",
                handle.id
            ))),
        }
    }

    async fn heartbeat(&self, handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError> {
        self.fetch_status(handle).await
    }
}

// ---------------------------------------------------------------- 不可用的 provider

/// docker：镜像里没有 Xvfb / x11vnc / noVNC。**不伪造截图**。
#[derive(Debug, Clone, Copy, Default)]
pub struct DockerDesktopRuntime;

impl DockerDesktopRuntime {
    const REASON: &'static str = "docker 镜像没有桌面进程（Xvfb/x11vnc/noVNC）";
}

/// local：命令直接跑在宿主上，没有隔离的桌面。
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalDesktopRuntime;

impl LocalDesktopRuntime {
    const REASON: &'static str = "local 执行面没有隔离的桌面";
}

#[async_trait]
impl DesktopRuntime for DockerDesktopRuntime {
    async fn start(&self, _handle: &SandboxHandle) -> Result<(), DesktopError> {
        Err(DesktopError::Unavailable(Self::REASON.to_owned()))
    }
    async fn status(&self, _handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError> {
        Err(DesktopError::Unavailable(Self::REASON.to_owned()))
    }
    async fn screenshot(&self, _handle: &SandboxHandle) -> Result<Vec<u8>, DesktopError> {
        Err(DesktopError::Unavailable(Self::REASON.to_owned()))
    }

    async fn input(
        &self,
        _handle: &SandboxHandle,
        _input: &DesktopInput,
    ) -> Result<(), DesktopError> {
        Err(DesktopError::Unavailable(Self::REASON.to_owned()))
    }
}

#[async_trait]
impl DesktopRuntime for LocalDesktopRuntime {
    async fn start(&self, _handle: &SandboxHandle) -> Result<(), DesktopError> {
        Err(DesktopError::Unavailable(Self::REASON.to_owned()))
    }
    async fn status(&self, _handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError> {
        Err(DesktopError::Unavailable(Self::REASON.to_owned()))
    }
    async fn screenshot(&self, _handle: &SandboxHandle) -> Result<Vec<u8>, DesktopError> {
        Err(DesktopError::Unavailable(Self::REASON.to_owned()))
    }

    async fn input(
        &self,
        _handle: &SandboxHandle,
        _input: &DesktopInput,
    ) -> Result<(), DesktopError> {
        Err(DesktopError::Unavailable(Self::REASON.to_owned()))
    }
}

// ---------------------------------------------------------------- registry

/// 按 `SandboxHandle::provider` 分发的桌面实现集合。
///
/// 与 [`crate::ProviderRegistry`] 同一取舍：一个部署里可能按工作区切后端，
/// 控制面只拿 `Arc<dyn DesktopRuntime>` 一个字段。
pub struct DesktopRegistry {
    providers: BTreeMap<SandboxProviderKind, Arc<dyn DesktopRuntime>>,
}

impl std::fmt::Debug for DesktopRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `dyn DesktopRuntime` 不要求 Debug：只打印装了哪些 kind。
        f.debug_struct("DesktopRegistry")
            .field("kinds", &self.kinds())
            .finish()
    }
}

impl DesktopRegistry {
    /// 按配置构造：docker / local 永远在（诚实不可用），配了 key 才加 Daytona。
    #[must_use]
    pub fn from_settings(settings: &SandboxSettings) -> Self {
        let mut providers: BTreeMap<SandboxProviderKind, Arc<dyn DesktopRuntime>> = BTreeMap::new();
        providers.insert(SandboxProviderKind::Docker, Arc::new(DockerDesktopRuntime));
        providers.insert(SandboxProviderKind::Local, Arc::new(LocalDesktopRuntime));
        if !settings.daytona.api_key.trim().is_empty() {
            let client = Arc::new(DaytonaClient::new(
                settings.daytona.api_key.clone(),
                settings.daytona.base_url.clone(),
            ));
            providers.insert(
                SandboxProviderKind::Daytona,
                Arc::new(
                    DaytonaDesktopRuntime::new(client)
                        .with_desktop_port(settings.daytona.desktop_port),
                ),
            );
        }
        Self { providers }
    }

    /// 空注册表（测试 / 显式没有桌面）。
    #[must_use]
    pub fn empty() -> Self {
        Self {
            providers: BTreeMap::new(),
        }
    }

    /// 塞一个实现（测试注入假 Daytona / 换实现时用）。
    #[must_use]
    pub fn with_runtime(
        mut self,
        kind: SandboxProviderKind,
        runtime: Arc<dyn DesktopRuntime>,
    ) -> Self {
        self.providers.insert(kind, runtime);
        self
    }

    #[must_use]
    pub fn get(&self, kind: SandboxProviderKind) -> Option<&Arc<dyn DesktopRuntime>> {
        self.providers.get(&kind)
    }

    #[must_use]
    pub fn kinds(&self) -> Vec<SandboxProviderKind> {
        self.providers.keys().copied().collect()
    }
}

#[async_trait]
impl DesktopRuntime for DesktopRegistry {
    fn transports(&self) -> &'static [&'static str] {
        // 注册表层面只按 handle.provider 转给具体 runtime；静态 slice 不能
        // 按 provider 区分，所以这里返回空，调用方用 `transports()`（并集）。
        &[]
    }

    async fn preview(&self, handle: &SandboxHandle) -> Result<Option<PreviewUrl>, DesktopError> {
        self.runtime_for(handle)?.preview(handle).await
    }

    async fn heartbeat(&self, handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError> {
        self.runtime_for(handle)?.heartbeat(handle).await
    }

    async fn start(&self, handle: &SandboxHandle) -> Result<(), DesktopError> {
        self.runtime_for(handle)?.start(handle).await
    }

    async fn status(&self, handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError> {
        self.runtime_for(handle)?.status(handle).await
    }

    async fn screenshot(&self, handle: &SandboxHandle) -> Result<Vec<u8>, DesktopError> {
        self.runtime_for(handle)?.screenshot(handle).await
    }

    async fn input(
        &self,
        handle: &SandboxHandle,
        input: &DesktopInput,
    ) -> Result<(), DesktopError> {
        self.runtime_for(handle)?.input(handle, input).await
    }
}

impl DesktopRegistry {
    /// 注册表里所有 provider 支持的传输并集（API 层据此回 transport 声明）。
    #[must_use]
    pub fn transports(&self) -> Vec<&'static str> {
        let mut transports: Vec<&'static str> = self
            .providers
            .values()
            .flat_map(|runtime| runtime.transports())
            .copied()
            .collect();
        transports.sort_unstable();
        transports.dedup();
        transports
    }

    fn runtime_for(
        &self,
        handle: &SandboxHandle,
    ) -> Result<&Arc<dyn DesktopRuntime>, DesktopError> {
        self.providers.get(&handle.provider).ok_or_else(|| {
            DesktopError::Unavailable(format!("provider {:?} 没有桌面能力", handle.provider))
        })
    }
}

/// 按环境配置构造桌面运行时。
///
/// `None` = 这个部署**没有桌面能力**（`ROOSTBOT_SANDBOX_PROVIDER` 空白 / `none`），
/// 控制面回 501 `desktop_unavailable`。docker / local 会返回注册表，但它们的三个
/// 方法都是 [`DesktopError::Unavailable`]——能力"存在但不可用"与"根本没有"在
/// HTTP 上是同一个 501，分开只是为了日志可读。
#[must_use]
pub fn desktop_runtime_from_env() -> Option<Arc<dyn DesktopRuntime>> {
    let settings = SandboxSettings::from_env();
    let provider = settings.provider.trim();
    if provider.is_empty() || provider == NO_PROVIDER {
        return None;
    }
    Some(Arc::new(DesktopRegistry::from_settings(&settings)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_http::{FakeHttpServer, FakeResponse, RecordedRequest};
    use roostbot_ports::SandboxProviderKind;
    use serde_json::json;

    fn handle(id: &str) -> SandboxHandle {
        SandboxHandle::new(id, SandboxProviderKind::Daytona)
    }

    /// toolbox 的 base URL 只能等端口定下来才知道，从请求的 Host 头派生
    /// （与 daytona.rs 的测试同一套写法）。
    fn toolbox_url(request: &RecordedRequest) -> String {
        let host = request.header("host").unwrap_or("127.0.0.1");
        format!("http://{host}/toolbox")
    }

    fn runtime(server: &FakeHttpServer) -> DaytonaDesktopRuntime {
        DaytonaDesktopRuntime::new(Arc::new(DaytonaClient::new(
            "secret-key",
            server.base_url(),
        )))
    }

    /// 一张 1x1 的 PNG（base64）。内容不重要，重要的是魔数与解码路径。
    const TINY_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    fn png_bytes() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(TINY_PNG_BASE64)
            .unwrap()
    }

    /// 1) start：先 GET status（inactive）再 POST start，两跳都打 toolbox。
    #[tokio::test]
    async fn start_checks_status_then_posts_start() {
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/sb-1/toolbox-proxy-url" => {
                FakeResponse::json(200, json!({ "url": toolbox_url(request) }).to_string())
            }
            "/toolbox/sb-1/computeruse/status" => {
                FakeResponse::json(200, r#"{"status":"inactive"}"#)
            }
            "/toolbox/sb-1/computeruse/start" => {
                FakeResponse::json(200, r#"{"message":"started"}"#)
            }
            other => FakeResponse::json(
                404,
                json!({ "message": format!("unexpected {other}") }).to_string(),
            ),
        })
        .await
        .unwrap();

        runtime(&server).start(&handle("sb-1")).await.unwrap();

        let requests = server.requests();
        let paths: Vec<&str> = requests.iter().map(RecordedRequest::path_only).collect();
        assert_eq!(
            paths,
            vec![
                "/sandbox/sb-1/toolbox-proxy-url",
                "/toolbox/sb-1/computeruse/status",
                "/toolbox/sb-1/computeruse/start",
            ],
            "必须复用缓存的 toolbox 地址：只取一次 proxy URL"
        );
        assert_eq!(
            requests[0].header("authorization"),
            Some("Bearer secret-key")
        );
        assert_eq!(requests[2].method, "POST");
    }

    /// computeruse 404 但沙箱还在：这是 snapshot 没有桌面，不是机器丢了。
    #[tokio::test]
    async fn missing_computeruse_is_unavailable_when_the_sandbox_still_exists() {
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/sb-1/toolbox-proxy-url" => {
                FakeResponse::json(200, json!({ "url": toolbox_url(request) }).to_string())
            }
            "/sandbox/sb-1" => FakeResponse::json(200, r#"{"id":"sb-1","state":"started"}"#),
            "/toolbox/sb-1/computeruse/status" => {
                FakeResponse::json(404, r#"{"message":"not found"}"#)
            }
            other => FakeResponse::json(
                404,
                json!({ "message": format!("unexpected {other}") }).to_string(),
            ),
        })
        .await
        .unwrap();

        let err = runtime(&server)
            .status(&handle("sb-1"))
            .await
            .expect_err("没有 computeruse 不能报成在跑");
        assert!(
            matches!(err, DesktopError::Unavailable(ref reason) if reason.contains("computeruse")),
            "{err}"
        );
        assert!(
            server
                .requests()
                .iter()
                .any(|request| request.path_only() == "/sandbox/sb-1"),
            "必须先确认沙箱还在，才把 404 归成没有桌面"
        );
    }

    /// start 幂等：桌面已经在跑就不 POST start。
    #[tokio::test]
    async fn start_is_a_noop_when_the_desktop_is_already_active() {
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/sb-1/toolbox-proxy-url" => {
                FakeResponse::json(200, json!({ "url": toolbox_url(request) }).to_string())
            }
            "/toolbox/sb-1/computeruse/status" => FakeResponse::json(200, r#"{"status":"active"}"#),
            other => FakeResponse::json(
                404,
                json!({ "message": format!("unexpected {other}") }).to_string(),
            ),
        })
        .await
        .unwrap();

        runtime(&server).start(&handle("sb-1")).await.unwrap();
        assert!(
            server
                .requests()
                .iter()
                .all(|request| request.path_only() != "/toolbox/sb-1/computeruse/start"),
            "已经 active 时不该再 POST start"
        );
    }

    /// 2) status：解析 `status == "active"`。
    #[tokio::test]
    async fn status_maps_the_daytona_state() {
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/sb-1/toolbox-proxy-url" => {
                FakeResponse::json(200, json!({ "url": toolbox_url(request) }).to_string())
            }
            "/toolbox/sb-1/computeruse/status" => FakeResponse::json(200, r#"{"status":"active"}"#),
            other => FakeResponse::json(
                404,
                json!({ "message": format!("unexpected {other}") }).to_string(),
            ),
        })
        .await
        .unwrap();

        let status = runtime(&server).status(&handle("sb-1")).await.unwrap();
        assert!(status.active);
        assert_eq!(status.detail.as_deref(), Some("active"));
        assert_eq!(
            server
                .last_request()
                .map(|request| request.path_only().to_owned()),
            Some("/toolbox/sb-1/computeruse/status".to_owned())
        );
    }

    /// 3) screenshot：base64 → PNG 字节（2fps 缓存不在这里测，在 API 层）。
    #[tokio::test]
    async fn screenshot_decodes_the_base64_png() {
        let expected = png_bytes();
        let body = json!({ "screenshot": TINY_PNG_BASE64, "sizeBytes": expected.len() });
        let server = FakeHttpServer::start(move |request| match request.path_only() {
            "/sandbox/sb-1/toolbox-proxy-url" => {
                FakeResponse::json(200, json!({ "url": toolbox_url(request) }).to_string())
            }
            "/toolbox/sb-1/computeruse/screenshot/compressed" => {
                FakeResponse::json(200, body.to_string())
            }
            other => FakeResponse::json(
                404,
                json!({ "message": format!("unexpected {other}") }).to_string(),
            ),
        })
        .await
        .unwrap();

        let bytes = runtime(&server).screenshot(&handle("sb-1")).await.unwrap();
        assert_eq!(bytes, expected, "解码后必须逐字节等于原 PNG");
        assert_eq!(&bytes[..8], &PNG_MAGIC);

        let request = server.last_request().expect("发过截图请求");
        assert_eq!(request.query(), Some("format=png"), "固定要 PNG");
    }

    /// 响应里不是 PNG（比如供应商回了 JSON）→ Failed，不把坏字节当截图。
    #[tokio::test]
    async fn screenshot_rejects_a_non_png_payload() {
        let not_png = base64::engine::general_purpose::STANDARD.encode(b"<html>oops</html>");
        let body = json!({ "screenshot": not_png });
        let server = FakeHttpServer::start(move |request| match request.path_only() {
            "/sandbox/sb-1/toolbox-proxy-url" => {
                FakeResponse::json(200, json!({ "url": toolbox_url(request) }).to_string())
            }
            "/toolbox/sb-1/computeruse/screenshot/compressed" => {
                FakeResponse::json(200, body.to_string())
            }
            other => FakeResponse::json(
                404,
                json!({ "message": format!("unexpected {other}") }).to_string(),
            ),
        })
        .await
        .unwrap();

        let err = runtime(&server)
            .screenshot(&handle("sb-1"))
            .await
            .unwrap_err();
        assert!(matches!(err, DesktopError::Failed(_)), "{err:?}");
    }

    /// 沙箱没了（404）→ Gone，而不是 Failed。
    #[tokio::test]
    async fn a_gone_sandbox_maps_to_gone() {
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/gone/toolbox-proxy-url" => {
                FakeResponse::json(404, r#"{"message":"sandbox not found"}"#)
            }
            other => FakeResponse::json(
                404,
                json!({ "message": format!("unexpected {other}") }).to_string(),
            ),
        })
        .await
        .unwrap();

        let err = runtime(&server).status(&handle("gone")).await.unwrap_err();
        assert!(matches!(err, DesktopError::Gone(_)), "{err:?}");
    }

    /// 4) unavailable：docker / local 三个方法都是 Unavailable，且**不联网**。
    #[tokio::test]
    async fn docker_and_local_are_unavailable_without_faking_a_frame() {
        let handle = SandboxHandle::new("whatever", SandboxProviderKind::Docker);
        for err in [
            DockerDesktopRuntime.start(&handle).await.unwrap_err(),
            DockerDesktopRuntime.status(&handle).await.unwrap_err(),
            DockerDesktopRuntime.screenshot(&handle).await.unwrap_err(),
            LocalDesktopRuntime.start(&handle).await.unwrap_err(),
            LocalDesktopRuntime.status(&handle).await.unwrap_err(),
            LocalDesktopRuntime.screenshot(&handle).await.unwrap_err(),
        ] {
            assert!(err.is_unavailable(), "{err:?}");
        }
    }

    /// 注册表按 handle 的 provider 分发；没有该 provider → Unavailable。
    #[tokio::test]
    async fn registry_dispatches_by_provider_and_defaults_to_unavailable() {
        let registry = DesktopRegistry::empty();
        let handle = handle("sb-1");
        let err = registry.status(&handle).await.unwrap_err();
        assert!(err.is_unavailable(), "{err:?}");

        // 塞一个假 Daytona（用 fake_http 真跑一遍）。
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/sb-1/toolbox-proxy-url" => {
                FakeResponse::json(200, json!({ "url": toolbox_url(request) }).to_string())
            }
            "/toolbox/sb-1/computeruse/status" => FakeResponse::json(200, r#"{"status":"active"}"#),
            other => FakeResponse::json(
                404,
                json!({ "message": format!("unexpected {other}") }).to_string(),
            ),
        })
        .await
        .unwrap();
        let registry =
            registry.with_runtime(SandboxProviderKind::Daytona, Arc::new(runtime(&server)));
        assert!(registry.status(&handle).await.unwrap().active);
    }

    /// 配置里没有 key 时注册表不含 Daytona（也不会去问供应商）。
    #[test]
    fn registry_only_includes_daytona_when_configured() {
        let registry = DesktopRegistry::from_settings(&SandboxSettings::default());
        assert_eq!(
            registry.kinds(),
            vec![SandboxProviderKind::Local, SandboxProviderKind::Docker]
        );

        let mut settings = SandboxSettings::default();
        settings.daytona.api_key = "key".to_owned();
        let registry = DesktopRegistry::from_settings(&settings);
        assert_eq!(
            registry.kinds(),
            vec![
                SandboxProviderKind::Local,
                SandboxProviderKind::Docker,
                SandboxProviderKind::Daytona
            ]
        );
    }

    /// 状态解析：缺字段 / 其它状态都算没起来。
    #[test]
    fn status_parsing_is_strict_about_active() {
        assert!(!status_from_value(&json!({})).active);
        assert!(!status_from_value(&json!({ "status": "starting" })).active);
        assert!(status_from_value(&json!({ "status": "active" })).active);
    }

    /// issue #97 P0 / #146：桌面 transport 声明与端口预览 URL 解析。
    #[test]
    fn desktop_transports_and_preview_parsing() {
        let runtime =
            DaytonaDesktopRuntime::new(Arc::new(DaytonaClient::new("key", "http://127.0.0.1:1")));
        assert_eq!(runtime.transports().to_vec(), vec!["novnc"]);
        // 没有端口 = 拿不到预览：transports 必须跟着变空，不能只声明不给 URL。
        assert!(runtime.with_desktop_port(None).transports().is_empty());
        assert!(DockerDesktopRuntime.transports().is_empty());
        assert!(LocalDesktopRuntime.transports().is_empty());

        let preview = preview_from_value(&json!({
            "url": " http://127.0.0.1:6080/vnc.html?autoconnect=1 ",
            "token": "preview-token",
            "expiresAt": "2030-01-01T00:00:00Z"
        }))
        .unwrap();
        assert_eq!(preview.url, "http://127.0.0.1:6080/vnc.html?autoconnect=1");
        assert_eq!(preview.expires_at.as_deref(), Some("2030-01-01T00:00:00Z"));

        // snake_case 也接；缺 url 必须失败（不猜一个看起来像真的地址）。
        assert!(
            preview_from_value(&json!({
                "url": "http://x/vnc.html",
                "expires_at": "2030-01-01T00:00:00Z"
            }))
            .is_ok()
        );
        assert!(preview_from_value(&json!({ "expiresAt": "x" })).is_err());
        assert!(preview_from_value(&json!({ "url": "   " })).is_err());
    }

    /// 注册表的传输并集：docker/local 空，配了 Daytona 才有 novnc；
    /// 开关桌面端口时跟着变（transports 与 preview 的契约一致）。
    #[test]
    fn registry_transport_union_only_includes_configured_providers() {
        let bare = DesktopRegistry::from_settings(&SandboxSettings::default());
        assert!(bare.transports().is_empty());
        let mut settings = SandboxSettings::default();
        settings.daytona.api_key = "key".to_owned();
        assert_eq!(
            DesktopRegistry::from_settings(&settings).transports(),
            vec!["novnc"]
        );

        settings.daytona.desktop_port = None;
        assert!(
            DesktopRegistry::from_settings(&settings)
                .transports()
                .is_empty(),
            "没有桌面端口就不能声明 novnc"
        );
    }

    /// #146：预览走**控制面**端口预览端点（不是 toolbox 的
    /// `/computeruse/preview`），并解析 url / expiresAt。
    #[tokio::test]
    async fn daytona_preview_hits_the_control_plane_port_preview_endpoint() {
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/sb-1/ports/6080/signed-preview-url" => FakeResponse::json(
                200,
                json!({
                    "url": "https://6080-sb-1.proxy.daytona.work/vnc.html?autoconnect=1",
                    "token": "preview-token",
                    "expiresAt": "2030-01-01T00:00:00Z"
                })
                .to_string(),
            ),
            other => FakeResponse::json(
                404,
                json!({ "message": format!("unexpected {other}") }).to_string(),
            ),
        })
        .await
        .unwrap();
        let runtime =
            DaytonaDesktopRuntime::new(Arc::new(DaytonaClient::new("key", server.base_url())));

        let preview = runtime.preview(&handle("sb-1")).await.unwrap().unwrap();
        assert_eq!(
            preview.url,
            "https://6080-sb-1.proxy.daytona.work/vnc.html?autoconnect=1"
        );
        assert_eq!(preview.expires_at.as_deref(), Some("2030-01-01T00:00:00Z"));

        let paths: Vec<String> = server
            .requests()
            .into_iter()
            .map(|request| request.path_only().to_owned())
            .collect();
        assert_eq!(
            paths,
            vec!["/sandbox/sb-1/ports/6080/signed-preview-url"],
            "预览是控制面端点；不能再去 toolbox 找 /computeruse/preview"
        );
        let request = server.last_request().unwrap();
        assert_eq!(request.method, "GET");
        assert_eq!(request.header("authorization"), Some("Bearer key"));
    }

    /// 端口可配置：请求必须打到配置的端口。
    #[tokio::test]
    async fn daytona_preview_uses_the_configured_desktop_port() {
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/sb-1/ports/5900/signed-preview-url" => FakeResponse::json(
                200,
                json!({ "url": "https://5900-sb-1.proxy.daytona.work" }).to_string(),
            ),
            other => FakeResponse::json(
                404,
                json!({ "message": format!("unexpected {other}") }).to_string(),
            ),
        })
        .await
        .unwrap();
        let runtime = runtime(&server).with_desktop_port(Some(5900));

        let preview = runtime.preview(&handle("sb-1")).await.unwrap().unwrap();
        assert_eq!(preview.url, "https://5900-sb-1.proxy.daytona.work");
        assert_eq!(preview.expires_at, None);
        assert_eq!(
            server
                .last_request()
                .map(|request| request.path_only().to_owned()),
            Some("/sandbox/sb-1/ports/5900/signed-preview-url".to_owned())
        );
    }

    /// #146：上游 404 / 501 = 没有预览能力 → Unavailable，绝不伪造 URL。
    #[tokio::test]
    async fn daytona_preview_maps_upstream_404_and_501_to_unavailable() {
        for status in [404_u16, 501] {
            let server = FakeHttpServer::start(move |_request| {
                FakeResponse::json(
                    status,
                    json!({ "message": "preview unavailable" }).to_string(),
                )
            })
            .await
            .unwrap();
            let err = runtime(&server)
                .preview(&handle("sb-1"))
                .await
                .expect_err("没有预览不能回一个 URL");
            assert!(
                err.is_unavailable(),
                "上游 {status} 必须是 Unavailable: {err:?}"
            );
        }
    }

    /// 没有端口：连请求都不发，直接 Unavailable（transports 已声明为空）。
    #[tokio::test]
    async fn daytona_preview_without_a_port_is_unavailable_without_a_request() {
        let server = FakeHttpServer::start(|request| {
            FakeResponse::json(
                200,
                json!({ "url": "https://should-not-be-used", "path": request.path }).to_string(),
            )
        })
        .await
        .unwrap();
        let runtime = runtime(&server).with_desktop_port(None);
        assert!(runtime.transports().is_empty());

        let err = runtime
            .preview(&handle("sb-1"))
            .await
            .expect_err("没有端口就没有预览");
        assert!(err.is_unavailable(), "{err:?}");
        assert!(server.requests().is_empty(), "没有端口时不该发 HTTP 请求");
    }
}
