//! 内置 Bot 市场（4 条）：`/api/v1/market/*`。
//!
//! 与 `market-data` / `marketplace` 完全分开：
//! - 目录是**编进二进制**的（`assets/bot-market/catalog.json`，71 个模板），
//!   **不再依赖 `ROOSTBOT_MARKET_BASE_URL`**，也不会在未配置上游时 503；
//! - `marketplace`（插件市场）的 `/api/v1/marketplace` 仍在
//!   [`crate::routes::marketplace`]，这里不碰；
//! - 四条路由的语义以 `apps/web/src/pages/Store/api.ts` 为准：
//!   - `GET /api/v1/market/bots?q=&category=` → `{bots, categories}`；
//!   - `GET /api/v1/market/bots/{slug}` → 详情（persona / tools / skills / installs）；
//!   - `POST /api/v1/market/bots/{slug}/install` → 201（复制成新 bot + journal）；
//!   - `GET /api/v1/market/me/installs` → 当前用户的安装历史（最近在前）。
//!
//! `installs` 只含**当前用户**的位置：归属过滤在存储层（journal 的 `user_id`），
//! 详情页不会泄露别人的工作区。已软删的 bot 不出现（journal 仍在，但列表过滤）。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::routing::{get, post};
use roostbot_core::WorkspaceId;
use roostbot_store::BotMarketInstall;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::auth::Principal;
use crate::bot_market::{
    self, Catalog, MarketBotDetail, MarketBotList, MarketInstallLocation, MarketInstallRecord,
    MarketInstallResult, MarketInstalls,
};
use crate::error::bot::BotError;
use crate::error::bot_market::BotMarketError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/market/bots", || get(list_bots)),
    route(Method::GET, "/api/v1/market/bots/{slug}", || get(get_bot)),
    route(Method::POST, "/api/v1/market/bots/{slug}/install", || {
        post(install_bot)
    }),
    route(Method::GET, "/api/v1/market/me/installs", || {
        get(my_installs)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    /// 匹配 name / summary / tags（大小写不敏感）。
    #[serde(default)]
    pub q: Option<String>,
    /// 精确匹配分类 id。
    #[serde(default)]
    pub category: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct InstallBody {
    /// 前端传字符串；这里自己解析，才能回契约里的 400 形状而不是 axum 的 422。
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

fn catalog() -> Result<&'static Catalog, BotMarketError> {
    Catalog::shared().map_err(BotMarketError::catalog)
}

/// 当前用户对这个模板的安装位置，只保留还活着的 bot（软删 = 不展示）。
async fn live_installs(
    state: &AppState,
    user_id: &str,
    slug: &str,
) -> Result<Vec<BotMarketInstall>, BotMarketError> {
    let rows = state
        .stores
        .bot_market
        .installs_for_slug(user_id, slug)
        .await?;
    let mut live = Vec::with_capacity(rows.len());
    for row in rows {
        // bot 是软删：journal 行还在，列表按 dsalpha 的 JOIN 语义过滤掉。
        if state
            .stores
            .bots
            .get_bot(row.bot_id)
            .await
            .map_err(BotError::from)?
            .is_none()
        {
            continue;
        }
        live.push(row);
    }
    Ok(live)
}

async fn workspace_name(state: &AppState, workspace_id: Uuid) -> Result<String, BotMarketError> {
    Ok(state
        .stores
        .workspace
        .get(WorkspaceId::from_uuid(workspace_id))
        .await?
        .map_or_else(String::new, |workspace| workspace.name))
}

/// `GET /api/v1/market/bots?q=&category=`
async fn list_bots(
    State(state): State<AppState>,
    principal: Principal,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Json<MarketBotList>, BotMarketError> {
    let catalog = catalog()?;
    let installed = state
        .stores
        .bot_market
        .installed_slugs(&principal.user_id)
        .await?;
    let locale = bot_market::resolve_locale(
        headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|value| value.to_str().ok()),
    );
    Ok(Json(MarketBotList {
        bots: catalog.list(
            query.q.as_deref().unwrap_or_default(),
            query.category.as_deref(),
            &installed,
        ),
        categories: catalog.categories(locale),
    }))
}

/// `GET /api/v1/market/bots/{slug}`
async fn get_bot(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(slug): AxumPath<String>,
) -> Result<Json<MarketBotDetail>, BotMarketError> {
    let catalog = catalog()?;
    if catalog.find(&slug).is_none() {
        return Err(BotMarketError::TemplateNotFound);
    }
    let mut installs = Vec::new();
    for row in live_installs(&state, &principal.user_id, &slug).await? {
        installs.push(MarketInstallLocation {
            workspace_id: row.workspace_id,
            workspace_name: workspace_name(&state, row.workspace_id).await?,
            bot_id: row.bot_id,
        });
    }
    catalog
        .detail(&slug, installs)
        .map(Json)
        .ok_or(BotMarketError::TemplateNotFound)
}

/// `POST /api/v1/market/bots/{slug}/install`
async fn install_bot(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(slug): AxumPath<String>,
    Json(body): Json<InstallBody>,
) -> Result<(StatusCode, Json<MarketInstallResult>), BotMarketError> {
    let raw = body
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            BotMarketError::InvalidRequest(json!({
                "code": "invalid_workspace_id",
                "message": "workspace_id 必须是 UUID。",
            }))
        })?;
    let workspace_id = Uuid::parse_str(raw).map_err(|_| {
        BotMarketError::InvalidRequest(json!({
            "code": "invalid_workspace_id",
            "message": "workspace_id 必须是 UUID。",
            "value": raw,
        }))
    })?;
    let result = bot_market::install(
        &state,
        &principal.user_id,
        workspace_id,
        &slug,
        body.name.as_deref(),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(result)))
}

