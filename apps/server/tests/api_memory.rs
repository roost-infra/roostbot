//! 批次 8b 契约测试：记忆的挂载点模型（`.agents/user` / `.agents/workspace`）。
//!
//! 三条验收（批次文档 §5）：
//! - 写 `.agents/user/a.md` → **新工作区（等价于新线程）** 读得到；**另一个用户读不到**；
//! - 超过 256 KiB 单条 / 8 MiB user 层总计 → 4xx 且错误可读；
//! - `.agents/` 之外仍走工作区后端（普通文件行为不变）。

mod common;

use axum::http::StatusCode;
use roostbot_store::MemoryLimits;
use serde_json::json;

use common::{ALICE, ALICE_ID, BOB, BOB_ID, Harness, code_of, entry_paths, id_of};

async fn memory_list(harness: &Harness, token: &str, uri: &str) -> (StatusCode, serde_json::Value) {
    let (status, _, body) = harness.send("GET", uri, token, None).await;
    (status, body)
}

#[tokio::test]
async fn user_memory_survives_new_workspace_and_is_invisible_to_other_users() {
    let harness = Harness::new();
    let alice_ws = id_of(&harness.create_workspace(ALICE, "alice-main", None).await);

    let (status, body) = harness
        .write_file(ALICE, &alice_ws, ".agents/user/a.md", "alice 的偏好")
        .await;
    assert_eq!(status, StatusCode::OK, "写用户记忆失败: {body}");

    // 同一用户的新工作区（= 新线程所在的另一间工作区）能读到：用户层跨工作区。
    let alice_ws2 = id_of(&harness.create_workspace(ALICE, "alice-second", None).await);
    let (status, body) = harness
        .read_file(ALICE, &alice_ws2, ".agents/user/a.md")
        .await;
    assert_eq!(status, StatusCode::OK, "新工作区应读到用户记忆: {body}");
    assert_eq!(body["content"], "alice 的偏好");

    // 另一个用户读不到：他的根是另一个目录，路径直接 404（不区分"不存在"与"无权"）。
    let bob_ws = id_of(&harness.create_workspace(BOB, "bob-main", None).await);
    let (status, body) = harness.read_file(BOB, &bob_ws, ".agents/user/a.md").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "跨用户读记忆必须 404: {body}"
    );

    // 只读浏览 API 同样按 principal 取根。
    let (status, body) = memory_list(&harness, ALICE, "/api/v1/memory/user/read?path=a.md").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "alice 的偏好");
    assert_eq!(body["scope"], "user");

    let (status, body) = memory_list(&harness, BOB, "/api/v1/memory/user/read?path=a.md").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "bob 读不到 alice 的记忆: {body}"
    );

    let (_, body) = memory_list(&harness, ALICE, "/api/v1/memory/user").await;
    assert_eq!(entry_paths(&body), vec!["a.md"]);
    let (_, body) = memory_list(&harness, BOB, "/api/v1/memory/user").await;
    assert!(entry_paths(&body).is_empty(), "bob 的记忆层应为空: {body}");

    // 落盘位置由服务端按 principal 决定：不在工作区目录里。
    assert!(
        harness.path(&format!("memory/{ALICE_ID}/a.md")).exists(),
        "用户记忆应落在 <data_dir>/memory/<user>/"
    );
    let bob_memory = harness.path(&format!("memory/{BOB_ID}"));
    assert!(
        !bob_memory.join("a.md").exists(),
        "bob 的记忆目录里不应有 alice 的文件: {}",
        bob_memory.display()
    );
}

#[tokio::test]
async fn single_entry_over_256_kib_is_rejected_as_memory_full() {
    let harness = Harness::new();
    let ws = id_of(&harness.create_workspace(ALICE, "alice-main", None).await);

    // 恰好 256 KiB 允许（上限是闭区间）。
    let exact = "x".repeat(256 * 1024);
    let (status, body) = harness
        .write_file(ALICE, &ws, ".agents/user/exact.md", &exact)
        .await;
    assert_eq!(status, StatusCode::OK, "256 KiB 应允许: {body}");

    // 多 1 字节就 413 `memory_full`，且**不截断**（文件不能被写进去）。
    let oversized = "y".repeat(256 * 1024 + 1);
    let (status, body) = harness
        .write_file(ALICE, &ws, ".agents/user/big.md", &oversized)
        .await;
    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "超过 256 KiB 必须 4xx: {body}"
    );
    assert_eq!(code_of(&body), "memory_full");
    assert!(
        body["detail"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("单条记忆")),
        "错误必须可读: {body}"
    );
    let (status, _) = harness.read_file(ALICE, &ws, ".agents/user/big.md").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "超限内容不能落盘");
}

