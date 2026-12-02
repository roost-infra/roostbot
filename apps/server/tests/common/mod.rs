//! 批次 8 契约测试共用的夹具（`mod common;` 引入，不是独立测试目标）。
//!
//! 与既有的 `api_workspaces.rs` / `users.rs` 一样**离网**：`AppState::builder` 注入
//! 内存存储与临时 `data_dir`，文件/记忆真的落盘（记忆的真相是磁盘）。

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::{AppState, router};
use roostbot_core::{Env, Settings};
use roostbot_store::{DiskMemoryStore, MemoryLimits};
use serde_json::{Value, json};
use tower::ServiceExt;

pub const ALICE: &str = "Bearer alice-token";
pub const BOB: &str = "Bearer bob-token";
pub const ALICE_ID: &str = "user-alice-token";
pub const BOB_ID: &str = "user-bob-token";

pub struct Harness {
    pub app: axum::Router,
    pub data_dir: tempfile::TempDir,
    state: AppState,
}

impl Harness {
    /// 路由背后的状态（需要直接断言工具装配时使用）。
    pub fn state(&self) -> &AppState {
        &self.state
    }

    pub fn new() -> Self {
        Self::with_limits(MemoryLimits::default())
    }

    /// 小容量夹具：避免测试真的写 8 MiB。
    pub fn with_limits(limits: MemoryLimits) -> Self {
        Self::build(limits, None, None, None)
    }

    /// 注入假 GitHub 连接器（coding 契约测试离网跑成功路径）。
    pub fn with_github_api(api: Arc<dyn roostbot_coding::GitHubApi>) -> Self {
        Self::build(MemoryLimits::default(), Some(api), None, None)
    }

    /// 注入假 GitHub 连接器 + GitHub App 授权（app 安装入口离网测试）。
    pub fn with_github_app(
        api: Arc<dyn roostbot_coding::GitHubApi>,
        app: Arc<roostbot_coding::GitHubAppAuth>,
    ) -> Self {
        Self::build(MemoryLimits::default(), Some(api), Some(app), None)
    }

    /// 同时注入假 GitHub 与 git 上游基地址（写闭环：clone / push 指向本地裸仓库）。
    pub fn with_github_git(
        api: Arc<dyn roostbot_coding::GitHubApi>,
        git_base: impl Into<String>,
    ) -> Self {
        Self::build(
            MemoryLimits::default(),
            Some(api),
            None,
            Some(git_base.into()),
        )
    }

    fn build(
        limits: MemoryLimits,
        github_api: Option<Arc<dyn roostbot_coding::GitHubApi>>,
        app_auth: Option<Arc<roostbot_coding::GitHubAppAuth>>,
        git_base: Option<String>,
    ) -> Self {
        let data_dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            data_dir: data_dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        };
        let memory = Arc::new(DiskMemoryStore::new(data_dir.path()).with_limits(limits));
        let mut builder = AppState::builder(settings, None)
            .with_memory_store(memory)
            // 制品快照走内存实现：契约测试不该往仓库里写 `data/artifacts`
            // （批次 1b 的"从工作区路径发布"会真的 append 一个版本）。
            .with_artifact_blobs(Arc::new(roostbot_api::artifacts::FakeBlobs::new()));
        if let Some(api) = github_api {
            builder = builder.with_github_api(api);
        }
        if let Some(app) = app_auth {
            builder = builder.with_github_app(app);
        } else {
            // 未注入 App 的夹具显式关闭：否则开发机配了有效 App id/私钥时，
            // `app_mode_without_deployment_config_is_503` 会走上真实 HTTP 传输。
            builder = builder.without_github_app();
        }
        if let Some(git_base) = git_base {
            builder = builder.with_github_git_base(git_base);
        }
        let state = builder.build();
        Self {
            app: router(state.clone()),
            data_dir,
            state,
        }
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.data_dir.path().join(relative)
    }

    /// 发请求并读回原始字节（下载接口不是 JSON）。
    pub async fn raw(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Vec<u8>>,
        content_type: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, token);
        if let Some(content_type) = content_type {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }
        let body = body.map_or_else(Body::empty, Body::from);
        let response: Response = self
            .app
            .clone()
            .oneshot(builder.body(body).expect("构造请求"))
            .await
            .expect("路由不应 panic");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes()
            .to_vec();
        (status, headers, bytes)
    }

    pub async fn send(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let raw_body = body.map(|json| json.to_string().into_bytes());
        let content_type = raw_body.as_ref().map(|_| "application/json");
        let (status, headers, bytes) = self.raw(method, uri, token, raw_body, content_type).await;
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|err| {
                panic!(
                    "响应体必须是 JSON: {err}；body={}",
                    String::from_utf8_lossy(&bytes)
                )
            })
        };
        (status, headers, json)
    }

    pub async fn create_workspace(&self, token: &str, name: &str, access: Option<&str>) -> Value {
        let mut body = json!({ "name": name });
        if let Some(access) = access {
            body["access"] = json!(access);
        }
        let (status, _, workspace) = self
            .send("POST", "/api/v1/workspaces", token, Some(body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "建工作区失败: {workspace}");
        workspace
    }

    pub async fn write_file(
        &self,
        token: &str,
        workspace_id: &str,
        path: &str,
        content: &str,
    ) -> (StatusCode, Value) {
        let (status, _, body) = self
            .send(
                "PUT",
                &format!("/api/v1/workspaces/{workspace_id}/files/write"),
                token,
                Some(json!({ "path": path, "content": content })),
            )
            .await;
        (status, body)
    }

    pub async fn read_file(
        &self,
        token: &str,
        workspace_id: &str,
        path: &str,
    ) -> (StatusCode, Value) {
        let (status, _, body) = self
            .send(
                "GET",
                &format!(
                    "/api/v1/workspaces/{workspace_id}/files/read?path={}",
                    urlencode(path)
                ),
                token,
                None,
            )
            .await;
        (status, body)
    }

    pub async fn list_files(
        &self,
        token: &str,
        workspace_id: &str,
        path: &str,
        depth: u32,
    ) -> (StatusCode, Value) {
        let (status, _, body) = self
            .send(
                "GET",
                &format!(
                    "/api/v1/workspaces/{workspace_id}/files?path={}&depth={depth}",
                    urlencode(path)
                ),
                token,
                None,
            )
            .await;
        (status, body)
    }

    /// `GET /workspaces/home`（knowledge / skills 挂载点都挂在 home 上）。
    pub async fn home_workspace(&self, token: &str) -> Value {
        let (status, _, workspace) = self
            .send("GET", "/api/v1/workspaces/home", token, None)
            .await;
        assert_eq!(status, StatusCode::OK, "取 home 工作区失败: {workspace}");
        workspace
    }
}

pub fn id_of(workspace: &Value) -> String {
    workspace["id"]
        .as_str()
        .expect("workspace 必须带 id")
        .to_owned()
}

pub fn code_of(body: &Value) -> &str {
    body["detail"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("错误体 detail 必须是对象: {body}"))
}

/// 只编码查询参数里会出问题的字符（空格 / `#` / `&` / `?` / `/` 不编码也行，
/// 但 `knowledge/` 这类路径带 `/`，编码后语义不变）。
pub fn urlencode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(char::from(byte));
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// 解析 `entries` 里的路径集合（列表接口形状统一）。
pub fn entry_paths(body: &Value) -> Vec<String> {
    body["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("缺少 entries: {body}"))
        .iter()
        .map(|entry| {
            entry["path"]
                .as_str()
                .expect("entry.path 是字符串")
                .to_owned()
        })
        .collect()
}
