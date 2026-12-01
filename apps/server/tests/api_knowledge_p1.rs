//! P1 契约测试：issue #107 知识库的写入 / 索引 / 关系图（ADR 0051）。
//!
//! 覆盖新增的 6 条接口：
//! - `PUT /knowledge/notes/{path}`（frontmatter 校验 + 写文件 + 同步索引）
//! - `DELETE /knowledge/notes/{path}`
//! - `POST /knowledge/notes/rename`（修 `[[...]]`）
//! - `GET /knowledge/backlinks?path=`
//! - `GET /knowledge/graph?symbol=&sector=&depth=`
//! - `POST /knowledge/reconcile`
//!
//! 外加 `GET /knowledge/search?q=&symbol=&sector=` 的过滤扩展。
//! **文件是真相**：每个写接口都同时断言磁盘内容与索引查询结果。

mod common;

use axum::http::{StatusCode, header};
use serde_json::{Value, json};

use common::{ALICE, Harness, code_of};

const ENTITY: &str = "---\n\
title: 贵州茅台\n\
type: entity\n\
symbols: [600519.SH]\n\
sectors: [白酒]\n\
tags: [消费]\n\
---\n\
# 贵州茅台\n\
alpha 高端白酒龙头。\n";

const LINKING: &str = "---\n\
title: 白酒板块\n\
type: note\n\
---\n\
# 白酒板块\n\
参见 [[entities/a|茅台]]。alpha\n";

fn node_ids(body: &Value) -> Vec<&str> {
    body["nodes"]
        .as_array()
        .expect("nodes 必须是数组")
        .iter()
        .filter_map(|node| node["id"].as_str())
        .collect()
}

fn edge_kinds(body: &Value) -> Vec<&str> {
    body["edges"]
        .as_array()
        .expect("edges 必须是数组")
        .iter()
        .filter_map(|edge| edge["kind"].as_str())
        .collect()
}

#[tokio::test]
async fn knowledge_p1_write_index_and_graph_contract() {
    let harness = Harness::new();
    harness.home_workspace(ALICE).await;

    // 1) frontmatter 校验：entity 缺 symbols → 400 + 机器可读 code。
    let (status, headers, body) = harness
        .send(
            "PUT",
            "/api/v1/knowledge/notes/entities/bad.md",
            ALICE,
            Some(json!({
                "content": "---\ntitle: 坏\ntype: entity\n---\n# 坏\n"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "frontmatter_invalid");
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .is_ok_and(|value| value.starts_with("application/json")),
        "错误体必须是 JSON"
    );

    // 2) PUT 合法 entity：200 + created/indexed，文件真的落盘。
    let (status, headers, body) = harness
        .send(
            "PUT",
            "/api/v1/knowledge/notes/entities/a.md",
            ALICE,
            Some(json!({ "content": ENTITY })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .is_ok_and(|value| value.starts_with("application/json"))
    );
    assert_eq!(body["path"], "entities/a.md");
    assert_eq!(body["created"], true);
    assert_eq!(body["type"], "entity");
    assert_eq!(body["symbols"], json!(["600519.SH"]));
    assert_eq!(body["indexed"], true);

    let (status, _, stored) = harness
        .send("GET", "/api/v1/knowledge/notes/entities/a.md", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(stored["content"], ENTITY);

    // 3) 再写一篇引用它的 note；反链立即可查（说明 PUT 已同步索引）。
    let (status, _, body) = harness
        .send(
            "PUT",
            "/api/v1/knowledge/notes/notes/b.md",
            ALICE,
            Some(json!({ "content": LINKING })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/backlinks?path=entities/a.md",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["path"], "entities/a.md");
    assert_eq!(body["total"], 1, "{body}");
    assert_eq!(body["items"][0]["path"], "notes/b.md");
    assert_eq!(body["items"][0]["kind"], "wikilink");
    assert_eq!(body["backlinks"], body["items"]);

    // 4) graph：note↔symbol / note↔sector 边 + note↔note wikilink。
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/graph?symbol=600519.SH",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids = node_ids(&body);
    assert!(ids.contains(&"note:entities/a.md"), "{body}");
    assert!(ids.contains(&"symbol:600519.SH"), "{body}");
    assert!(ids.contains(&"sector:白酒"), "{body}");
    assert!(ids.contains(&"note:notes/b.md"), "{body}");
    let kinds = edge_kinds(&body);
    assert!(kinds.contains(&"symbol"), "{body}");
    assert!(kinds.contains(&"sector"), "{body}");
    assert!(kinds.contains(&"wikilink"), "{body}");
    assert_eq!(body["filters"]["symbol"], "600519.SH");
    assert_eq!(body["filters"]["depth"], 1);

    // 5) search 扩展：关键词 + symbol 过滤（AND）。
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/search?q=alpha&symbol=600519.SH",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1, "{body}");
    assert_eq!(body["items"][0]["path"], "entities/a.md");
    assert_eq!(body["filters"]["symbol"], "600519.SH");

    // 6) rename：旧文件消失、引用它的 wikilink 被改写、索引重建。
    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/knowledge/notes/rename",
            ALICE,
            Some(json!({ "from": "entities/a.md", "to": "entities/c.md" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["updated_links"], 1, "{body}");
    assert_eq!(body["indexed"], true);

    let (status, _, _) = harness
        .send("GET", "/api/v1/knowledge/notes/entities/a.md", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, body) = harness
        .send("GET", "/api/v1/knowledge/notes/notes/b.md", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["content"]
            .as_str()
            .is_some_and(|content| content.contains("[[entities/c|茅台]]")),
        "{body}"
    );

    // 7) 删除：文件和索引行都消失。
    let (status, _, body) = harness
        .send(
            "DELETE",
            "/api/v1/knowledge/notes/entities/c.md",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], true);
    assert_eq!(body["indexed"], true);

    let (status, _, _) = harness
        .send("GET", "/api/v1/knowledge/notes/entities/c.md", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 8) 显式 reconcile：按文件重建索引（只剩 notes/b.md）。
    let (status, _, body) = harness
        .send("POST", "/api/v1/knowledge/reconcile", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["notes"], 1, "{body}");
    assert!(body["links"].as_u64().is_some(), "{body}");
    assert_eq!(body["indexed"], true);

    // 9) 未授权的新写接口是 401，不是 400/404。
    let (status, _, _) = harness
        .send(
            "PUT",
            "/api/v1/knowledge/notes/notes/x.md",
            "",
            Some(json!({ "content": "# x\n" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
