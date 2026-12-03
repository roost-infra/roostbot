//! MCP vault 密钥。
//!
//! # 作用域是**用户级**（0030 迁移起）
//!
//! 路径里的 `?workspace_id=` **只为兼容旧契约**，且**可选**（前端 4 条 vault 调用
//! 都不带它）：密钥归属由当前 Bearer 的 `user_id` 决定，被这个用户的所有工作区
//! 共享。带了参数只在响应里回显一个 `workspace_id`，不带就不回显。
//!
//! dsalpa 的教训：同一个用户的两个工作区读同一份凭据，工作区级 vault 会让
//! "在 A 配过的 token"在 B 里不存在；用户级 MCP server 的 `env_refs` 更是
//! 天然跨工作区。作用域越细，引用越容易在运行期解析失败，而用户不知道
//! "密钥还分工作区"。
//!
//! # 三条不可退让的规则
//!
//! 1. **只写不读**：没有任何端点回显明文，`GET` 只返回名字 + 指纹（`masked_value`）；
//! 2. **明文不落库**：写入立即经 [`crate::secrets::SecretBox::seal`]（AES-256-GCM），
//!    落库的是密文 + 指纹；
//! 3. **明文不进日志/Debug**：本模块不 `tracing::` 请求体，响应体类型
//!    [`VaultSecretView`] 本来就没有密文字段。
//!
//! `GET /mcp/vault/blueprints` 是同一套 vault 的**元数据**面：从内置清单与
//! 已启用插件的 `mcpServers.env` 键名收集"建议配置但尚未配置"的名字，
//! 不建表、不碰值。

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use roostbot_core::WorkspaceId;
use roostbot_store::{MAX_PLUGINS_PER_USER, MAX_SECRETS_PER_USER, UserVaultSecret};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
    route(Method::GET, "/api/v1/mcp/vault/blueprints", || {
        get(list_blueprints)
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
    /// 给人看的说明（前端创建表单会发）；不是秘密，可以进日志。
    #[serde(default)]
    pub description: Option<String>,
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
            .field("description", &self.description)
            .finish()
    }
}

