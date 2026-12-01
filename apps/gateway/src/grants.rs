//! 签发与校验 grant（ADR 0023）。
//!
//! 签发时**网关自己去读**身份、权限与 vault：api 只告诉它"谁、在哪、哪个回合"，
//! 不把 allow / deny 或策略当参数传进来——那样网关就只是签名机，不是权威。
//!
//! vault 的规则不变：只解封本回合**实际引用**的名字（`enabled` server 的
//! `env_refs` / `header_refs`），明文只出现在响应里，令牌只带指纹。

use chrono::Utc;
use roostbot_core::WorkspaceId;
use roostbot_grant::{
    BotIdentity, GRANT_ISSUER, GrantClaims, GrantError, GrantRequest, GrantResponse,
    IntrospectResponse, SandboxClaim, ToolPermissions, VaultClaim, VaultIssue, VaultStatus,
};
use roostbot_policy::SandboxPolicy;
use roostbot_protocol::workspace::{Workspace, WorkspaceAccess};
use roostbot_vault::{collect_vault_refs, resolve_vault};
use uuid::Uuid;

use crate::error::GatewayError;
use crate::state::GatewayState;

/// 签发一张 grant（`POST /internal/v1/grants`）。
///
/// # Errors
/// 请求不合法 / 资源不属于该用户 / 读库失败 / 签名失败。
pub async fn issue(
    state: &GatewayState,
    request: GrantRequest,
) -> Result<GrantResponse, GatewayError> {
    let user_id = request.user_id.trim();
    if user_id.is_empty() {
        return Err(GatewayError::BadRequest {
            code: "invalid_user",
            message: "user_id 不能为空".to_owned(),
        });
    }
    let subject = request.subject().ok_or_else(|| GatewayError::BadRequest {
        code: "invalid_subject",
        message: "run_id 与 computer_id 必须恰好给一个".to_owned(),
    })?;
    let workspace_id = match request.workspace_id.as_deref() {
        Some(raw) => Some(
            raw.parse::<WorkspaceId>()
                .map_err(|err| GatewayError::BadRequest {
                    code: "invalid_workspace_id",
                    message: format!("workspace_id 不是合法 UUID: {err}"),
                })?,
        ),
        None => None,
    };

    let workspace = match workspace_id {
        Some(workspace_id) => {
            let workspace = state
                .workspaces
                .get(workspace_id)
                .await
                .map_err(unavailable)?
                // 不属于该用户的工作区按"不存在"处理，不泄露存在性。
                .filter(|workspace| workspace.owner_id == user_id)
                .ok_or(GatewayError::NotFound {
                    code: "workspace_not_found",
                })?;
            Some(workspace)
        }
        None => None,
    };

    let mut tools = ToolPermissions {
        approval: "ask".to_owned(),
        ..ToolPermissions::default()
    };
    let mut identity = None;
    if let Some(raw) = request.bot_id.as_deref() {
        let bot_id = Uuid::parse_str(raw).map_err(|err| GatewayError::BadRequest {
            code: "invalid_bot_id",
            message: format!("bot_id 不是合法 UUID: {err}"),
        })?;
        let bot = state
            .bots
            .bot_for_user(user_id, bot_id)
            .await
            .map_err(unavailable)?
            .ok_or(GatewayError::NotFound {
                code: "bot_not_found",
            })?;
        tools.allow.clone_from(&bot.tools_allow);
        tools.deny.clone_from(&bot.tools_deny);
        bot.approval.as_str().clone_into(&mut tools.approval);
        identity = Some(BotIdentity {
            bot_id: bot.id.to_string(),
            name: bot.name,
            role: bot.role,
        });
    }
    tools.guarded = guarded_for(&tools.approval, &state.config.guarded_tools);

    let vault = issue_vault(state, user_id, workspace.as_ref()).await;
    let now = Utc::now().timestamp();
    let claims = GrantClaims {
        iss: GRANT_ISSUER.to_owned(),
        iat: now,
        exp: now + state.config.ttl_secs,
        jti: Uuid::now_v7().to_string(),
        user_id: user_id.to_owned(),
        workspace_id: workspace.as_ref().map(|workspace| workspace.id.to_string()),
        subject,
        identity,
        tools,
        sandbox: sandbox_claim(workspace.as_ref()),
        egress: state.config.egress.clone(),
        vault: VaultClaim {
            status: vault.status,
            fingerprint: vault.fingerprint.clone(),
            refs: vault.refs.clone(),
            missing: vault.missing.clone(),
        },
    };
    let token = state.signer.issue(&claims).map_err(|err| {
        tracing::error!(error = %err, "签发 grant 失败");
        GatewayError::Unavailable {
            message: err.to_string(),
        }
    })?;
    tracing::info!(
        %user_id,
        subject = ?claims.subject,
        exp = claims.exp,
        refs = claims.vault.refs.len(),
        "已签发 grant"
    );
    Ok(GrantResponse {
        token,
        claims,
        vault,
    })
}

