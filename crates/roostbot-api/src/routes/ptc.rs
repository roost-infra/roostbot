//! PTC 控制面回连入口：沙箱里的脚本经它调用**本次运行**工具面里的工具。
//!
//! 为什么要有这条路由：远端沙箱（daytona）回不到控制面的 `127.0.0.1`，
//! 只有控制面自己的 HTTP 服务是沙箱够得着的（issue #105）。本地 / 同宿主执行面
//! 仍然走回环桥，两条通道**共用同一份派发**（`roostbot_tools::RpcSession::dispatch`），
//! 所以脚本看到的 `ok` / `error.code` 完全一致。
//!
//! 鉴权是**一次性 token**（按 run 生成、运行结束即注销，见 [`RpcBridge`] 的 `Drop`），
//! 不是用户 Bearer：沙箱里没有用户会话，也不该有。
//!
//! 多实例部署的前提是"同一 run 的回连请求落在发起它的那个进程"——会话捏着不可序列化
//! 的 `ToolSurface` / `ToolCtx`。代价与重估条件见 `docs/adr/0021-ptc-remote-rpc.md`。
//!
//! [`RpcBridge`]: roostbot_tools::RpcBridge

use axum::Json;
use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use roostbot_tools::{
    RPC_BODY_LIMIT, RPC_PATH, RpcDispatch, RpcRejection, RpcRequest, rpc_error, rpc_session,
};
use serde_json::Value;

use crate::auth::bearer_from_headers;
use crate::error::ptc::rejection_status;
use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[route(Method::POST, RPC_PATH, || post(call))];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 控制面回连：校验一次性 token，派发到本次运行的 `ToolSurface`。
///
/// 响应体永远是 `{"ok": ...}`（见 `crate::error::ptc`）；只有**通道层拒绝**
/// 才用非 2xx。控制面的响应不该被任何中间层缓存：带 `Cache-Control: no-store`。
async fn call(headers: HeaderMap, body: Bytes) -> Response {
    if body.len() > RPC_BODY_LIMIT {
        return reject(
            RpcRejection::BadRequest,
            rpc_error(
                "body_too_large",
                &format!("控制面 RPC 请求体超过 {RPC_BODY_LIMIT} 字节"),
            ),
        );
    }
    let Ok(request) = serde_json::from_slice::<RpcRequest>(&body) else {
        return reject(
            RpcRejection::BadRequest,
            rpc_error("bad_request", "请求不是合法 JSON"),
        );
    };

    // token 可以放在 `Authorization: Bearer` 或请求体里（回环桥只有后者）；
    // 两者都给就必须一致，否则按伪造处理。
    let header_token = bearer_from_headers(&headers);
    let token = match (header_token, request.token.is_empty()) {
        (Some(token), true) => token.to_owned(),
        (Some(token), false) if token == request.token => token.to_owned(),
        (Some(_), false) => {
            return reject(
                RpcRejection::Unauthorized,
                rpc_error("unauthorized", "Authorization 头与请求体里的 token 不一致"),
            );
        }
        (None, false) => request.token.clone(),
        (None, true) => {
            return reject(
                RpcRejection::Unauthorized,
                rpc_error("unauthorized", "缺少一次性 token"),
            );
        }
    };

    let Some(session) = rpc_session(&token) else {
        return reject(
            RpcRejection::Unauthorized,
            rpc_error("unauthorized", "token 无效，或这次运行已经结束"),
        );
    };

    respond(session.dispatch(RpcRequest { token, ..request }).await)
}

/// 派发结局 → HTTP 响应（状态码由 `crate::error::ptc` 决定，handler 不拼数字）。
fn respond(dispatch: RpcDispatch) -> Response {
    let status = match dispatch.rejection {
        Some(rejection) => rejection_status(rejection),
        None => StatusCode::OK,
    };
    emit(status, dispatch.body)
}

/// 通道层拒绝。
fn reject(rejection: RpcRejection, body: Value) -> Response {
    emit(rejection_status(rejection), body)
}

fn emit(status: StatusCode, body: Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}
