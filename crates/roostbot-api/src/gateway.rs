//! 调用网关的内部 API（ADR 0023）：起回合时**只调一次**。
//!
//! api 不是授权的权威：它只告诉网关"谁、在哪个工作区、哪个回合、以哪个 bot
//! 的身份跑"，网关自己去读身份、权限与 vault，回一张签名过的短时 grant。
//!
//! # 失败策略
//!
//! 配置了 `ROOSTBOT_GATEWAY_URL` 就连过去；连不上 / 非 2xx → 起回合失败
//! （503 `gateway_unavailable`）。**不**回退到进程内解密：那会让"权威在网关"
//! 变成一句只在正常路径成立的话。
//!
//! dev 且**没有配置** URL 时，`start_turn` 走既有的进程内发布路径（打 WARN），
//! 否则本地开发与全部契约测试都要先起一个网关进程。非 dev 缺少 URL 在启动时
//! 就失败（`apps/server`），回合路径再拒一次（503 `gateway_unconfigured`）。

use std::time::Duration;

use async_trait::async_trait;
use roostbot_grant::{GrantClaims, GrantRequest, GrantResponse};
use thiserror::Error;

/// 网关基地址（`http(s)://host:port`，不带尾斜杠）。
pub const GATEWAY_URL_ENV: &str = "ROOSTBOT_GATEWAY_URL";
/// 内部服务令牌（与网关的 `ROOSTBOT_SERVICE_TOKEN` 同一份）。
pub const SERVICE_TOKEN_ENV: &str = "ROOSTBOT_SERVICE_TOKEN";

/// 调网关失败。`Display` 只写短原因，完整信息进日志，不拼进客户端响应。
#[derive(Debug, Error)]
pub enum GrantClientError {
    #[error("未配置 {GATEWAY_URL_ENV}")]
    NotConfigured,
    #[error("配置了 {GATEWAY_URL_ENV} 但缺少 {SERVICE_TOKEN_ENV}")]
    MissingServiceToken,
    #[error("网关请求失败: {0}")]
    Transport(String),
    #[error("网关返回 {status}: {body}")]
    Status { status: u16, body: String },
    #[error("网关响应不是合法 grant: {0}")]
    Decode(String),
}

/// 本回合的授权快照：网关签发的 token 与声明（claims）。
///
/// **不含 vault 明文**——明文只写进 run 目录的文件，随 run 结束删除（见
/// `crate::vault::PreparedRun`）。`claims.tools` 是本回合工具权限快照的来源
/// （`bot_resolver::TurnTools::from_claims`）；token 是后续切片里"工具调用向网关
/// 出示凭据"（egress relay / MCP）要用的那张票，本切片保证它在 `RunStart` 有落脚点。
#[derive(Debug, Clone)]
pub struct RunGrant {
    pub token: String,
    pub claims: GrantClaims,
}

/// 起回合时的签发入口。trait 而非常量：契约测试注入假实现，确定地数调用次数
/// 与制造"网关挂了"。
#[async_trait]
pub trait GrantIssuer: Send + Sync + std::fmt::Debug {
    async fn issue(&self, request: GrantRequest) -> Result<GrantResponse, GrantClientError>;
}

/// HTTP 实现：`POST {base}/internal/v1/grants`，`Authorization: Bearer <service token>`。
#[derive(Debug, Clone)]
pub struct HttpGrantIssuer {
    base_url: String,
    service_token: String,
    client: reqwest::Client,
}

impl HttpGrantIssuer {
    /// 显式构造（`apps/server` 用启动时校验过的配置；测试指向回环端口）。
    ///
    /// # Errors
    /// HTTP 客户端构造失败（TLS 后端初始化失败等）。
    pub fn new(
        base_url: impl Into<String>,
        service_token: impl Into<String>,
    ) -> Result<Self, GrantClientError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|err| GrantClientError::Transport(err.to_string()))?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            service_token: service_token.into(),
            client,
        })
    }

    /// 读环境变量：URL 为空 → `Ok(None)`（没配置）；URL 有、令牌空 → 错误
    /// （配置了一半的网关比没有更危险）。
    ///
    /// # Errors
    /// 只配了 URL 没配服务令牌，或 HTTP 客户端构造失败。
    pub fn from_env() -> Result<Option<Self>, GrantClientError> {
        Self::from_values(
            non_empty(GATEWAY_URL_ENV).as_deref(),
            non_empty(SERVICE_TOKEN_ENV).as_deref(),
        )
    }

    /// [`Self::from_env`] 的纯函数核心（测试不碰进程环境）。
    ///
    /// # Errors
    /// 只配了 URL 没配服务令牌，或 HTTP 客户端构造失败。
    pub fn from_values(
        base_url: Option<&str>,
        service_token: Option<&str>,
    ) -> Result<Option<Self>, GrantClientError> {
        let Some(base_url) = base_url.map(str::trim).filter(|url| !url.is_empty()) else {
            return Ok(None);
        };
        let token = service_token
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or(GrantClientError::MissingServiceToken)?;
        Ok(Some(Self::new(base_url, token)?))
    }

    /// 网关基地址（日志用；不含令牌）。
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

