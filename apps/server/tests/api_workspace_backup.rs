//! issue #20 契约测试：工作区文件备份 / 状态 / 恢复（manifest + 内容寻址 blob）。
//!
//! 与 `api_workspace_files_advanced.rs` 同一套离网夹具：内存存储 + 临时
//! `data_dir`，文件真的落盘、blob 真的进 `<data_dir>/blobs/`。
//!
//! 三条接口的响应形状照 dsalpha：
//! - `POST .../files/backup` → `{workspace_id, synced, skipped, deleted, errors,
//!   oversized, total_size, max_file_bytes, unsaved[], unsaved_count}`；
//! - `GET .../files/backup-status` → `{workspace_id, backed_up[], modified[],
//!   untracked[], total_backed_up_size, restore_offered_at, restore_incomplete,
//!   last_backed_up_at}`；
//! - `POST .../files/restore-choice` → `{workspace_id, choice, restored, failed[],
//!   restore_incomplete, restore_offered_at}`。

mod common;

use std::path::PathBuf;

use axum::http::StatusCode;
use common::{ALICE, BOB, Harness, code_of, id_of};
use serde_json::{Value, json};

/// 工作区在控制面磁盘上的根目录（服务端算出来的那个）。
fn root_of(workspace: &Value) -> PathBuf {
    PathBuf::from(
        workspace["root_path"]
            .as_str()
            .expect("workspace 必须带 root_path"),
    )
}

async fn backup(harness: &Harness, token: &str, workspace_id: &str) -> (StatusCode, Value) {
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/files/backup"),
            token,
            None,
        )
        .await;
    (status, body)
}

async fn backup_status(harness: &Harness, token: &str, workspace_id: &str) -> (StatusCode, Value) {
    let (status, _, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files/backup-status"),
            token,
            None,
        )
        .await;
    (status, body)
}

async fn restore_choice(
    harness: &Harness,
    token: &str,
    workspace_id: &str,
    choice: &str,
) -> (StatusCode, Value) {
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/files/restore-choice"),
            token,
            Some(json!({ "choice": choice })),
        )
        .await;
    (status, body)
}

fn as_strings(value: &Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} 必须是数组: {value}"))
        .iter()
        .map(|item| item.as_str().expect("数组元素是字符串").to_owned())
        .collect()
}

// ---------------------------------------------------------------- 备份

#[tokio::test]
async fn backup_route_saves_files_and_reports_counts() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "备份工作区", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    harness
        .write_file(ALICE, &workspace_id, "docs/a.md", "# a")
        .await;
    harness.write_file(ALICE, &workspace_id, "b.txt", "b").await;

    let (status, body) = backup(&harness, ALICE, &workspace_id).await;
    assert_eq!(status, StatusCode::OK, "备份应成功: {body}");
    assert_eq!(body["workspace_id"], workspace_id);
    assert_eq!(body["synced"], 2);
    assert_eq!(body["skipped"], 0);
    assert_eq!(body["deleted"], 0);
    assert_eq!(body["errors"], 0);
    assert_eq!(body["oversized"], 0);
    assert_eq!(body["total_size"], 4, "`# a` + `b`");
    assert!(
        body["max_file_bytes"].as_u64().is_some(),
        "默认单文件上限必须报到响应里"
    );
    assert_eq!(body["unsaved"], json!([]));
    assert_eq!(body["unsaved_count"], 0);

    // 真的落到了内容寻址目录：`<data_dir>/blobs/<前两位>/<sha256>`。
    let blobs = std::fs::read_dir(harness.path("blobs"))
        .expect("blobs 目录应存在")
        .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
        .count();
    assert_eq!(blobs, 2, "两份不同内容应有两个 blob");

    // 第二次是增量的：全部 skip，不重写 blob。
    let (status, body) = backup(&harness, ALICE, &workspace_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["synced"], 0);
    assert_eq!(body["skipped"], 2);
    assert_eq!(body["deleted"], 0);
}

#[tokio::test]
async fn backup_only_moves_changed_files() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "增量工作区", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    harness
        .write_file(ALICE, &workspace_id, "keep.txt", "keep")
        .await;
    harness
        .write_file(ALICE, &workspace_id, "change.txt", "before")
        .await;
    let (status, _) = backup(&harness, ALICE, &workspace_id).await;
    assert_eq!(status, StatusCode::OK);

    harness
        .write_file(ALICE, &workspace_id, "change.txt", "after-changed")
        .await;
    let (status, body) = backup(&harness, ALICE, &workspace_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["synced"], 1, "只搬变化的那一个");
    assert_eq!(body["skipped"], 1);
    assert_eq!(body["deleted"], 0);
    assert_eq!(body["total_size"], 4 + 13);
}

