//! PTC 控制面回连的 HTTP 契约（issue #105）：`POST /api/v1/ptc/call`。
//!
//! 调用方是沙箱里的 Python SDK（`roostbot_tools._call_control_plane`），不是前端：
//! 它只看 `ok` 与 `error.code`，状态码只用来区分"通道层拒绝"。断言形状
//! （状态码 + 响应体 + `Cache-Control`）见 `docs/contracts/ptc.md` §7。
//!
//! 全部离网：注册一个假工具面，进程内派发。

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_agent::tool::{
    Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec, ToolSurface,
};
use roostbot_api::AppState;
use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId};
use roostbot_tools::{MAX_RPC_CALLS, RpcRequest, register_rpc_session, unregister_rpc_session};
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN_HEADER: &str = "authorization";

fn settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "warn".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::env::temp_dir().join("roostbot-test-data-ptc-rpc"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

fn app() -> axum::Router {
    roostbot_api::router(AppState::new(settings(), None))
}

/// 回显 `args` 的工具（派发成功的证据）。
#[derive(Debug)]
struct EchoTool {
    name: &'static str,
}

#[async_trait]
impl Tool for EchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<Value>(self.name, "回显参数（契约测试）")
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(json!({ "echo": args }).to_string()))
    }
}

fn ctx() -> ToolCtx {
    ToolCtx {
        thread_id: ThreadId::now(),
        run_id: RunId::now(),
        call_id: "call-1".to_owned(),
        turn_id: Some(TurnId::now()),
        preapproved: false,
    }
}

/// 注册一次"运行中的会话"，返回它的 token。
fn session_with(names: &[&'static str]) -> (Arc<roostbot_tools::RpcSession>, String) {
    let registry = ToolRegistry::new();
    for name in names {
        registry.register(Arc::new(EchoTool { name }));
    }
    let session = register_rpc_session(registry.surface(), ctx(), None);
    let token = session.token().to_owned();
    (session, token)
}

async fn post(body: &Value, bearer: Option<&str>) -> Response {
    let payload = serde_json::to_vec(body).expect("请求体是 JSON");
    let mut request = Request::builder()
        .method("POST")
        .uri(roostbot_tools::RPC_PATH)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = bearer {
        request = request.header(TOKEN_HEADER, format!("Bearer {token}"));
    }
    app()
        .oneshot(request.body(Body::from(payload)).expect("请求构造"))
        .await
        .expect("路由不 panic")
}

async fn json_body(response: Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("响应体")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("响应体是 JSON")
}

fn header_of(response: &Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// 验收 1：一次性 token → 派发到本次 surface 里的工具，结果是工具的输出。
#[tokio::test]
async fn dispatches_a_surface_tool_with_the_one_time_token() {
    let (session, token) = session_with(&["search_filings"]);
    let response = post(
        &json!({ "token": token, "tool": "search_filings", "args": { "query": "AAPL" } }),
        Some(&token),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    // 控制面的响应不被任何中间层缓存。
    assert_eq!(
        header_of(&response, "cache-control").as_deref(),
        Some("no-store")
    );
    let body = json_body(response).await;
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["result"]["echo"]["query"], "AAPL");
    assert_eq!(session.calls(), 1);
    unregister_rpc_session(&token);
}

/// token 只放在请求体里也能用（回环桥就是这个形状）。
#[tokio::test]
async fn accepts_the_token_in_the_body_only() {
    let (_session, token) = session_with(&["read_file"]);
    let response = post(
        &json!({ "token": token, "tool": "read_file", "args": {} }),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["ok"], true);
    unregister_rpc_session(&token);
}

/// 验收 2：未授权 token → 401 + `error.code = unauthorized`。
#[tokio::test]
async fn rejects_unknown_tokens() {
    let response = post(
        &json!({ "token": "not-a-real-token", "tool": "read_file", "args": {} }),
        Some("not-a-real-token"),
    )
    .await;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        header_of(&response, "cache-control").as_deref(),
        Some("no-store")
    );
    let body = json_body(response).await;
    assert_eq!(body["ok"], false, "{body}");
    assert_eq!(body["error"]["code"], "unauthorized");
}

/// 头与体里的 token 不一致 = 伪造，按未授权处理。
#[tokio::test]
async fn rejects_a_header_body_token_mismatch() {
    let (_session, token) = session_with(&["read_file"]);
    let response = post(
        &json!({ "token": "other-token", "tool": "read_file", "args": {} }),
        Some(&token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(response).await["error"]["code"], "unauthorized");
    unregister_rpc_session(&token);
}

/// 验收 2：surface 外的工具 → 403 `tool_not_in_surface`。
#[tokio::test]
async fn rejects_tools_outside_the_surface() {
    let (_session, token) = session_with(&["read_file"]);
    let response = post(
        &json!({ "token": token, "tool": "run_command", "args": {} }),
        Some(&token),
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = json_body(response).await;
    assert_eq!(body["error"]["code"], "tool_not_in_surface", "{body}");
    unregister_rpc_session(&token);
}

/// 验收 2：`execute_code` 递归 → 403（而不是把控制面套进一层新脚本）。
#[tokio::test]
async fn rejects_execute_code_recursion() {
    let (_session, token) = session_with(&[roostbot_tools::EXECUTE_CODE_TOOL]);
    let response = post(
        &json!({ "token": token, "tool": roostbot_tools::EXECUTE_CODE_TOOL, "args": {} }),
        Some(&token),
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(response).await["error"]["code"],
        "recursive_execute_code"
    );
    unregister_rpc_session(&token);
}

/// 请求体不是合法 JSON → 400，形状仍是 `{ok:false,error}`（不是 `{detail}`）。
#[tokio::test]
async fn rejects_malformed_bodies() {
    let response = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(roostbot_tools::RPC_PATH)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{ not json"))
                .expect("请求构造"),
        )
        .await
        .expect("路由不 panic");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["ok"], false, "{body}");
    assert_eq!(body["error"]["code"], "bad_request");
}

/// 验收 2：每次运行的控制面调用次数上限（1000 次之后 429）。
#[tokio::test]
async fn enforces_the_per_run_call_limit() {
    let (session, token) = session_with(&["read_file"]);
    let request = || RpcRequest {
        token: token.clone(),
        tool: "read_file".to_owned(),
        args: json!({}),
    };
    for _ in 0..MAX_RPC_CALLS {
        assert!(session.dispatch(request()).await.rejection.is_none());
    }

    let response = post(
        &json!({ "token": token, "tool": "read_file", "args": {} }),
        Some(&token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json_body(response).await["error"]["code"], "rpc_call_limit");
    unregister_rpc_session(&token);
}

/// 运行结束后（会话注销）token 立刻失效：脚本不能再回连。
#[tokio::test]
async fn the_token_dies_with_the_run() {
    let (session, token) = session_with(&["read_file"]);
    assert!(roostbot_tools::rpc_session(&token).is_some());

    unregister_rpc_session(&token);

    assert!(
        roostbot_tools::rpc_session(&token).is_none(),
        "注销必须真的摘掉会话"
    );
    drop(session);

    let response = post(
        &json!({ "token": token, "tool": "read_file", "args": {} }),
        Some(&token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
