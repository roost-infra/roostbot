//! 契约测试：coding 写闭环（issue #340）。
//!
//! 全部离网：GitHub REST 用假实现，git 上游是临时裸仓库（`file://`）。断言口径
//! 仍是状态码 + 响应体 + 关键响应头（AGENTS.md 第 6 条）。

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::{StatusCode, header};
use common::{ALICE, Harness, code_of, id_of};
use roostbot_coding::{
    CheckRuns, CodingError, GitHubApi, NewComment, NewPullRequest, PostedComment, PullRequest,
    PullRequestFile, RepoSlug, ReviewComment, Viewer,
};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
struct PostedPr {
    title: String,
    body: Option<String>,
    base: String,
    head: String,
}

#[derive(Debug, Default)]
struct FakeGitHub {
    created: Mutex<Vec<PostedPr>>,
}

fn pull_request(number: u64, input: &NewPullRequest<'_>) -> PullRequest {
    PullRequest {
        number,
        title: input.title.to_owned(),
        state: "open".to_owned(),
        draft: false,
        author: Some("alice-gh".to_owned()),
        body: input.body.map(str::to_owned),
        head_ref: input.head.to_owned(),
        head_sha: "f00dbabe".to_owned(),
        base_ref: input.base.to_owned(),
        html_url: format!("https://github.com/acme/app/pull/{number}"),
        created_at: None,
        updated_at: None,
        merged_at: None,
    }
}

#[async_trait]
impl GitHubApi for FakeGitHub {
    async fn viewer(&self, token: &str) -> Result<Viewer, CodingError> {
        if token == "gh-token" {
            Ok(Viewer {
                login: "alice-gh".to_owned(),
            })
        } else {
            Err(CodingError::Unauthorized)
        }
    }

    async fn list_pull_requests(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        _state: &str,
        _limit: usize,
    ) -> Result<Vec<PullRequest>, CodingError> {
        Ok(Vec::new())
    }

    async fn pull_request(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        _number: u64,
    ) -> Result<PullRequest, CodingError> {
        Err(CodingError::NotFound)
    }

    async fn pull_request_files(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        _number: u64,
    ) -> Result<Vec<PullRequestFile>, CodingError> {
        Ok(Vec::new())
    }

    async fn review_comments(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        _number: u64,
    ) -> Result<Vec<ReviewComment>, CodingError> {
        Ok(Vec::new())
    }

    async fn check_runs(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        _sha: &str,
    ) -> Result<CheckRuns, CodingError> {
        Ok(CheckRuns::from_checks(0, Vec::new()))
    }

    async fn create_comment(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        _number: u64,
        _input: NewComment<'_>,
    ) -> Result<PostedComment, CodingError> {
        Err(CodingError::Forbidden("read only".to_owned()))
    }

    async fn create_pull_request(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        input: NewPullRequest<'_>,
    ) -> Result<PullRequest, CodingError> {
        self.created.lock().expect("锁").push(PostedPr {
            title: input.title.to_owned(),
            body: input.body.map(str::to_owned),
            base: input.base.to_owned(),
            head: input.head.to_owned(),
        });
        Ok(pull_request(42, &input))
    }
}

/// 临时 git 上游：`<dir>/acme/app.git` 是裸仓库，`file://<dir>` 即 git base。
struct Upstream {
    dir: tempfile::TempDir,
}

impl Upstream {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("上游临时目录");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).expect("建工作目录");
        git(&work, &["init", "-b", "main"]);
        std::fs::write(work.join("README.md"), "hello\n").expect("写文件");
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-m", "init"]);
        let bare = dir.path().join("acme").join("app.git");
        std::fs::create_dir_all(bare.parent().expect("父目录")).expect("建 acme");
        git(
            dir.path(),
            &[
                "clone",
                "--bare",
                work.to_str().expect("utf8"),
                bare.to_str().expect("utf8"),
            ],
        );
        Self { dir }
    }

    fn base_url(&self) -> String {
        format!("file://{}", self.dir.path().display())
    }

    fn bare_path(&self) -> PathBuf {
        self.dir.path().join("acme").join("app.git")
    }
}

fn git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git 可执行");
    assert!(
        output.status.success(),
        "git {args:?} 失败: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn coding_url(workspace_id: &str, suffix: &str) -> String {
    format!("/api/v1/workspaces/{workspace_id}/coding/repos/acme/app{suffix}")
}