/// 解析路径里的 `workspace_id`。
///
/// **语义是用户级，参数是可选**：0030 之前的前端都会带 `?workspace_id=`，但
/// 现在的调用方（`userVault.ts` 的 4 条）一个参数都不带。删掉参数不会破坏
/// 任何语义——它只决定响应里是否回显一个 `workspace_id` 形状字段。要求它
/// 必填正是探针里 `GET /mcp/vault/secrets → 400` 的原因。
fn workspace_from(query: &VaultQuery) -> Result<Option<WorkspaceId>, McpError> {
    match query.workspace_id.as_deref() {
        Some(raw) => parse_workspace(raw).map(Some),
        None => Ok(None),
    }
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

fn secret_location(workspace_id: Option<WorkspaceId>, name: &str) -> String {
    match workspace_id {
        Some(workspace_id) => {
            format!("/api/v1/mcp/vault/secrets/{name}?workspace_id={workspace_id}")
        }
        None => format!("/api/v1/mcp/vault/secrets/{name}"),
    }
}

/// 一条密钥的 HTTP 视图，**形状按前端 `UserVaultSecret`**
/// （`apps/web/src/pages/ChatAgent/utils/api/userVault.ts`）：
/// `user_vault_secret_id / name / description / masked_value / created_at / updated_at`。
///
/// - `user_vault_secret_id`：vault 的主键是 `(user_id, name)`，名字在用户内唯一，
///   前端后续的 edit/delete 也按 name 走，所以它就是这个名字；不另编一个 id。
/// - `masked_value`：**没有明文可遮**（永不回显）。这里给 `sha256:<16 hex>` 指纹：
///   它由明文单向派生、可用于"换没换值"的判断，且不含任何可还原的秘密。
/// - `workspace_id`：只有请求带了 `?workspace_id=` 才回显（旧契约形状兼容）。
#[derive(Debug, Clone, Serialize)]
pub struct VaultSecretView {
    pub user_vault_secret_id: String,
    pub name: String,
    pub description: String,
    pub masked_value: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceId>,
}

/// `GET /api/v1/mcp/vault/secrets` 的响应：`{secrets: [...], remaining_slots}`。
///
/// `remaining_slots` 来自 `MAX_SECRETS_PER_USER` 与当前行数的差——前端用它做
/// "还能加几个"与"到上限"的文案，不是编出来的数字。
#[derive(Debug, Clone, Serialize)]
pub struct VaultSecretList {
    pub secrets: Vec<VaultSecretView>,
    pub remaining_slots: usize,
}

impl VaultSecretView {
    fn of(secret: UserVaultSecret, workspace_id: Option<WorkspaceId>) -> Self {
        Self {
            user_vault_secret_id: secret.name.clone(),
            name: secret.name,
            description: secret.description,
            masked_value: secret.fingerprint,
            created_at: secret.created_at,
            updated_at: secret.updated_at,
            workspace_id,
        }
    }
}

/// `GET /api/v1/mcp/vault/secrets`（`?workspace_id=` 可选）
///
/// 只返回前端读取的 `{secrets: [...], remaining_slots}`；**没有 ciphertext /
/// value 字段**。列出的是**当前用户**的全部密钥（跨工作区共享）。
pub async fn list_secrets(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<VaultQuery>,
) -> Result<Json<VaultSecretList>, McpError> {
    let workspace_id = workspace_from(&query)?;
    let secrets = state
        .stores
        .mcp
        .list_user_secrets(&principal.user_id)
        .await?;
    let remaining_slots = MAX_SECRETS_PER_USER.saturating_sub(secrets.len());
    Ok(Json(VaultSecretList {
        secrets: secrets
            .into_iter()
            .map(|secret| VaultSecretView::of(secret, workspace_id))
            .collect(),
        remaining_slots,
    }))
}

/// `POST /api/v1/mcp/vault/secrets`（`?workspace_id=` 可选）
///
/// 落库到**当前用户**的 vault（`UNIQUE(user_id, name)`，上限 50）。
pub async fn create_secret(
    State(state): State<AppState>,
    principal: Principal,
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

    // 只有这里见过明文：seal 之后立刻丢弃；trait 没有 reveal，之后再也拿不回来。
    let ciphertext = state
        .secrets
        .seal(value)
        .map_err(|err| McpError::from(ApiError::Internal(format!("secret 封装失败: {err}"))))?;
    let fingerprint = state.secrets.fingerprint(value);
    let secret = state
        .stores
        .mcp
        .create_user_secret(
            &principal.user_id,
            &name,
            ciphertext,
            fingerprint,
            body.description.as_deref().unwrap_or(""),
        )
        .await?;
    let secret = VaultSecretView::of(secret, workspace_id);

    let mut response = (StatusCode::CREATED, Json(secret)).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&secret_location(workspace_id, &name)).expect("location 是合法头值"),
    );
    Ok(response)
}

/// `PUT /api/v1/mcp/vault/secrets/{name}`（`?workspace_id=` 可选）
///
/// 覆写**密文与指纹**；描述不在覆写范围（存储层 update 只收密文/指纹）。
pub async fn update_secret(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<VaultQuery>,
    Json(body): Json<SecretBody>,
) -> Result<Json<VaultSecretView>, McpError> {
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
        .update_user_secret(&principal.user_id, &name, ciphertext, fingerprint)
        .await?;
    Ok(Json(VaultSecretView::of(secret, workspace_id)))
}

