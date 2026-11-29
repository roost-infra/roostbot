//! T7a 契约测试：多文件技能 / 物化 / agent 自装 / 停用 / move / 上限。
//!
//! 覆盖的是**不变量**，不是实现细节：
//! - 多文件技能物化后三个文件都在；
//! - agent 在沙箱里直接写的技能，物化**永不删除**，API 列表里 `source: "agent"`；
//! - 删除 DB 行 → 目录被清；agent 自装的不动；
//! - 停用 → 目录仍在、manifest 不含它（模型看不见）；
//! - 改名后目录跟着变、旧目录被清理；
//! - 超限 → 413 `skill_limit_exceeded`，reason 明确。

mod common;

use std::io::{Cursor, Write as _};
use std::path::PathBuf;

use axum::http::StatusCode;
use common::{ALICE, Harness, code_of, id_of};
use serde_json::{Value, json};
use zip::write::SimpleFileOptions;

const ENTRY: &str = "# demo\n\n先读 references/a.md，再跑 scripts/x.py。\n";

fn skill_files() -> Value {
    json!({
        "SKILL.md": ENTRY,
        "references/a.md": "参考：先看测试，再看实现。\n",
        "scripts/x.py": "print('check')\n",
    })
}

/// 物化目录：P2.2 起工作区按用户隔离，根目录从详情接口拿（不自己拼）。
async fn skills_dir(harness: &Harness, workspace_id: &str) -> PathBuf {
    let (status, _, workspace) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{workspace}");
    PathBuf::from(workspace["root_path"].as_str().expect("root_path"))
        .join(".agents")
        .join("skills")
}

fn read_file(path: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

async fn create_multi(harness: &Harness, token: &str, name: &str) -> (StatusCode, Value) {
    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/skills",
            token,
            Some(json!({
                "name": name,
                "description": "多文件技能",
                "files": skill_files(),
                "command": "/demo-cmd",
                "allowed_tools": ["Read", "Bash"],
            })),
        )
        .await;
    (status, body)
}

async fn sync(harness: &Harness, token: &str, workspace_id: &str) -> (StatusCode, Value) {
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/skills/sync"),
            token,
            None,
        )
        .await;
    (status, body)
}

async fn manifest(harness: &Harness, workspace_id: &str) -> Value {
    let path = skills_dir(harness, workspace_id)
        .await
        .join(".skills_manifest.json");
    let text = read_file(&path).unwrap_or_else(|| panic!("缺 manifest: {}", path.display()));
    serde_json::from_str(&text).expect("manifest 是 JSON")
}

async fn lock(harness: &Harness, workspace_id: &str) -> Value {
    let path = skills_dir(harness, workspace_id)
        .await
        .join("skills-lock.json");
    let text = read_file(&path).unwrap_or_else(|| panic!("缺 lock: {}", path.display()));
    serde_json::from_str(&text).expect("lock 是 JSON")
}

fn zip_file(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buffer);
        for (path, data) in entries {
            zip.start_file(*path, SimpleFileOptions::default())
                .expect("写 zip 条目");
            zip.write_all(data.as_bytes()).expect("写 zip 内容");
        }
        zip.finish().expect("收口 zip");
    }
    buffer.into_inner()
}

