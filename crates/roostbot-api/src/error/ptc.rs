//! PTC 控制面回连路由（`POST /api/v1/ptc/call`）的错误映射。
//!
//! **形状与其它模块不同**：这里的调用方不是前端，而是沙箱里的 Python SDK
//! （`roostbot_tools._call_control_plane`），它只读 `ok` / `error.code`。
//! 所以错误体是 `{"ok": false, "error": {"code", "message"}}`，与回环桥
//! （`roostbot_tools::code_exec` 的那条本地 HTTP 通道）逐字节同形——脚本不该
//! 因为"回环还是远端"而看到两种错误。
//!
//! 状态码的含义只有一条：**通道层拒绝**（token / 白名单 / 次数）才占用非 2xx；
//! 工具自己失败（`invalid_args`、`failed`…）是工具结果，回 200 + `ok: false`
//! （与契约 §8「代码错误不是 HTTP 错误」同一取舍）。
//!
//! 见 `docs/contracts/ptc.md` §7 与 `docs/adr/0021-ptc-remote-rpc.md`。

use axum::http::StatusCode;

use roostbot_tools::RpcRejection;

/// 通道层拒绝 → 状态码。**只有这里决定数字**（AGENTS.md 第 5 条）。
#[must_use]
pub const fn rejection_status(rejection: RpcRejection) -> StatusCode {
    match rejection {
        RpcRejection::Unauthorized => StatusCode::UNAUTHORIZED,
        RpcRejection::BadRequest => StatusCode::BAD_REQUEST,
        RpcRejection::NotAuthorized => StatusCode::FORBIDDEN,
        RpcRejection::CallLimit => StatusCode::TOO_MANY_REQUESTS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 契约 §7：通道层拒绝的状态码表。改这里等于改契约。
    #[test]
    fn rejection_statuses_are_the_contract_ones() {
        assert_eq!(
            rejection_status(RpcRejection::Unauthorized),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            rejection_status(RpcRejection::BadRequest),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            rejection_status(RpcRejection::NotAuthorized),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            rejection_status(RpcRejection::CallLimit),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}
