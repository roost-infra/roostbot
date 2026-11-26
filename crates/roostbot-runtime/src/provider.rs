//! Layer 3：RuntimeProvider —— 计算与生命周期。
//!
//! 对齐 `roost-cloud` 的 `RuntimeProvider` 端口：**只做计算**，
//! 不签 token、不写库、不碰模型 key、不产生事件。
//!
//! 实现候选：`docker` / `daytona` / `kubernetes` / `local`。
//! 注意：这些是**部署形态**，与 Layer 4 的 harness 正交。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeProviderId {
    Docker,
    Daytona,
    Kubernetes,
    Local,
    Other(String),
}

impl RuntimeProviderId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Docker => "docker",
            Self::Daytona => "daytona",
            Self::Kubernetes => "kubernetes",
            Self::Local => "local",
            Self::Other(name) => name,
        }
    }
}

/// 运行时在提供者侧的键（容器名 / sandbox id / pod 名）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RuntimeKey(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimePhase {
    Pending,
    Starting,
    Ready,
    Stopped,
    Failed,
}

/// 控制面只描述"运行什么"，不描述"怎么跑"。
#[derive(Debug, Clone)]
pub struct RuntimeSpec {
    pub workspace_id: String,
    pub name: Option<String>,
    pub image: Option<String>,
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    /// 秘密只传引用，不传值（值由提供者从自己的 secret store 取）。
    pub secrets: Vec<SecretRef>,
    pub cpus: Option<f32>,
    pub memory_mb: Option<u32>,
    pub network: NetworkMode,
    pub labels: Vec<(String, String)>,
    pub ready_timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    pub name: String,
    pub reference: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkMode {
    None,
    Host,
    Bridge,
    Private,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeStatus {
    pub key: RuntimeKey,
    pub phase: RuntimePhase,
    /// 提供者给出的可读原因（为什么没 ready）。
    pub message: Option<String>,
}

#[async_trait]
pub trait RuntimeProvider: Send + Sync + std::fmt::Debug {
    fn id(&self) -> RuntimeProviderId;

    async fn ensure(&self, spec: RuntimeSpec) -> Result<RuntimeKey, String>;

    async fn status(&self, key: &RuntimeKey) -> Result<Option<RuntimeStatus>, String>;

    async fn stop(&self, key: &RuntimeKey) -> Result<(), String>;

    /// 可选：取日志（不是所有提供者都支持）。
    async fn logs(&self, _key: &RuntimeKey) -> Result<String, String> {
        Err("该提供者不支持读取日志".to_owned())
    }

    /// 可选：在运行时里执行一次性命令（诊断用，不是产品路径）。
    async fn exec(&self, _key: &RuntimeKey, _argv: &[String]) -> Result<String, String> {
        Err("该提供者不支持一次性执行".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_ids_are_kebab_case() {
        assert_eq!(
            serde_json::to_string(&RuntimeProviderId::Kubernetes).unwrap(),
            "\"kubernetes\""
        );
        assert_eq!(RuntimeProviderId::Docker.as_str(), "docker");
    }

    #[test]
    fn phases_are_snake_case() {
        assert_eq!(
            serde_json::to_string(&RuntimePhase::Ready).unwrap(),
            "\"ready\""
        );
    }
}