#[tokio::test]
async fn user_tier_total_is_capped_and_overwrite_counts_as_delta() {
    // 小额度：真的写 8 MiB 也能跑，但没意义，纯属拖慢 CI。
    let harness = Harness::with_limits(MemoryLimits {
        max_entry_bytes: 1024,
        max_total_bytes: 2048,
    });
    let ws = id_of(&harness.create_workspace(ALICE, "alice-main", None).await);

    let kib = "a".repeat(1024);
    for (path, content) in [
        (".agents/user/a.md", kib.clone()),
        (".agents/user/b.md", kib.clone()),
    ] {
        let (status, body) = harness.write_file(ALICE, &ws, path, &content).await;
        assert_eq!(status, StatusCode::OK, "写 {path} 失败: {body}");
    }

    // 覆盖同一个文件按差额算，不该被重复计数。
    let (status, body) = harness
        .write_file(ALICE, &ws, ".agents/user/a.md", &kib)
        .await;
    assert_eq!(status, StatusCode::OK, "同大小覆盖写不应超限: {body}");

    let (status, body) = harness
        .write_file(ALICE, &ws, ".agents/user/c.md", "z")
        .await;
    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "超总量必须 4xx: {body}"
    );
    assert_eq!(code_of(&body), "memory_full");
    assert!(
        body["detail"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("空间已满")),
        "错误必须可读: {body}"
    );

    let (_, body) = memory_list(&harness, ALICE, "/api/v1/memory/user").await;
    assert_eq!(body["used_bytes"], 2048, "{body}");
    assert_eq!(body["limits"]["max_total_bytes"], 2048);
    assert_eq!(entry_paths(&body), vec!["a.md", "b.md"]);
}

#[tokio::test]
async fn read_only_workspace_blocks_memory_writes() {
    let harness = Harness::new();
    let ws = id_of(
        &harness
            .create_workspace(ALICE, "alice-readonly", Some("read_only"))
            .await,
    );

    for path in [".agents/user/a.md", "plain.txt"] {
        let (status, body) = harness.write_file(ALICE, &ws, path, "x").await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "只读工作区写 {path} 必须 403: {body}"
        );
        assert_eq!(code_of(&body), "write_denied");
    }
    assert!(
        !harness.path(&format!("memory/{ALICE_ID}/a.md")).exists(),
        "拒绝后不能留下记忆文件"
    );

    // 只读不影响浏览（挂载点目录仍然可见）。
    let (status, body) = harness.list_files(ALICE, &ws, ".agents", 1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(entry_paths(&body).contains(&"user".to_owned()), "{body}");
}

#[tokio::test]
async fn paths_outside_agents_still_use_the_workspace_backend() {
    let harness = Harness::new();
    let workspace = harness.create_workspace(ALICE, "alice-main", None).await;
    let ws = id_of(&workspace);
    let ws_root = std::path::PathBuf::from(workspace["root_path"].as_str().expect("root_path"));

    let (status, body) = harness.write_file(ALICE, &ws, "note.txt", "普通文件").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = harness.read_file(ALICE, &ws, "note.txt").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "普通文件");

    // 普通文件不进记忆层；它落在工作区目录里。
    let (_, body) = memory_list(&harness, ALICE, "/api/v1/memory/user").await;
    assert!(
        !entry_paths(&body).contains(&"note.txt".to_owned()),
        "普通文件不应出现在记忆层: {body}"
    );
    assert!(
        ws_root.join("note.txt").exists(),
        "普通文件应落在工作区根目录"
    );

    // 根目录列表里同时出现真实文件与虚拟的 `.agents`。
    let (status, body) = harness.list_files(ALICE, &ws, ".", 1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries = entry_paths(&body);
    assert!(entries.contains(&"note.txt".to_owned()), "{entries:?}");
    assert!(entries.contains(&".agents".to_owned()), "{entries:?}");
}

#[tokio::test]
async fn workspace_memory_is_scoped_to_its_workspace() {
    let harness = Harness::new();
    let workspace1 = harness.create_workspace(ALICE, "alice-one", None).await;
    let ws1 = id_of(&workspace1);
    let ws1_root = std::path::PathBuf::from(workspace1["root_path"].as_str().expect("root_path"));
    let ws2 = id_of(&harness.create_workspace(ALICE, "alice-two", None).await);

    let (status, body) = harness
        .write_file(ALICE, &ws1, ".agents/workspace/m.md", "只属于这间工作区")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = harness
        .read_file(ALICE, &ws1, ".agents/workspace/m.md")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = harness
        .read_file(ALICE, &ws2, ".agents/workspace/m.md")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "工作区记忆不能跨工作区");

    let (status, body) =
        memory_list(&harness, ALICE, &format!("/api/v1/memory/workspaces/{ws1}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(entry_paths(&body), vec!["m.md"]);
    assert_eq!(body["scope"], "workspace");

    let (_, body) = memory_list(&harness, ALICE, &format!("/api/v1/memory/workspaces/{ws2}")).await;
    assert!(entry_paths(&body).is_empty(), "另一间工作区应为空: {body}");

    // 别人的工作区：不存在与不属于自己都是 404（不泄露存在性）。
    let (status, body) =
        memory_list(&harness, BOB, &format!("/api/v1/memory/workspaces/{ws1}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    assert!(ws1_root.join(".agents/workspace/m.md").exists());
}

#[tokio::test]
async fn agents_listing_shows_mounts_and_memory_browse_returns_limits() {
    let harness = Harness::new();
    let ws = id_of(&harness.create_workspace(ALICE, "alice-main", None).await);

    let (status, body) = harness.list_files(ALICE, &ws, ".agents", 1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(entry_paths(&body), vec!["skills", "user", "workspace"]);

    // 默认上限就是契约里的 256 KiB / 8 MiB。
    let (_, body) = memory_list(&harness, ALICE, "/api/v1/memory/user").await;
    assert_eq!(body["limits"]["max_entry_bytes"], json!(256 * 1024));
    assert_eq!(body["limits"]["max_total_bytes"], json!(8 * 1024 * 1024));
    assert_eq!(body["used_bytes"], 0);
}
