//! uvx / stdio 预设的沙箱 sidecar 启动计划（issue #87）。
//!
//! 背景：控制面只注册 http/sse 的 MCP server；`assets/mcp/*.json` 里像 a-share
//! 这样的 stdio 包（`uvx --from aktools …`）不能在控制面直接 spawn。它们应该由
//! **沙箱 sidecar** 启动：控制面把命令交给沙箱的 `ExecServer`，MCP 的 stdio 由
//! 沙箱侧的桥接进程暴露给控制面。
//!
//! 本模块只做**可测试的启动计划**：命令校验、POSIX 引用、env key 列表、首次
//! 启动提示。真正的桥接在 `crate::mcp_stdio_bridge`：进程由沙箱 `ExecServer`
//! 启动，控制面用 exec + 文件 spool 转发 JSON-RPC（现有 ExecServer 没有持久
//! stdio 会话，这是具体卡点，见模块文档）。
//!
//! 安全：`env` 的 value 可能带密钥，列表视图只回 key 名；`launch_command()`
//! 才会带值，且调用方负责不把它写进日志/响应。

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::Serialize;
use thiserror::Error;

use crate::mcp_presets::{McpPackPreset, PackServer};

/// sidecar 启动计划。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SidecarPlan {
    pub pack: String,
    pub server: String,
    pub transport: String,
    pub command: String,
    pub args: Vec<String>,
    /// env 的 key 名；value 不外传。
    pub env_keys: Vec<String>,
    #[serde(skip)]
    env: BTreeMap<String, String>,
    /// 首次启动的依赖提示（例如 uvx 下载 ~150 MB）。
    pub first_launch: Option<String>,
}

impl SidecarPlan {
    /// 实际启动命令（POSIX 单引号引用）。**可能含 env value**，不要直接回给前端。
    #[must_use]
    pub fn launch_command(&self) -> String {
        let mut env_prefix = String::new();
        for (key, value) in &self.env {
            let _ = write!(env_prefix, "{}={} ", quote(key), quote(value));
        }
        let mut command = String::new();
        if !self.env.is_empty() {
            command.push_str("env ");
            command.push_str(&env_prefix);
        }
        command.push_str(&quote(&self.command));
        for arg in &self.args {
            command.push(' ');
            command.push_str(&quote(arg));
        }
        command
    }
}

/// 计划生成失败：配置本身不完整，不能猜一个命令去跑。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SidecarError {
    #[error("server {server:?} 的 transport 不是 stdio: {transport:?}")]
    NotStdio { server: String, transport: String },
    #[error("stdio sidecar {server:?} 缺少 command")]
    MissingCommand { server: String },
    #[error("server {server:?} 的 command/args/env 含 NUL，无法作为 argv 传递")]
    NulByte { server: String },
}

fn quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

fn validate(server: &str, spec: &PackServer) -> Result<(), SidecarError> {
    if spec.transport != "stdio" {
        return Err(SidecarError::NotStdio {
            server: server.to_owned(),
            transport: spec.transport.clone(),
        });
    }
    let Some(command) = spec.command.as_deref().map(str::trim) else {
        return Err(SidecarError::MissingCommand {
            server: server.to_owned(),
        });
    };
    if command.is_empty() || command.contains('\0') {
        return Err(SidecarError::MissingCommand {
            server: server.to_owned(),
        });
    }
    if spec.args.iter().any(|arg| arg.contains('\0'))
        || spec
            .env
            .iter()
            .any(|(key, value)| key.is_empty() || key.contains('\0') || value.contains('\0'))
    {
        return Err(SidecarError::NulByte {
            server: server.to_owned(),
        });
    }
    Ok(())
}

