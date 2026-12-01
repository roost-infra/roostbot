//! P3 契约测试：issue #107 知识库的中文全文搜索 / 版本历史 / 导出。
//!
//! 覆盖：
//! - `GET /knowledge/search?q=` 从 `knowledge_notes` 索引匹配 title / body /
//!   tags / symbols / sectors（中文子串）；
//! - `GET /knowledge/versions?path=` / `GET /knowledge/versions/{hash}?path=` /
//!   `POST /knowledge/notes/restore`：每次写入留版、可读回、可恢复；
//! - `GET /knowledge/export[?path=]`：整库 tar 或单篇 markdown 下载。
//!
//! **文件仍是唯一真相**：恢复/导出都对照磁盘内容断言。

mod common;

use axum::http::{StatusCode, header};
use serde_json::{Value, json};

use common::{ALICE, Harness, urlencode};

const ENTITY_V1: &str = "---\n\
title: 贵州茅台\n\
type: entity\n\
symbols: [600519.SH]\n\
sectors: [白酒]\n\
tags: [消费, 护城河]\n\
---\n\
# 贵州茅台\n\
高端白酒龙头，量比放大。\n";

const ENTITY_V2: &str = "---\n\
title: 贵州茅台\n\
type: entity\n\
symbols: [600519.SH]\n\
sectors: [白酒]\n\
tags: [消费, 护城河]\n\
---\n\
# 贵州茅台\n\
高端白酒龙头，渠道改革推进。\n";

