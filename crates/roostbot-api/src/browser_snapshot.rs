//! 浏览器 MCP 的 `tools/list` **快照同步**：把端点上的工具清单灌进 direct 面。
//!
//! 设计见 `docs/design/browser.md` §5.1 / §7。没有这一步，`browser` server 行
//! 只是"去哪儿拨"——`resolve_direct_tools` 读快照读到空，模型永远看不到
//! `browser__*` 工具（P2 的已知缺口）。本模块补上同步入口：
//!
//! ```text
//! browser_mcp (端点) --initialize + tools/list--> Vec<SnapshotToolDraft>
//!                                                   │
//!        绑定覆盖：每条工具 → direct（调用一次浏览器不是一段可编排的代码）
//!                                                   ▼
//!                          MemoryMcpSnapshotStore（内置 server 的进程内快照）
//!                                                   │
//!                         resolve_direct_tools（快照仍是唯一工具清单来源）
//! ```
//!
//! # 为什么是进程内快照，不是数据库
//!
//! `browser` 是**内置** server，没有 `mcp_servers` 行；PG 快照存储按 `server_id`
//! 落库（`replace_snapshot` 要求 server 行存在），写进去会失败。浏览器工具清单
//! 又完全由部署的镜像版本决定，跨副本/跨重启一致的唯一来源是端点本身——每次
//! 进程起来拉一次即可。所以内置 server 用 `MemoryMcpSnapshotStore`：同一套
//! 快照类型、同一套绑定规则，只是不落库。
//!
//! # 为什么绑定直接是 `direct`
//!
//! 浏览器工具是**有状态、按步执行**的页面动作（打开、点、输入、截图），把它们
//! 包成 PTC 沙箱里的 wrapper 没有意义：沙箱里没有那条 MCP 连接，反而多一层
//! 不可观测的转发。`direct` 是唯一诚实的绑定（与 §5.1 的"接进 direct 面"一致）。
//!
//! # 失败不阻断回合
//!
//! 端点没起 / 超时 / 协议不符时**不注册任何 browser 工具**、记一条 WARN，并做
//! 60 秒负缓存：下一个回合再试，但不会每个回合都等 5 秒。浏览器起来之后
//! （`browser-view` 的 `start` / `browser-control` 的 `take`）下一次装配就会
//! 成功，模型在回合边界看到 `browser__*`。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use roostbot_core::WorkspaceId;
use roostbot_store::{
    BindingSettings, McpServerKey, McpSnapshotStore as _, MemoryMcpSnapshotStore,
    SnapshotToolDraft, ToolBinding, ToolSnapshot,
};

use crate::state::AppState;

/// 拉一轮 `tools/list` 的墙钟：回合内装配工具面，等不起 20 秒。
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// 失败之后的负缓存：60 秒内不再为一个还没起来的端点付每次 5 秒。
pub const RETRY_AFTER: Duration = Duration::from_secs(60);

/// 同步失败。都不含上游响应体（可能带内部地址）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrowserSnapshotError {
    /// 这个部署没配浏览器端点（不该来同步）。
    #[error("没有配置浏览器 MCP 端点")]
    Unconfigured,
    /// 端点不应答 / 协议不符。
    #[error("拉取浏览器工具清单失败: {0}")]
    Discovery(String),
    /// 写快照失败（进程内存储不该失败，留作接口演进）。
    #[error("写浏览器工具快照失败: {0}")]
    Store(String),
    /// 超过 [`DISCOVERY_TIMEOUT`]。
    #[error("拉取浏览器工具清单超时")]
    Timeout,
}

/// 内置 server 的进程内快照 + 同步节流。
#[derive(Debug, Default)]
pub struct BrowserSnapshots {
    store: MemoryMcpSnapshotStore,
    /// 每个工作区上次尝试的时间（成功与否都记）。
    attempts: Mutex<HashMap<WorkspaceId, Instant>>,
}

impl BrowserSnapshots {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 快照键：内置 server 按工作区隔离（一台机器上的浏览器）。
    #[must_use]
    pub fn key(workspace_id: WorkspaceId) -> McpServerKey {
        McpServerKey::workspace(workspace_id, crate::browser::BROWSER_MCP_SERVER_NAME)
    }