/// `GET /api/v1/market/me/installs`
async fn my_installs(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<MarketInstalls>, BotMarketError> {
    let catalog = catalog()?;
    let rows = state.stores.bot_market.list(&principal.user_id).await?;
    let mut installs = Vec::with_capacity(rows.len());
    for row in rows {
        // 与详情一致：已软删的 bot 不再出现在安装历史里。
        if state
            .stores
            .bots
            .get_bot(row.bot_id)
            .await
            .map_err(BotError::from)?
            .is_none()
        {
            continue;
        }
        let name = catalog
            .find(&row.slug)
            .map_or_else(|| row.slug.clone(), |bot| bot.name.clone());
        installs.push(MarketInstallRecord {
            install_id: row.id,
            slug: row.slug,
            name,
            version: row.version,
            workspace_id: row.workspace_id,
            workspace_name: workspace_name(&state, row.workspace_id).await?,
            bot_id: row.bot_id,
            created_at: row.created_at,
        });
    }
    Ok(Json(MarketInstalls { installs }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings};
    use roostbot_protocol::Workspace;
    use roostbot_protocol::workspace::{WorkspaceAccess, WorkspaceStatus};
    use roostbot_store::{ApprovalMode, BotStatus, NewBot};
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    const TOKEN: &str = "Bearer alice";
    const USER: &str = "user-alice";

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            data_dir: std::env::temp_dir()
                .join(format!("roostbot-market-route-{}", Uuid::now_v7())),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            integrations: roostbot_core::IntegrationSettings::default(),
        }
    }

    fn state() -> AppState {
        AppState::builder(settings(), None)
            .with_catalog(Arc::new(crate::catalog::ModelCatalog::dev_echo()))
            .build()
    }

    async fn workspace(state: &AppState, owner: &str, name: &str) -> Workspace {
        state
            .stores
            .workspace
            .create(Workspace {
                id: WorkspaceId::now(),
                owner_id: owner.to_owned(),
                name: name.to_owned(),
                description: None,
                access: WorkspaceAccess::WorkspaceWrite,
                status: WorkspaceStatus::Ready,
                computer_id: None,
                root_path: String::new(),
                dir_name: format!("ws-{}", Uuid::now_v7()),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .expect("建工作区")
    }

    async fn seed_bot(state: &AppState, owner: &str, workspace: Uuid, name: &str) {
        state
            .stores
            .bots
            .create_bot(NewBot {
                id: Uuid::now_v7(),
                user_id: owner.to_owned(),
                workspace_id: Some(workspace),
                name: name.to_owned(),
                role: roostbot_store::ROLE_ANALYST.to_owned(),
                runtime: "harness".to_owned(),
                persona: String::new(),
                avatar: json!({}),
                provider: None,
                model: None,
                skills: Vec::new(),
                tools_allow: Vec::new(),
                tools_deny: Vec::new(),
                approval: ApprovalMode::Ask,
                memory_scopes: Vec::new(),
                status: BotStatus::Active,
                primary_thread_id: None,
                created_by: owner.to_owned(),
            })
            .await
            .expect("建 bot");
    }

    async fn call(
        app: Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let body = body.map(|value| value.to_string().into_bytes());
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, TOKEN);
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let response = app
            .oneshot(
                request
                    .body(body.map_or_else(Body::empty, Body::from))
                    .expect("请求"),
            )
            .await
            .expect("响应");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn list_route_returns_cards_and_categories() {
        let app = crate::router::router(state());
        let (status, body) = call(app, "GET", "/api/v1/market/bots?q=财报", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let bots = body["bots"].as_array().expect("bots 数组");
        assert!(!bots.is_empty());
        assert!(bots.iter().all(|bot| bot.get("persona").is_none()));
        assert_eq!(body["categories"].as_array().expect("categories").len(), 6);
        assert!(body["categories"][0].get("id").is_some());
        assert!(body["categories"][0].get("label").is_some());
    }

    #[tokio::test]
    async fn detail_route_exposes_persona_and_only_my_installs() {
        let state = state();
        let mine = workspace(&state, USER, "我的研究").await;
        let theirs = workspace(&state, "user-bob", "别人的").await;
        bot_market::install(&state, USER, mine.id.as_uuid(), "a-share-researcher", None)
            .await
            .expect("alice 安装");
        bot_market::install(
            &state,
            "user-bob",
            theirs.id.as_uuid(),
            "a-share-researcher",
            None,
        )
        .await
        .expect("bob 安装");

        let app = crate::router::router(state);
        let (status, body) = call(
            app.clone(),
            "GET",
            "/api/v1/market/bots/a-share-researcher",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body["persona"].as_str().expect("persona").is_empty());
        assert!(!body["tools"].as_array().expect("tools").is_empty());
        assert!(body["skills"].as_array().is_some());
        let installs = body["installs"].as_array().expect("installs");
        assert_eq!(installs.len(), 1, "只应看到自己的安装: {body}");
        assert_eq!(installs[0]["workspace_id"], mine.id.as_uuid().to_string());
        assert_eq!(installs[0]["workspace_name"], "我的研究");
        assert!(installs[0].get("bot_id").is_some());

        let (status, body) = call(app, "GET", "/api/v1/market/bots/no-such-bot", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["detail"]["code"], "market_bot_not_found");
    }

    #[tokio::test]
    async fn install_route_creates_a_bot_and_records_the_install() {
        let state = state();
        let ws = workspace(&state, USER, "研究").await;
        let app = crate::router::router(state.clone());
        let (status, body) = call(
            app.clone(),
            "POST",
            "/api/v1/market/bots/a-share-researcher/install",
            Some(json!({ "workspace_id": ws.id.as_uuid(), "name": "我的研究员" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body["install_id"].is_string());
        assert_eq!(body["bot"]["name"], "我的研究员");
        assert_eq!(body["bot"]["workspace_id"], ws.id.as_uuid().to_string());

        let bot_id =
            Uuid::parse_str(body["bot"]["bot_id"].as_str().expect("bot_id")).expect("uuid");
        let bot = state
            .stores
            .bots
            .get_bot(bot_id)
            .await
            .expect("读 bot")
            .expect("bot");
        assert_eq!(bot.role, "analyst");
        assert!(!bot.persona.is_empty());

        let (status, body) = call(app, "GET", "/api/v1/market/me/installs", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["installs"].as_array().expect("installs").len(), 1);
        assert_eq!(body["installs"][0]["name"], "A股研究员");
        assert_eq!(body["installs"][0]["workspace_name"], "研究");
    }

    #[tokio::test]
    async fn me_installs_is_empty_then_newest_first() {
        let state = state();
        let first_ws = workspace(&state, USER, "第一间").await;
        let second_ws = workspace(&state, USER, "第二间").await;
        let app = crate::router::router(state);

        let (status, body) = call(app.clone(), "GET", "/api/v1/market/me/installs", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["installs"], json!([]));

        for (ws, slug) in [
            (&first_ws, "a-share-researcher"),
            (&second_ws, "earnings-analyst"),
        ] {
            let (status, body) = call(
                app.clone(),
                "POST",
                &format!("/api/v1/market/bots/{slug}/install"),
                Some(json!({ "workspace_id": ws.id.as_uuid() })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }

        let (status, body) = call(app, "GET", "/api/v1/market/me/installs", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let installs = body["installs"].as_array().expect("installs");
        assert_eq!(installs.len(), 2);
        assert_eq!(
            installs[0]["slug"], "earnings-analyst",
            "最近的在前: {body}"
        );
        assert_eq!(installs[0]["workspace_name"], "第二间");
        assert_eq!(installs[1]["slug"], "a-share-researcher");
    }

    #[tokio::test]
    async fn install_route_refuses_home_and_foreign_workspaces() {
        let state = state();
        let home = workspace(&state, USER, "home").await;
        let foreign = workspace(&state, "user-bob", "别人的").await;
        let app = crate::router::router(state);

        let (status, body) = call(
            app.clone(),
            "POST",
            "/api/v1/market/bots/a-share-researcher/install",
            Some(json!({ "workspace_id": home.id.as_uuid() })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["detail"]["code"], "market_home_workspace");

        let (status, body) = call(
            app.clone(),
            "POST",
            "/api/v1/market/bots/a-share-researcher/install",
            Some(json!({ "workspace_id": foreign.id.as_uuid() })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["detail"]["code"], "workspace_not_found");

        let (status, body) = call(
            app,
            "POST",
            "/api/v1/market/bots/a-share-researcher/install",
            Some(json!({ "workspace_id": "not-a-uuid" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["detail"]["code"], "invalid_workspace_id");
    }

    #[tokio::test]
    async fn full_workspace_route_is_409() {
        let state = state();
        let ws = workspace(&state, USER, "满的").await;
        for index in 0..bot_market::MAX_WORKSPACE_BOTS {
            seed_bot(&state, USER, ws.id.as_uuid(), &format!("bot-{index}")).await;
        }
        let app = crate::router::router(state);
        let (status, body) = call(
            app,
            "POST",
            "/api/v1/market/bots/a-share-researcher/install",
            Some(json!({ "workspace_id": ws.id.as_uuid() })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["detail"]["code"], "market_workspace_full");
    }
}