/// 校验 grant（`POST /internal/v1/grants/introspect`）。
///
/// 过期 / 篡改都回 `active=false`（200），而不是 401：调用方是服务，不是人；
/// 它需要的是机器可读的 `reason` 来决定重签还是失败。
#[must_use]
pub fn introspect(state: &GatewayState, token: &str) -> IntrospectResponse {
    match state.signer.verify(token, Utc::now().timestamp()) {
        Ok(claims) => IntrospectResponse {
            active: true,
            claims: Some(claims),
            reason: None,
        },
        Err(err) => {
            let reason = match err {
                GrantError::Expired { .. } => "expired",
                GrantError::Signature => "bad_signature",
                GrantError::Malformed(_) => "malformed",
                GrantError::Key(_) => "signer_unavailable",
            };
            tracing::debug!(reason, "introspect 拒绝");
            IntrospectResponse {
                active: false,
                claims: None,
                reason: Some(reason.to_owned()),
            }
        }
    }
}

/// 本回合要签发的 vault：只解被引用的名字；失败**不阻断签发**（与 api 既有的
/// "vault 不可用不影响回合"语义一致，受影响的只是 MCP 凭据）。
///
/// span `gateway.vault`：网关内部最慢的一段（读 MCP server + 解密被引用的密钥），
/// 只有 `workspace_id` 进字段；解出来的明文凭据**不进任何日志 / span**。
#[tracing::instrument(
    name = "gateway.vault",
    skip(state, user_id, workspace),
    fields(workspace_id = %workspace.map(|workspace| workspace.id.to_string()).unwrap_or_default())
)]
async fn issue_vault(
    state: &GatewayState,
    user_id: &str,
    workspace: Option<&Workspace>,
) -> VaultIssue {
    let empty = VaultIssue {
        status: VaultStatus::Empty,
        fingerprint: None,
        refs: Vec::new(),
        missing: Vec::new(),
        secrets: std::collections::BTreeMap::new(),
    };
    let Some(workspace) = workspace else {
        return empty;
    };
    let servers = match state.mcp.list_servers(workspace.id).await {
        Ok(servers) => servers,
        Err(err) => {
            tracing::warn!(%user_id, error = %err, "读取 MCP server 失败，本回合不签发 vault");
            return VaultIssue {
                status: VaultStatus::Unavailable,
                ..empty
            };
        }
    };
    // 用户级 app connector（Composio）也会进沙箱 overlay；缺了它的 header 引用，
    // 沙箱里的 HTTP MCP 调用会没有凭据。同名以工作区级为准。
    let inherited = match state.mcp_user.list_inherited_servers(user_id).await {
        Ok(servers) => servers,
        Err(err) => {
            tracing::warn!(%user_id, error = %err, "读取用户级 MCP server 失败；vault 只签发工作区级引用");
            Vec::new()
        }
    };
    let refs = collect_vault_refs(&servers, &inherited);
    match resolve_vault(state.mcp.as_ref(), state.secrets.as_ref(), user_id, &refs).await {
        Ok(None) => empty,
        Ok(Some(resolved)) => {
            tracing::info!(
                %user_id,
                refs = resolved.refs.len(),
                missing = resolved.missing.len(),
                "已签发本回合的 vault（只含被引用的密钥）"
            );
            VaultIssue {
                status: VaultStatus::Ready,
                fingerprint: Some(resolved.fingerprint),
                refs: resolved.refs,
                missing: resolved.missing,
                secrets: resolved.plaintexts,
            }
        }
        Err(err) => {
            tracing::warn!(%user_id, error = %err, "签发 vault 失败，本回合 MCP 凭据不可用");
            VaultIssue {
                status: VaultStatus::Unavailable,
                ..empty
            }
        }
    }
}

/// 工作区访问档 → 沙箱策略快照。
///
/// 没有工作区的授权（电脑级 / 遗留调用）按最保守的只读处理，**不**默认放开。
fn sandbox_claim(workspace: Option<&Workspace>) -> SandboxClaim {
    let Some(workspace) = workspace else {
        return SandboxClaim {
            workspace_access: WorkspaceAccess::ReadOnly.as_str().to_owned(),
            policy_ref: "computer:read_only".to_owned(),
            policy: SandboxPolicy::ReadOnly {
                network_access: false,
            },
            writable_roots: Vec::new(),
        };
    };
    let (policy, writable_roots) = match workspace.access {
        WorkspaceAccess::ReadOnly => (
            SandboxPolicy::ReadOnly {
                network_access: false,
            },
            Vec::new(),
        ),
        WorkspaceAccess::WorkspaceWrite => (
            SandboxPolicy::WorkspaceWrite {
                writable_roots: vec![workspace.root_path.clone()],
                network_access: false,
                excluded: Vec::new(),
            },
            vec![workspace.root_path.clone()],
        ),
        WorkspaceAccess::Full => (SandboxPolicy::DangerFullAccess, Vec::new()),
    };
    SandboxClaim {
        workspace_access: workspace.access.as_str().to_owned(),
        policy_ref: format!("workspace:{}", workspace.access.as_str()),
        policy,
        writable_roots,
    }
}

/// 审批档位 → 守卫工具。`auto` / `full` 不再按工具弹卡（结构性动作仍由 api 管）。
fn guarded_for(approval: &str, deployment: &[String]) -> Vec<String> {
    match approval {
        "auto" | "full" => Vec::new(),
        _ => deployment.to_vec(),
    }
}

fn unavailable(err: impl std::fmt::Display) -> GatewayError {
    GatewayError::Unavailable {
        message: err.to_string(),
    }
}
