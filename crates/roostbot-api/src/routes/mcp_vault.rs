//! MCP vault 密钥（批次 5a）。
//!
//! 三条不可退让的规则：
//! 1. **只写不读**：没有任何端点回显明文，`GET` 只返回名字 + 指纹；
//! 2. **明文不落库**：写入立即经 [`crate::secrets::SecretBox::seal`]，落库的是密文 + 指纹；
//! 3. **明文不进日志/Debug**：本模块不 `tracing::` 请求体，响应体类型
//!    [`McpVaultSecret`] 本来就没有密文字段。
//!
//! `workspace_id` 的交代：契约里的路径没有工作区段（`/mcp/vault/secrets`），但
//! `mcp_vault_secrets` 的主键是 `(workspace_id, name)`，值必须归属一个工作区。
//! 5a 先要求 `?workspace_id=`，交给工作区上下文（批次 1 的 header/路由）落地后再简化。
//! 缺少时回 400 `workspace_id_required`，不猜默认工作区——猜错等于把密钥写进别人的边界。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use roostbot_core::WorkspaceId;
use roostbot_store::McpVaultSecret;
use serde::Deserialize;
use serde_json::json;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::error::mcp::McpError;
use crate::routes::mcp::parse_workspace;
use crate::state::AppState;
use axum::http::Method;
use axum::routing::{delete, get, post, put};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/mcp/vault/secrets", || {
        get(list_secrets)
    }),
    route(Method::POST, "/api/v1/mcp/vault/secrets", || {
        post(create_secret)
    }),
    route(Method::PUT, "/api/v1/mcp/vault/secrets/{name}", || {
        put(update_secret)
    }),
    route(Method::DELETE, "/api/v1/mcp/vault/secrets/{name}", || {
        delete(delete_secret)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// secret 名：环境变量风格，允许大写（与 server 名的小写规则不同）。
pub const SECRET_NAME_PATTERN: &str = "^[A-Za-z_][A-Za-z0-9_.-]{0,63}$";

#[derive(Debug, Deserialize)]
pub struct VaultQuery {
    #[serde(default)]
    pub workspace_id: Option<String>,
}

#[derive(Deserialize)]
pub struct SecretBody {
    #[serde(default)]
    pub name: Option<String>,
    /// 明文只在本次请求里存在；`secret` 是兼容别名。
    #[serde(default, alias = "secret")]
    pub value: Option<String>,
}

/// **手写 `Debug`**：请求体里有明文，derive 出来的 `Debug` 等于给日志埋雷。
impl std::fmt::Debug for SecretBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretBody")
            .field("name", &self.name)
            .field(
                "value",
                &self.value.as_ref().map_or("<absent>", |_| "<redacted>"),
            )
            .finish()
    }
}

fn workspace_from(query: &VaultQuery) -> Result<WorkspaceId, McpError> {
    let Some(raw) = query.workspace_id.as_deref() else {
        return Err(McpError::bad_request(json!({
            "code": "workspace_id_required",
            "hint": "vault 按工作区隔离，请带 ?workspace_id=",
        })));
    };
    parse_workspace(raw)
}

fn valid_secret_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

fn invalid_secret_name(name: &str) -> McpError {
    McpError::bad_request(json!({
        "code": "invalid_secret_name",
        "name": name,
        "pattern": SECRET_NAME_PATTERN,
    }))
}

fn required_value(body: &SecretBody) -> Result<&str, McpError> {
    body.value
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            McpError::bad_request(json!({
                "code": "value_required",
                "message": "value 不能为空",
            }))
        })
}

fn secret_location(workspace_id: WorkspaceId, name: &str) -> String {
    format!("/api/v1/mcp/vault/secrets/{name}?workspace_id={workspace_id}")
}