    /// 当前快照（从未同步过 = 空）。
    pub async fn snapshot(&self, workspace_id: WorkspaceId) -> ToolSnapshot {
        self.store
            .snapshot(&Self::key(workspace_id))
            .await
            .unwrap_or_default()
    }

    /// 快照没有就同步一次（带负缓存）。返回可直接进 direct 面的快照。
    ///
    /// 失败返回空快照并记 WARN；调用方（[`crate::mcp_direct::resolve_direct_tools`]）
    /// 照常跳过这个 server。
    pub async fn ensure_synced(&self, state: &AppState, workspace_id: WorkspaceId) -> ToolSnapshot {
        let current = self.snapshot(workspace_id).await;
        if current.is_synced() {
            return current;
        }
        let now = Instant::now();
        {
            let mut attempts = self.attempts.lock().expect("同步节流锁未被毒化");
            if attempts
                .get(&workspace_id)
                .is_some_and(|last| now.saturating_duration_since(*last) < RETRY_AFTER)
            {
                return ToolSnapshot::default();
            }
            attempts.insert(workspace_id, now);
        }
        match sync(state, workspace_id).await {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::warn!(
                    workspace_id = %workspace_id,
                    code = err.code(),
                    error = %err,
                    "浏览器工具清单同步失败；本回合不注册 browser 工具"
                );
                ToolSnapshot::default()
            }
        }
    }
}

impl BrowserSnapshotError {
    /// 稳定的机器可读码（日志 / 诊断）。
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unconfigured => "browser_snapshot_unconfigured",
            Self::Discovery(_) => "browser_snapshot_discovery",
            Self::Store(_) => "browser_snapshot_store",
            Self::Timeout => "browser_snapshot_timeout",
        }
    }
}

/// 拉一次 `tools/list` 并写入进程内快照。
///
/// # Errors
/// 没配端点、端点失败 / 超时、写快照失败。
pub async fn sync(
    state: &AppState,
    workspace_id: WorkspaceId,
) -> Result<ToolSnapshot, BrowserSnapshotError> {
    let Some(config) = state.browser_mcp.as_deref() else {
        return Err(BrowserSnapshotError::Unconfigured);
    };
    let endpoint = config.endpoint().to_owned();
    let discovery = tokio::time::timeout(
        DISCOVERY_TIMEOUT,
        state.mcp_discovery.discover(&endpoint, ""),
    )
    .await
    .map_err(|_| {
        // 内置浏览器 MCP 的发现失败：`mcp_discovery_failures_total{server="browser"}`。
        state.telemetry.mcp_discovery_failure("browser");
        BrowserSnapshotError::Timeout
    })?;
    let tools = discovery.map_err(|err| {
        state.telemetry.mcp_discovery_failure("browser");
        BrowserSnapshotError::Discovery(err.to_string())
    })?;
    if tools.is_empty() {
        // 一个工具都没有：不写"已同步"的空快照（否则下次不再重试）。
        // 空清单同样是发现失败（浏览器工具不可用），与超时 / 上游错误一起计数。
        state.telemetry.mcp_discovery_failure("browser");
        return Err(BrowserSnapshotError::Discovery(
            "端点返回了空工具清单".to_owned(),
        ));
    }
    let key = BrowserSnapshots::key(workspace_id);
    // 绑定：每条工具都 direct（见模块文档）。先写设置再写快照，快照行就会物化
    // 出 `direct`；顺序反过来会先写出一批 `ptc` 行，再由 set_binding_settings
    // 重算（多一次写，语义相同，这里选更短的一条）。
    let settings = BindingSettings {
        overrides: tools
            .iter()
            .map(|tool| (tool.name.clone(), ToolBinding::Direct))
            .collect(),
        preset: None,
    };
    state
        .browser_snapshots
        .store
        .set_binding_settings(&key, settings)
        .await
        .map_err(|err| BrowserSnapshotError::Store(err.to_string()))?;
    let synced_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    state
        .browser_snapshots
        .store
        .replace_snapshot(&key, tools, &synced_at)
        .await
        .map_err(|err| BrowserSnapshotError::Store(err.to_string()))
}

