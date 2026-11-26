//! 批次 8b 契约测试：memo（用户资料）与 knowledge（工作区知识库）。
//!
//! memo 是用户自己的资料层（`<data_dir>/memo/<user>/`），按 principal 隔离；
//! knowledge 挂在 **home 工作区**的 `knowledge/` 目录，没有新表，也不做 embedding。

mod common;

use axum::http::{StatusCode, header};
use serde_json::json;

use common::{ALICE, BOB, Harness, code_of, entry_paths, id_of, urlencode};

#[tokio::test]
async fn memo_round_trip_and_isolation() {
    let harness = Harness::new();

    let (status, _, body) = harness
        .send(
            "PUT",
            "/api/v1/memo/user/write",
            ALICE,
            Some(json!({ "path": "research/notes.md", "content": "用户上传的资料" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["size_bytes"], "用户上传的资料".len());

    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/memo/user?path=research&depth=2",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(entry_paths(&body), vec!["notes.md"]);

    let (status, _, body) = harness
        .send(
            "GET",
            &format!(
                "/api/v1/memo/user/read?path={}",
                urlencode("research/notes.md")
            ),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "用户上传的资料");
    assert_eq!(body["scope"], "memo");

    // 下载：原始文本 + attachment 头（v1 只支持 UTF-8 文本资料）。
    let (status, headers, bytes) = harness
        .raw(
            "GET",
            &format!(
                "/api/v1/memo/user/download?path={}",
                urlencode("research/notes.md")
            ),
            ALICE,
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(String::from_utf8_lossy(&bytes), "用户上传的资料");
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok()),
        Some("attachment; filename=\"notes.md\"")
    );

    // 单次上传（base64），形状与 files/upload 一致。
    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/memo/user/upload",
            ALICE,
            Some(json!({ "path": "uploaded.txt", "content_base64": "bWVtbyB1cGxvYWRlZA==" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["size_bytes"], "memo uploaded".len());
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/memo/user/read?path=uploaded.txt",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "memo uploaded");

    // 另一个用户的 memo 层是空的：读路径直接 404。
    let (_, _, body) = harness.send("GET", "/api/v1/memo/user", BOB, None).await;
    assert!(entry_paths(&body).is_empty(), "bob 的 memo 应为空: {body}");
    let (status, _, _) = harness
        .send("GET", "/api/v1/memo/user/read?path=uploaded.txt", BOB, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = harness
        .raw(
            "GET",
            "/api/v1/memo/user/download?path=uploaded.txt",
            BOB,
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 删除；再读 404。根目录不能删（返回 400 `path_invalid`）。
    let (status, _, _) = harness
        .send("DELETE", "/api/v1/memo/user?path=uploaded.txt", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = harness
        .send(
            "GET",
            "/api/v1/memo/user/read?path=uploaded.txt",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, body) = harness
        .send("DELETE", "/api/v1/memo/user", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "path_invalid");
}

#[tokio::test]
async fn memo_regenerate_returns_a_manifest_without_indexing() {
    let harness = Harness::new();
    let (status, _, _) = harness
        .send(
            "PUT",
            "/api/v1/memo/user/write",
            ALICE,
            Some(json!({ "path": "a.md", "content": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/memo/user/regenerate",
            ALICE,
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["indexed"], false, "v1 不做 PDF 抽取/索引重建: {body}");
    assert!(
        body["regenerated_at"].as_str().is_some(),
        "必须回时间戳: {body}"
    );
    let items = body["items"]
        .as_array()
        .unwrap_or_else(|| panic!("缺少 items: {body}"));
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["path"], "a.md");
}

#[tokio::test]
async fn knowledge_notes_list_read_search_summary() {
    let harness = Harness::new();
    let home = id_of(&harness.home_workspace(ALICE).await);
    let guide = "买入前检查仓位\n风险优先于收益\n";
    let deep = "仓位管理与止损";
    for (path, content) in [
        ("knowledge/guide.md", guide),
        ("knowledge/sub/deep.md", deep),
    ] {
        let (status, body) = harness.write_file(ALICE, &home, path, content).await;
        assert_eq!(status, StatusCode::OK, "写 {path} 失败: {body}");
    }

    let (status, _, body) = harness
        .send("GET", "/api/v1/knowledge/notes?depth=3", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries = entry_paths(&body);
    assert!(entries.contains(&"guide.md".to_owned()), "{entries:?}");
    assert!(entries.contains(&"sub/deep.md".to_owned()), "{entries:?}");

    // 通配路径 `{path:path}`：允许跨目录。
    let (status, _, body) = harness
        .send("GET", "/api/v1/knowledge/notes/sub/deep.md", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], deep);

    let (status, _, body) = harness
        .send("GET", "/api/v1/knowledge/notes/missing.md", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // 搜索：大小写不敏感的子串扫描，返回命中行。
    let (status, _, body) = harness
        .send(
            "GET",
            &format!("/api/v1/knowledge/search?q={}", urlencode("仓位")),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["items"]
        .as_array()
        .unwrap_or_else(|| panic!("缺少 items: {body}"));
    assert_eq!(items.len(), 2, "两篇 note 都提到仓位: {body}");
    assert!(items.iter().any(|item| item["path"] == "guide.md"));
    assert!(items.iter().any(|item| item["path"] == "sub/deep.md"));
    assert!(
        items[0]["snippet"]
            .as_str()
            .is_some_and(|s| s.contains("仓位"))
    );

    let (status, _, body) = harness
        .send("GET", "/api/v1/knowledge/search?q=", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let (status, _, body) = harness
        .send("GET", "/api/v1/knowledge/summary", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["note_count"], 2);
    assert_eq!(body["markdown_count"], 2);
    assert_eq!(
        body["total_bytes"],
        json!((guide.len() + deep.len()) as u64)
    );
    assert!(body["generated_at"].as_str().is_some());

    // knowledge 属于 home 工作区：另一个用户看不到 alice 的笔记。
    let (_, _, body) = harness
        .send("GET", "/api/v1/knowledge/notes?depth=3", BOB, None)
        .await;
    assert!(entry_paths(&body).is_empty(), "bob 的知识库应为空: {body}");
    let (_, _, body) = harness
        .send("GET", "/api/v1/knowledge/search?q=仓位", BOB, None)
        .await;
    assert!(
        body["items"].as_array().is_some_and(Vec::is_empty),
        "bob 搜不到 alice 的笔记: {body}"
    );
}