async fn connect(harness: &Harness, workspace_id: &str) {
    let (status, _, body) = harness
        .send(
            "PUT",
            &format!("/api/v1/workspaces/{workspace_id}/coding/github/connection"),
            ALICE,
            Some(json!({ "token": "gh-token" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn workspace_root(workspace: &Value) -> PathBuf {
    PathBuf::from(workspace["root_path"].as_str().expect("root_path"))
}

#[tokio::test]
async fn clone_worktree_commit_push_pr_and_cleanup() {
    let upstream = Upstream::new();
    let api = Arc::new(FakeGitHub::default());
    let harness = Harness::with_github_git(api.clone(), upstream.base_url());
    let workspace = harness.create_workspace(ALICE, "coding-git", None).await;
    let workspace_id = id_of(&workspace);
    connect(&harness, &workspace_id).await;

    // 还没 clone。
    let (status, _, body) = harness
        .send("GET", &coding_url(&workspace_id, "/status"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cloned"], false);

    // clone → repos/acme/app。
    let (status, headers, cloned) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{cloned}");
    assert_eq!(cloned["repo"], "acme/app");
    assert_eq!(cloned["relative_path"], "repos/acme/app");
    assert_eq!(cloned["branch"], "main");
    assert_eq!(
        headers[header::CONTENT_LOCATION],
        format!("/api/v1/workspaces/{workspace_id}/coding/repos/acme/app/status")
    );

    // 再 clone 一次：不覆盖已有目录。
    let (status, _, body) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "coding_conflict");

    // 建任务 worktree：独立 roostbot/<task>/<short-id> 分支。
    let (status, _, worktree) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "task_id": "task-1", "base_ref": "main" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{worktree}");
    let branch = worktree["branch"].as_str().expect("branch").to_owned();
    assert!(branch.starts_with("roostbot/task-1/"), "{branch}");
    let worktree_path = PathBuf::from(worktree["path"].as_str().expect("path"));
    assert!(
        worktree_path.join("README.md").exists(),
        "worktree 已 checkout"
    );
    assert!(
        worktree["relative_path"]
            .as_str()
            .expect("relative_path")
            .contains(".roostbot/worktrees/")
    );

    // agent 改代码 → commit。
    std::fs::write(worktree_path.join("NOTES.md"), "changed by agent\n").expect("写改动");
    let (status, _, committed) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/commit"),
            ALICE,
            Some(json!({
                "worktree": worktree_path.to_string_lossy(),
                "message": "feat: task-1 change",
                "paths": ["NOTES.md"],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{committed}");
    assert_eq!(committed["branch"], branch);
    assert_eq!(
        committed["commit"].as_str().expect("commit").len(),
        40,
        "返回完整 commit sha"
    );

    // 空提交被拒绝。
    let (status, _, body) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/commit"),
            ALICE,
            Some(json!({
                "worktree": worktree_path.to_string_lossy(),
                "message": "empty",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // push → 本地裸仓库真的出现该分支。
    let (status, _, pushed) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/push"),
            ALICE,
            Some(json!({ "worktree": worktree_path.to_string_lossy() })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pushed}");
    assert_eq!(pushed["branch"], branch);
    let output = Command::new("git")
        .args([
            "--git-dir",
            upstream.bare_path().to_str().expect("utf8"),
            "rev-parse",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .expect("git 可执行");
    assert!(
        output.status.success(),
        "上游没有收到分支: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // 开 PR：head 从 worktree 推导。
    let (status, headers, pr) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/pull-requests"),
            ALICE,
            Some(json!({
                "title": "Task 1",
                "body": "agent changes",
                "base": "main",
                "worktree": worktree_path.to_string_lossy(),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{pr}");
    assert_eq!(pr["number"], 42);
    assert_eq!(pr["url"], "https://github.com/acme/app/pull/42");
    assert_eq!(pr["head"], branch);
    assert_eq!(
        headers[header::CONTENT_LOCATION],
        format!("/api/v1/workspaces/{workspace_id}/coding/repos/acme/app/pull-requests/42")
    );
    {
        let posted = api.created.lock().expect("锁");
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].title, "Task 1");
        assert_eq!(posted[0].body.as_deref(), Some("agent changes"));
        assert_eq!(posted[0].base, "main");
        assert_eq!(posted[0].head, branch);
    }

    // 清理 worktree + 本地分支；远端分支保留（不 force push / 不删远端）。
    let (status, _, cleaned) = harness
        .send(
            "DELETE",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "worktree": worktree_path.to_string_lossy() })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{cleaned}");
    assert_eq!(cleaned["worktree_removed"], true);
    assert_eq!(cleaned["branch_deleted"], true);
    assert!(!worktree_path.exists(), "worktree 目录应被删除");

    let (status, _, body) = harness
        .send("GET", &coding_url(&workspace_id, "/status"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cloned"], true);
    assert!(
        body["worktrees"]
            .as_array()
            .expect("worktrees")
            .iter()
            .all(|wt| wt["branch"] != branch),
        "清理后 status 不应再有该分支: {body}"
    );
}

#[tokio::test]
async fn push_rejects_main_branch() {
    let upstream = Upstream::new();
    let api = Arc::new(FakeGitHub::default());
    let harness = Harness::with_github_git(api, upstream.base_url());
    let workspace = harness.create_workspace(ALICE, "coding-git", None).await;
    let workspace_id = id_of(&workspace);
    connect(&harness, &workspace_id).await;
    let (status, _, body) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let root = workspace_root(&workspace);

    // 手工造一个位于受管目录、但分支是 main 的工作树：push 必须在跑 git 前拒绝。
    let worktree = root.join(".roostbot").join("worktrees").join("main-wt");
    std::fs::create_dir_all(&worktree).expect("建目录");
    git(&worktree, &["init", "-b", "main"]);

    let (status, _, body) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/push"),
            ALICE,
            Some(json!({ "worktree": worktree.to_string_lossy() })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let detail = body["detail"]["message"]
        .as_str()
        .or_else(|| body["detail"].as_str())
        .unwrap_or_default();
    assert!(
        detail.contains("main"),
        "拒绝原因要能看出来是 main 分支: {body}"
    );
}

#[tokio::test]
async fn clone_requires_connection() {
    let upstream = Upstream::new();
    let harness = Harness::with_github_git(Arc::new(FakeGitHub::default()), upstream.base_url());
    let workspace = harness.create_workspace(ALICE, "coding-git", None).await;
    let workspace_id = id_of(&workspace);

    let (status, _, body) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "github_not_connected");
}
