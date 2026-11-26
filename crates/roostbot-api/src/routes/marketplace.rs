//! 市场（批次 12b，1 条）：`GET /api/v1/marketplace`。
//!
//! **读静态清单**，不建表、不打上游：清单路径来自
//! `ROOSTBOT_MARKETPLACE_FILE`（默认进程工作目录下的 `marketplace.json`）。
//!
//! 三种结果，语义严格区分：
//! 1. 文件存在且是合法目录 → 200 + 条目；
//! 2. **文件不存在 → 200 + 空列表**：这是"目录为空"，不是"集成未配置"
//!    （与批次 12a 的 503 `integration_unconfigured` 语义不同：市场是可选数据源，
//!    空目录是合法状态，前端渲染一个空市场即可）；
//! 3. 文件坏了（不是 JSON / 形状不对 / 不是对象数组）→ 500 `marketplace_invalid`。
//!    这种情况**不能**回空列表：那会把"运维贴错文件"伪装成"目录为空"。
//!
//! 接受两种文件形状：裸数组 `[ {…} ]`，或 `{"plugins": [ {…} ]}`——运维手写清单时
//! 不必记住要包一层。

use std::path::Path;

use axum::Json;
use axum::extract::State;
use axum::http::Method;
use axum::routing::get;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::plugin::PluginError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[route(Method::GET, "/api/v1/marketplace", || {
    get(list_marketplace)
})];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 空目录：200 + `plugins: []`（**不是** 503）。
fn empty_catalog() -> Value {
    json!({ "plugins": [], "source": "static" })
}

fn invalid_catalog(reason: impl Into<String>) -> PluginError {
    PluginError::Internal(json!({
        "code": "marketplace_invalid",
        "reason": reason.into(),
        "hint": "市场清单必须是 JSON 数组或 {\"plugins\": [...]}",
    }))
}

/// `GET /api/v1/marketplace`
pub async fn list_marketplace(
    State(state): State<AppState>,
    _principal: Principal,
) -> Result<Json<Value>, PluginError> {
    let path = state.integrations.marketplace_file.clone();
    match tokio::fs::read(&path).await {
        Ok(bytes) => Ok(Json(parse_catalog(&path, &bytes)?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(path = %path.display(), "市场清单不存在：按空目录处理");
            Ok(Json(empty_catalog()))
        }
        Err(err) => {
            tracing::error!(path = %path.display(), error = %err, "市场清单读取失败");
            Err(PluginError::Internal(json!({
                "code": "marketplace_unreadable",
                "reason": err.to_string(),
            })))
        }
    }
}

/// 解析静态清单：形状不对一律 500（这是本实例自己的配置问题，不是客户端的错）。
fn parse_catalog(path: &Path, bytes: &[u8]) -> Result<Value, PluginError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|err| {
        tracing::error!(path = %path.display(), error = %err, "市场清单不是合法 JSON");
        invalid_catalog(format!("不是合法 JSON: {err}"))
    })?;
    let entries = match value {
        Value::Array(entries) => entries,
        Value::Object(mut object) => {
            let Some(Value::Array(entries)) = object.remove("plugins") else {
                tracing::error!(path = %path.display(), "市场清单缺少 plugins 数组");
                return Err(invalid_catalog("对象形状需要 plugins 数组"));
            };
            entries
        }
        _ => {
            tracing::error!(path = %path.display(), "市场清单顶层不是数组/对象");
            return Err(invalid_catalog("顶层必须是数组或对象"));
        }
    };
    if entries.iter().any(|entry| !entry.is_object()) {
        tracing::error!(path = %path.display(), "市场清单里有非对象条目");
        return Err(invalid_catalog("每个条目必须是对象"));
    }
    Ok(json!({ "plugins": entries, "source": "static" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_bare_array_and_wrapped_shape() {
        let path = Path::new("marketplace.json");
        let bare = parse_catalog(path, br#"[{"name":"a","version":"1.0.0"}]"#).expect("裸数组");
        assert_eq!(bare["plugins"].as_array().expect("数组").len(), 1);

        let wrapped = parse_catalog(path, br#"{"plugins":[{"name":"b"}]}"#).expect("包装形状");
        assert_eq!(wrapped["plugins"][0]["name"], "b");
    }

    #[test]
    fn broken_catalogs_are_500_not_empty_lists() {
        let path = Path::new("marketplace.json");
        for raw in [
            &b"{not json"[..],
            &b"\"a string\""[..],
            &b"{\"items\": []}"[..],
            &b"[1, 2]"[..],
        ] {
            let err = parse_catalog(path, raw).expect_err("坏清单");
            assert_eq!(err.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(err.detail_json()["code"], "marketplace_invalid");
        }
    }
}
