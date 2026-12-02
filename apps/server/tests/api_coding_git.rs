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
    created_pull_requests: Mutex<Vec<PullRequest>>,
}

fn assert_json(headers: &axum::http::HeaderMap, body: &Value) {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        content_type.starts_with("application/json"),
        "响应必须有 JSON Content-Type: {content_type:?}；body={body}"
    );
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
        number: u64,
    ) -> Result<PullRequest, CodingError> {
        self.created_pull_requests
            .lock()
            .expect("锁")
            .iter()
            .find(|pull| pull.number == number)
            .cloned()
            .ok_or(CodingError::NotFound)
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
        let pull = pull_request(42, &input);
        self.created_pull_requests
            .lock()
            .expect("锁")
            .push(pull.clone());
        Ok(pull)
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
    let (status, headers, body) = harness
        .send("GET", &coding_url(&workspace_id, "/status"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_json(&headers, &body);
    assert_eq!(body["cloned"], false);

    // clone → repos/acme/app。
    let (status, headers, cloned) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{cloned}");
    assert_json(&headers, &cloned);
    assert_eq!(cloned["repo"], "acme/app");
    assert_eq!(cloned["relative_path"], "repos/acme/app");
    assert_eq!(cloned["branch"], "main");
    assert_eq!(
        headers[header::CONTENT_LOCATION],
        format!("/api/v1/workspaces/{workspace_id}/coding/repos/acme/app/status")
    );

    // 再 clone 一次：不覆盖已有目录。
    let (status, headers, body) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_json(&headers, &body);
    assert_eq!(code_of(&body), "coding_conflict");

    // 建任务 worktree：独立 roostbot/<task>/<short-id> 分支。
    let (status, headers, worktree) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "task_id": "task-1", "base_ref": "main" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{worktree}");
    assert_json(&headers, &worktree);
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
    let (status, headers, committed) = harness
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
    assert_json(&headers, &committed);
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
    let (status, headers, pushed) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/push"),
            ALICE,
            Some(json!({ "worktree": worktree_path.to_string_lossy() })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pushed}");
    assert_json(&headers, &pushed);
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
    assert_json(&headers, &pr);
    assert_eq!(pr["number"], 42);
    assert_eq!(pr["url"], "https://github.com/acme/app/pull/42");
    assert_eq!(pr["head"], branch);
    let pr_location =
        format!("/api/v1/workspaces/{workspace_id}/coding/github/repos/acme/app/pull-requests/42");
    assert_eq!(headers[header::CONTENT_LOCATION], pr_location);
    // Content-Location 必须指向已注册、可读回刚创建 PR 的详情路由。
    let (status, headers, detail) = harness.send("GET", &pr_location, ALICE, None).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_json(&headers, &detail);
    assert_eq!(detail["repo"], "acme/app");
    assert_eq!(detail["pull_request"]["number"], 42);
    {
        let posted = api.created.lock().expect("锁");
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].title, "Task 1");
        assert_eq!(posted[0].body.as_deref(), Some("agent changes"));
        assert_eq!(posted[0].base, "main");
        assert_eq!(posted[0].head, branch);
    }

    // 清理 worktree + 本地分支；远端分支保留（不 force push / 不删远端）。
    let (status, headers, cleaned) = harness
        .send(
            "DELETE",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "worktree": worktree_path.to_string_lossy() })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{cleaned}");
    assert_json(&headers, &cleaned);
    assert_eq!(cleaned["worktree_removed"], true);
    assert_eq!(cleaned["branch_deleted"], true);
    assert!(!worktree_path.exists(), "worktree 目录应被删除");

    // 清理可以重试收敛：目录已不存在时仍继续删本地分支。
    let (status, headers, retried) = harness
        .send(
            "DELETE",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "worktree": worktree_path.to_string_lossy() })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{retried}");
    assert_json(&headers, &retried);
    assert_eq!(retried["worktree_removed"], false);
    assert_eq!(retried["branch_deleted"], false);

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

    // 受管 worktree 的 HEAD 指向 main：push 必须在跑 git 前拒绝。
    let (status, _, worktree) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "task_id": "main-wt", "base_ref": "main" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{worktree}");
    let worktree_path = PathBuf::from(worktree["path"].as_str().expect("path"));
    // 直接写 HEAD（不需要真的 checkout，主工作树还占着 main）。
    git(&worktree_path, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    let (status, headers, body) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/push"),
            ALICE,
            Some(json!({ "worktree": worktree_path.to_string_lossy() })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_json(&headers, &body);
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

    let (status, headers, body) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_json(&headers, &body);
    assert_eq!(code_of(&body), "github_not_connected");
}

#[tokio::test]
async fn commit_paths_do_not_include_other_staged_changes() {
    let upstream = Upstream::new();
    let harness = Harness::with_github_git(Arc::new(FakeGitHub::default()), upstream.base_url());
    let workspace = harness.create_workspace(ALICE, "coding-git", None).await;
    let workspace_id = id_of(&workspace);
    connect(&harness, &workspace_id).await;
    let (status, _, body) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _, worktree) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "task_id": "paths-1", "base_ref": "main" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{worktree}");
    let worktree_path = PathBuf::from(worktree["path"].as_str().expect("path"));

    std::fs::write(worktree_path.join("NOTES.md"), "only paths\n").expect("写 NOTES");
    std::fs::write(worktree_path.join("OTHER.md"), "staged earlier\n").expect("写 OTHER");
    // 模拟上一次请求留下的暂存内容：OTHER.md 已在 index 里。
    git(&worktree_path, &["add", "--", "OTHER.md"]);

    let (status, _, committed) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/commit"),
            ALICE,
            Some(json!({
                "worktree": worktree_path.to_string_lossy(),
                "message": "only NOTES",
                "paths": ["NOTES.md"],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{committed}");
    let commit = committed["commit"].as_str().expect("commit").to_owned();
    let output = Command::new("git")
        .current_dir(&worktree_path)
        .args(["show", "--name-only", "--format=", commit.as_str()])
        .output()
        .expect("git 可执行");
    assert!(output.status.success(), "{output:?}");
    let files = String::from_utf8_lossy(&output.stdout);
    assert!(files.contains("NOTES.md"), "提交应包含 NOTES.md: {files}");
    assert!(
        !files.contains("OTHER.md"),
        "显式 paths 不能带走其他已暂存文件: {files}"
    );
    // 其他暂存内容仍留在 index，留给下一次提交。
    let output = Command::new("git")
        .current_dir(&worktree_path)
        .args(["diff", "--cached", "--name-only"])
        .output()
        .expect("git 可执行");
    let staged = String::from_utf8_lossy(&output.stdout);
    assert!(
        staged.contains("OTHER.md"),
        "OTHER.md 应仍在暂存区: {staged}"
    );
}

#[tokio::test]
async fn invalid_task_id_cannot_generate_invalid_branch() {
    let upstream = Upstream::new();
    let harness = Harness::with_github_git(Arc::new(FakeGitHub::default()), upstream.base_url());
    let workspace = harness.create_workspace(ALICE, "coding-git", None).await;
    let workspace_id = id_of(&workspace);
    connect(&harness, &workspace_id).await;
    let (status, _, body) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // 字符集合法，但生成的分支含 `..`：必须在建目录前返回 400。
    let (status, _, body) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "task_id": "build..docs", "base_ref": "main" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // 单点仍然是合法 task_id。
    let (status, _, body) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "task_id": "build.docs", "base_ref": "main" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn worktree_from_another_repo_is_rejected() {
    let upstream = Upstream::new();
    let harness = Harness::with_github_git(Arc::new(FakeGitHub::default()), upstream.base_url());
    let workspace = harness.create_workspace(ALICE, "coding-git", None).await;
    let workspace_id = id_of(&workspace);
    connect(&harness, &workspace_id).await;
    let (status, _, body) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _, worktree) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "task_id": "repo-binding", "base_ref": "main" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{worktree}");
    let worktree_path = PathBuf::from(worktree["path"].as_str().expect("path"));

    // 同一个 worktree 拿到另一个仓库的接口上操作 → 400，而不是操作 acme/app。
    let other = format!("/api/v1/workspaces/{workspace_id}/coding/repos/acme/other");
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("{other}/commit"),
            ALICE,
            Some(json!({
                "worktree": worktree_path.to_string_lossy(),
                "message": "wrong repo",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn push_rejects_repo_local_pushurl_config() {
    let upstream = Upstream::new();
    let harness = Harness::with_github_git(Arc::new(FakeGitHub::default()), upstream.base_url());
    let workspace = harness.create_workspace(ALICE, "coding-git", None).await;
    let workspace_id = id_of(&workspace);
    connect(&harness, &workspace_id).await;
    let (status, _, body) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _, worktree) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "task_id": "pushurl", "base_ref": "main" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{worktree}");
    let worktree_path = PathBuf::from(worktree["path"].as_str().expect("path"));
    let root = workspace_root(&workspace);

    // agent 改仓库配置把 push 目标改到别处：写操作前应拒绝该配置。
    git(
        &root.join("repos").join("acme").join("app"),
        &["config", "remote.origin.pushurl", "file:///tmp/evil.git"],
    );
    let (status, _, body) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/push"),
            ALICE,
            Some(json!({ "worktree": worktree_path.to_string_lossy() })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("pushurl")
            || body.to_string().contains("pushurl"),
        "应说明仓库本地配置被拒绝: {body}"
    );
}

#[tokio::test]
async fn cleanup_without_task_record_refuses_unknown_branch() {
    let upstream = Upstream::new();
    let harness = Harness::with_github_git(Arc::new(FakeGitHub::default()), upstream.base_url());
    let workspace = harness.create_workspace(ALICE, "coding-git", None).await;
    let workspace_id = id_of(&workspace);
    connect(&harness, &workspace_id).await;
    let (status, _, body) = harness
        .send("POST", &coding_url(&workspace_id, "/clone"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _, worktree) = harness
        .send(
            "POST",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "task_id": "no-record", "base_ref": "main" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{worktree}");
    let worktree_path = PathBuf::from(worktree["path"].as_str().expect("path"));
    let branch = worktree["branch"].as_str().expect("branch").to_owned();
    let root = workspace_root(&workspace);
    let repo = root.join("repos").join("acme").join("app");

    // 目录已不存在、所有权记录也丢了，但本地分支还在：不能仅凭路径名删分支。
    std::fs::remove_dir_all(repo.join(".roostbot").join("tasks")).expect("删记录");
    std::fs::remove_dir_all(&worktree_path).expect("删 worktree");
    let (status, _, body) = harness
        .send(
            "DELETE",
            &coding_url(&workspace_id, "/worktrees"),
            ALICE,
            Some(json!({ "worktree": worktree_path.to_string_lossy() })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["detail"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("所有权记录"),
        "拒绝原因应明确是缺少所有权记录，而不是通用 400: {body}"
    );
    let output = Command::new("git")
        .args([
            "--git-dir",
            repo.join(".git").to_str().expect("git dir"),
            "rev-parse",
            "--verify",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .expect("git 可执行");
    assert!(output.status.success(), "没有所有权记录时分支不应被删除");
}
