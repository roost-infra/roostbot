//! issue #333 契约测试：workspace 多仓库发现 / 当前 changes status / worktree diff，
//! 以及 create review 的 `repo_path` 必填契约。
//!
//! 与 `api_workspaces.rs` 一样离网：内存存储 + 临时 `data_dir`，git 仓库真的落盘。

mod common;

use std::path::Path;

use axum::http::{StatusCode, header};
use common::{ALICE, Harness};
use serde_json::{Value, json};

fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git 可执行");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir");
    git(dir, &["init", "-q"]);
    git(dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

fn repo_path<'a>(repos: &'a Value, path: &str) -> &'a Value {
    repos
        .as_array()
        .expect("repos 必须是裸数组")
        .iter()
        .find(|repo| repo["path"] == path)
        .unwrap_or_else(|| panic!("缺少 repo {path}: {repos}"))
}

#[tokio::test]
async fn workspace_git_changes_contract() {
    let harness = Harness::new();
    let workspace = harness.create_workspace(ALICE, "git-work", None).await;
    let workspace_id = workspace["id"].as_str().expect("workspace id");
    let root = workspace["root_path"].as_str().expect("root_path");

    let repo_a = Path::new(root).join("repo-a");
    let repo_b = Path::new(root).join("repo-b");
    init_repo(&repo_a);
    init_repo(&repo_b);
    std::fs::write(repo_a.join("a.txt"), "one\n").expect("write");
    commit_all(&repo_a, "a");
    std::fs::write(repo_b.join("b.txt"), "b\n").expect("commit");
    commit_all(&repo_b, "b");

    // repo-a 有未提交改动；repo-b 干净。
    std::fs::write(repo_a.join("a.txt"), "one\ntwo\n").expect("write");
    std::fs::create_dir_all(Path::new(root).join("data")).expect("mkdir");

    // GET /repos：两个仓库都被发现，非 git 目录不出现。
    let (status, headers, repos) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/repos"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(repos.as_array().expect("裸数组").len(), 2);
    let a = repo_path(&repos, "repo-a");
    assert_eq!(a["name"], "repo-a");
    assert_eq!(a["branch"], "main");
    assert!(a["dirty"].as_bool().expect("dirty"));
    assert_eq!(a["changed_count"], 1);
    let b = repo_path(&repos, "repo-b");
    assert!(!b["dirty"].as_bool().expect("dirty"));
    assert_eq!(b["changed_count"], 0);

    // GET /git/status：worktree 的未提交改动可见，不需要 base ref。
    let status_uri = format!("/api/v1/workspaces/{workspace_id}/git/status?repo=repo-a");
    let (status, _, body) = harness.send("GET", &status_uri, ALICE, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["repo"], "repo-a");
    assert_eq!(body["branch"], "main");
    assert!(body["dirty"].as_bool().expect("dirty"));
    assert!(!body["truncated"].as_bool().expect("truncated"));
    let files = body["files"].as_array().expect("files 数组");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "a.txt");
    assert_eq!(files[0]["status"], "modified");
    assert_eq!(files[0]["additions"], 1);
    assert_eq!(files[0]["deletions"], 0);
    assert!(!files[0]["untracked"].as_bool().expect("untracked"));

    // GET /git/diff：未提交改动直接给 unified diff。
    let diff_uri = format!("/api/v1/workspaces/{workspace_id}/git/diff?repo=repo-a&path=a.txt");
    let (status, headers, diff) = harness.send("GET", &diff_uri, ALICE, None).await;
    assert_eq!(status, StatusCode::OK, "{diff}");
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(diff["repo"], "repo-a");
    assert_eq!(diff["path"], "a.txt");
    assert_eq!(diff["status"], "modified");
    assert!(
        diff["patch"].as_str().expect("patch").contains("+two"),
        "{diff}"
    );

    // repo-a 的改动不会串到 repo-b。
    let (status, _, other) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/git/status?repo=repo-b"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(other["files"].as_array().expect("files").is_empty());

    // 非 git workspace：空数组而不是报错。
    let empty = harness.create_workspace(ALICE, "empty-work", None).await;
    let empty_id = empty["id"].as_str().expect("id");
    let (status, _, repos) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{empty_id}/repos"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(repos.as_array().expect("裸数组").is_empty());
}

/// `POST /code-reviews` 的 `repo_path` 契约：必填、workspace 内 git 仓库根相对路径；
/// 根仓库显式传 `.`，省略或空值返回 400（旧客户端默认 `.` 的行为已移除）。
#[tokio::test]
async fn create_review_requires_repo_path_contract() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "review-repo-path", None)
        .await;
    let workspace_id = workspace["id"].as_str().expect("workspace id");
    let root = Path::new(workspace["root_path"].as_str().expect("root_path"));

    // workspace 根本身就是 git 仓库：根仓库的 repo_path 是 `.`。
    init_repo(root);
    std::fs::write(root.join("note.txt"), "one\n").expect("write");
    commit_all(root, "base");
    std::fs::write(root.join("note.txt"), "one\ntwo\n").expect("write");
    commit_all(root, "head");

    let (status, headers, thread) = harness
        .send(
            "POST",
            "/api/v1/threads",
            ALICE,
            Some(json!({ "title": "review" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建线程失败: {thread}");
    assert!(headers.get(header::CONTENT_LOCATION).is_some());
    let thread_id = thread["id"].as_str().expect("thread id").to_owned();
    let uri = format!("/api/v1/workspaces/{workspace_id}/code-reviews");

    // 省略 repo_path / 空串 / 纯空白：400，旧客户端会撞上这条不兼容变化。
    for body in [
        json!({ "thread_id": thread_id, "base_ref": "HEAD~1", "head_sha": "HEAD" }),
        json!({ "thread_id": thread_id, "base_ref": "HEAD~1", "head_sha": "HEAD", "repo_path": "" }),
        json!({ "thread_id": thread_id, "base_ref": "HEAD~1", "head_sha": "HEAD", "repo_path": "   " }),
    ] {
        let (status, _, error) = harness.send("POST", &uri, ALICE, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["detail"]["message"], "repo_path 必填", "{error}");
    }

    // 根仓库显式传 `.`：201 + Content-Location，响应的 repo_path 是 `.`。
    let (status, headers, review) = harness
        .send(
            "POST",
            &uri,
            ALICE,
            Some(json!({
                "thread_id": thread_id,
                "repo_path": ".",
                "base_ref": "HEAD~1",
                "head_sha": "HEAD",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{review}");
    assert_eq!(review["repo_path"], ".");
    let expected_location = format!(
        "/api/v1/workspaces/{workspace_id}/code-reviews/{}",
        review["id"].as_str().expect("review id")
    );
    assert_eq!(
        headers
            .get(header::CONTENT_LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some(expected_location.as_str())
    );

    // 路径存在但不是 git 仓库根目录：400。
    std::fs::create_dir_all(root.join("plain")).expect("mkdir");
    let (status, _, error) = harness
        .send(
            "POST",
            &uri,
            ALICE,
            Some(json!({
                "thread_id": thread_id,
                "repo_path": "plain",
                "base_ref": "HEAD~1",
                "head_sha": "HEAD",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(
        error["detail"]["message"], "repo_path 不是工作区内的 git 仓库根目录",
        "{error}"
    );
}