#[tokio::test]
async fn multi_file_skill_is_stored_as_a_tree_and_materialized() {
    let harness = Harness::new();
    let ws = id_of(&harness.create_workspace(ALICE, "alice-main", None).await);
    let (status, body) = create_multi(&harness, ALICE, "demo").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["file_count"], 3);
    assert_eq!(body["entry"], "SKILL.md");
    assert_eq!(body["command"], "demo-cmd");
    assert_eq!(body["allowed_tools"], json!(["Read", "Bash"]));

    // `/content` 返回整棵文件树（`entry` + `files`），`content` 仍是入口正文。
    let (status, _, body) = harness
        .send("GET", "/api/v1/skills/demo/content", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["entry"], "SKILL.md");
    let files = body["files"].as_object().expect("files 是对象");
    assert_eq!(files.len(), 3, "{body}");
    assert_eq!(files["references/a.md"], "参考：先看测试，再看实现。\n");
    assert_eq!(body["content"], ENTRY);

    // 物化：三个文件都写到 `<ws>/.agents/skills/demo/`。
    let (status, body) = sync(&harness, ALICE, &ws).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["written"], json!(["demo"]));
    let dir = skills_dir(&harness, &ws).await.join("demo");
    for rel in ["SKILL.md", "references/a.md", "scripts/x.py"] {
        let content = read_file(&dir.join(rel));
        assert!(content.is_some(), "沙箱里缺文件: {rel}");
    }
    assert_eq!(
        read_file(&dir.join("references/a.md")).as_deref(),
        Some("参考：先看测试，再看实现。\n")
    );

    // 清单是 name → hash；lock 记所有权与版本。
    let manifest = manifest(&harness, &ws).await;
    assert_eq!(manifest["version"], 1);
    assert_eq!(
        manifest["skills"].as_object().map(serde_json::Map::len),
        Some(1)
    );
    let hash = manifest["skills"]["demo"].as_str().expect("hash");
    assert!(hash.starts_with("sha256:"), "{hash}");
    let lock = lock(&harness, &ws).await;
    let entry = &lock["skills"]["demo"];
    assert_eq!(entry["owner"], "user");
    assert_eq!(entry["sourceType"], "langalpha-user");
    assert_eq!(entry["confirmed"], true);
    assert_eq!(entry["computedHash"], hash);
    assert!(!entry["version"].as_str().unwrap_or_default().is_empty());
    assert_eq!(entry["allowedTools"], json!(["Read", "Bash"]));

    // 幂等：再同步一次全部 unchanged。
    let (_, body) = sync(&harness, ALICE, &ws).await;
    assert_eq!(body["written"], json!([]));
    assert_eq!(body["unchanged"], json!(["demo"]));
}

#[tokio::test]
async fn the_mount_shows_every_file_and_agent_skills() {
    let harness = Harness::new();
    let ws = id_of(&harness.create_workspace(ALICE, "alice-mount", None).await);
    create_multi(&harness, ALICE, "demo").await;
    // agent 自装：直接写磁盘（等价于沙箱里 bash 写）。
    let mine = skills_dir(&harness, &ws).await.join("mine");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::write(mine.join("SKILL.md"), "# mine\n\nagent 写的\n").unwrap();
    sync(&harness, ALICE, &ws).await;

    // 模型的文件工具看得见多文件技能的每一个文件（不只是 SKILL.md）。
    for (rel, expected) in [
        ("demo/SKILL.md", ENTRY),
        ("demo/references/a.md", "参考：先看测试，再看实现。\n"),
        ("demo/scripts/x.py", "print('check')\n"),
    ] {
        let (status, body) = harness
            .read_file(ALICE, &ws, &format!(".agents/skills/{rel}"))
            .await;
        assert_eq!(status, StatusCode::OK, "{rel}: {body}");
        assert_eq!(body["content"], expected, "{rel}");
    }
    // 子目录也能列出来。
    let (status, body) = harness
        .list_files(ALICE, &ws, ".agents/skills/demo/references", 1)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(common::entry_paths(&body), vec!["a.md"]);

    // agent 自装的技能同样可读，且出现在挂载点根目录里。
    let (status, body) = harness
        .read_file(ALICE, &ws, ".agents/skills/mine/SKILL.md")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "# mine\n\nagent 写的\n");
    let (status, body) = harness.list_files(ALICE, &ws, ".agents/skills", 1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let names = common::entry_paths(&body);
    assert!(names.contains(&"demo".to_owned()), "{names:?}");
    assert!(names.contains(&"mine".to_owned()), "{names:?}");

    // 挂载点仍然只读。
    let (status, body) = harness
        .write_file(ALICE, &ws, ".agents/skills/mine/SKILL.md", "hijack")
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(code_of(&body), "write_denied");
}

