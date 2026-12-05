//! 桌面能力接口（issue #97 P0）：机器桌面的启停、截图、键鼠输入、预览。
//!
//! 与 [`crate::sandbox::SandboxProvider`]（机器生命周期）、[`crate::ExecServer`]
//! （机器内执行）并列的第三种能力。**声明必须与预览一致**：拿不到预览 URL 的
//! provider 不能声明 `novnc`（#146）。
//!
//! 放在接口层（而不是 `roostbot-sandbox`）的理由同 `market`/`sec`：控制面要持有
//! `Arc<dyn DesktopRuntime>`，它不该为了一个 trait 依赖整个沙箱实现。

use async_trait::async_trait;
use thiserror::Error;

use crate::{PreviewUrl, SandboxHandle};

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