/// `DELETE /api/v1/mcp/vault/secrets/{name}`（`?workspace_id=` 可选）
pub async fn delete_secret(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<VaultQuery>,
) -> Result<StatusCode, McpError> {
    let _ = workspace_from(&query)?;
    state
        .stores
        .mcp
        .delete_user_secret(&principal.user_id, &name)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------- blueprints

/// 一个"建议配置"的 vault 凭据。
///
/// 可选字段缺省时**不序列化**（前端不必区分 `null` 与缺失）。
#[derive(Debug, Clone, Serialize)]
pub struct VaultBlueprintView {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs_url: Option<String>,
    /// 哪些 MCP server 引用这个名字（内置 server 名 / 插件里的 server key）。
    pub used_by: Vec<String>,
    /// 当前用户的 vault 里是否已经有这个名字。
    pub configured: bool,
}

#[derive(Debug, Default)]
struct BlueprintDraft {
    label: Option<String>,
    description: Option<String>,
    regex: Option<String>,
    docs_url: Option<String>,
    used_by: BTreeSet<String>,
}

impl BlueprintDraft {
    /// 先声明者赢（元数据），后来者只补 `used_by`（别名语义）。
    fn note_metadata(&mut self, label: Option<&String>, description: Option<&String>) {
        if self.label.is_none() {
            self.label = label.cloned();
        }
        if self.description.is_none() {
            self.description = description.cloned();
        }
    }
}

/// `GET /api/v1/mcp/vault/blueprints`：`200` + 数组（没有声明时是空数组）。
///
/// 来源只有两处，**不建表**：
/// 1. 内置清单（`builtin_mcp.json` 的 `vault_blueprints`，纯元数据）；
/// 2. 已启用插件的 `mcp_document.mcpServers.*.env` / `.headers` 的**键名**。
///
/// `configured` 来自当前用户已有的 secret 名——这就是 "recommended but not set"
/// 的判定，不需要第二份状态。
pub async fn list_blueprints(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Vec<VaultBlueprintView>>, McpError> {
    let user_id = principal.user_id;
    let existing: BTreeSet<String> = state
        .stores
        .mcp
        .list_user_secrets(&user_id)
        .await?
        .into_iter()
        .map(|secret| secret.name)
        .collect();

    let mut collected: BTreeMap<String, BlueprintDraft> = BTreeMap::new();

    // 1) 内置清单：每个 server 声明它期望的凭据（元数据最完整的一处）。
    for server in state.builtin_mcp.servers() {
        for blueprint in &server.vault_blueprints {
            let draft = collected.entry(blueprint.name.clone()).or_default();
            draft.note_metadata(blueprint.label.as_ref(), blueprint.description.as_ref());
            if draft.regex.is_none() {
                draft.regex.clone_from(&blueprint.regex);
            }
            if draft.docs_url.is_none() {
                draft.docs_url.clone_from(&blueprint.docs_url);
            }
            draft.used_by.insert(server.name.clone());
        }
    }

    // 2) 已启用插件：`mcpServers.<key>.env|headers` 的键名就是 secret 名。
    //    `plugin_fanout` 已经把值丢掉、只留引用；这里只读键名。
    let plugins = state
        .stores
        .plugins
        .list_plugins(&user_id, MAX_PLUGINS_PER_USER)
        .await
        .map_err(|err| McpError::Unavailable(format!("读取插件清单失败: {err}")))?;
    for plugin in plugins {
        if !plugin.enabled {
            continue;
        }
        let Some(servers) = plugin
            .mcp_document
            .as_ref()
            .and_then(|document| document.get("mcpServers"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        for (server_name, entry) in servers {
            for field in ["env", "headers"] {
                let Some(keys) = entry.get(field).and_then(Value::as_object) else {
                    continue;
                };
                for name in keys.keys() {
                    if !valid_secret_name(name) {
                        tracing::warn!(
                            plugin = %plugin.name,
                            server = %server_name,
                            name = %name,
                            "插件声明的 vault 键名非法，忽略"
                        );
                        continue;
                    }
                    collected
                        .entry(name.clone())
                        .or_default()
                        .used_by
                        .insert(server_name.clone());
                }
            }
        }
    }

    let blueprints = collected
        .into_iter()
        .map(|(name, draft)| VaultBlueprintView {
            configured: existing.contains(&name),
            name,
            label: draft.label,
            description: draft.description,
            regex: draft.regex,
            docs_url: draft.docs_url,
            used_by: draft.used_by.into_iter().collect(),
        })
        .collect();
    Ok(Json(blueprints))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::extract::State;
    use roostbot_core::{Env, Settings};
    use roostbot_store::{NewPlugin, PluginManifest};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::mcp_surface::BuiltinMcpCatalog;

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-vault-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state_with_builtin(catalog: &str) -> AppState {
        let catalog = BuiltinMcpCatalog::from_json(catalog).expect("测试清单合法");
        AppState::builder(settings(), None)
            .without_mcp_oauth()
            .with_builtin_mcp_catalog(Arc::new(catalog))
            .build()
    }

    fn principal(user: &str) -> Principal {
        Principal::new(user)
    }

    async fn seed_plugin(state: &AppState, user: &str, name: &str, mcp: Value) {
        state
            .stores
            .plugins
            .create_plugin(NewPlugin {
                user_id: user.to_owned(),
                workspace_id: None,
                manifest: PluginManifest::parse(&json!({"name": name, "version": "1.0.0"}))
                    .expect("插件清单合法"),
                mcp_document: Some(mcp),
                readme: None,
                components: Vec::new(),
                source_ref: None,
                content_hash: String::new(),
                enabled: true,
                ..Default::default()
            })
            .await
            .expect("建插件");
    }

    /// 1) blueprints 的形状 + `configured`：内置元数据、插件 env/headers 键名、
    ///    已配置的名字为 true，未配置为 false。
    #[tokio::test]
    async fn blueprints_shape_and_configured() {
        let state = state_with_builtin(
            r#"{
              "servers": [{
                "name": "github", "transport": "stdio", "command": "npx",
                "vault_blueprints": [{
                  "name": "GITHUB_TOKEN", "label": "GitHub token",
                  "description": "访问 GitHub API", "regex": "^ghp_",
                  "docs_url": "https://docs.example/github"
                }]
              }]
            }"#,
        );
        let user = "user-blueprints";
        seed_plugin(
            &state,
            user,
            "notion-pack",
            json!({"mcpServers": {
                "notion": {
                    "env": {"NOTION_TOKEN": "", "NOTION_DB": ""},
                    "headers": {"NOTION_KEY": ""}
                }
            }}),
        )
        .await;
        // 已配置一个：GITHUB_TOKEN。
        state
            .stores
            .mcp
            .create_user_secret(
                user,
                "GITHUB_TOKEN",
                b"v1:fake".to_vec(),
                "sha256:x".to_owned(),
                "",
            )
            .await
            .expect("种子 secret");

        let Json(blueprints) = list_blueprints(State(state.clone()), principal(user))
            .await
            .expect("blueprints");

        let names: Vec<&str> = blueprints.iter().map(|bp| bp.name.as_str()).collect();
        assert_eq!(
            names,
            ["GITHUB_TOKEN", "NOTION_DB", "NOTION_KEY", "NOTION_TOKEN"]
        );

        let github = &blueprints[0];
        assert_eq!(github.label.as_deref(), Some("GitHub token"));
        assert_eq!(github.regex.as_deref(), Some("^ghp_"));
        assert_eq!(
            github.docs_url.as_deref(),
            Some("https://docs.example/github")
        );
        assert_eq!(github.used_by, vec!["github"]);
        assert!(github.configured, "库里已有同名 secret");

        let notion = &blueprints[3];
        assert_eq!(notion.used_by, vec!["notion"]);
        assert!(!notion.configured);
        assert!(notion.label.is_none());

        // 同一个名字被内置 + 插件同时声明：used_by 合并，元数据先声明者赢。
        seed_plugin(
            &state,
            user,
            "github-pack",
            json!({"mcpServers": {"github-helper": {"env": {"GITHUB_TOKEN": ""}}}}),
        )
        .await;
        let Json(blueprints) = list_blueprints(State(state.clone()), principal(user))
            .await
            .expect("blueprints");
        let github = blueprints
            .iter()
            .find(|bp| bp.name == "GITHUB_TOKEN")
            .expect("GITHUB_TOKEN");
        assert_eq!(github.used_by, vec!["github", "github-helper"]);
        assert_eq!(github.label.as_deref(), Some("GitHub token"));
    }

    /// 2) 没有任何声明 → 200 + 空数组（不建表、不伪造推荐）。
    #[tokio::test]
    async fn blueprints_are_empty_without_declarations() {
        let state = state_with_builtin(r#"{"servers":[]}"#);
        let Json(blueprints) = list_blueprints(State(state), principal("user-empty"))
            .await
            .expect("blueprints");
        assert!(blueprints.is_empty());
    }

    /// 3) reveal 路由**不存在**（永不提供明文回显）。
    #[test]
    fn reveal_route_is_absent() {
        for (method, path) in crate::contract::declared() {
            assert!(
                !path.contains("/reveal"),
                "reveal 永不提供，但路由表里有 {method} {path}"
            );
        }
    }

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
            description: None,
        };
        assert!(required_value(&body).is_err());
    }

    #[test]
    fn body_debug_redacts_the_plaintext() {
        let body = SecretBody {
            name: Some("GITHUB_TOKEN".to_owned()),
            value: Some("ghp_super_secret_value_123".to_owned()),
            description: Some("用于 GitHub API".to_owned()),
        };
        let debug = format!("{body:?}");
        assert!(!debug.contains("ghp_super_secret_value_123"), "{debug}");
        assert!(debug.contains("<redacted>"));
    }

    // ------------------------------------------------------- A5：vault 参数/形状

    /// A5：**不带** `workspace_id` 也能读——这正是探针里 400 的现场。
    #[tokio::test]
    async fn list_secrets_without_workspace_id_is_ok() {
        let state = state_with_builtin(r#"{"servers":[]}"#);
        let user = "user-vault-noparam";
        state
            .stores
            .mcp
            .create_user_secret(
                user,
                "GITHUB_TOKEN",
                b"v1:fake".to_vec(),
                "sha256:0123456789abcdef".to_owned(),
                "gh token",
            )
            .await
            .expect("种子 secret");

        let Json(body) = list_secrets(
            State(state),
            principal(user),
            Query(VaultQuery { workspace_id: None }),
        )
        .await
        .expect("不带参数也能列");

        // 形状按 `userVault.ts` 的 `UserVaultSecretList`。
        assert_eq!(body.remaining_slots, MAX_SECRETS_PER_USER - 1);
        assert_eq!(body.secrets.len(), 1);
        let secret = &body.secrets[0];
        assert_eq!(secret.user_vault_secret_id, "GITHUB_TOKEN");
        assert_eq!(secret.name, "GITHUB_TOKEN");
        assert_eq!(secret.description, "gh token");
        assert_eq!(secret.masked_value, "sha256:0123456789abcdef");
        assert!(
            secret.workspace_id.is_none(),
            "没带参数就不回显 workspace_id"
        );
        // 永不回显明文（连字段都不存在）。
        let json = serde_json::to_value(&body).expect("序列化");
        assert!(json["secrets"][0].get("value").is_none());
        assert!(json["secrets"][0].get("ciphertext").is_none());
        assert_eq!(json["remaining_slots"], MAX_SECRETS_PER_USER - 1);
    }

    /// A5：**带** `workspace_id` 仍然工作（旧契约兼容），且只影响回显。
    #[tokio::test]
    async fn list_secrets_with_workspace_id_echoes_it() {
        let state = state_with_builtin(r#"{"servers":[]}"#);
        let user = "user-vault-param";
        let workspace_id = roostbot_core::WorkspaceId::now();
        state
            .stores
            .mcp
            .create_user_secret(
                user,
                "OPENAI_KEY",
                b"v1:fake".to_vec(),
                "sha256:fedcba9876543210".to_owned(),
                "",
            )
            .await
            .expect("种子 secret");

        let Json(body) = list_secrets(
            State(state),
            principal(user),
            Query(VaultQuery {
                workspace_id: Some(workspace_id.to_string()),
            }),
        )
        .await
        .expect("带参数也能列");

        assert_eq!(body.secrets.len(), 1);
        assert_eq!(body.secrets[0].workspace_id, Some(workspace_id));
    }

    /// A5：非法 `workspace_id` 仍然 400（参数从"必填"改成"可选但校验"）。
    #[tokio::test]
    async fn list_secrets_rejects_an_invalid_workspace_id() {
        let state = state_with_builtin(r#"{"servers":[]}"#);
        let error = list_secrets(
            State(state),
            principal("user-vault-invalid"),
            Query(VaultQuery {
                workspace_id: Some("not-a-uuid".to_owned()),
            }),
        )
        .await
        .expect_err("非法 id");
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );
    }

    /// A5：未授权 → 401（鉴权在参数解析之前，缺 Bearer 不会被当成参数错误）。
    #[tokio::test]
    async fn vault_secrets_require_a_bearer() {
        let state = state_with_builtin(r#"{"servers":[]}"#);
        let app = crate::router::router(state);
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/v1/mcp/vault/secrets")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
    }
}
