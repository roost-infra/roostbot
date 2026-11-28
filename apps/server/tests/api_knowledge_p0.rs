//! P0 契约测试：issue #107 知识库 vault 的**增量**部分（`docs/adr/0020` 契约 1 / 2）。
//!
//! - `GET /api/v1/knowledge/notes`：每条 entry 增加 `frontmatter` 字段
//!   （无 → `{}`、正常 → 对象、脏 YAML → `null`），既有键一个都不改；
//! - `GET /api/v1/knowledge/related?symbol=|sector=`：二选一，按 frontmatter 精确匹配，
//!   `updated` 倒序，`limit` 默认 50 / 上限 200。
//!
//! 不建索引表：P0 一律实时扫 `knowledge/`（文件是真相，索引是派生）。

mod common;

use std::thread::sleep;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::{ALICE, BOB, Harness, code_of, id_of};

/// 一篇完整的 entity note：中文标量、中文数组、行内数组、值里的冒号都在。
const ENTITY: &str = "---\n\
title: 贵州茅台\n\
type: entity\n\
symbols: [600519.SH]\n\
sectors: [白酒]\n\
tags: [消费, 护城河]\n\
note: a: b\n\
confidence: medium\n\
---\n\
# 贵州茅台\n\
高端白酒龙头。\n";

/// 没有 frontmatter 的 note。
const PLAIN: &str = "# 没有 frontmatter\n正文\n";

/// 有 `---` 但不在子集里（缺冒号的行）= 脏 YAML。
const BROKEN: &str = "---\n这一行没有冒号\n---\n# 坏了\n";

async fn seed(harness: &Harness, files: &[(&str, &str)]) {
    let home = id_of(&harness.home_workspace(ALICE).await);
    for (path, content) in files {
        let (status, body) = harness.write_file(ALICE, &home, path, content).await;
        assert_eq!(status, StatusCode::OK, "写 {path} 失败: {body}");
    }
}

/// 从 `notes` 列表里取一条（`entries` 与 `notes` 同值，这里顺带断言这一点）。
fn row<'a>(body: &'a Value, path: &str) -> &'a Value {
    body["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("缺少 entries: {body}"))
        .iter()
        .find(|row| row["path"] == path)
        .unwrap_or_else(|| panic!("缺少 {path}: {body}"))
}

#[tokio::test]
async fn notes_carry_frontmatter_in_three_shapes() {
    let harness = Harness::new();
    seed(
        &harness,
        &[
            ("knowledge/entities/600519-贵州茅台.md", ENTITY),
            ("knowledge/plain.md", PLAIN),
            ("knowledge/broken.md", BROKEN),
        ],
    )
    .await;

    let (status, _, body) = harness
        .send("GET", "/api/v1/knowledge/notes?depth=3", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["root"], "knowledge");

    // 1) 正常 frontmatter：解析成对象，中文与行内数组都对。
    let entity = row(&body, "entities/600519-贵州茅台.md");
    assert_eq!(entity["frontmatter"]["title"], "贵州茅台");
    assert_eq!(entity["frontmatter"]["type"], "entity");
    assert_eq!(entity["frontmatter"]["symbols"], json!(["600519.SH"]));
    assert_eq!(entity["frontmatter"]["sectors"], json!(["白酒"]));
    assert_eq!(entity["frontmatter"]["tags"], json!(["消费", "护城河"]));
    // 值里的冒号保留（只按第一个 ':' 切分）。
    assert_eq!(entity["frontmatter"]["note"], "a: b");
    assert_eq!(entity["frontmatter"]["confidence"], "medium");

    // 既有键一个都不改：kind / size / title / updated 仍在。
    assert_eq!(entity["kind"], "file");
    assert_eq!(entity["title"], "贵州茅台");
    assert!(entity["size"].as_u64().is_some(), "{entity}");
    assert!(entity["updated"].as_str().is_some(), "{entity}");

    // 2) 没有 frontmatter → `{}`；3) 脏 YAML → `null`（都不 500、条目都不丢）。
    assert_eq!(row(&body, "plain.md")["frontmatter"], json!({}));
    assert_eq!(row(&body, "broken.md")["frontmatter"], Value::Null);
    assert_eq!(row(&body, "broken.md")["kind"], "file");

    // 目录不带 frontmatter 键。
    let dir = row(&body, "entities");
    assert_eq!(dir["kind"], "dir");
    assert!(
        dir.get("frontmatter").is_none(),
        "目录不该有 frontmatter: {dir}"
    );

    // `entries` 与 `notes` 继续保持同值（既有兼容约定）。
    assert_eq!(body["entries"], body["notes"]);
}