async fn put(harness: &Harness, path: &str, content: &str) -> Value {
    let (status, _, body) = harness
        .send(
            "PUT",
            &format!("/api/v1/knowledge/notes/{path}"),
            ALICE,
            Some(json!({ "content": content })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "写 {path} 失败: {body}");
    body
}

async fn search(harness: &Harness, q: &str) -> Value {
    let (status, _, body) = harness
        .send(
            "GET",
            &format!("/api/v1/knowledge/search?q={}", urlencode(q)),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "搜索失败: {body}");
    body
}

#[tokio::test]
async fn knowledge_p3_chinese_search_uses_the_index() {
    let harness = Harness::new();
    put(&harness, "entities/a.md", ENTITY_V1).await;
    put(
        &harness,
        "sectors/liquor.md",
        "---\ntitle: 白酒板块\ntype: sector\nsectors: [白酒]\n---\n# 白酒板块\n渠道库存下降。\n",
    )
    .await;

    // 正文中文命中，snippet 带上下文。
    let body = search(&harness, "渠道改革").await;
    assert_eq!(body["total"], 0, "V1 里还没有渠道改革: {body}");

    // title 命中。
    let body = search(&harness, "贵州茅台").await;
    assert_eq!(body["total"], 1, "{body}");
    assert_eq!(body["items"][0]["path"], "entities/a.md");
    assert_eq!(body["items"][0]["title"], "贵州茅台");

    // body 中文命中。
    let body = search(&harness, "高端白酒").await;
    assert_eq!(body["total"], 1, "{body}");
    assert!(
        body["items"][0]["snippet"]
            .as_str()
            .is_some_and(|snippet| snippet.contains("高端白酒")),
        "snippet 应包含命中上下文: {body}"
    );

    // tags 命中。
    let body = search(&harness, "护城河").await;
    assert_eq!(body["total"], 1, "{body}");
    assert_eq!(body["items"][0]["path"], "entities/a.md");

    // symbols 命中。
    let body = search(&harness, "600519").await;
    assert_eq!(body["total"], 1, "{body}");
    assert_eq!(body["items"][0]["symbols"], json!(["600519.SH"]));

    // sectors 命中；与关键词 AND 过滤保持 P1 契约。
    let body = search(&harness, "白酒").await;
    assert_eq!(body["total"], 2, "{body}");
    let (status, _, filtered) = harness
        .send(
            "GET",
            &format!(
                "/api/v1/knowledge/search?q={}&sector={}",
                urlencode("白酒"),
                urlencode("白酒")
            ),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{filtered}");
    assert_eq!(filtered["total"], 2, "{filtered}");
    assert_eq!(filtered["filters"]["sector"], "白酒");
}

#[tokio::test]
async fn knowledge_p3_versions_record_and_restore() {
    let harness = Harness::new();
    put(&harness, "entities/a.md", ENTITY_V1).await;
    put(&harness, "entities/a.md", ENTITY_V2).await;

    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/versions?path=entities/a.md",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2, "两次写入各留一版: {body}");
    assert_eq!(body["versions"], body["items"]);

    // 逐版读回，找到 V1 的 hash（正文恢复必须逐字节一致）。
    let versions = body["items"].as_array().expect("items");
    let mut v1_hash = None;
    for entry in versions {
        let hash = entry["content_hash"].as_str().expect("hash");
        let (status, _, version) = harness
            .send(
                "GET",
                &format!("/api/v1/knowledge/versions/{hash}?path=entities/a.md"),
                ALICE,
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{version}");
        if version["content"] == ENTITY_V1 {
            v1_hash = Some(hash.to_owned());
        }
    }
    let hash = v1_hash.expect("应能找到 V1 的历史版本");

    let (status, _, restored) = harness
        .send(
            "POST",
            "/api/v1/knowledge/notes/restore",
            ALICE,
            Some(json!({ "path": "entities/a.md", "content_hash": hash })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["restored_from"], hash);
    assert_eq!(restored["title"], "贵州茅台");
    assert_eq!(restored["indexed"], true);

    // 文件是真相：磁盘内容回到 V1。
    let (status, _, note) = harness
        .send("GET", "/api/v1/knowledge/notes/entities/a.md", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{note}");
    assert_eq!(note["content"], ENTITY_V1);

    // 恢复的内容与已有版本同 hash，不会新长一版。
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/versions?path=entities/a.md",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2, "{body}");

    // 删除后历史保留（版本表没有外键）。
    let (status, _, body) = harness
        .send(
            "DELETE",
            "/api/v1/knowledge/notes/entities/a.md",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/versions?path=entities/a.md",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["total"].as_u64().is_some_and(|total| total >= 2),
        "{body}"
    );
}

#[tokio::test]
async fn knowledge_p3_export_archive_and_single_note() {
    let harness = Harness::new();
    put(&harness, "entities/a.md", ENTITY_V1).await;
    put(
        &harness,
        "daily/2026-11-28.md",
        "---\ntitle: 复盘\ntype: daily\n---\n# 复盘\n缩量震荡。\n",
    )
    .await;

    // 整库 tar：头 + 两个 note 的路径与内容都在字节里。
    let (status, headers, bytes) = harness
        .raw("GET", "/api/v1/knowledge/export", ALICE, None, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE].to_str().ok(),
        Some("application/x-tar")
    );
    assert!(
        headers[header::CONTENT_DISPOSITION]
            .to_str()
            .is_ok_and(|value| value.contains("knowledge.tar")),
        "{headers:?}"
    );
    assert_eq!(headers["x-knowledge-export-files"].to_str().ok(), Some("2"));
    assert!(bytes.len() >= 512, "tar 至少有一个头块");
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("knowledge/entities/a.md"), "缺少 entity 文件");
    assert!(
        text.contains("knowledge/daily/2026-11-28.md"),
        "缺少复盘文件"
    );
    assert!(text.contains("渠道改革推进") || text.contains("高端白酒龙头"));
    assert!(text.contains("缩量震荡"));

    // 单篇下载：markdown 内容与磁盘逐字节一致，带 attachment 头。
    let (status, headers, bytes) = harness
        .raw(
            "GET",
            "/api/v1/knowledge/export?path=entities/a.md",
            ALICE,
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE].to_str().ok(),
        Some("text/markdown; charset=utf-8")
    );
    assert!(
        headers[header::CONTENT_DISPOSITION]
            .to_str()
            .is_ok_and(|value| value.contains("attachment")),
        "{headers:?}"
    );
    assert_eq!(String::from_utf8_lossy(&bytes), ENTITY_V1);
}
