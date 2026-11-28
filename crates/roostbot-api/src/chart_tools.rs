//! 图表标注工具的**适配层**：把 `roostbot-tools` 的服务接口接到工作区存储。
//!
//! 三件事只在这一层做：
//!
//! 1. **归属校验**：工具上下文只有 `thread_id`。这里按
//!    `thread → owner → workspace_for` 解析工作区；线程不存在 / 没 owner /
//!    工作区不属于该用户一律 [`ChartAnnotationError::NotOwned`]（工具层翻成
//!    稳定 code 的工具错误，不泄露存在性）。
//! 2. **持久化**：写 / 读 / 删都走 [`AppState::stores`] 的
//!    `chart_annotations`（PG 走迁移 `0040`，无数据库时是内存实现）。
//! 3. **形状转换**：领域行只把 `payload` 交给工具层——前端
//!    `StoredAnnotation` 就是这份 payload，工具层不重新拼字段。
//!
//! 事件（SSE artifact）不在这里发：工具把 `AgentEvent::Artifact` 捎在
//! `ToolOutput.events` 里，引擎统一发；这层只保证"返回 Ok = 已经落库"。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_core::{ThreadId, WorkspaceId};
use roostbot_tools::{
    ChartAnnotationError, ChartAnnotationService, ChartMutation, ChartSnapshot, NewChartAnnotation,
};
use uuid::Uuid;

use crate::auth::Principal;
use crate::routes::workspaces::workspace_for;
use crate::state::AppState;

/// 装配图表标注服务（`conversation.rs` 只调这一行）。
#[must_use]
pub fn deps(state: &AppState) -> Arc<dyn ChartAnnotationService> {
    Arc::new(ApiChartAnnotations {
        state: state.clone(),
    })
}

/// 按线程解析并校验工作区。
#[derive(Debug)]
struct ApiChartAnnotations {
    state: AppState,
}

impl ApiChartAnnotations {
    async fn resolve(
        &self,
        thread_id: ThreadId,
    ) -> Result<(WorkspaceId, String), ChartAnnotationError> {
        let owner = self
            .state
            .stores
            .thread
            .owner(thread_id)
            .await
            .map_err(|err| ChartAnnotationError::Unavailable(err.to_string()))?
            .ok_or(ChartAnnotationError::NotOwned)?;
        let thread = self
            .state
            .stores
            .thread
            .load_thread(thread_id)
            .await
            .map_err(|err| ChartAnnotationError::Unavailable(err.to_string()))?
            .ok_or(ChartAnnotationError::NotOwned)?;
        let principal = Principal {
            user_id: owner.clone(),
        };
        let workspace = workspace_for(&self.state, &principal, &thread.workspace_id.to_string())
            .await
            .map_err(|_| ChartAnnotationError::NotOwned)?;
        Ok((workspace.id, owner))
    }

    async fn snapshot(
        &self,
        workspace_id: WorkspaceId,
        chart_id: &str,
    ) -> Result<ChartSnapshot, ChartAnnotationError> {
        let rows = self
            .state
            .stores
            .chart_annotations
            .list_for_chart(workspace_id, chart_id)
            .await
            .map_err(|err| ChartAnnotationError::Unavailable(err.to_string()))?;
        Ok(ChartSnapshot {
            workspace_id: workspace_id.to_string(),
            annotations: rows.into_iter().map(|row| row.payload).collect(),
        })
    }
}

#[async_trait]
impl ChartAnnotationService for ApiChartAnnotations {
    async fn add(
        &self,
        thread_id: ThreadId,
        annotation: NewChartAnnotation,
    ) -> Result<ChartSnapshot, ChartAnnotationError> {
        let (workspace_id, _owner) = self.resolve(thread_id).await?;
        let stored = roostbot_store::ChartAnnotation {
            annotation_id: annotation.annotation_id,
            workspace_id,
            chart_id: annotation.chart_id.clone(),
            symbol: annotation.symbol,
            timeframe: annotation.timeframe,
            payload: annotation.payload,
            // 由存储实现填（PG 用 `now()`，内存用 UTC now）。
            created_at: String::new(),
            updated_at: String::new(),
        };
        self.state
            .stores
            .chart_annotations
            .upsert(stored)
            .await
            .map_err(|err| ChartAnnotationError::Unavailable(err.to_string()))?;
        self.snapshot(workspace_id, &annotation.chart_id).await
    }

    async fn list(
        &self,
        thread_id: ThreadId,
        chart_id: &str,
    ) -> Result<ChartSnapshot, ChartAnnotationError> {
        let (workspace_id, _owner) = self.resolve(thread_id).await?;
        self.snapshot(workspace_id, chart_id).await
    }

    async fn remove(
        &self,
        thread_id: ThreadId,
        chart_id: &str,
        ids: &[Uuid],
    ) -> Result<ChartMutation, ChartAnnotationError> {
        let (workspace_id, _owner) = self.resolve(thread_id).await?;
        let removed = self
            .state
            .stores
            .chart_annotations
            .remove(workspace_id, chart_id, ids)
            .await
            .map_err(|err| ChartAnnotationError::Unavailable(err.to_string()))?;
        Ok(ChartMutation {
            workspace_id: workspace_id.to_string(),
            removed,
        })
    }