#[tokio::test]
async fn zip_upload_builds_the_same_tree() {
    let harness = Harness::new();
    let ws = id_of(&harness.create_workspace(ALICE, "alice-zip", None).await);
    let zip = zip_file(&[
        (
            "zipped/SKILL.md",
            "---\nname: zipped\ndescription: 来自 zip\n---\n# zipped\n",
        ),
        ("zipped/references/b.md", "b\n"),
        ("zipped/scripts/y.py", "print(2)\n"),
    ]);
    let boundary = "----roostbot-t7a-boundary";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"zipped.zip\"\r\nContent-Type: application/zip\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&zip);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let (status, _, bytes) = harness
        .raw(
            "POST",
            "/api/v1/skills",
            ALICE,
            Some(body),
            Some(&content_type),
        )
        .await;
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["name"], "zipped", "名字来自 SKILL.md frontmatter");
    assert_eq!(body["file_count"], 3);

    let (status, body) = sync(&harness, ALICE, &ws).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let dir = skills_dir(&harness, &ws).await.join("zipped");
    assert_eq!(
        read_file(&dir.join("references/b.md")).as_deref(),
        Some("b\n"),
        "zip 的单一顶层目录应被剥掉"
    );
}

#[tokio::test]
async fn agent_installed_skill_is_discovered_and_never_deleted() {
    let harness = Harness::new();
    let ws = id_of(&harness.create_workspace(ALICE, "alice-agent", None).await);
    // 模拟 agent 在沙箱里用 shell 直接写（工作区真的挂在磁盘上）。
    let mine = skills_dir(&harness, &ws).await.join("mine");
    std::fs::create_dir_all(&mine).expect("建目录");
    std::fs::write(
        mine.join("SKILL.md"),
        "---\nname: mine\ndescription: agent 自己装的\n---\n# mine\n",
    )
    .expect("写技能");

    let (status, body) = sync(&harness, ALICE, &ws).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["discovered"], json!(["mine"]));
    assert_eq!(
        body["visible"],
        json!([]),
        "agent 自装不进 manifest: {body}"
    );
    assert!(mine.join("SKILL.md").is_file(), "物化不能删 agent 的文件");

    // API 列表（工作区视角）里是 source: agent。
    let (status, _, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{ws}/skills"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mine_json = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["name"] == "mine")
        .unwrap_or_else(|| panic!("列表里应有 mine: {body}"));
    assert_eq!(mine_json["source"], "agent");
    assert_eq!(mine_json["description"], "agent 自己装的");
    assert_eq!(mine_json["editable"], false);

    // 用户级列表带上 `?workspace_id=` 时也是同一份合并视图（前端斜杠命令菜单走这条）。
    let (status, _, body) = harness
        .send(
            "GET",
            &format!("/api/v1/skills?workspace_id={ws}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["scope"], "workspace");
    // 列表现在同时带内置 platform 技能；只看 agent 来源的行。
    let agent_sources: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["source"].as_str())
        .filter(|source| *source == "agent")
        .collect();
    assert_eq!(agent_sources, vec!["agent"], "{body}");

    // lock 里标了 agent：这是"永不删除"的唯一判据。
    let lock = lock(&harness, &ws).await;
    assert_eq!(lock["skills"]["mine"]["owner"], "user");
    assert_eq!(lock["skills"]["mine"]["sourceType"], "agent");
    assert_eq!(lock["skills"]["mine"]["confirmed"], true);

    // 再物化一次：文件仍然在（这条不变量的回归点）。
    sync(&harness, ALICE, &ws).await;
    assert!(mine.join("SKILL.md").is_file(), "第二次物化也不能删");

    // 建一个 DB 技能 → 同步 → 删 DB 行 → 目录清掉，但 agent 自装的目录不动。
    let (status, body) = create_multi(&harness, ALICE, "demo").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    sync(&harness, ALICE, &ws).await;
    assert!(
        skills_dir(&harness, &ws)
            .await
            .join("demo/SKILL.md")
            .is_file()
    );
    let (status, _, _) = harness
        .send("DELETE", "/api/v1/skills/demo", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = sync(&harness, ALICE, &ws).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["pruned"], json!(["demo"]));
    assert!(
        !skills_dir(&harness, &ws).await.join("demo").exists(),
        "DB 删除后目录应被清理"
    );
    assert!(mine.join("SKILL.md").is_file(), "agent 自装永不删除");
}

#[tokio::test]
async fn disabled_skill_keeps_its_dir_but_leaves_the_visible_manifest() {
    let harness = Harness::new();
    let ws = id_of(&harness.create_workspace(ALICE, "alice-disable", None).await);
    let (status, body) = create_multi(&harness, ALICE, "demo").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    sync(&harness, ALICE, &ws).await;

    // 停用：目录留着（重新启用不需要重新上传），manifest 里没有它。
    let (status, _, body) = harness
        .send(
            "PATCH",
            "/api/v1/skills/demo",
            ALICE,
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], false);
    let (status, body) = sync(&harness, ALICE, &ws).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["visible"], json!([]));
    assert!(
        skills_dir(&harness, &ws)
            .await
            .join("demo/SKILL.md")
            .is_file()
    );
    let manifest = manifest(&harness, &ws).await;
    assert!(
        manifest["skills"].get("demo").is_none(),
        "停用的技能不能出现在 manifest 里: {manifest}"
    );

    // 重新启用 → 不重新上传就回到清单。
    harness
        .send(
            "PATCH",
            "/api/v1/skills/demo",
            ALICE,
            Some(json!({ "enabled": true })),
        )
        .await;
    let (_, body) = sync(&harness, ALICE, &ws).await;
    assert_eq!(body["visible"], json!(["demo"]));
}

