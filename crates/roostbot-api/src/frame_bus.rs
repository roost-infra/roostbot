//! 帧总线契约的**统一出口**（契约本体在 `roostbot-frame`）。
//!
//! 放在 api 里做 re-export，是为了让调用方只依赖一个路径：
//! 引擎侧（`Runs` / `MemoryFrameBus`）、路由侧（SSE）、以及将来的外部实现都从这里拿类型。

pub use roostbot_frame::{FrameBus, FrameSubscription, FramesError};

use roostbot_core::settings::FramesBackend;

/// 帧总线的部署配置（`ROOSTBOT_FRAMES` / `ROOSTBOT_FRAMES_URL`）。
///
/// 单独一个结构体而不是塞进 `Settings`：这两种配置只影响**启动装配**，
/// 不参与任何业务规则；也让 `Settings` 的结构体字面量（测试里上百处）不用动。
#[derive(Debug, Clone, Default)]
pub struct FramesSettings {
    pub backend: FramesBackend,
    pub url: Option<String>,
}

impl FramesSettings {
    /// 从环境变量读取并校验：非 `memory` 后端必须有连接串。
    ///
    /// # Errors
    /// 后端取值未知，或缺少连接串。
    pub fn from_env() -> Result<Self, FramesError> {
        use std::env;

        let backend = FramesBackend::parse(&env::var("ROOSTBOT_FRAMES").unwrap_or_default())
            .map_err(|err| FramesError::Config(err.to_string()))?;
        let url = env::var("ROOSTBOT_FRAMES_URL")
            .ok()
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty());
        if backend != FramesBackend::Memory && url.is_none() {
            return Err(FramesError::Config(format!(
                "后端 {} 需要 ROOSTBOT_FRAMES_URL（redis://… 或 nats://…）",
                backend.as_str()
            )));
        }
        Ok(Self { backend, url })
    }
}
