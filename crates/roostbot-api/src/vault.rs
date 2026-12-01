//! 起回合时的 vault 接线：**授权与解密在网关**（ADR 0023）。
//!
//! 这个模块只剩三件事：
//!
//! 1. 起回合时向网关要一次 grant（api 只消费签发结果，不自己读库解封）；
//! 2. 把网关返回的签发结果写成 `<run_dir>/mcp_vault_secrets.json`（0600）；
//! 3. 控制面自己要用某几个密钥时（MCP 直接工具面）只解封被引用的名字。
//!
//! 发布规则没有变：只写该工作区**启用 server 实际引用**的名字、目录 `0700`、
//! 文件 `0600`、run 结束立即删除。变的是**解密发生在网关**：api 拿到的只是
//! 本回合被引用的那几条明文，不再自己做快照 / 收敛 / 解封。
//!
//! # dev 回退
//!
//! 没有配置 `ROOSTBOT_GATEWAY_URL` 且 `ROOSTBOT_ENV=dev` 时，走既有的进程内
//! 发布（`roostbot_vault::publish_vault`）+ WARN。本地开发与全部契约测试不必
//! 先起网关；**非 dev 缺配置直接 503 `gateway_unconfigured`**，不静默解密。

use std::collections::BTreeMap;
use std::path::PathBuf;

use roostbot_core::{RunId, WorkspaceId};
use roostbot_grant::{GrantRequest, VaultStatus};
use serde_json::json;
use uuid::Uuid;

use crate::error::ApiError;
use crate::gateway::RunGrant;
use crate::state::AppState;

/// 与 `roostbot-vault` 保持同一份常量 / 函数（旧调用点路径不变）。
pub use roostbot_vault::{
    VAULT_FILE_NAME, VaultError, collect_server_refs, collect_vault_refs, referenced_plaintexts,
    remove_vault_file, run_dir,
};

/// 一次待提交的 vault 文件。
///
/// `start_turn` 在**占住线程槽位之前**就要问网关（网关挂了要 503，且不留
/// running 的 run），但文件里是明文，所以"写出来"与"这一回合真的起跑"之间
/// 任何失败都必须把它删掉。[`Drop`] 就是那个保证：没有 [`Self::commit`] 就删。
#[derive(Debug)]
pub struct PendingVault(Option<PathBuf>);

impl PendingVault {
    fn none() -> Self {
        Self(None)
    }

    fn some(path: PathBuf) -> Self {
        Self(Some(path))
    }

    /// 提交：本回合起跑，文件留给 `conversation` 在 run 结束时删除。
    #[must_use]
    pub fn commit(mut self) -> Option<PathBuf> {
        self.0.take()
    }
}

impl Drop for PendingVault {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            remove_vault_file(&path);
            tracing::debug!(path = %path.display(), "回合未起跑：已删除待提交的 vault 文件");
        }
    }
}

/// `prepare_vault_for_run` 的结果：待提交的 vault 文件 + 本回合的授权快照。
///
/// 两者**故意分开**：文件里是明文，按 run 生命周期落盘 / 删除；`grant` 只有
/// 签名过的 token 与 claims（不含明文），要跟着回合进入 `RunStart`。
#[derive(Debug)]
pub struct PreparedRun {
    /// 待提交的 vault 文件（没有引用 / 写失败时是空的，`Drop` 保证不落明文）。
    pub vault: PendingVault,
    /// 网关签发的授权快照；`None` = dev 的进程内发布路径（没问网关）。
    pub grant: Option<RunGrant>,
}

