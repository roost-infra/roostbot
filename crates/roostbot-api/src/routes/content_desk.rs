//! 内容台（批次 12b，2 条）：`GET /api/v1/content-desk/state`、
//! `POST /api/v1/content-desk/ops`。
//!
//! v1 只落地**状态**：`content_desk_state` 每用户一行，`GET` 是
//! **读或建**（单行 upsert，幂等——重复读不改 `updated_at`）。
//!
//! `POST /ops` 收命令列表 `{op: "generate"|"rewrite"|"publish", payload}`，
//! 但 v1 **没有生成/改写/发布流水线**（需要模型与发布通道），
//! 所以对任何命令都诚实回 **400 `unsupported_op`**：
//! 不排队、不伪造进度、不假装成功——那会让前端拿一个永远不完成的"任务"。
//! 等流水线落地时只换 [`dispatch`] 一处，响应形状不需要改。

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::Method;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::plugin::PluginError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/content-desk/state", || {
        get(read_state)
    }),
    route(Method::POST, "/api/v1/content-desk/ops", || post(run_ops)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 契约里承认的命令名。**承认 ≠ 已实现**：见 [`run_ops`]。
pub const KNOWN_OPS: &[&str] = &["generate", "rewrite", "publish"];

#[derive(Debug, Default, Deserialize)]
pub struct OpBody {
    #[serde(default)]
    pub op: Option<String>,
    #[serde(default)]
    pub payload: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OpsBody {
    /// `[{op, payload}, …]`
    Array(Vec<OpBody>),
    /// `{"ops": [{op, payload}, …]}`
    Wrapped { ops: Vec<OpBody> },
}

impl OpsBody {
    fn into_ops(self) -> Vec<OpBody> {
        match self {
            Self::Array(ops) | Self::Wrapped { ops } => ops,
        }
    }
}

fn invalid_ops(reason: impl Into<String>) -> PluginError {
    PluginError::BadRequest(json!({
        "code": "invalid_ops",
        "field": "ops",
        "reason": reason.into(),
        "hint": "命令列表形如 [{\"op\":\"generate\",\"payload\":{…}}]",
    }))
}

/// `GET /api/v1/content-desk/state`
///
/// 读或建：第一次读会建一行空状态（`{}`），之后重复读返回同一行
/// （`created_at` / `updated_at` 都不动），所以幂等。
pub async fn read_state(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, PluginError> {
    let desk = state
        .stores
        .plugins
        .content_desk_state(&principal.user_id)
        .await?;
    Ok(Json(json!({
        "state": desk.payload,
        "created_at": desk.created_at,
        "updated_at": desk.updated_at,
    })))
}

/// `POST /api/v1/content-desk/ops`
///
/// v1 对所有命令回 400 `unsupported_op`（见模块文档）。请求体形状仍然严格校验：
/// 畸形请求拿 `invalid_ops`，能看懂但做不到的拿 `unsupported_op`。
pub async fn run_ops(
    State(_state): State<AppState>,
    _principal: Principal,
    body: Bytes,
) -> Result<Json<Value>, PluginError> {
    let parsed: OpsBody = serde_json::from_slice(&body)
        .map_err(|err| invalid_ops(format!("不是合法 JSON: {err}")))?;
    let ops = parsed.into_ops();
    let Some(first) = ops.first() else {
        return Err(invalid_ops("命令列表不能为空"));
    };
    let Some(op) = first
        .op
        .as_deref()
        .map(str::trim)
        .filter(|op| !op.is_empty())
    else {
        return Err(invalid_ops("每条命令必须有非空 op"));
    };
    Err(dispatch(op))
}

/// 命令分发。v1 只有"做不到"这一条分支，但保留函数边界：
/// 流水线落地时在这里接上，路由与错误形状都不用改。
fn dispatch(op: &str) -> PluginError {
    PluginError::BadRequest(json!({
        "code": "unsupported_op",
        "op": op,
        "known_ops": KNOWN_OPS,
        "implemented_ops": [],
        "hint": "内容台的生成/改写/发布流水线在 v1 未实现；state 接口仍可用",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_envelope_shapes_are_accepted() {
        let array: OpsBody = serde_json::from_str(r#"[{"op":"generate"}]"#).expect("裸数组");
        assert_eq!(array.into_ops().len(), 1);
        let wrapped: OpsBody =
            serde_json::from_str(r#"{"ops":[{"op":"publish","payload":{}}]}"#).expect("包装");
        assert_eq!(wrapped.into_ops().len(), 1);
    }

    #[test]
    fn any_op_reports_itself_as_unsupported() {
        for (op, known) in [("generate", true), ("publish", true), ("translate", false)] {
            let detail = dispatch(op).detail_json();
            assert_eq!(detail["code"], "unsupported_op");
            assert_eq!(detail["op"], op);
            assert_eq!(detail["implemented_ops"], json!([]));
            // 已知命令与不认识的名字都回同一个码；`known_ops` 让前端能区分。
            assert_eq!(
                detail["known_ops"].as_array().expect("数组").len(),
                KNOWN_OPS.len()
            );
            if known {
                assert!(KNOWN_OPS.contains(&op));
            }
        }
    }
}