/// `GET /api/v1/mcp/vault/secrets?workspace_id=…`
///
/// 只返回 `{workspace_id, name, fingerprint, created_at}`；**没有 ciphertext / value 字段**。
pub async fn list_secrets(
    State(state): State<AppState>,
    _principal: Principal,
    Query(query): Query<VaultQuery>,
) -> Result<Json<Vec<McpVaultSecret>>, McpError> {
    let workspace_id = workspace_from(&query)?;
    let secrets = state.stores.mcp.list_secrets(workspace_id).await?;
    Ok(Json(secrets))
}

/// `POST /api/v1/mcp/vault/secrets?workspace_id=…`
pub async fn create_secret(
    State(state): State<AppState>,
    _principal: Principal,
    Query(query): Query<VaultQuery>,
    Json(body): Json<SecretBody>,
) -> Result<Response, McpError> {
    let workspace_id = workspace_from(&query)?;
    let Some(name) = body.name.clone() else {
        return Err(invalid_secret_name(""));
    };
    if !valid_secret_name(&name) {
        return Err(invalid_secret_name(&name));
    }
    let value = required_value(&body)?;

    // 只有这里见过明文：seal 之后立刻丢弃；trait 没有 open，之后再也拿不回来。
    let ciphertext = state
        .secrets
        .seal(value)
        .map_err(|err| McpError::from(ApiError::Internal(format!("secret 封装失败: {err}"))))?;
    let fingerprint = state.secrets.fingerprint(value);
    let secret = state
        .stores
        .mcp
        .create_secret(workspace_id, &name, ciphertext, fingerprint)
        .await?;

    let mut response = (StatusCode::CREATED, Json(secret)).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&secret_location(workspace_id, &name)).expect("location 是合法头值"),
    );
    Ok(response)
}

/// `PUT /api/v1/mcp/vault/secrets/{name}?workspace_id=…`
pub async fn update_secret(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<VaultQuery>,
    Json(body): Json<SecretBody>,
) -> Result<Json<McpVaultSecret>, McpError> {
    let workspace_id = workspace_from(&query)?;
    if !valid_secret_name(&name) {
        return Err(invalid_secret_name(&name));
    }
    let value = required_value(&body)?;

    let ciphertext = state
        .secrets
        .seal(value)
        .map_err(|err| McpError::from(ApiError::Internal(format!("secret 封装失败: {err}"))))?;
    let fingerprint = state.secrets.fingerprint(value);
    let secret = state
        .stores
        .mcp
        .update_secret(workspace_id, &name, ciphertext, fingerprint)
        .await?;
    Ok(Json(secret))
}

/// `DELETE /api/v1/mcp/vault/secrets/{name}?workspace_id=…`
pub async fn delete_secret(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<VaultQuery>,
) -> Result<StatusCode, McpError> {
    let workspace_id = workspace_from(&query)?;
    state.stores.mcp.delete_secret(workspace_id, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_names_allow_env_var_style() {
        for name in ["GITHUB_TOKEN", "_internal", "a.b-c_1"] {
            assert!(valid_secret_name(name), "{name} 应该是合法 secret 名");
        }
        for name in ["", "-leading-dash", "has space", "名字"] {
            assert!(!valid_secret_name(name), "{name} 不该通过校验");
        }
        let too_long = "a".repeat(65);
        assert!(!valid_secret_name(&too_long), "超过 64 字符不该通过");
    }

    #[test]
    fn required_value_rejects_empty() {
        let body = SecretBody {
            name: Some("GITHUB_TOKEN".to_owned()),
            value: Some(String::new()),
        };
        assert!(required_value(&body).is_err());
    }

    #[test]
    fn body_debug_redacts_the_plaintext() {
        let body = SecretBody {
            name: Some("GITHUB_TOKEN".to_owned()),
            value: Some("ghp_super_secret_value_123".to_owned()),
        };
        let debug = format!("{body:?}");
        assert!(!debug.contains("ghp_super_secret_value_123"), "{debug}");
        assert!(debug.contains("<redacted>"));
    }
}