/// 起回合时的接线：申请一次 grant → 写本回合的 vault 文件 → 返回待提交的句柄。
///
/// 与旧实现的语义差异：**网关不可用时回合失败**（503），而不是降级成"没有
/// MCP 凭据"。配置了权威却不问它，等于把"权威在网关"变成一句空话。
///
/// # Errors
/// 网关连不上 / 非 2xx（503 `gateway_unavailable`）；非 dev 未配置网关
/// （503 `gateway_unconfigured`）。
pub async fn prepare_vault_for_run(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    run_id: RunId,
    bot_id: Option<Uuid>,
) -> Result<PreparedRun, ApiError> {
    let Some(issuer) = state.grants.as_deref() else {
        if !state.settings.env.is_dev() {
            tracing::error!(
                %run_id,
                "未配置 ROOSTBOT_GATEWAY_URL：非 dev 环境不能起回合"
            );
            return Err(ApiError::service_unavailable_with(json!({
                "code": "gateway_unconfigured",
                "message": "未配置网关：非 dev 环境不能起回合",
            })));
        }
        tracing::warn!(
            %run_id,
            "未配置网关（dev）：用进程内 vault 发布，不签发 grant"
        );
        return Ok(PreparedRun {
            vault: publish_in_process(state, user_id, workspace_id, run_id)
                .await
                .map_or_else(PendingVault::none, PendingVault::some),
            // 没问网关就没有 token / claims：工具权限回退到起跑前的 bot 行。
            grant: None,
        });
    };

    let request = GrantRequest {
        user_id: user_id.to_owned(),
        workspace_id: Some(workspace_id.to_string()),
        run_id: Some(run_id.to_string()),
        computer_id: None,
        bot_id: bot_id.map(|id| id.to_string()),
    };
    let issued = issuer.issue(request).await.map_err(|err| {
        tracing::error!(%run_id, error = %err, "网关签发 grant 失败；回合不接受");
        ApiError::service_unavailable_with(json!({
            "code": "gateway_unavailable",
            "message": "网关不可用，回合未接受",
        }))
    })?;
    tracing::info!(
        %run_id,
        exp = issued.claims.exp,
        refs = issued.vault.refs.len(),
        missing = issued.vault.missing.len(),
        "已取得本回合的 grant"
    );

    // token + claims 先摘出来（不含明文），vault 明文留在 `issued.vault` 里，
    // 只用于写文件——它不随回合进入 `RunStart`。
    let grant = Some(RunGrant {
        token: issued.token.clone(),
        claims: issued.claims.clone(),
    });

    if issued.vault.secrets.is_empty() {
        if issued.vault.status == VaultStatus::Unavailable {
            tracing::warn!(%run_id, "网关未能签发 vault；本回合 MCP 凭据不可用");
        }
        return Ok(PreparedRun {
            vault: PendingVault::none(),
            grant,
        });
    }
    let root = state.workspace_root_for_id(workspace_id).await;
    let dir = run_dir(&root, run_id);
    match roostbot_vault::write_vault_file(&dir, &issued.vault.secrets) {
        Ok(path) => {
            tracing::info!(
                %run_id,
                refs = issued.vault.refs.len(),
                dir = %dir.display(),
                "已写入本回合的 vault 文件（只含被引用的密钥）"
            );
            Ok(PreparedRun {
                vault: PendingVault::some(path),
                grant,
            })
        }
        Err(err) => {
            // 落盘失败与旧语义一致：只 WARN（受影响的只是 MCP 凭据），
            // 明文不留在内存里——`issued` 随本函数结束丢弃。
            tracing::warn!(%run_id, error = %err, "写入 vault 文件失败，本回合 MCP 凭据不可用");
            Ok(PreparedRun {
                vault: PendingVault::none(),
                grant,
            })
        }
    }
}

/// 控制面自己要用某几个密钥时（直接工具面）：**只解封被引用的名字**。
///
/// 与 [`prepare_vault_for_run`] 的区别：不写沙箱文件、不做指纹收敛（没有落盘，
/// 不存在"写出去的不是当前库"这个窗口）。返回 `name -> 明文`，库里没有的引用
/// 跳过（运行期的 MCP 客户端/直接调用会报缺失，而不是把整次装配拖失败）。
///
/// # Errors
/// 读快照失败或密文解不开。
pub async fn resolve_secret_values(
    state: &AppState,
    user_id: &str,
    names: &[String],
) -> Result<BTreeMap<String, String>, VaultError> {
    if names.is_empty() {
        return Ok(BTreeMap::new());
    }
    let snapshot = state.stores.mcp.user_vault_snapshot(user_id).await?;
    referenced_plaintexts(&snapshot, state.secrets.as_ref(), names)
}

/// dev / 测试的进程内发布。**不签发 grant**，所以只在 `ROOSTBOT_ENV=dev` 且
/// 没有配置网关时走这里（见模块文档）。
async fn publish_in_process(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    run_id: RunId,
) -> Option<PathBuf> {
    let servers = match state.stores.mcp.list_servers(workspace_id).await {
        Ok(servers) => servers,
        Err(err) => {
            tracing::warn!(%workspace_id, error = %err, "读取 MCP server 失败，本回合不发布 vault");
            return None;
        }
    };
    // 用户级 server（Composio 等 app connector）也会随 `new_workspaces` 进 overlay，
    // 它们的 vault 引用必须一起发布；同名以工作区级为准（与 overlay 合并规则一致）。
    let inherited = state
        .stores
        .mcp_user
        .list_inherited_servers(user_id)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(%user_id, error = %err, "读取继承的用户级 MCP server 失败；vault 只发布工作区级引用");
            Vec::new()
        });
    let refs = collect_vault_refs(&servers, &inherited);
    if refs.is_empty() {
        return None;
    }
    let root = state.workspace_root_for_id(workspace_id).await;
    let dir = run_dir(&root, run_id);
    match roostbot_vault::publish_vault(
        state.stores.mcp.as_ref(),
        state.secrets.as_ref(),
        user_id,
        &refs,
        &dir,
    )
    .await
    {
        Ok(published) => published.map(|published| published.path),
        Err(err) => {
            tracing::warn!(%run_id, error = %err, "发布 vault 文件失败，本回合 MCP 凭据不可用");
            None
        }
    }
}
