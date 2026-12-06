//! `ROOSTBOT_MODEL_MODE`：模型调用是直连、录制还是回放。
//!
//! 它是**harness 层的概念**，不是某个 provider 的细节：回放（ADR 0028）是测试与
//! 契约校验的手段，仓库里两条链路都要问"现在是不是回放"——
//! 目录解析（要不要 provider key）与 verify 中间件（要不要跑 `cargo check`）。
//!
//! 所以枚举与它的环境变量名放在这里；`roostbot-providers` 从本 crate 转出
//! （既有 `roostbot_providers::ModelMode` 写法不变）。

/// 读取模式的最终来源（进程环境）。
pub const MODEL_MODE_ENV: &str = "ROOSTBOT_MODEL_MODE";

/// `ROOSTBOT_MODEL_MODE` 的取值。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ModelMode {
    /// 直连 provider（默认）。
    #[default]
    Live,
    /// 直连 provider，并把每次调用追加进 transcript。
    Record,
    /// 只读 transcript；缺一条就失败。
    Replay,
}

impl ModelMode {
    /// 解析环境变量值。空白 / `live` = [`Self::Live`]。
    ///
    /// # Errors
    /// 取值不认识时返回 [`ModelError::Config`]（不猜、也不静默降级成 live）。
    pub fn parse(raw: Option<&str>) -> Result<Self, crate::model::ModelError> {
        let raw = raw.map(str::trim).unwrap_or_default();
        match raw.to_ascii_lowercase().as_str() {
            "" | "live" => Ok(Self::Live),
            "record" => Ok(Self::Record),
            "replay" => Ok(Self::Replay),
            other => Err(crate::model::ModelError::Config(format!(
                "未知的 {MODEL_MODE_ENV}={other}（可选 live / record / replay）"
            ))),
        }
    }

    /// 从环境变量读。
    ///
    /// # Errors
    /// 取值不认识时返回错误。
    pub fn from_env() -> Result<Self, crate::model::ModelError> {
        let raw = std::env::var(MODEL_MODE_ENV).ok();
        Self::parse(raw.as_deref())
    }

    /// 现在是不是回放模式（未设置 / 非法值都当"不是"）。
    #[must_use]
    pub fn is_replay() -> bool {
        Self::from_env().is_ok_and(|mode| mode == Self::Replay)
    }
}
