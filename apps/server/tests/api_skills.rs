//! 批次 8b 契约测试：技能 CRUD + 容量上限 + `.agents/skills` 只读挂载点。
//!
//! 重点两条：
//! - 用户级 / 工作区级同名时**工作区级覆盖**（挂载点合并规则）；
//! - `POST /skills/{name}/move` 按规格 v1 暂缓 → 显式 501，不假装成功。

mod common;

use axum::http::{StatusCode, header};
use serde_json::json;

use common::{ALICE, BOB, Harness, code_of, entry_paths, id_of};

const SKILL_CONTENT: &str = "检查 diff：先看测试，再看实现。\n";

async fn create_skill(
    harness: &Harness,
    token: &str,
    name: &str,
    content: &str,
) -> (StatusCode, serde_json::Value) {
    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/skills",
            token,
            Some(json!({ "name": name, "description": "简介", "content": content })),
        )
        .await;
    (status, body)
}

#[tokio::test]
async fn skill_crud_and_limits() {
    let harness = Harness::new();

    let (status, headers, body) = harness
        .send(
            "POST",
            "/api/v1/skills",
            ALICE,
            Some(json!({
                "name": "review",
                "description": "代码审查",
                "content": SKILL_CONTENT,
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建技能失败: {body}");
    assert_eq!(body["name"], "review");
    assert_eq!(body["scope"], "user");
    assert_eq!(body["size_bytes"], SKILL_CONTENT.len());
    assert_eq!(
        headers
            .get(header::CONTENT_LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/api/v1/skills/review")
    );

    let (status, _, body) = harness.send("GET", "/api/v1/skills", ALICE, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["items"][0]["name"], "review");
    assert!(
        body["items"][0].get("content").is_none(),
        "列表应是瘦视图，内容走 /content: {body}"
    );

    let (status, _, body) = harness
        .send("GET", "/api/v1/skills/review/content", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], SKILL_CONTENT);

    // 改内容（PATCH 省略 name/description = 不动它们）。
    let (status, _, body) = harness
        .send(
            "PATCH",
            "/api/v1/skills/review",
            ALICE,
            Some(json!({ "content": "v2" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["size_bytes"], 2);
    assert_eq!(body["description"], "代码审查");
    let (_, _, body) = harness
        .send("GET", "/api/v1/skills/review/content", ALICE, None)
        .await;
    assert_eq!(body["content"], "v2");

    // 改名。
    let (status, _, body) = harness
        .send(
            "PATCH",
            "/api/v1/skills/review",
            ALICE,
            Some(json!({ "name": "code-review" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "code-review");
    let (status, _, _) = harness
        .send("GET", "/api/v1/skills/review/content", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "旧名字应 404");
    let (status, _, _) = harness
        .send("GET", "/api/v1/skills/code-review/content", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);

    // `description: null` = 清空（与"字段缺失=不动"区分）。
    let (status, _, body) = harness
        .send(
            "PATCH",
            "/api/v1/skills/code-review",
            ALICE,
            Some(json!({ "description": null })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["description"].is_null(), "{body}");

    // 容量上限（契约：100 条 / 单条 64 KiB / 总计 1 MiB）。
    let (status, _, body) = harness
        .send("GET", "/api/v1/skills/limits", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["max_skills_per_scope"], 100);
    assert_eq!(body["max_skill_bytes"], 64 * 1024);
    assert_eq!(body["max_total_bytes"], 1024 * 1024);
    assert_eq!(body["used"]["skills"], 1);
    assert_eq!(body["used"]["bytes"], 2);

    let (status, _, _) = harness
        .send("DELETE", "/api/v1/skills/code-review", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, body) = harness
        .send("GET", "/api/v1/skills/code-review/content", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(code_of(&body), "skill_not_found");

    let (status, _, body) = harness
        .send("DELETE", "/api/v1/skills/code-review", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn duplicate_and_invalid_names_are_rejected() {
    let harness = Harness::new();
    let (status, _) = create_skill(&harness, ALICE, "Review", "a").await;
    assert_eq!(status, StatusCode::CREATED);

    // 大小写不敏感唯一（与数据库的 lower(name) 唯一索引同语义）。
    let (status, body) = create_skill(&harness, ALICE, "review", "b").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "skill_exists");

    for name in ["../escape", "a/b", "", ".."] {
        let (status, body) = create_skill(&harness, ALICE, name, "x").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name} 应 400: {body}");
        assert_eq!(code_of(&body), "skill_name_invalid", "{name}: {body}");
    }

    let (status, _, body) = harness
        .send(
            "PATCH",
            "/api/v1/skills/ghost",
            ALICE,
            Some(json!({ "content": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(code_of(&body), "skill_not_found");
}

#[tokio::test]
async fn content_over_64_kib_is_413() {
    let harness = Harness::new();
    let oversized = "x".repeat(64 * 1024 + 1);
    let (status, body) = create_skill(&harness, ALICE, "big", &oversized).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(code_of(&body), "skill_limit_exceeded");
    assert_eq!(body["detail"]["reason"], "content_too_large");

    let (_, _, body) = harness.send("GET", "/api/v1/skills", ALICE, None).await;
    assert_eq!(
        body["items"].as_array().map(Vec::len),
        Some(0),
        "列表为空: {body}"
    );
}

#[tokio::test]
async fn skills_are_isolated_between_users() {
    let harness = Harness::new();
    let (status, _) = create_skill(&harness, ALICE, "review", "alice 的").await;
    assert_eq!(status, StatusCode::CREATED);

    let (_, _, body) = harness.send("GET", "/api/v1/skills", BOB, None).await;
    assert_eq!(body["items"].as_array().map(Vec::len), Some(0), "{body}");
    let (status, _, body) = harness
        .send("GET", "/api/v1/skills/review/content", BOB, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _, body) = harness
        .send(
            "PATCH",
            "/api/v1/skills/review",
            BOB,
            Some(json!({ "content": "hijack" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _, body) = harness
        .send("DELETE", "/api/v1/skills/review", BOB, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // bob 可以自己建同名技能（作用域是 (user, name)）。
    let (status, body) = create_skill(&harness, BOB, "review", "bob 的").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (_, _, body) = harness
        .send("GET", "/api/v1/skills/review/content", ALICE, None)
        .await;
    assert_eq!(body["content"], "alice 的");
}

#[tokio::test]
async fn workspace_skills_override_user_skills_in_the_mount() {
    let harness = Harness::new();
    let ws = id_of(&harness.create_workspace(ALICE, "alice-main", None).await);

    // 用户级技能。
    let (status, _) = create_skill(&harness, ALICE, "review", "用户版").await;
    assert_eq!(status, StatusCode::CREATED);

    // 工作区级同名技能。
    let (status, headers, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{ws}/skills"),
            ALICE,
            Some(json!({ "name": "review", "content": "工作区版" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["scope"], "workspace");
    assert_eq!(
        headers
            .get(header::CONTENT_LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some(format!("/api/v1/workspaces/{ws}/skills/review").as_str())
    );

    // 挂载点是合并视图：工作区级覆盖用户级。
    let (status, body) = harness
        .read_file(ALICE, &ws, ".agents/skills/review/SKILL.md")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "工作区版");

    // 列技能目录只看到 SKILL.md。
    let (status, body) = harness
        .list_files(ALICE, &ws, ".agents/skills/review", 1)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(entry_paths(&body), vec!["SKILL.md"]);

    // PATCH 工作区级 → 挂载点立刻反映（每次读都从 store 现取，没有缓存）。
    let (status, _, body) = harness
        .send(
            "PATCH",
            &format!("/api/v1/workspaces/{ws}/skills/review"),
            ALICE,
            Some(json!({ "content": "工作区版 v2" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = harness
        .read_file(ALICE, &ws, ".agents/skills/review/SKILL.md")
        .await;
    assert_eq!(body["content"], "工作区版 v2");

    // 越权：别人的工作区一律 404。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{ws}/skills"),
            BOB,
            Some(json!({ "name": "x", "content": "y" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _, body) = harness
        .send(
            "DELETE",
            &format!("/api/v1/workspaces/{ws}/skills/review"),
            BOB,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // 删掉工作区级 → 挂载点回落到用户级。
    let (status, _, _) = harness
        .send(
            "DELETE",
            &format!("/api/v1/workspaces/{ws}/skills/review"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, body) = harness
        .read_file(ALICE, &ws, ".agents/skills/review/SKILL.md")
        .await;
    assert_eq!(body["content"], "用户版");

    // `.agents/skills` 是只读挂载：写进去必须被拒（写走 /api/v1/skills）。
    let (status, body) = harness
        .write_file(ALICE, &ws, ".agents/skills/review/SKILL.md", "hack")
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(code_of(&body), "write_denied");
}

#[tokio::test]
async fn move_is_explicitly_not_implemented() {
    let harness = Harness::new();
    let (status, _) = create_skill(&harness, ALICE, "review", "x").await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/skills/review/move",
            ALICE,
            Some(json!({ "target": "workspace" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert_eq!(code_of(&body), "skill_move_unsupported");

    // 技能还在原处（没有半执行）。
    let (status, _, _) = harness
        .send("GET", "/api/v1/skills/review/content", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);
}