    async fn clear(
        &self,
        thread_id: ThreadId,
        chart_id: &str,
    ) -> Result<ChartMutation, ChartAnnotationError> {
        let (workspace_id, _owner) = self.resolve(thread_id).await?;
        let removed = self
            .state
            .stores
            .chart_annotations
            .clear(workspace_id, chart_id)
            .await
            .map_err(|err| ChartAnnotationError::Unavailable(err.to_string()))?;
        Ok(ChartMutation {
            workspace_id: workspace_id.to_string(),
            removed,
        })
    }
}

#[cfg(test)]
mod tests {
    use roostbot_core::{Env, Settings, ThreadId};
    use roostbot_protocol::Thread;
    use roostbot_protocol::item::ThreadSettings;
    use roostbot_protocol::workspace::{Workspace, WorkspaceAccess, WorkspaceStatus};
    use serde_json::{Value, json};

    use super::*;

    fn test_settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-chart-tools-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state() -> AppState {
        AppState::builder(test_settings(), None).build()
    }

    fn workspace(owner: &str) -> Workspace {
        Workspace {
            id: WorkspaceId::now(),
            owner_id: owner.to_owned(),
            name: "图表工具测试".to_owned(),
            description: None,
            access: WorkspaceAccess::WorkspaceWrite,
            computer_id: None,
            root_path: String::new(),
            dir_name: format!("ws-{}", Uuid::now_v7()),
            status: WorkspaceStatus::Ready,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    async fn seed_thread(state: &AppState, owner: &str, workspace: &Workspace) -> ThreadId {
        state
            .stores
            .workspace
            .create(workspace.clone())
            .await
            .expect("建工作区");
        let thread_id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: Some("图表".to_owned()),
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                owner,
            )
            .await
            .expect("建线程");
        thread_id
    }

    fn new_annotation(chart_id: &str, payload: Value) -> NewChartAnnotation {
        NewChartAnnotation {
            annotation_id: Uuid::now_v7(),
            chart_id: chart_id.to_owned(),
            symbol: "GOOGL".to_owned(),
            timeframe: "1day".to_owned(),
            payload,
        }
    }

    #[tokio::test]
    async fn add_resolves_the_threads_workspace_and_returns_the_whole_chart() {
        let state = state();
        let workspace = workspace("alice");
        let thread_id = seed_thread(&state, "alice", &workspace).await;
        let service = deps(&state);

        let first = service
            .add(
                thread_id,
                new_annotation("GOOGL:1day", json!({"annotation_id": "a"})),
            )
            .await
            .expect("第一次画");
        assert_eq!(first.workspace_id, workspace.id.to_string());
        assert_eq!(first.annotations.len(), 1);

        let second = service
            .add(
                thread_id,
                new_annotation("GOOGL:1day", json!({"annotation_id": "b"})),
            )
            .await
            .expect("第二次画");
        assert_eq!(second.annotations.len(), 2, "返回累计快照");
        assert_eq!(second.annotations[1], json!({"annotation_id": "b"}));
    }

    #[tokio::test]
    async fn list_remove_and_clear_scoped_to_the_chart() {
        let state = state();
        let workspace = workspace("alice");
        let thread_id = seed_thread(&state, "alice", &workspace).await;
        let service = deps(&state);

        let target = new_annotation("GOOGL:1day", json!({"annotation_id": "target"}));
        let target_id = target.annotation_id;
        service.add(thread_id, target).await.expect("画目标");
        service
            .add(
                thread_id,
                new_annotation("GOOGL:1hour", json!({"annotation_id": "other-chart"})),
            )
            .await
            .expect("画另一张图");

        assert_eq!(
            service
                .list(thread_id, "GOOGL:1day")
                .await
                .unwrap()
                .annotations
                .len(),
            1
        );
        let removed = service
            .remove(thread_id, "GOOGL:1day", &[target_id])
            .await
            .expect("删除");
        assert_eq!(removed.removed, 1);
        assert!(
            service
                .list(thread_id, "GOOGL:1day")
                .await
                .unwrap()
                .annotations
                .is_empty()
        );
        // 另一张图不受影响。
        assert_eq!(
            service
                .list(thread_id, "GOOGL:1hour")
                .await
                .unwrap()
                .annotations
                .len(),
            1
        );
        let cleared = service.clear(thread_id, "GOOGL:1hour").await.expect("清空");
        assert_eq!(cleared.removed, 1);
    }

    #[tokio::test]
    async fn another_users_thread_is_not_owned() {
        let state = state();
        let alice_workspace = workspace("alice");
        state
            .stores
            .workspace
            .create(alice_workspace.clone())
            .await
            .expect("建 alice 工作区");
        // bob 的线程挂在 alice 的工作区上：thread owner 是 bob，workspace_for 必失败。
        let thread_id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: alice_workspace.id,
                    title: Some("越权".to_owned()),
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "bob",
            )
            .await
            .expect("建 bob 线程");
        let service = deps(&state);
        let err = service
            .add(
                thread_id,
                new_annotation("GOOGL:1day", json!({"annotation_id": "nope"})),
            )
            .await
            .expect_err("跨工作区");
        assert_eq!(err, ChartAnnotationError::NotOwned);
    }
}