#[tokio::test]
async fn move_renames_the_materialized_dir_and_prunes_the_old_one() {
    let harness = Harness::new();
    let ws = id_of(&harness.create_workspace(ALICE, "alice-move", None).await);
    create_multi(&harness, ALICE, "demo").await;
    sync(&harness, ALICE, &ws).await;
    assert!(
        skills_dir(&harness, &ws)
            .await
            .join("demo/SKILL.md")
            .is_file()
    );

    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/skills/demo/move",
            ALICE,
            Some(json!({ "name": "renamed" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = sync(&harness, ALICE, &ws).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["pruned"], json!(["demo"]));
    assert!(
        !skills_dir(&harness, &ws).await.join("demo").exists(),
        "旧目录应清理"
    );
    assert!(
        skills_dir(&harness, &ws)
            .await
            .join("renamed/references/a.md")
            .is_file(),
        "新目录应带整棵树"
    );
    assert!(manifest(&harness, &ws).await["skills"]["renamed"].is_string());
}

#[tokio::test]
async fn limits_are_real_and_exceeded_uploads_are_413() {
    let harness = Harness::new();
    // 65 个文件 > 64：413 + 明确的 reason。
    let mut files = serde_json::Map::new();
    for index in 0..65 {
        files.insert(format!("f{index}.md"), json!("x"));
    }
    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/skills",
            ALICE,
            Some(json!({ "name": "too-many", "files": files })),
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(code_of(&body), "skill_limit_exceeded");
    assert_eq!(body["detail"]["reason"], "too_many_files");

    // 合计超过 1 MiB：413。
    let mut huge = serde_json::Map::new();
    huge.insert("SKILL.md".to_owned(), json!("# big\n"));
    huge.insert(
        "references/big.md".to_owned(),
        json!("y".repeat(1024 * 1024)),
    );
    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/skills",
            ALICE,
            Some(json!({ "name": "too-big", "files": huge })),
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["detail"]["reason"], "total_bytes_exceeded");

    // 路径越界：400，不是把文件写到目录外面去。
    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/skills",
            ALICE,
            Some(json!({
                "name": "escape",
                "files": { "SKILL.md": "# x\n", "../evil.md": "y" },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "skill_file_invalid");

    // 没有入口文件：400。
    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/skills",
            ALICE,
            Some(json!({ "name": "no-entry", "files": { "references/a.md": "a" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "skill_entry_missing");
}

#[tokio::test]
async fn workspace_skill_overrides_user_skill_in_the_materialized_tree() {
    let harness = Harness::new();
    let ws = id_of(
        &harness
            .create_workspace(ALICE, "alice-override", None)
            .await,
    );
    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/skills",
            ALICE,
            Some(json!({ "name": "review", "content": "用户版\n" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{ws}/skills"),
            ALICE,
            Some(json!({ "name": "review", "content": "工作区版\n" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    sync(&harness, ALICE, &ws).await;
    assert_eq!(
        read_file(&skills_dir(&harness, &ws).await.join("review/SKILL.md")).as_deref(),
        Some("工作区版\n"),
        "物化按合并规则：工作区级覆盖用户级"
    );
}

/// issue #91：同步后 44 个平台技能文件可读；同名用户技能遮住清单与文件；写/删被拒绝。
#[tokio::test]
async fn platform_skills_materialize_and_user_version_wins() {
    let harness = Harness::new();
    let ws = id_of(
        &harness
            .create_workspace(ALICE, "alice-platform", None)
            .await,
    );
    let (status, body) = sync(&harness, ALICE, &ws).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["platform_written"].as_array().map(Vec::len),
        Some(roostbot_api::platform_skills::PLATFORM_SKILLS.len())
    );

    let dir = skills_dir(&harness, &ws).await;
    for skill in roostbot_api::platform_skills::PLATFORM_SKILLS {
        // 整包都要落盘：随包的 `scripts/` 与 `references/` 不是只写在文档里。
        for (rel, body) in skill.files {
            assert_eq!(
                read_file(&dir.join(skill.name).join(rel)).as_deref(),
                Some(*body),
                "平台技能文件不可读: {}/{}",
                skill.name,
                rel
            );
        }
    }
    let (status, body) = harness
        .read_file(ALICE, &ws, ".agents/skills/market-watch/SKILL.md")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let canonical = roostbot_api::platform_skills::get("market-watch")
        .expect("内置技能")
        .content;
    assert_eq!(body["content"], canonical);

    let (status, body) = harness
        .write_file(ALICE, &ws, ".agents/skills/market-watch/SKILL.md", "hacked")
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(code_of(&body), "write_denied");
    let (status, _, body) = harness
        .send(
            "DELETE",
            &format!("/api/v1/workspaces/{ws}/files?path=.agents/skills/market-watch/SKILL.md"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        read_file(&dir.join("market-watch/SKILL.md")).as_deref(),
        Some(canonical),
        "拒绝之后磁盘正文不能变"
    );

    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/skills",
            ALICE,
            Some(json!({
                "name": "market-watch",
                "description": "用户自己的盘面监视",
                "content": "用户版本\n",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = sync(&harness, ALICE, &ws).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        read_file(&dir.join("market-watch/SKILL.md")).as_deref(),
        Some("用户版本\n")
    );
    let (status, body) = harness
        .read_file(ALICE, &ws, ".agents/skills/market-watch/SKILL.md")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "用户版本\n");

    let (status, _, listed) = harness
        .send(
            "GET",
            &format!("/api/v1/skills?workspace_id={ws}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let rows: Vec<&Value> = listed["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .filter(|item| item["name"] == "market-watch")
        .collect();
    assert_eq!(rows.len(), 1, "同名只留用户行: {listed}");
    assert_eq!(rows[0]["source"], "user");
    assert_eq!(rows[0]["shadows_inherited"], true);
    assert_ne!(rows[0]["origin"], "platform");
}

/// 多文件内置技能：整包落盘、挂载点能读随包脚本、详情接口交出整包、坏副本被修回来。
///
/// 这条覆盖 issue #184 的正题——`scripts/` 与 `references/` 要真的到达
/// `.agents/skills/<name>/…` 并且 agent 读得到，而不是只 README 里写着。
#[tokio::test]
async fn multi_file_platform_skill_reaches_disk_and_the_mount() {
    let harness = Harness::new();
    let ws = id_of(
        &harness
            .create_workspace(ALICE, "alice-platform-multi", None)
            .await,
    );
    let skill = roostbot_api::platform_skills::PLATFORM_SKILLS
        .iter()
        .find(|skill| skill.files.iter().any(|(path, _)| path.contains('/')))
        .expect("至少要有一个多文件内置技能");
    let subdir = skill
        .files
        .iter()
        .map(|(path, _)| *path)
        .find(|path| path.contains('/'))
        .expect("多文件技能要有子目录文件");
    let (dir_name, file_name) = subdir.split_once('/').expect("子目录文件");
    let body = skill
        .files
        .iter()
        .find(|(path, _)| *path == subdir)
        .map(|(_, body)| *body)
        .expect("随包文件正文");

    let (status, body_json) = sync(&harness, ALICE, &ws).await;
    assert_eq!(status, StatusCode::OK, "{body_json}");
    let dir = skills_dir(&harness, &ws).await;
    assert_eq!(
        read_file(&dir.join(skill.name).join(subdir)).as_deref(),
        Some(body),
        "随包文件没落盘: {}/{}",
        skill.name,
        subdir
    );

    // 1) 挂载点：列目录看得见 `scripts/`，读文件拿得到正文。
    let (status, listed) = harness
        .list_files(ALICE, &ws, &format!(".agents/skills/{}", skill.name), 1)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let names = common::entry_paths(&listed);
    assert!(names.contains(&"SKILL.md".to_owned()), "{names:?}");
    assert!(
        names.contains(&dir_name.to_owned()),
        "根下缺 {dir_name}: {names:?}"
    );
    let (status, children) = harness
        .list_files(
            ALICE,
            &ws,
            &format!(".agents/skills/{}/{dir_name}", skill.name),
            1,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{children}");
    assert!(
        common::entry_paths(&children).contains(&file_name.to_owned()),
        "{dir_name} 里缺 {file_name}"
    );
    let (status, read) = harness
        .read_file(
            ALICE,
            &ws,
            &format!(".agents/skills/{}/{subdir}", skill.name),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["content"], body);

    // 2) 详情接口：`files` 是整包，计数是实数。
    let (status, _, content) = harness
        .send(
            "GET",
            &format!("/api/v1/skills/{}/content", skill.name),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{content}");
    assert_eq!(
        content["file_count"].as_u64(),
        Some(skill.files.len() as u64),
        "详情要给整包文件数: {content}"
    );
    assert_eq!(content["size_bytes"].as_u64(), Some(skill.size_bytes()));
    let files = content["files"].as_object().expect("files 是对象");
    assert_eq!(files.len(), skill.files.len(), "整包文件都要在: {content}");
    assert_eq!(files[subdir].as_str(), Some(body));
    assert_eq!(
        content["content"].as_str(),
        Some(skill.content),
        "content 仍是入口正文"
    );

    // 3) 随包文件被改坏 → 下一次同步写回内置版本。
    std::fs::write(dir.join(skill.name).join(subdir), "被改坏的脚本\n").expect("改坏");
    let (status, again) = sync(&harness, ALICE, &ws).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert!(
        again["platform_written"]
            .as_array()
            .expect("platform_written")
            .iter()
            .any(|name| name == skill.name),
        "被改坏的包必须重写: {again}"
    );
    assert_eq!(
        read_file(&dir.join(skill.name).join(subdir)).as_deref(),
        Some(body),
        "随包文件必须写回内置版本"
    );

    // 4) 二次同步是 no-op（44 个都 unchanged）。
    let (status, third) = sync(&harness, ALICE, &ws).await;
    assert_eq!(status, StatusCode::OK, "{third}");
    assert!(
        third["platform_written"]
            .as_array()
            .expect("platform_written")
            .is_empty(),
        "{third}"
    );
    assert_eq!(
        third["platform_unchanged"].as_array().map(Vec::len),
        Some(roostbot_api::platform_skills::PLATFORM_SKILLS.len())
    );
}
