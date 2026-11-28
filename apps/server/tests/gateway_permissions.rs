//! grant 里的权限快照（#126）：起回合之后，工具面按 `claims.tools` 装配。
//!
//! 断言的是**生成给模型的工具清单**（`ModelRequest::tools`），不是内部字段：
//!
//! 1. 网关签发的 grant 说 deny `write_file` → 模型看不到它（即使 bot 行没限制）；
//! 2. 没有 grant（dev 的进程内 vault 发布路径）→ 回退到 bot 行（这里没有 bot，
//!    所以是全量工具面），语义与 #126 之前一致。
//!
//! 全部离网：假 `GrantIssuer` + 内存存储 + 临时 `data_dir` + 脚本模型。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, Usage};
use roostbot_api::AppState;
use roostbot_api::catalog::{FixedModelFactory, ModelCatalog};
use roostbot_api::gateway::{GrantClientError, GrantIssuer};
use roostbot_api::turn::{StartTurn, start_turn};
use roostbot_core::{Env, Settings, ThreadId};
use roostbot_grant::{
    EgressClaim, GrantClaims, GrantRequest, GrantResponse, SandboxClaim, ToolPermissions,
    VaultClaim, VaultIssue, VaultStatus,
};
use roostbot_policy::SandboxPolicy;
use roostbot_protocol::TurnStatus;

const TOKEN: &str = "owner-token";

/// 与 `auth::Principal` 的派生规则一致：`user-<token 前 12 字节>`。
fn user_id() -> String {
    format!("user-{}", &TOKEN[..TOKEN.len().min(12)])
}

const CATALOG: &str = r#"
{
  "default": "echo",
  "providers": {
    "local": {"base_url": "", "api_key_env": "UNUSED"}
  },
  "models": [
    {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
  ]
}
"#;

// ------------------------------------------------------------------ 假模型

/// 一回合只回一句文本；顺手记下**真正发给模型的工具清单**。
#[derive(Debug, Default)]
struct ScriptedModel {
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedModel {
    fn tools(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("锁未被毒化")
            .first()
            .map(|request| request.tools.iter().map(|spec| spec.name.clone()).collect())
            .unwrap_or_default()
    }
}

#[async_trait]
impl Model for ScriptedModel {
    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        self.requests
            .lock()
            .expect("锁未被毒化")
            .push(request.clone());
        Ok(ModelResponse {
            text: Some("收到".to_owned()),
            usage: Usage::default(),
            ..ModelResponse::default()
        })
    }
}

// ------------------------------------------------------------------ 假网关

/// 网关的替身：只关心它签出去的 `tools` 快照。
#[derive(Debug)]
struct FakeIssuer {
    tools: ToolPermissions,
}

#[async_trait]
impl GrantIssuer for FakeIssuer {
    async fn issue(&self, request: GrantRequest) -> Result<GrantResponse, GrantClientError> {
        let now = chrono::Utc::now().timestamp();
        let subject = request
            .subject()
            .ok_or_else(|| GrantClientError::Decode("缺 subject".to_owned()))?;
        let claims = GrantClaims {
            iss: roostbot_grant::GRANT_ISSUER.to_owned(),
            iat: now,
            exp: now + 300,
            jti: uuid::Uuid::now_v7().to_string(),
            user_id: request.user_id,
            workspace_id: request.workspace_id,
            subject,
            identity: None,
            tools: self.tools.clone(),
            sandbox: SandboxClaim {
                workspace_access: "workspace_write".to_owned(),
                policy_ref: "workspace:workspace_write".to_owned(),
                policy: SandboxPolicy::WorkspaceWrite {
                    writable_roots: Vec::new(),
                    network_access: false,
                    excluded: Vec::new(),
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
        Ok(GrantResponse {
            token: "fake-grant-token".to_owned(),
            claims,
            vault: VaultIssue {
                status: VaultStatus::Empty,
                fingerprint: None,
                refs: Vec::new(),
                missing: Vec::new(),
                secrets: std::collections::BTreeMap::new(),
            },
        })
    }
}

// ------------------------------------------------------------------ 夹具

struct Harness {
    state: AppState,
    model: Arc<ScriptedModel>,
    thread: ThreadId,
    // 目录要活到测试结束：工作区与文件工具落在 data_dir 下。
    _dir: tempfile::TempDir,
}

impl Harness {
    /// `tools` = 网关要签的权限快照；`None` = 这一轮不问网关（dev 回退路径）。
    fn new(tools: Option<ToolPermissions>) -> Self {
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
        };
        let model = Arc::new(ScriptedModel::default());
        let mut builder = AppState::builder(settings, None)
            .with_catalog(Arc::new(
                ModelCatalog::from_json(CATALOG).expect("测试目录合法"),
            ))
            .with_model_factory(Arc::new(FixedModelFactory::new(model.clone())));
        if let Some(tools) = tools {
            builder = builder.with_grant_issuer(Arc::new(FakeIssuer { tools }));
        }
        Self {
            state: builder.build(),
            model,
            thread: ThreadId::now(),
            _dir: dir,
        }
    }

    /// 起一个普通回合并等它结束；返回本回合发给模型的工具名。
    async fn run_turn(&self) -> Vec<String> {
        start_turn(
            &self.state,
            StartTurn::user(self.thread, user_id(), "看一下这个工作区"),
        )
        .await
        .expect("回合应被接受");
        for _ in 0..1200 {
            if let Ok(stored) = self.state.stores.thread.load(self.thread).await
                && stored
                    .turns
                    .last()
                    .is_some_and(|turn| turn.status != TurnStatus::Running)
            {
                return self.model.tools();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("12s 内回合没有结束");
    }
}

/// `claims.tools.deny` 生效：模型看不到被 deny 的工具（bot 行没有限制）。
#[tokio::test]
async fn grant_snapshot_narrows_the_tool_surface() {
    let harness = Harness::new(Some(ToolPermissions {
        allow: Vec::new(),
        deny: vec!["write_file".to_owned()],
        guarded: Vec::new(),
        approval: "auto".to_owned(),
    }));
    let tools = harness.run_turn().await;
    assert!(
        tools.iter().any(|name| name == "read_file"),
        "快照只 deny 了 write_file，其余工具应保留：{tools:?}"
    );
    assert!(
        !tools.iter().any(|name| name == "write_file"),
        "grant 里 deny 的工具不能出现在模型面：{tools:?}"
    );
}

/// 没有 grant（dev 的进程内发布路径）：回退到 bot 行；没有 bot = 全量工具面。
#[tokio::test]
async fn without_grant_the_tool_surface_falls_back_to_the_bot_row() {
    let harness = Harness::new(None);
    let tools = harness.run_turn().await;
    assert!(
        tools.iter().any(|name| name == "write_file"),
        "没有 grant 时不该凭空窄化工具面：{tools:?}"
    );
}