#[async_trait]
impl GrantIssuer for HttpGrantIssuer {
    async fn issue(&self, request: GrantRequest) -> Result<GrantResponse, GrantClientError> {
        let response = self
            .client
            .post(format!("{}/internal/v1/grants", self.base_url))
            .bearer_auth(&self.service_token)
            .json(&request)
            .send()
            .await
            .map_err(|err| GrantClientError::Transport(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(GrantClientError::Status {
                status: status.as_u16(),
                body: body.chars().take(512).collect(),
            });
        }
        response
            .json::<GrantResponse>()
            .await
            .map_err(|err| GrantClientError::Decode(err.to_string()))
    }
}

fn non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|raw| raw.trim().to_owned())
        .filter(|raw| !raw.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_grant::{
        EgressClaim, GrantClaims, GrantSubject, SandboxClaim, ToolPermissions, VaultClaim,
        VaultIssue, VaultStatus,
    };
    use roostbot_policy::SandboxPolicy;

    fn response() -> GrantResponse {
        let claims = GrantClaims {
            iss: roostbot_grant::GRANT_ISSUER.to_owned(),
            iat: 1,
            exp: 2,
            jti: "jti".to_owned(),
            user_id: "user-a".to_owned(),
            workspace_id: None,
            subject: GrantSubject::Run {
                run_id: "run-a".to_owned(),
            },
            identity: None,
            tools: ToolPermissions::default(),
            sandbox: SandboxClaim {
                workspace_access: "read_only".to_owned(),
                policy_ref: "workspace:read_only".to_owned(),
                policy: SandboxPolicy::ReadOnly {
                    network_access: false,
                },
                writable_roots: Vec::new(),
            },
            egress: EgressClaim::default(),
            vault: VaultClaim {
                status: VaultStatus::Empty,
                fingerprint: None,
                refs: Vec::new(),
                missing: Vec::new(),
            },
        };
        GrantResponse {
            token: "signed-token".to_owned(),
            claims,
            vault: VaultIssue {
                status: VaultStatus::Empty,
                fingerprint: None,
                refs: Vec::new(),
                missing: Vec::new(),
                secrets: std::collections::BTreeMap::new(),
            },
        }
    }

    /// 配置解析：URL 空 = 没配置；URL 有、令牌空 = 错误（不静默不带令牌）。
    #[test]
    fn config_requires_url_and_token_together() {
        assert!(matches!(
            HttpGrantIssuer::from_values(None, Some("token")),
            Ok(None)
        ));
        assert!(matches!(
            HttpGrantIssuer::from_values(Some("  "), Some("token")),
            Ok(None)
        ));
        assert!(matches!(
            HttpGrantIssuer::from_values(Some("http://gw:8001"), None),
            Err(GrantClientError::MissingServiceToken)
        ));
        let configured = HttpGrantIssuer::from_values(Some("http://gw:8001/"), Some("token"))
            .expect("合法配置")
            .expect("URL 有值就必须构造");
        assert_eq!(configured.base_url(), "http://gw:8001");
    }

    /// 真打一次回环 HTTP：路径、Bearer 头、JSON 往返都对。
    #[tokio::test]
    async fn issues_over_http_with_service_token() {
        use axum::extract::State;
        use axum::http::HeaderMap;
        use axum::routing::post;
        use axum::{Json, Router};
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Seen {
            auth: Arc<Mutex<Option<String>>>,
        }

        async fn handler(
            State(seen): State<Seen>,
            headers: HeaderMap,
            Json(request): Json<GrantRequest>,
        ) -> Json<GrantResponse> {
            assert_eq!(request.user_id, "user-a");
            *seen.auth.lock().unwrap() = headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            Json(response())
        }

        let seen = Seen {
            auth: Arc::new(Mutex::new(None)),
        };
        let app = Router::new()
            .route("/internal/v1/grants", post(handler))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let issuer = HttpGrantIssuer::new(format!("http://{addr}"), "svc-token").unwrap();
        let issued = issuer
            .issue(GrantRequest {
                user_id: "user-a".to_owned(),
                workspace_id: None,
                run_id: Some("run-a".to_owned()),
                computer_id: None,
                bot_id: None,
            })
            .await
            .expect("调用网关");
        assert_eq!(issued.token, "signed-token");
        assert_eq!(
            seen.auth.lock().unwrap().as_deref(),
            Some("Bearer svc-token")
        );
    }
}