#[tokio::test]
async fn backup_prunes_files_deleted_from_the_workspace() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "删除对账", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    harness.write_file(ALICE, &workspace_id, "a.txt", "a").await;
    harness.write_file(ALICE, &workspace_id, "b.txt", "b").await;
    backup(&harness, ALICE, &workspace_id).await;

    let (status, _, _) = harness
        .send(
            "DELETE",
            &format!("/api/v1/workspaces/{workspace_id}/files?path=b.txt"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, body) = backup(&harness, ALICE, &workspace_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["deleted"], 1);
    let (_, status_body) = backup_status(&harness, ALICE, &workspace_id).await;
    assert_eq!(as_strings(&status_body, "backed_up"), vec!["a.txt"]);
    assert_eq!(status_body["total_backed_up_size"], 1);
}

#[tokio::test]
async fn backup_skips_internal_and_dependency_dirs() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "跳过内部目录", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    harness.write_file(ALICE, &workspace_id, "a.txt", "a").await;
    let root = root_of(&workspace);
    for (dir, name) in [
        (".agents/user", "prefs.md"),
        (".roboroot", "state.json"),
        (".git", "HEAD"),
        ("node_modules/pkg", "index.js"),
        ("__pycache__", "x.pyc"),
    ] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join(name), b"internal").unwrap();
    }

    let (status, body) = backup(&harness, ALICE, &workspace_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["synced"], 1, "只备份用户文件: {body}");
    let (_, status_body) = backup_status(&harness, ALICE, &workspace_id).await;
    assert_eq!(as_strings(&status_body, "untracked"), Vec::<String>::new());
    assert_eq!(as_strings(&status_body, "backed_up"), vec!["a.txt"]);
}

#[tokio::test]
async fn backup_rejects_other_users_workspace() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "私有工作区", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    let (status, body) = backup(&harness, BOB, &workspace_id).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "不泄露存在性: {body}");
}

// ---------------------------------------------------------------- 状态

#[tokio::test]
async fn backup_status_classifies_backed_up_modified_untracked() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "状态分类", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    harness
        .write_file(ALICE, &workspace_id, "unchanged.txt", "same")
        .await;
    harness
        .write_file(ALICE, &workspace_id, "changed.txt", "before")
        .await;
    backup(&harness, ALICE, &workspace_id).await;

    harness
        .write_file(ALICE, &workspace_id, "changed.txt", "after-changed")
        .await;
    harness
        .write_file(ALICE, &workspace_id, "new.txt", "new")
        .await;

    let (status, body) = backup_status(&harness, ALICE, &workspace_id).await;
    assert_eq!(status, StatusCode::OK, "状态应成功: {body}");
    assert_eq!(body["workspace_id"], workspace_id);
    assert_eq!(as_strings(&body, "backed_up"), vec!["unchanged.txt"]);
    assert_eq!(as_strings(&body, "modified"), vec!["changed.txt"]);
    assert_eq!(as_strings(&body, "untracked"), vec!["new.txt"]);
    assert_eq!(body["total_backed_up_size"], 10);
    assert!(body["last_backed_up_at"].is_string());
    assert!(body["restore_offered_at"].is_null());
    assert_eq!(body["restore_incomplete"], false);
}

#[tokio::test]
async fn backup_status_reports_mirror_when_folder_is_gone() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "目录不在", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    harness.write_file(ALICE, &workspace_id, "a.txt", "a").await;
    backup(&harness, ALICE, &workspace_id).await;
    std::fs::remove_dir_all(root_of(&workspace)).unwrap();

    let (status, body) = backup_status(&harness, ALICE, &workspace_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        as_strings(&body, "backed_up"),
        vec!["a.txt"],
        "目录不在时清单即事实"
    );
    assert_eq!(as_strings(&body, "modified"), Vec::<String>::new());
    assert_eq!(as_strings(&body, "untracked"), Vec::<String>::new());
}

// ---------------------------------------------------------------- 恢复选择