/// 一个包里的 stdio server → sidecar 启动计划。
pub fn plan_for_server(
    pack: &str,
    server: &str,
    spec: &PackServer,
) -> Result<SidecarPlan, SidecarError> {
    validate(server, spec)?;
    let command = spec
        .command
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let first_launch = if command == "uvx" || command.ends_with("/uvx") {
        Some(
            "首次启动会由 uvx 下载并缓存依赖（a-share/AKShare 约 150 MB；yfinance 依赖数十 MB）"
                .to_owned(),
        )
    } else {
        None
    };
    Ok(SidecarPlan {
        pack: pack.to_owned(),
        server: server.to_owned(),
        transport: spec.transport.clone(),
        command,
        args: spec.args.clone(),
        env_keys: spec.env.keys().cloned().collect(),
        env: spec.env.clone(),
        first_launch,
    })
}

/// 一个包清单里的全部 stdio server。
pub fn plans_for_pack(pack: &McpPackPreset) -> Result<Vec<SidecarPlan>, SidecarError> {
    pack.servers
        .iter()
        .filter(|(_, spec)| spec.transport == "stdio")
        .map(|(server, spec)| plan_for_server(&pack.name, server, spec))
        .collect()
}

/// 编进二进制的 5 个包 → 全部 sidecar 计划。坏资产回错误，不静默跳过。
pub fn bundled_sidecar_plans() -> Result<Vec<SidecarPlan>, String> {
    let packs = crate::mcp_presets::bundled_packs()?;
    let mut plans = Vec::new();
    for pack in packs {
        plans.extend(
            plans_for_pack(pack).map_err(|err| format!("assets/mcp/{}.json: {err}", pack.name))?,
        );
    }
    Ok(plans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_plan_quotes_the_uvx_command() {
        let packs = crate::mcp_presets::bundled_packs().unwrap();
        let a_share = packs.iter().find(|pack| pack.name == "a-share").unwrap();
        let plans = plans_for_pack(a_share).unwrap();
        assert_eq!(plans.len(), 1);
        let plan = &plans[0];
        assert_eq!(plan.server, "aktools");
        assert_eq!(
            plan.launch_command(),
            "'uvx' '--from' 'aktools==0.1.13' 'aktools-mcp'"
        );
        assert!(plan.first_launch.as_deref().unwrap().contains("150 MB"));
        assert!(plan.env_keys.is_empty());
    }

    #[test]
    fn non_stdio_and_broken_servers_are_rejected() {
        let http = PackServer {
            transport: "http".to_owned(),
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            url: Some("http://127.0.0.1:1/mcp".to_owned()),
            url_env: None,
            default_url: None,
            process: None,
            expose: Vec::new(),
        };
        assert!(matches!(
            plan_for_server("p", "s", &http),
            Err(SidecarError::NotStdio { .. })
        ));

        let mut stdio = http.clone();
        stdio.transport = "stdio".to_owned();
        assert!(matches!(
            plan_for_server("p", "s", &stdio),
            Err(SidecarError::MissingCommand { .. })
        ));
        stdio.command = Some("uvx".to_owned());
        stdio.args = vec!["x\0y".to_owned()];
        assert!(matches!(
            plan_for_server("p", "s", &stdio),
            Err(SidecarError::NulByte { .. })
        ));
    }

    #[test]
    fn env_values_are_not_part_of_the_serialized_plan() {
        let spec = PackServer {
            transport: "stdio".to_owned(),
            command: Some("uvx".to_owned()),
            args: vec!["--from".to_owned(), "aktools==0.1.13".to_owned()],
            env: BTreeMap::from([("API_KEY".to_owned(), "secret".to_owned())]),
            url: None,
            url_env: None,
            default_url: None,
            process: None,
            expose: Vec::new(),
        };
        let plan = plan_for_server("p", "s", &spec).unwrap();
        let json = serde_json::to_string(&plan).unwrap();
        assert!(json.contains("API_KEY"));
        assert!(!json.contains("secret"), "value 不能进序列化: {json}");
        assert!(plan.launch_command().contains("'API_KEY'='secret'"));
        assert!(plan.launch_command().starts_with("env "));
    }

    #[test]
    fn bundled_plans_cover_uvx_packs() {
        let plans = bundled_sidecar_plans().unwrap();
        assert!(
            plans
                .iter()
                .any(|plan| plan.pack == "a-share" && plan.command == "uvx"),
            "a-share 必须出现在 sidecar 计划里: {plans:?}"
        );
    }
}