/// 工具清单里的工具名（测试 / 日志）。
#[must_use]
pub fn tool_names(tools: &[SnapshotToolDraft]) -> Vec<&str> {
    tools.iter().map(|tool| tool.name.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use roostbot_core::Settings;

    use super::*;
    use crate::mcp_oauth::McpDiscoveryError;
    use crate::mcp_oauth::McpToolDiscovery;

    /// 假发现：固定返回一组工具（或固定失败），记录调用次数。
    #[derive(Debug, Default)]
    struct FakeDiscovery {
        calls: std::sync::atomic::AtomicUsize,
        fail: bool,
    }

    #[async_trait]
    impl McpToolDiscovery for FakeDiscovery {
        async fn discover(
            &self,
            _server_url: &str,
            _access_token: &str,
        ) -> Result<Vec<SnapshotToolDraft>, McpDiscoveryError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail {
                return Err(McpDiscoveryError::Transport("连不上".to_owned()));
            }
            Ok(vec![
                SnapshotToolDraft::new(
                    "browser_navigate",
                    "打开页面",
                    serde_json::json!({"type": "object"}),
                ),
                SnapshotToolDraft::new(
                    "browser_take_screenshot",
                    "截图",
                    serde_json::json!({"type": "object"}),
                ),
            ])
        }
    }

    fn state(discovery: Arc<dyn McpToolDiscovery>, endpoint: bool) -> AppState {
        let settings = Settings {
            env: roostbot_core::Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!(
                "roostbot-browser-snapshot-{}",
                uuid::Uuid::now_v7()
            )),
            market_base_url: None,
            market_disabled: true,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        };
        let mut builder = AppState::builder(settings, None)
            .with_mcp_discovery(discovery)
            .without_browser_runtime();
        if endpoint {
            builder = builder.with_browser_mcp_config(
                crate::browser_mcp::BrowserMcpConfig::parse("http://127.0.0.1:18931/mcp")
                    .expect("合法端点"),
            );
        }
        builder.build()
    }

    /// 同步一次：工具进进程内快照，绑定物化成人人 `direct`。
    #[tokio::test]
    async fn a_sync_writes_the_tools_as_direct_bindings() {
        let discovery = Arc::new(FakeDiscovery::default());
        let state = state(Arc::clone(&discovery) as Arc<dyn McpToolDiscovery>, true);
        let workspace = WorkspaceId::now();
        let snapshot = sync(&state, workspace).await.expect("同步");
        let stored = state.browser_snapshots.snapshot(workspace).await;
        assert_eq!(
            stored
                .tools
                .iter()
                .map(|tool| (tool.name.as_str(), tool.binding))
                .collect::<Vec<_>>(),
            vec![
                ("browser_navigate", ToolBinding::Direct),
                ("browser_take_screenshot", ToolBinding::Direct)
            ]
        );
        assert_eq!(stored.synced_at, snapshot.synced_at);
        assert_eq!(discovery.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// 没配端点：不拨号，报 Unconfigured。
    #[tokio::test]
    async fn syncing_without_an_endpoint_is_refused() {
        let discovery = Arc::new(FakeDiscovery::default());
        let state = state(Arc::clone(&discovery) as Arc<dyn McpToolDiscovery>, false);
        assert_eq!(
            sync(&state, WorkspaceId::now()).await,
            Err(BrowserSnapshotError::Unconfigured)
        );
        assert_eq!(
            BrowserSnapshotError::Unconfigured.code(),
            "browser_snapshot_unconfigured"
        );
        assert_eq!(discovery.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// 失败做 60 秒负缓存：下一次装配不再拨号；成功之后直接命中快照。
    #[tokio::test]
    async fn a_failed_sync_is_not_retried_on_every_turn() {
        let discovery = Arc::new(FakeDiscovery {
            fail: true,
            ..FakeDiscovery::default()
        });
        let state = state(Arc::clone(&discovery) as Arc<dyn McpToolDiscovery>, true);
        let workspace = WorkspaceId::now();
        let first = state
            .browser_snapshots
            .ensure_synced(&state, workspace)
            .await;
        assert!(!first.is_synced());
        let second = state
            .browser_snapshots
            .ensure_synced(&state, workspace)
            .await;
        assert!(!second.is_synced());
        assert_eq!(
            discovery.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "负缓存内不再拨号"
        );
    }
}