#[tokio::test]
async fn related_matches_frontmatter_symbols_and_sectors() {
    let harness = Harness::new();
    seed(
        &harness,
        &[
            ("knowledge/entities/600519-贵州茅台.md", ENTITY),
            (
                "knowledge/entities/000001-平安银行.md",
                "---\ntitle: 平安银行\ntype: entity\nsymbols: [000001.SZ]\nsectors: [银行]\n---\n# 平安银行\n",
            ),
            (
                "knowledge/sectors/白酒.md",
                "---\ntitle: 白酒\ntype: sector\nsectors: [白酒]\n---\n# 白酒\n",
            ),
            ("knowledge/plain.md", PLAIN),
            ("knowledge/broken.md", BROKEN),
        ],
    )
    .await;

    // symbol 精确匹配：只命中 symbols 里写了它的那一篇。
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/related?symbol=600519.SH",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["root"], "knowledge");
    assert_eq!(body["query"], json!({ "symbol": "600519.SH" }));
    assert_eq!(body["total"], 1, "{body}");
    assert_eq!(body["truncated"], false);
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["path"], "entities/600519-贵州茅台.md");
    assert_eq!(items[0]["title"], "贵州茅台");
    assert_eq!(items[0]["type"], "entity");
    assert_eq!(items[0]["symbols"], json!(["600519.SH"]));
    assert_eq!(items[0]["sectors"], json!(["白酒"]));
    // P0 只有 frontmatter 命中；`body` 是 P1 的事（字段先占位）。
    assert_eq!(items[0]["reason"], "frontmatter");
    assert!(items[0]["updated"].as_str().is_some(), "{body}");

    // 大写/变形都不算命中（精确匹配）。
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/related?symbol=600519",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 0, "symbol 必须是精确匹配: {body}");

    // sector 命中两篇（entity + sector 各一篇），`updated` 倒序。
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/related?sector=%E7%99%BD%E9%85%92",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["query"], json!({ "sector": "白酒" }));
    assert_eq!(body["total"], 2, "{body}");
    let paths: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["path"].as_str())
        .collect();
    assert!(paths.contains(&"entities/600519-贵州茅台.md"), "{paths:?}");
    assert!(paths.contains(&"sectors/白酒.md"), "{paths:?}");

    // 另一个用户的知识库是空的：不 404，就空结果。
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/related?symbol=600519.SH",
            BOB,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 0, "{body}");
}

#[tokio::test]
async fn related_sorts_newest_first_and_honours_limit() {
    let harness = Harness::new();
    seed(
        &harness,
        &[(
            "knowledge/old.md",
            "---\ntitle: 旧\nsymbols: [600519.SH]\n---\n# 旧\n",
        )],
    )
    .await;
    // mtime 精度是毫秒级，隔一下才能稳定区分先后（P0 以文件 mtime 为准）。
    sleep(Duration::from_millis(20));
    seed(
        &harness,
        &[(
            "knowledge/new.md",
            "---\ntitle: 新\nsymbols: [600519.SH]\n---\n# 新\n",
        )],
    )
    .await;

    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/related?symbol=600519.SH",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let paths: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["path"].as_str())
        .collect();
    assert_eq!(paths, vec!["new.md", "old.md"], "updated 倒序: {body}");

    // limit 截断：`truncated` 置真，`total` 仍是命中总数（前端据此显示"还有更多"）。
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/related?symbol=600519.SH&limit=1",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2, "{body}");
    assert_eq!(body["truncated"], true);
    assert_eq!(body["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["items"][0]["path"], "new.md");
}

#[tokio::test]
async fn related_requires_exactly_one_of_symbol_or_sector() {
    let harness = Harness::new();
    seed(&harness, &[("knowledge/plain.md", PLAIN)]).await;

    // 都不给 → 400。
    let (status, _, body) = harness
        .send("GET", "/api/v1/knowledge/related", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["detail"]["message"].as_str().is_some(),
        "400 必须带 detail.message: {body}"
    );

    // 空字符串等于没给 → 仍然 400（不是"查空字符串"）。
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/related?symbol=&sector=",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // 两个都给 → 400。
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/related?symbol=600519.SH&sector=%E7%99%BD%E9%85%92",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // 未授权 → 401。
    let (status, _, _) = harness
        .send(
            "GET",
            "/api/v1/knowledge/related?symbol=600519.SH",
            "",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn notes_path_escape_is_rejected() {
    let harness = Harness::new();
    seed(&harness, &[("knowledge/plain.md", PLAIN)]).await;

    // `path` 越界（`..`）→ 400，且不泄露宿主路径。
    let (status, _, body) = harness
        .send("GET", "/api/v1/knowledge/notes?path=../..", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let detail = body["detail"].to_string();
    assert!(
        !detail.contains("/Users/") && !detail.contains("/private/"),
        "错误体不得泄露宿主路径: {detail}"
    );

    // `folder` 越界 → 400（与文件接口同一套 normalize_relative）。
    let (status, _, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/notes?folder=..%2F..%2Fetc",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "path_invalid");
}
