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
use common::{ALICE, BOB, Harness, code_of, id_of};
use roostbot_coding::{
    CheckRun, CheckRuns, CodingError, GitHubApi, NewComment, PostedComment, PullRequest,
    PullRequestFile, RepoSlug, ReviewComment, Viewer,
};
use serde_json::{Value, json};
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
        _token: &str,
        _repo: &RepoSlug,
        _state: &str,
        _limit: usize,
    ) -> Result<Vec<PullRequest>, CodingError> {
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
