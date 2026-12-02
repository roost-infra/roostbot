//! 契约测试：coding / GitHub 连接器（issue #181）。
//!
//! 全部离网：`Harness::with_github_api` 注入假传输。断言口径是状态码 + 响应体 +
//! 关键响应头（AGENTS.md 第 6 条）：
//!
//! - 连接后能列 PR、读 diff / 评论 / CI；
//! - 评论真的传给 GitHub（假实现记录入参）；
//! - 只读 token 写评论回 403，不是静默成功；
//! - 没连接是 409，别的用户看不到工作区（404）。

mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::{StatusCode, header};
use chrono::{Duration, Utc};
use common::{ALICE, BOB, Harness, code_of, id_of};
use roostbot_coding::{
    CheckRun, CheckRuns, CodingError, GitHubApi, GitHubAppAuth, GitHubAppConfig,
    GitHubAppTransport, Installation, InstallationToken, NewComment, PostedComment, PullRequest,
    PullRequestFile, RepoSlug, ReviewComment, SystemClock, Viewer,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use uuid::Uuid;

#[derive(Debug, Default)]
struct Posted {
    token: String,
    number: u64,
    body: String,
    path: Option<String>,
    line: Option<u32>,
}

#[derive(Debug, Default)]
struct FakeGitHub {
    posted: Mutex<Vec<Posted>>,
    read_tokens: Mutex<Vec<String>>,
}

fn pr() -> PullRequest {
    PullRequest {
        number: 7,
        title: "Add coding pack".to_owned(),
        state: "open".to_owned(),
        draft: false,
        author: Some("alice".to_owned()),
        body: Some("最小闭环".to_owned()),
        head_ref: "feat/coding".to_owned(),
        head_sha: "abc1234".to_owned(),
        base_ref: "main".to_owned(),
        html_url: "https://github.com/acme/app/pull/7".to_owned(),
        created_at: Some("2026-11-30T00:00:00Z".to_owned()),
        updated_at: Some("2026-11-30T00:00:00Z".to_owned()),
        merged_at: None,
    }
}

#[async_trait]
impl GitHubApi for FakeGitHub {
    async fn viewer(&self, token: &str) -> Result<Viewer, CodingError> {
        match token {
            "gh-token" => Ok(Viewer {
                login: "alice-gh".to_owned(),
            }),
            "readonly" => Ok(Viewer {
                login: "readonly-gh".to_owned(),
            }),
            _ => Err(CodingError::Unauthorized),
        }
    }

    async fn list_pull_requests(
        &self,
        token: &str,
        _repo: &RepoSlug,
        _state: &str,
        _limit: usize,
    ) -> Result<Vec<PullRequest>, CodingError> {
        self.read_tokens.lock().expect("锁").push(token.to_owned());
        Ok(vec![pr()])
    }

    async fn pull_request(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        number: u64,
    ) -> Result<PullRequest, CodingError> {
        if number == 7 {
            Ok(pr())
        } else {
            Err(CodingError::NotFound)
        }
    }

    async fn pull_request_files(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        _number: u64,
    ) -> Result<Vec<PullRequestFile>, CodingError> {
        Ok(vec![PullRequestFile {
            path: "src/lib.rs".to_owned(),
            previous_path: None,
            status: "modified".to_owned(),
            additions: 2,
            deletions: 1,
            changes: 3,
            patch: Some("@@ -1,2 +1,3 @@\n-old\n+new\n+more".to_owned()),
        }])
    }

    async fn review_comments(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        _number: u64,
    ) -> Result<Vec<ReviewComment>, CodingError> {
        Ok(vec![ReviewComment {
            id: 11,
            path: Some("src/lib.rs".to_owned()),
            line: Some(2),
            original_line: Some(2),
            side: Some("RIGHT".to_owned()),
            body: "这里要补测试".to_owned(),
            author: Some("bob".to_owned()),
            html_url: Some("https://github.com/acme/app/pull/7#discussion_r11".to_owned()),
            created_at: Some("2026-11-30T00:00:00Z".to_owned()),
            in_reply_to_id: None,
        }])
    }

    async fn check_runs(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        _sha: &str,
    ) -> Result<CheckRuns, CodingError> {
        Ok(CheckRuns::from_checks(
            1,
            vec![CheckRun {
                name: "ci".to_owned(),
                status: "completed".to_owned(),
                conclusion: Some("failure".to_owned()),
                details_url: None,
                html_url: Some("https://github.com/acme/app/actions/1".to_owned()),
            }],
        ))
    }

    async fn create_comment(
        &self,
        token: &str,
        _repo: &RepoSlug,
        number: u64,
        input: NewComment<'_>,
    ) -> Result<PostedComment, CodingError> {
        if token == "readonly" {
            return Err(CodingError::Forbidden(
                "Resource not accessible by integration".to_owned(),
            ));
        }
        self.posted.lock().expect("锁").push(Posted {
            token: token.to_owned(),
            number,
            body: input.body.to_owned(),
            path: input.path.map(str::to_owned),
            line: input.line,
        });
        Ok(PostedComment {
            id: Some(21),
            html_url: Some("https://github.com/acme/app/pull/7#discussion_r21".to_owned()),
            path: input.path.map(str::to_owned),
            line: input.line,
            body: input.body.to_owned(),
        })
    }
}

fn coding_url(workspace_id: &str, suffix: &str) -> String {
    format!("/api/v1/workspaces/{workspace_id}/coding/github{suffix}")
}

async fn connect(harness: &Harness, workspace_id: &str, token: &str) -> Value {
    let (status, _, body) = harness
        .send(
            "PUT",
            &coding_url(workspace_id, "/connection"),
            ALICE,
            Some(json!({ "token": token })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn connect_lists_prs_reads_diff_comments_and_ci() {
    let api = Arc::new(FakeGitHub::default());
    let harness = Harness::with_github_api(api.clone());
    let workspace = harness.create_workspace(ALICE, "coding", None).await;
    let workspace_id = id_of(&workspace);

    let (status, _, before) = harness
        .send(
            "GET",
            &coding_url(&workspace_id, "/connection"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before["connected"], false);

    let connected = connect(&harness, &workspace_id, "gh-token").await;
    assert_eq!(connected["connected"], true);
    assert_eq!(connected["login"], "alice-gh");
    assert_eq!(connected["workspace_id"], workspace_id);
    assert!(
        !connected.to_string().contains("gh-token"),
        "响应绝不能再回显 token"
    );

    let (status, headers, list) = harness
        .send(
            "GET",
            &coding_url(&workspace_id, "/repos/acme/app/pull-requests?state=open"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(list["repo"], "acme/app");
    assert_eq!(list["state"], "open");
    assert_eq!(list["pull_requests"][0]["number"], 7);
    assert_eq!(list["pull_requests"][0]["head_sha"], "abc1234");

    let (status, _, detail) = harness
        .send(
            "GET",
            &coding_url(&workspace_id, "/repos/acme/app/pull-requests/7"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["pull_request"]["title"], "Add coding pack");
    assert_eq!(detail["files"][0]["path"], "src/lib.rs");
    assert!(
        detail["files"][0]["patch"]
            .as_str()
            .expect("patch")
            .contains("@@ -1,2 +1,3 @@")
    );
    assert_eq!(detail["comments"][0]["body"], "这里要补测试");
    assert_eq!(detail["comments"][0]["line"], 2);
    assert_eq!(detail["checks"]["state"], "failure");
    assert_eq!(detail["checks"]["checks"][0]["name"], "ci");
}

#[tokio::test]
async fn inline_comment_is_written_back_to_github() {
    let api = Arc::new(FakeGitHub::default());
    let harness = Harness::with_github_api(api.clone());
    let workspace = harness.create_workspace(ALICE, "coding", None).await;
    let workspace_id = id_of(&workspace);
    connect(&harness, &workspace_id, "gh-token").await;

    let (status, headers, body) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/repos/acme/app/pull-requests/7/comments"),
            ALICE,
            Some(json!({
                "body": "这里需要补测试",
                "path": "src/lib.rs",
                "line": 2,
                "side": "RIGHT",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        headers[header::CONTENT_LOCATION],
        format!("/api/v1/workspaces/{workspace_id}/coding/github/repos/acme/app/pull-requests/7")
    );
    assert_eq!(body["repo"], "acme/app");
    assert_eq!(body["number"], 7);
    assert_eq!(body["comment"]["path"], "src/lib.rs");
    assert_eq!(body["comment"]["line"], 2);

    let posted = api.posted.lock().expect("锁");
    assert_eq!(posted.len(), 1, "评论必须真的写回上游");
    assert_eq!(posted[0].token, "gh-token");
    assert_eq!(posted[0].number, 7);
    assert_eq!(posted[0].body, "这里需要补测试");
    assert_eq!(posted[0].path.as_deref(), Some("src/lib.rs"));
    assert_eq!(posted[0].line, Some(2));
}

#[tokio::test]
async fn read_only_token_cannot_comment() {
    let api = Arc::new(FakeGitHub::default());
    let harness = Harness::with_github_api(api);
    let workspace = harness.create_workspace(ALICE, "coding", None).await;
    let workspace_id = id_of(&workspace);
    connect(&harness, &workspace_id, "readonly").await;

    let (status, _, body) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/repos/acme/app/pull-requests/7/comments"),
            ALICE,
            Some(json!({ "body": "试图写评论" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(code_of(&body), "github_forbidden");
}

#[tokio::test]
async fn missing_connection_is_conflict_and_disconnect_is_idempotent() {
    let harness = Harness::with_github_api(Arc::new(FakeGitHub::default()));
    let workspace = harness.create_workspace(ALICE, "coding", None).await;
    let workspace_id = id_of(&workspace);

    let (status, _, body) = harness
        .send(
            "GET",
            &coding_url(&workspace_id, "/repos/acme/app/pull-requests"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "github_not_connected");

    connect(&harness, &workspace_id, "gh-token").await;
    let (status, _, body) = harness
        .send(
            "DELETE",
            &coding_url(&workspace_id, "/connection"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["connected"], false);

    let (status, _, body) = harness
        .send(
            "GET",
            &coding_url(&workspace_id, "/repos/acme/app/pull-requests"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "github_not_connected");
}

#[tokio::test]
async fn other_users_cannot_use_alices_coding_workspace() {
    let harness = Harness::with_github_api(Arc::new(FakeGitHub::default()));
    let workspace = harness.create_workspace(ALICE, "coding", None).await;
    let workspace_id = id_of(&workspace);
    connect(&harness, &workspace_id, "gh-token").await;

    let (status, _, body) = harness
        .send(
            "GET",
            &coding_url(&workspace_id, "/repos/acme/app/pull-requests"),
            BOB,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn invalid_repo_and_task_thread_are_rejected() {
    let harness = Harness::with_github_api(Arc::new(FakeGitHub::default()));
    let workspace = harness.create_workspace(ALICE, "coding", None).await;
    let workspace_id = id_of(&workspace);
    connect(&harness, &workspace_id, "gh-token").await;

    let (status, _, body) = harness
        .send(
            "GET",
            &coding_url(&workspace_id, "/repos/bad%21owner/app/pull-requests"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let (status, _, body) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/repos/acme/app/pull-requests/7/task"),
            ALICE,
            Some(json!({ "thread_id": Uuid::now_v7().to_string() })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

// ---------------------------------------------------------------- GitHub App（#340）

/// 固定 RSA 私钥（仅测试；与 `roostbot-coding` 单测同一把）。
const TEST_RSA_KEY: &str = r"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDCwKq/ZrEQHja6
jM9P7KYT5IRUpExzzI0VIRPtU1LPdJULRg//n9hCljswUpQ+rhSrgO/IFhHvirmY
Vz6MKSxTM+sWYHCQbfYY/UETUVkbZaD0uNtdUXGb/7lU89sYt2vcx3uxEIxPEQC/
gfDCNRNBO67HKEHdCSWlkVotebztX+n2ad0pTazXLH4MQmndtCvr4RAHWGHkqOmb
kol4q2xDE3HKRJNBDQyO6mim9wL3GXHgbJc3dDy/p/Zxi5c5iY/dWX2tjfSAAmQL
xiW15j8zy21WsKFSNiWHpi1XuJbuNzADpa81UCrT0JSevg44khqkeP4nQHEj5hdn
86casLh9AgMBAAECggEAFwJqagi4/L2FG89NIxVDnfAOzm1G9xuAw7FPyGdizk3o
2hciBsKc62kSfygSicFJgeXO7qXk4pdSTDRqmGa47O+iY9drFTVYsSUiziR7UahV
NvSsPj9EG/k/rVDOXwI0xTXwYEAjQ6gvnXC9wERDDR7/DFquRW4yO3iL3fmXH7hT
QfQlC14eTj2F1sd1fCiKTAK4n3wANMMT2w9EaU4+59Q429VXJgkSEPQpRWNfJlRb
dbDVyvzBia2Q7naurEYfjQzBnX/QuvMBPK/CNOY+UuOqiQ9PXzxB2480o2+GJLgD
svieV66zPMNv8HVKmmzLldvvB+yJLcsIsMj/g2qkwQKBgQD3lOk7t7ybt4WIfLI8
ZJ9/qY180eDoO5wuzD9HYIGjH7lZR+ZzgXZnZS7rRJVla5uWYC6VQNmfIvJspAHc
EvWLCU48SpY1Jdu+2ebreumMBiDhzCQ9c479LeQtRpEcKpgN8n7YkCwR9oaJfwcy
6TTFe2JsJAtO16gADqr6G11tTQKBgQDJX+b1PTlUsNVorFFAbiLoWQofhIfZ6Xp5
vTP/uELn6pz1KfxtEXngtQP80hO0CXmADK4r5FXlLWKykUdOA5rvRB1JDG4Rt7m7
hZ5Ufjh4Bp7CzAywnzgQ2XmFhICpeQ+yHn+RGwGMw88g2WIuvDEg1ae/8MXxUmsK
KbfBL0Kf8QKBgA1T7tpQIc8gKggW7mFh6VQuBHfbtIfL7bR3OlDVWSU25/tua3F8
XqtiPwxbPM+g41dNBjTysMRoVTST/6WhP6akcZm9SijCSPoVMOEsVLY8/jgpjSnh
tqjad5YYXmdtw5G8pCd0W2r8InH0bKbI9xZKdhnsNs+fvGOEZp/gKT9hAoGBALWs
9ftOrwh/OSnkPLG6K3gfzIg+0ymAAOUQE3ejz4jYG577sCbeW2ylIuHWzbvhyGIE
Dqa+q9fFKIQdmY0Cp6cxdpJOyoblkIVjuUJVVbDDmDv6R4CZRMW+zmns7v72n3h9
F23cRXuvtJDYTkIHuvL6jwsVuB9N0hArLwL1FlChAoGAb1TDVvnnOvGXfEzy2UqA
klB4IK7Nav05D2BrFVdxp08Y5OwQignzU9/7AQAATHB7iMrP1KkEGVldz2dsiPy9
LFFs8X5hNp2XSHSgk+rgnGQYrpRpdmIROSUQDZMU0IALzA1293huvrJUE3ZJ69xo
D9B8bE0R/MR+PF+jLPf2Tlc=
-----END PRIVATE KEY-----";

#[derive(Debug, Default)]
struct FakeApp {
    token_calls: AtomicUsize,
    repo_checks: AtomicUsize,
    repo_forbidden: bool,
}

#[async_trait]
impl GitHubAppTransport for FakeApp {
    async fn create_installation_token(
        &self,
        _jwt: &str,
        installation_id: u64,
    ) -> Result<InstallationToken, CodingError> {
        self.token_calls.fetch_add(1, Ordering::Relaxed);
        Ok(InstallationToken {
            token: format!("inst-{installation_id}"),
            expires_at: Utc::now() + Duration::hours(1),
        })
    }

    async fn installation(
        &self,
        _jwt: &str,
        installation_id: u64,
    ) -> Result<Installation, CodingError> {
        Ok(Installation {
            id: installation_id,
            login: "acme-bot".to_owned(),
            repository_selection: Some("selected".to_owned()),
        })
    }

    async fn installation_for_repo(
        &self,
        _jwt: &str,
        _repo: &RepoSlug,
    ) -> Result<Installation, CodingError> {
        Ok(Installation {
            id: 42,
            login: "acme-bot".to_owned(),
            repository_selection: Some("selected".to_owned()),
        })
    }

    async fn check_repository(&self, _token: &str, _repo: &RepoSlug) -> Result<(), CodingError> {
        self.repo_checks.fetch_add(1, Ordering::Relaxed);
        if self.repo_forbidden {
            return Err(CodingError::Forbidden(
                "Resource not accessible by integration".to_owned(),
            ));
        }
        Ok(())
    }
}

fn app_auth(transport: Arc<FakeApp>) -> Arc<GitHubAppAuth> {
    let config = GitHubAppConfig::new(7, TEST_RSA_KEY).expect("测试私钥");
    Arc::new(
        GitHubAppAuth::new(config, transport, Arc::new(SystemClock)).expect("构造 GitHub App 授权"),
    )
}

#[tokio::test]
async fn app_installation_connects_and_routes_use_installation_token() {
    let github = Arc::new(FakeGitHub::default());
    let app = Arc::new(FakeApp::default());
    let harness = Harness::with_github_app(github.clone(), app_auth(app.clone()));
    let workspace = harness.create_workspace(ALICE, "coding-app", None).await;
    let workspace_id = id_of(&workspace);

    let (status, _, body) = harness
        .send(
            "PUT",
            &coding_url(&workspace_id, "/connection"),
            ALICE,
            Some(json!({ "mode": "app", "installation_id": 42, "repo": "acme/app" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["connected"], true);
    assert_eq!(body["mode"], "app");
    assert_eq!(body["login"], "acme-bot");
    let rendered = body.to_string();
    assert!(!rendered.contains("PRIVATE KEY"), "响应不能泄露私钥");
    assert!(
        !rendered.contains("inst-42"),
        "响应不能泄露 installation token"
    );
    assert_eq!(app.repo_checks.load(Ordering::Relaxed), 1);

    let (status, _, body) = harness
        .send(
            "GET",
            &coding_url(&workspace_id, "/connection"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["connected"], true);
    assert_eq!(body["mode"], "app");
    assert_eq!(body["login"], "acme-bot");

    let (status, _, list) = harness
        .send(
            "GET",
            &coding_url(&workspace_id, "/repos/acme/app/pull-requests"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        github.read_tokens.lock().expect("锁").as_slice(),
        ["inst-42"],
        "读路径必须用 installation token，而不是 PAT"
    );
}

#[tokio::test]
async fn app_repo_permission_error_is_forbidden_and_pat_fallback_still_works() {
    let app = Arc::new(FakeApp {
        repo_forbidden: true,
        ..FakeApp::default()
    });
    let harness = Harness::with_github_app(Arc::new(FakeGitHub::default()), app_auth(app));
    let workspace = harness
        .create_workspace(ALICE, "coding-app-denied", None)
        .await;
    let workspace_id = id_of(&workspace);

    let (status, _, body) = harness
        .send(
            "PUT",
            &coding_url(&workspace_id, "/connection"),
            ALICE,
            Some(json!({ "mode": "app", "installation_id": 42, "repo": "acme/private" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(code_of(&body), "github_forbidden");

    // PAT 兼容路径不受 app 配置影响。
    let connected = connect(&harness, &workspace_id, "gh-token").await;
    assert_eq!(connected["connected"], true);
    assert_eq!(connected["mode"], "pat");
    assert_eq!(connected["login"], "alice-gh");
}

#[tokio::test]
async fn app_mode_without_deployment_config_is_503() {
    let harness = Harness::with_github_api(Arc::new(FakeGitHub::default()));
    let workspace = harness.create_workspace(ALICE, "coding-no-app", None).await;
    let workspace_id = id_of(&workspace);

    let (status, _, body) = harness
        .send(
            "PUT",
            &coding_url(&workspace_id, "/connection"),
            ALICE,
            Some(json!({ "mode": "app", "installation_id": 42 })),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(code_of(&body), "github_app_unconfigured");
    assert!(
        !body.to_string().contains("PRIVATE KEY"),
        "错误体不能泄露私钥"
    );
}