#[tokio::test]
async fn missing_folder_offers_restore_then_snapshot_writes_files_back() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "快照恢复", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    harness
        .write_file(ALICE, &workspace_id, "docs/a.md", "# a")
        .await;
    harness.write_file(ALICE, &workspace_id, "b.txt", "b").await;
    let (status, _) = backup(&harness, ALICE, &workspace_id).await;
    assert_eq!(status, StatusCode::OK);

    let root = root_of(&workspace);
    std::fs::remove_dir_all(&root).unwrap();

    // 目录整块没了：备份既不 prune 也不报错，而是置"恢复待选择"。
    let (status, body) = backup(&harness, ALICE, &workspace_id).await;
    assert_eq!(status, StatusCode::OK, "held 也是 200: {body}");
    assert_eq!(body["deleted"], 0);
    assert_eq!(body["synced"], 0);
    let (_, status_body) = backup_status(&harness, ALICE, &workspace_id).await;
    assert!(
        status_body["restore_offered_at"].is_string(),
        "应置恢复选择标记: {status_body}"
    );

    let (status, body) = restore_choice(&harness, ALICE, &workspace_id, "snapshot").await;
    assert_eq!(status, StatusCode::OK, "恢复应成功: {body}");
    assert_eq!(body["choice"], "snapshot");
    assert_eq!(body["restored"], 2);
    assert_eq!(body["failed"], json!([]));
    assert_eq!(body["restore_incomplete"], false);
    assert!(body["restore_offered_at"].is_null());
    assert_eq!(std::fs::read(root.join("docs/a.md")).unwrap(), b"# a");
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"b");

    // 恢复后状态必须认账（stamp 已刷新，不报 modified）。
    let (_, status_body) = backup_status(&harness, ALICE, &workspace_id).await;
    assert_eq!(
        as_strings(&status_body, "backed_up"),
        vec!["b.txt", "docs/a.md"]
    );
    assert_eq!(as_strings(&status_body, "modified"), Vec::<String>::new());
}

#[tokio::test]
async fn empty_folder_choice_keeps_folder_and_backup_follows_it() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "保留空目录", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    harness.write_file(ALICE, &workspace_id, "a.txt", "a").await;
    backup(&harness, ALICE, &workspace_id).await;
    let root = root_of(&workspace);
    std::fs::remove_dir_all(&root).unwrap();
    backup(&harness, ALICE, &workspace_id).await;

    let (status, body) = restore_choice(&harness, ALICE, &workspace_id, "empty_folder").await;
    assert_eq!(status, StatusCode::OK, "选择应成功: {body}");
    assert_eq!(body["choice"], "empty_folder");
    assert_eq!(body["restored"], 0);
    assert_eq!(body["failed"], json!([]));
    assert!(body["restore_offered_at"].is_null());
    assert!(root.is_dir(), "empty_folder 把目录当作空的回来了");
    assert_eq!(
        std::fs::read_dir(&root).unwrap().count(),
        0,
        "empty_folder 不写任何文件"
    );

    // 标记已消费：下一次备份跟着空目录 prune（这是"备份跟着文件夹走"）。
    let (status, body) = backup(&harness, ALICE, &workspace_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["deleted"], 1, "清单应被 prune: {body}");
    assert_eq!(body["total_size"], 0);
}

#[tokio::test]
async fn restore_choice_without_offer_is_conflict() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "无待选择", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    harness.write_file(ALICE, &workspace_id, "a.txt", "a").await;
    backup(&harness, ALICE, &workspace_id).await;

    let (status, body) = restore_choice(&harness, ALICE, &workspace_id, "snapshot").await;
    assert_eq!(status, StatusCode::CONFLICT, "没有待选择必须 409: {body}");
    assert_eq!(code_of(&body), "no_restore_offer");

    // 第二个标签页：标记已经被消费，再选一次也 409。
    std::fs::remove_dir_all(root_of(&workspace)).unwrap();
    backup(&harness, ALICE, &workspace_id).await;
    let (status, _) = restore_choice(&harness, ALICE, &workspace_id, "snapshot").await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = restore_choice(&harness, ALICE, &workspace_id, "empty_folder").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code_of(&body), "no_restore_offer");
}

#[tokio::test]
async fn restore_choice_rejects_other_users_workspace() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "别人的恢复", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    let (status, body) = restore_choice(&harness, BOB, &workspace_id, "snapshot").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "不泄露存在性: {body}");
}

#[tokio::test]
async fn restore_choice_rejects_unknown_choice() {
    let harness = Harness::new();
    let workspace = harness
        .create_workspace(ALICE, "非法选择", Some("workspace_write"))
        .await;
    let workspace_id = id_of(&workspace);
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/files/restore-choice"),
            ALICE,
            Some(json!({ "choice": "yolo" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code_of(&body), "invalid_body");
}
