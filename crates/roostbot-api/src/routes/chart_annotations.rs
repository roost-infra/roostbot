//! 图表标注列表：`GET /api/v1/workspaces/{workspace_id}/chart-annotations?symbol=…`。
//!
//! 形状是前端 `useChartAnnotationSync` 直接消费的：
//!
//! ```json
//! {
//!   "workspace_id": "…",
//!   "charts": [
//!     { "chart_id": "GOOGL:1day", "symbol": "GOOGL", "timeframe": "1day",
//!       "annotations": [ { "annotation_id": "…", "type": "price_line", … } ] }
//!   ]
//! }
//! ```
//!
//! - 有 `symbol`：只回该标的的**全部 timeframe**（切换周期不用重新拉）；
//! - 无 `symbol`：回该工作区全部图表，按 `chart_id` 升序；
//! - 空结果：`{workspace_id, charts: []}`（不是 404）；
//! - 别人的工作区：404（与 `workspace_for` 的其它接口一致，不泄露存在性）。
//!
//! 写路径不在这里：agent 用 `draw_chart_annotation` /
//! `manage_chart_annotations`（见 `roostbot-tools::chart`）。

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::Method;
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::workspaces::workspace_for;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[route(
    Method::GET,
    "/api/v1/workspaces/{workspace_id}/chart-annotations",
    || get(list_chart_annotations),
)];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 列表查询参数。
#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    /// 只回这个标的的全部 timeframe。缺省 = 整个工作区。
    #[serde(default)]
    pub symbol: Option<String>,
}

/// 归一化查询标的：去空白、大写、空串当缺省。
fn normalize_symbol(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|symbol| !symbol.is_empty())
        .map(str::to_ascii_uppercase)
}

/// `GET …/chart-annotations`。
pub async fn list_chart_annotations(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let symbol = normalize_symbol(query.symbol.as_deref());
    let rows = state
        .stores
        .chart_annotations
        .list_for_workspace(workspace.id, symbol.as_deref())
        .await?;

    // 按 chart_id 分组；BTreeMap 天然给出稳定升序（与仓储的 order by 同口径，
    // 内存实现也一致）。
    let mut grouped: BTreeMap<String, (String, String, Vec<Value>)> = BTreeMap::new();
    for row in rows {
        let entry = grouped
            .entry(row.chart_id)
            .or_insert_with(|| (row.symbol, row.timeframe, Vec::new()));
        entry.2.push(row.payload);
    }
    let charts: Vec<Value> = grouped
        .into_iter()
        .map(|(chart_id, (symbol, timeframe, annotations))| {
            json!({
                "chart_id": chart_id,
                "symbol": symbol,
                "timeframe": timeframe,
                "annotations": annotations,
            })
        })
        .collect();

    Ok(Json(json!({
        "workspace_id": workspace.id.to_string(),
        "charts": charts,
    })))
}

#[cfg(test)]
mod tests {
    use axum::extract::{Path, Query, State};
    use roostbot_core::{Env, Settings, WorkspaceId};
    use roostbot_protocol::workspace::{Workspace, WorkspaceAccess, WorkspaceStatus};
    use roostbot_store::ChartAnnotation;
    use serde_json::json;
    use uuid::Uuid;

    use super::*;

    fn test_settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir()
                .join(format!("roostbot-chart-routes-{}", Uuid::now_v7())),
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
            name: "图表测试".to_owned(),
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

    async fn seed_workspace(state: &AppState, owner: &str) -> Workspace {
        let workspace = workspace(owner);
        state
            .stores
            .workspace
            .create(workspace.clone())
            .await
            .expect("建工作区");
        workspace
    }

    async fn seed(
        state: &AppState,
        workspace_id: WorkspaceId,
        chart_id: &str,
        symbol: &str,
        timeframe: &str,
        annotation_id: &str,
    ) {
        state
            .stores
            .chart_annotations
            .upsert(ChartAnnotation {
                annotation_id: Uuid::parse_str(annotation_id).expect("测试 id 是 uuid"),
                workspace_id,
                chart_id: chart_id.to_owned(),
                symbol: symbol.to_owned(),
                timeframe: timeframe.to_owned(),
                payload: json!({
                    "annotation_id": annotation_id,
                    "symbol": symbol,
                    "timeframe": timeframe,
                    "chart_id": chart_id,
                    "type": "price_line",
                    "price": 1.0,
                }),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .expect("落库");
    }

    async fn list(
        state: &AppState,
        user: &str,
        workspace_id: WorkspaceId,
        symbol: Option<&str>,
    ) -> Result<Value, ApiError> {
        let response = list_chart_annotations(
            State(state.clone()),
            Principal {
                user_id: user.to_owned(),
            },
            Path(workspace_id.to_string()),
            Query(ListQuery {
                symbol: symbol.map(str::to_owned),
            }),
        )
        .await?;
        Ok(response.0)
    }

    #[tokio::test]
    async fn list_with_symbol_groups_all_timeframes() {
        let state = state();
        let workspace = seed_workspace(&state, "alice").await;
        let day = Uuid::now_v7().to_string();
        let hour = Uuid::now_v7().to_string();
        seed(&state, workspace.id, "GOOGL:1day", "GOOGL", "1day", &day).await;
        seed(&state, workspace.id, "GOOGL:1hour", "GOOGL", "1hour", &hour).await;
        seed(
            &state,
            workspace.id,
            "NVDA:1day",
            "NVDA",
            "1day",
            &Uuid::now_v7().to_string(),
        )
        .await;

        let body = list(&state, "alice", workspace.id, Some("googl"))
            .await
            .unwrap();
        assert_eq!(body["workspace_id"], workspace.id.to_string());
        let charts = body["charts"].as_array().expect("charts 数组");
        assert_eq!(charts.len(), 2, "只回 GOOGL 的两个 timeframe");
        assert_eq!(charts[0]["chart_id"], "GOOGL:1day");
        assert_eq!(charts[1]["chart_id"], "GOOGL:1hour");
        assert_eq!(charts[0]["symbol"], "GOOGL");
        assert_eq!(charts[0]["annotations"][0]["annotation_id"], day);
    }

    #[tokio::test]
    async fn list_without_symbol_returns_every_chart_sorted() {
        let state = state();
        let workspace = seed_workspace(&state, "alice").await;
        seed(
            &state,
            workspace.id,
            "NVDA:1day",
            "NVDA",
            "1day",
            &Uuid::now_v7().to_string(),
        )
        .await;
        seed(
            &state,
            workspace.id,
            "AAPL:1day",
            "AAPL",
            "1day",
            &Uuid::now_v7().to_string(),
        )
        .await;

        let body = list(&state, "alice", workspace.id, None).await.unwrap();
        let ids: Vec<&str> = body["charts"]
            .as_array()
            .expect("charts 数组")
            .iter()
            .filter_map(|chart| chart["chart_id"].as_str())
            .collect();
        assert_eq!(ids, ["AAPL:1day", "NVDA:1day"]);
    }

    #[tokio::test]
    async fn empty_result_is_an_empty_charts_array() {
        let state = state();
        let workspace = seed_workspace(&state, "alice").await;
        let body = list(&state, "alice", workspace.id, Some("ZZZZ"))
            .await
            .unwrap();
        assert_eq!(body["charts"], json!([]));
    }

    #[tokio::test]
    async fn another_users_workspace_is_404() {
        let state = state();
        let workspace = seed_workspace(&state, "alice").await;
        let err = list(&state, "bob", workspace.id, None)
            .await
            .expect_err("越权");
        assert!(matches!(err, ApiError::NotFound(_)));
    }
}
