//! 网关的进程内状态：**唯一持有 vault 解密与 grant 签名的地方**。
//!
//! 状态里没有 api 的 `Stores`（28 个 trait 对象）：网关只读三张表相关的接口
//! （MCP 配置与密钥、bot 身份、工作区归属），其余一概不碰。少一个字段就少
//! 一条"顺手在这里也写一下"的路。

use std::sync::Arc;

use roostbot_core::Env;
use roostbot_grant::{DEFAULT_TTL_SECS, EgressClaim, GrantSigner};
use roostbot_policy::tools::guarded_tools_from_config;
use roostbot_store::{BotStore, McpStore, UserMcpStore, WorkspaceStore};
use roostbot_vault::SecretBox;

/// 部署配置（全部来自环境变量，启动时一次解析完）。
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// grant 有效期（秒）。短：按分钟计，不签发长期凭据。
    pub ttl_secs: i64,
    /// 内部服务令牌（ADR 0004）。api / worker 调用网关时带 `Authorization: Bearer`。
    pub service_token: String,
    /// 部署守卫工具（`ROOSTBOT_GUARDED_TOOLS`；与 api 的审批面同源）。
    pub guarded_tools: Vec<String>,
    /// 出站允许 / 拒绝主机（v1 只是快照，代理在沙箱侧实现）。
    pub egress: EgressClaim,
}

/// 配置错误：写错就启动失败，不静默降级成"没有鉴权"。
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{key} 配置非法: {reason}")]
    Invalid { key: &'static str, reason: String },
    #[error("{0} 未配置：非 dev 环境必须显式给出")]
    Missing(&'static str),
}

impl GatewayConfig {
    /// 从环境变量读取。`env` 决定缺失服务令牌 / 签名密钥时的策略。
    ///
    /// # Errors
    /// 服务令牌缺失（非 dev）、TTL / egress 取值非法。
    pub fn from_env(env: Env) -> Result<Self, ConfigError> {
        let service_token = match non_empty("ROOSTBOT_SERVICE_TOKEN") {
            Some(token) => token,
            None if env.is_dev() => {
                tracing::warn!(
                    "未配置 ROOSTBOT_SERVICE_TOKEN：使用固定的 dev 服务令牌（DEV ONLY）"
                );
                "dev-service-token".to_owned()
            }
            None => return Err(ConfigError::Missing("ROOSTBOT_SERVICE_TOKEN")),
        };
        let ttl_secs = match non_empty("ROOSTBOT_GRANT_TTL_SECS") {
            Some(raw) => raw.parse::<i64>().map_err(|err| ConfigError::Invalid {
                key: "ROOSTBOT_GRANT_TTL_SECS",
                reason: err.to_string(),
            })?,
            None => DEFAULT_TTL_SECS,
        };
        if !(30..=900).contains(&ttl_secs) {
            return Err(ConfigError::Invalid {
                key: "ROOSTBOT_GRANT_TTL_SECS",
                reason: format!("必须在 30..=900 秒之间（实际 {ttl_secs}）"),
            });
        }
        // 本地执行面（`ROOSTBOT_ALLOW_LOCAL_EXEC=1`）要额外把 run_command /
        // execute_code 放进守卫面，与 api 审批 broker 用的是同一个解析函数。
        let local_exec = matches!(
            std::env::var("ROOSTBOT_ALLOW_LOCAL_EXEC")
                .ok()
                .as_deref()
                .map(str::trim),
            Some("1" | "true" | "TRUE" | "yes" | "YES")
        );
        let guarded_tools =
            guarded_tools_from_config(non_empty("ROOSTBOT_GUARDED_TOOLS").as_deref(), local_exec);
        let egress = EgressClaim {
            allow: comma_list("ROOSTBOT_EGRESS_ALLOW"),
            deny: comma_list("ROOSTBOT_EGRESS_DENY"),
        };
        Ok(Self {
            ttl_secs,
            service_token,
            guarded_tools,
            egress,
        })
    }
}

fn non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|raw| raw.trim().to_owned())
        .filter(|raw| !raw.is_empty())
}

fn comma_list(name: &str) -> Vec<String> {
    non_empty(name)
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// 网关状态。
#[derive(Clone)]
pub struct GatewayState {
    pub mcp: Arc<dyn McpStore>,
    /// 用户级 MCP（`scope='user'`）：issue #286 的 app connector 行在这里。
    /// 签发 vault 时要把 `new_workspaces=true` 的继承行引用一起解封，否则沙箱
    /// 里的 Composio HTTP MCP 拿不到 header 凭据。
    pub mcp_user: Arc<dyn UserMcpStore>,
    pub bots: Arc<dyn BotStore>,
    pub workspaces: Arc<dyn WorkspaceStore>,
    /// **只在这里解密**（ADR 0023）。
    pub secrets: Arc<dyn SecretBox>,
    pub signer: GrantSigner,
    pub config: Arc<GatewayConfig>,
    /// 指标句柄（未配置 telemetry 时是 no-op）。RED 中间件与内部 span 共用。
    pub telemetry: roostbot_telemetry_otlp::Telemetry,
}

impl std::fmt::Debug for GatewayState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayState")
            .field("signer", &self.signer)
            .field("config", &self.config)
            .field("telemetry", &self.telemetry.enabled())
            .finish_non_exhaustive()
    }
}
