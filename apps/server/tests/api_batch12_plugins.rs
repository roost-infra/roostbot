//! 批次 12b/12c 契约测试：插件（分发包装）/ 市场 / 页面插件 / 内容台 / 计费转发。
//!
//! 全部**离网**：`AppState::builder(settings, None)` 落到内存存储；集成配置
//! （console 地址 / 市场清单路径）用 `with_integrations` 注入；计费转发用一个
//! `127.0.0.1` 的假 console，`cargo test` 不碰数据库、真实网络与用户目录。
//!
//! 插件部分（12c）覆盖的验收点：
//! - 上传 zip/tar.gz（multipart）→ 201；`skills/` fan-out 成 SkillStore 行、
//!   `mcpServers` fan-out 成 McpStore 行，两处都带 `source_plugin`；
//! - 技能出现在 `.agents/skills/<name>/SKILL.md` 投影里；`enabled=false` 后
//!   投影里没有它、但行还在；
//! - 卸载删掉两处 fan-out 行；致命问题 422（坏归档 / 缺 name / 多插件）；
//! - 可容忍问题 201 + 每组件 status（非法技能名 → `invalid`）；
//! - export 能直接再上传（round-trip）；`source_url` / `sse-upgrades` 501；
//! - 工具面里**没有** `plugin__` 前缀（空壳已删）。

use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::response::Response;
use axum::{Router, routing::any};
use flate2::Compression;
use flate2::write::GzEncoder;
use http_body_util::BodyExt;
use roostbot_agent::tool::ToolRegistry;
use roostbot_api::tier::TierCache;
use roostbot_api::{AppState, SkillFs, router};
use roostbot_core::{Env, Integrations, Settings};
use roostbot_store::ComponentKind;
use roostbot_tools::FileSystem;
use serde_json::{Value, json};
use tower::ServiceExt;
use zip::write::SimpleFileOptions;

const ALICE: &str = "alice-token";

/// 与 `auth::Principal` 的派生规则一致：`user-<token 前 12 字节>`。
fn user_id(token: &str) -> String {
    format!("user-{}", &token[..token.len().min(12)])
}

fn test_settings(data_dir: &std::path::Path) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: data_dir.to_path_buf(),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

struct Harness {
    app: Router,
    state: AppState,
    /// 只为兜住 TempDir 的生命周期（字段名带下划线：不读它也不告警）。
    _dir: tempfile::TempDir,
    /// 市场静态清单路径（默认不存在 → 空目录）。
    marketplace: PathBuf,
    user: String,
}

impl Harness {
    /// printf：默认未配置 console、市场清单不存在。
    fn new() -> Self {
        Self::with_console(None)
    }

    fn with_console(console_base_url: Option<String>) -> Self {
        Self::with_console_and_tiers(console_base_url, None)
    }

    /// 注入档位缓存（测试过期后重新刷新：`TierCache::with_ttl`）。
    fn with_console_and_tiers(
        console_base_url: Option<String>,
        tiers: Option<Arc<TierCache>>,
    ) -> Self {
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let marketplace = dir.path().join("marketplace.json");
        let integrations = Integrations {
            console_base_url,
            marketplace_file: marketplace.clone(),
        };
        let mut builder = AppState::builder(test_settings(dir.path()), None)
            .with_config_integrations(Arc::new(integrations));
        if let Some(tiers) = tiers {
            builder = builder.with_tier_cache(tiers);
        }
        let state = builder.build();
        Self {
            app: router(state.clone()),
            state,
            _dir: dir,
            marketplace,
            user: user_id(ALICE),
        }
    }

    /// 从内存存储里读回插件（fan-out 测试要看**存储事实**）。
    async fn stored_plugins(&self) -> Vec<roostbot_store::Plugin> {
        self.state
            .stores
            .plugins
            .list_plugins(&self.user, 100)
            .await
            .expect("读插件列表")
    }

    async fn stored_skills(&self) -> Vec<roostbot_store::SkillRecord> {
        self.state
            .stores
            .skills
            .list(&self.user, None)
            .await
            .expect("读技能列表")
    }

    async fn stored_servers(&self) -> Vec<roostbot_store::McpServer> {
        self.state
            .stores
            .mcp
            .list_servers_for_user(&self.user)
            .await
            .expect("读 MCP server 列表")
    }

    /// `.agents/skills` 的只读投影（与回合装配同一个实现）。
    fn skills_fs(&self) -> SkillFs {
        SkillFs::new(self.state.stores.skills.clone(), self.user.clone(), None)
    }
}

async fn call(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<Vec<u8>>,
    token: Option<&str>,
) -> Response {
    let content_type = body.is_some().then_some("application/json");
    call_ct(app, method, uri, body, content_type, token).await
}

async fn call_ct(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<Vec<u8>>,
    content_type: Option<&str>,
    token: Option<&str>,
) -> Response {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    let body = body.map_or_else(Body::empty, Body::from);
    app.clone()
        .oneshot(builder.body(body).expect("合法请求"))
        .await
        .expect("请求不 panic")
}

async fn body_bytes(response: Response) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .expect("读响应体")
        .to_bytes()
        .to_vec()
}

async fn body_json(response: Response) -> Value {
    let bytes = body_bytes(response).await;
    serde_json::from_slice(&bytes).unwrap_or_else(|err| {
        panic!(
            "响应不是 JSON（{err}）: {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

fn raw(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("序列化 JSON")
}

// ------------------------------------------------------------ 包夹具

fn plugin_manifest(name: &str, version: &str) -> Vec<u8> {
    raw(&json!({
        "name": name,
        "version": version,
        "description": "测试插件",
        "author": "Roost",
        "license": "MIT",
        "keywords": ["test"],
        // 未知顶层字段必须被容忍并原样保留（export round-trip）。
        "x-unknown": {"kept": true},
    }))
}

fn skill_md(body: &str) -> Vec<u8> {
    format!("---\ndescription: 测试技能\n---\n\n# 测试技能\n\n{body}\n").into_bytes()
}

fn mcp_json(value: &Value) -> Vec<u8> {
    raw(value)
}

fn zip_file(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buffer);
        for (path, data) in entries {
            zip.start_file(*path, SimpleFileOptions::default())
                .expect("写 zip 条目");
            zip.write_all(data).expect("写 zip 内容");
        }
        zip.finish().expect("收口 zip");
    }
    buffer.into_inner()
}

fn tgz_file(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (path, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, *path, data.as_slice())
            .expect("写 tar 条目");
    }
    let encoder = builder.into_inner().expect("收口 tar");
    encoder.finish().expect("收口 gzip")
}

/// 一个最小插件包：`plugin.json` + 额外条目。
fn plugin_zip(name: &str, version: &str, extra: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut entries: Vec<(&str, Vec<u8>)> = vec![("plugin.json", plugin_manifest(name, version))];
    entries.extend(extra.iter().map(|(path, data)| (*path, data.clone())));
    zip_file(&entries)
}

fn multipart(parts: &[(&str, Option<&str>, &[u8])]) -> (String, Vec<u8>) {
    const BOUNDARY: &str = "----roostbot-test-boundary";
    let mut body = Vec::new();
    for (name, filename, data) in parts {
        body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
        match filename {
            Some(filename) => body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\n\
                     Content-Type: application/octet-stream\r\n\r\n"
                )
                .as_bytes(),
            ),
            None => body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            ),
        }
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={BOUNDARY}"), body)
}

async fn upload(app: &Router, bytes: &[u8], filename: &str) -> Response {
    let (content_type, body) = multipart(&[("file", Some(filename), bytes)]);
    call_ct(
        app,
        Method::POST,
        "/api/v1/plugins/upload",
        Some(body),
        Some(&content_type),
        Some(ALICE),
    )
    .await
}

async fn get_plugin_view(app: &Router, name: &str) -> Value {
    let response = call(
        app,
        Method::GET,
        &format!("/api/v1/plugins/{name}"),
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await
}

fn component<'a>(view: &'a Value, kind: &str, key: &str) -> &'a Value {
    view["components"]
        .as_array()
        .expect("组件数组")
        .iter()
        .find(|component| component["kind"] == kind && component["key"] == key)
        .unwrap_or_else(|| panic!("组件清单里没有 {kind}:{key}：{view}"))
}

// ------------------------------------------------------------ 1. 上传 + fan-out

#[tokio::test]
async fn upload_zip_with_skill_creates_plugin_and_component() {
    let h = Harness::new();
    let bytes = plugin_zip(
        "market-brief",
        "1.0.0",
        &[("skills/review/SKILL.md", skill_md("审查 diff"))],
    );
    let response = upload(&h.app, &bytes, "market-brief.zip").await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/api/v1/plugins/market-brief")
    );
    let created = body_json(response).await;
    assert_eq!(created["plugin"]["name"], "market-brief");
    assert_eq!(created["plugin"]["version"], "1.0.0");
    assert_eq!(created["plugin"]["enabled"], true);
    assert_eq!(created["report"]["skills_created"], 1);
    assert_eq!(created["report"]["components"][0]["kind"], "skill");
    assert_eq!(created["report"]["components"][0]["key"], "review");
    assert_eq!(created["report"]["components"][0]["status"], "created");

    let view = get_plugin_view(&h.app, "market-brief").await;
    assert_eq!(component(&view, "skill", "review")["enabled"], true);
    assert_eq!(component(&view, "skill", "review")["status"], "enabled");
    // 插件不再声明工具（空壳已删）。
    assert!(view.get("tools").is_none(), "插件视图不该再有工具清单");
}

#[tokio::test]
async fn uploaded_skill_appears_in_the_agents_skills_projection() {
    let h = Harness::new();
    let bytes = plugin_zip(
        "market-brief",
        "1.0.0",
        &[
            ("skills/review/SKILL.md", skill_md("审查 diff")),
            (
                "skills/review/references/notes.md",
                "# 备注\n\n- 先看测试".as_bytes().to_vec(),
            ),
        ],
    );
    assert_eq!(
        upload(&h.app, &bytes, "market-brief.zip").await.status(),
        StatusCode::CREATED
    );

    // 投影就是 `.agents/skills/<name>/SKILL.md`（批次 8b 的实现，直接复用）。
    let fs = h.skills_fs();
    let read = fs
        .read_file("review/SKILL.md", 1, None)
        .await
        .expect("技能在投影里");
    assert!(read.content.contains("审查 diff"));
    assert!(
        read.content.contains("references/notes.md"),
        "多文件技能按约定拼进同一条 content：{}",
        read.content
    );

    // 存储事实：一行技能，带 provenance。
    let skills = h.stored_skills().await;
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].name, "review");
    assert_eq!(skills[0].source_plugin.as_deref(), Some("market-brief"));
    assert!(skills[0].enabled);
}

#[tokio::test]
async fn upload_with_mcp_json_writes_a_server_row_with_provenance() {
    let h = Harness::new();
    let bytes = plugin_zip(
        "market-brief",
        "1.0.0",
        &[(
            "mcp.json",
            mcp_json(&json!({
                "mcpServers": {
                    "github": {
                        "type": "stdio",
                        "command": "npx",
                        "args": ["-y", "server-github"],
                        "env": {"GITHUB_TOKEN": "should-not-be-stored"}
                    }
                }
            })),
        )],
    );
    let response = upload(&h.app, &bytes, "market-brief.zip").await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = body_json(response).await;
    assert_eq!(created["report"]["servers_created"], 1);
    assert_eq!(created["report"]["components"][0]["kind"], "mcp");
    assert_eq!(created["report"]["components"][0]["key"], "github");
    assert_eq!(created["report"]["components"][0]["status"], "created");

    let servers = h.stored_servers().await;
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].name, "github");
    assert_eq!(servers[0].source_plugin.as_deref(), Some("market-brief"));
    assert_eq!(servers[0].command.as_deref(), Some("npx"));
    assert_eq!(servers[0].env_refs, vec!["GITHUB_TOKEN"]);
    // 值绝不落库。
    assert!(!format!("{servers:?}").contains("should-not-be-stored"));
}

#[tokio::test]
async fn uninstall_removes_skill_and_mcp_rows() {
    let h = Harness::new();
    let bytes = plugin_zip(
        "market-brief",
        "1.0.0",
        &[
            ("skills/review/SKILL.md", skill_md("审查 diff")),
            (
                "mcp.json",
                mcp_json(&json!({
                    "mcpServers": {
                        "github": {"type": "stdio", "command": "npx"}
                    }
                })),
            ),
        ],
    );
    assert_eq!(
        upload(&h.app, &bytes, "market-brief.zip").await.status(),
        StatusCode::CREATED
    );
    assert_eq!(h.stored_skills().await.len(), 1);
    assert_eq!(h.stored_servers().await.len(), 1);

    let deleted = call(
        &h.app,
        Method::DELETE,
        "/api/v1/plugins/market-brief",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

    assert!(h.stored_plugins().await.is_empty());
    assert!(h.stored_skills().await.is_empty(), "技能行必须一起删");
    assert!(
        h.stored_servers().await.is_empty(),
        "MCP server 行必须一起删"
    );
    let read = h.skills_fs().read_file("review/SKILL.md", 1, None).await;
    assert!(read.is_err(), "卸载后投影里也不该有它");
}

#[tokio::test]
async fn disabled_plugin_hides_skills_from_the_projection_but_keeps_rows() {
    let h = Harness::new();
    let bytes = plugin_zip(
        "market-brief",
        "1.0.0",
        &[("skills/review/SKILL.md", skill_md("审查 diff"))],
    );
    assert_eq!(
        upload(&h.app, &bytes, "market-brief.zip").await.status(),
        StatusCode::CREATED
    );

    let patched = call(
        &h.app,
        Method::PATCH,
        "/api/v1/plugins/market-brief/enabled",
        Some(raw(&json!({"enabled": false}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(patched.status(), StatusCode::OK);
    let view = body_json(patched).await;
    assert_eq!(view["enabled"], false);
    assert_eq!(component(&view, "skill", "review")["enabled"], false);
    assert_eq!(component(&view, "skill", "review")["status"], "disabled");

    // 行还在（用户改过的内容不能丢），只是不进投影。
    let skills = h.stored_skills().await;
    assert_eq!(skills.len(), 1);
    assert!(!skills[0].enabled);
    assert!(
        h.skills_fs()
            .read_file("review/SKILL.md", 1, None)
            .await
            .is_err(),
        "停用插件的技能不得出现在 .agents/skills"
    );

    // 重新启用 → 回到投影。
    let patched = call(
        &h.app,
        Method::PATCH,
        "/api/v1/plugins/market-brief/enabled",
        Some(raw(&json!({"enabled": true}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(patched.status(), StatusCode::OK);
    assert!(
        h.skills_fs()
            .read_file("review/SKILL.md", 1, None)
            .await
            .is_ok()
    );
}

// ------------------------------------------------------------ 2. 致命 422

#[tokio::test]
async fn bad_zip_is_422_invalid_archive() {
    let h = Harness::new();
    let response = upload(&h.app, b"this is not an archive", "broken.zip").await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "invalid_archive");
    assert!(h.stored_plugins().await.is_empty());
}

#[tokio::test]
async fn missing_name_is_422_with_the_field() {
    let h = Harness::new();
    let bytes = zip_file(&[(
        "plugin.json",
        raw(&json!({"version": "1.0.0", "description": "缺 name"})),
    )]);
    let response = upload(&h.app, &bytes, "plugin.zip").await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "invalid_plugin_manifest");
    assert_eq!(detail["detail"]["field"], "name");
    assert!(h.stored_plugins().await.is_empty(), "422 不该落库");
}

#[tokio::test]
async fn two_manifests_in_one_archive_is_422_multiple_plugins() {
    let h = Harness::new();
    let bytes = zip_file(&[
        ("plugin.json", plugin_manifest("one", "1.0.0")),
        ("plugins/two/plugin.json", plugin_manifest("two", "1.0.0")),
    ]);
    let response = upload(&h.app, &bytes, "marketplace.zip").await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "multiple_plugins");
    let candidates = detail["detail"]["candidates"].as_array().expect("候选列表");
    assert_eq!(candidates.len(), 2);
    assert!(candidates.iter().any(|candidate| candidate == "."));
    assert!(
        candidates
            .iter()
            .any(|candidate| candidate == "plugins/two")
    );
    assert!(h.stored_plugins().await.is_empty());
}

#[tokio::test]
async fn subdir_selects_one_plugin_out_of_a_multi_plugin_archive() {
    let h = Harness::new();
    let bytes = zip_file(&[
        ("plugin.json", plugin_manifest("root-one", "1.0.0")),
        ("plugins/two/plugin.json", plugin_manifest("two", "1.0.0")),
        ("plugins/two/skills/review/SKILL.md", skill_md("two 的技能")),
    ]);
    let (content_type, body) = multipart(&[
        ("file", Some("marketplace.zip"), bytes.as_slice()),
        ("subdir", None, b"plugins/two"),
    ]);
    let response = call_ct(
        &h.app,
        Method::POST,
        "/api/v1/plugins/upload",
        Some(body),
        Some(&content_type),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = body_json(response).await;
    assert_eq!(created["plugin"]["name"], "two");
    assert_eq!(h.stored_skills().await.len(), 1);
}

#[tokio::test]
async fn oversized_package_is_413() {
    let h = Harness::new();
    // 用伪随机字节：全 `a` 的 8 MiB 会被 deflate 压到几 KB，测不到 413。
    let mut state = 0x1234_5678u32;
    let big: Vec<u8> = (0..=roostbot_store::MAX_PACKAGE_BYTES)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let bytes = plugin_zip("big", "1.0.0", &[("big.bin", big)]);
    let response = upload(&h.app, &bytes, "big.zip").await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "upload_too_large"
    );
}

#[tokio::test]
async fn upload_requires_a_file_field() {
    let h = Harness::new();
    let (content_type, body) = multipart(&[("subdir", None, b"whatever")]);
    let response = call_ct(
        &h.app,
        Method::POST,
        "/api/v1/plugins/upload",
        Some(body),
        Some(&content_type),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "invalid_upload"
    );
}

// ------------------------------------------------------------ 3. 可容忍 201

#[tokio::test]
async fn invalid_skill_name_is_201_with_invalid_component() {
    let h = Harness::new();
    let bytes = plugin_zip(
        "market-brief",
        "1.0.0",
        &[
            // 空格在技能名里非法 → 这条组件 invalid，但整个包照常装。
            ("skills/bad name/SKILL.md", skill_md("坏的")),
            ("skills/good/SKILL.md", skill_md("好的")),
        ],
    );
    let response = upload(&h.app, &bytes, "market-brief.zip").await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = body_json(response).await;
    let components = created["report"]["components"].as_array().expect("组件");
    let bad = components
        .iter()
        .find(|component| component["key"] == "bad name")
        .expect("非法技能要有结果");
    assert_eq!(bad["status"], "invalid");
    assert!(!bad["reason"].as_str().unwrap_or_default().is_empty());
    let good = components
        .iter()
        .find(|component| component["key"] == "good")
        .expect("合法技能照常装");
    assert_eq!(good["status"], "created");
    assert_eq!(h.stored_skills().await.len(), 1);
}

#[tokio::test]
async fn installing_the_same_plugin_twice_is_409() {
    let h = Harness::new();
    let bytes = plugin_zip("market-brief", "1.0.0", &[]);
    assert_eq!(
        upload(&h.app, &bytes, "market-brief.zip").await.status(),
        StatusCode::CREATED
    );
    let again = upload(&h.app, &bytes, "market-brief.zip").await;
    assert_eq!(
        again.status(),
        StatusCode::CONFLICT,
        "同名插件重复安装：整个插件 409（组件级 exists 只用于跨插件撞名）"
    );
    let detail = body_json(again).await;
    assert_eq!(detail["detail"]["code"], "plugin_exists");
    assert_eq!(detail["detail"]["name"], "market-brief");
}

// ------------------------------------------------------------ 4. 更新 / 导出

#[tokio::test]
async fn update_upload_replaces_the_old_fan_out() {
    let h = Harness::new();
    let first = plugin_zip(
        "market-brief",
        "1.0.0",
        &[("skills/old/SKILL.md", skill_md("旧技能"))],
    );
    assert_eq!(
        upload(&h.app, &first, "market-brief.zip").await.status(),
        StatusCode::CREATED
    );

    let second = plugin_zip(
        "market-brief",
        "2.0.0",
        &[
            ("skills/old/SKILL.md", skill_md("旧技能 v2")),
            ("skills/new/SKILL.md", skill_md("新技能")),
        ],
    );
    let (content_type, body) = multipart(&[("file", Some("market-brief.zip"), second.as_slice())]);
    let response = call_ct(
        &h.app,
        Method::POST,
        "/api/v1/plugins/market-brief/update/upload",
        Some(body),
        Some(&content_type),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let updated = body_json(response).await;
    assert_eq!(updated["plugin"]["version"], "2.0.0");
    assert_eq!(updated["report"]["skills_created"], 2);

    let mut names: Vec<String> = h
        .stored_skills()
        .await
        .into_iter()
        .map(|skill| skill.name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["new", "old"], "旧 fan-out 必须先删再装");
    let skills = h.stored_skills().await;
    let old = skills
        .iter()
        .find(|skill| skill.name == "old")
        .expect("old");
    assert!(old.content.contains("旧技能 v2"), "内容要被新包替换");
}

#[tokio::test]
async fn update_upload_rejects_a_different_plugin_name() {
    let h = Harness::new();
    assert_eq!(
        upload(&h.app, &plugin_zip("market-brief", "1.0.0", &[]), "a.zip")
            .await
            .status(),
        StatusCode::CREATED
    );
    let (content_type, body) = multipart(&[(
        "file",
        Some("other.zip"),
        plugin_zip("other", "2.0.0", &[]).as_slice(),
    )]);
    let response = call_ct(
        &h.app,
        Method::POST,
        "/api/v1/plugins/market-brief/update/upload",
        Some(body),
        Some(&content_type),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(response).await["detail"]["code"], "name_mismatch");
}

#[tokio::test]
async fn export_can_be_uploaded_again() {
    let h = Harness::new();
    let bytes = plugin_zip(
        "market-brief",
        "1.0.0",
        &[
            ("skills/review/SKILL.md", skill_md("审查 diff")),
            (
                "README.md",
                "# Market Brief\n\n每日简报。".as_bytes().to_vec(),
            ),
        ],
    );
    assert_eq!(
        upload(&h.app, &bytes, "market-brief.zip").await.status(),
        StatusCode::CREATED
    );

    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/plugins/market-brief/export",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/zip")
    );
    assert!(
        response
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("market-brief-1.0.0.zip")),
        "导出必须带附件文件名"
    );
    let exported = body_bytes(response).await;

    // 卸载后把导出的 zip 原样再导入：201，技能还在，未知字段也保住了。
    assert_eq!(
        call(
            &h.app,
            Method::DELETE,
            "/api/v1/plugins/market-brief",
            None,
            Some(ALICE),
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    let reimported = upload(&h.app, &exported, "round-trip.zip").await;
    assert_eq!(reimported.status(), StatusCode::CREATED);
    let view = get_plugin_view(&h.app, "market-brief").await;
    assert_eq!(component(&view, "skill", "review")["enabled"], true);
    assert_eq!(component(&view, "skill", "review")["status"], "enabled");
    let skills = h.stored_skills().await;
    assert!(skills[0].content.contains("审查 diff"));
}

// ------------------------------------------------------------ 5. 501 / 工具面

#[tokio::test]
async fn source_url_install_is_501() {
    let h = Harness::new();
    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins",
        Some(raw(
            &json!({"source_url": "https://example.com/plugin.zip"}),
        )),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "source_url_unsupported");
    assert!(h.stored_plugins().await.is_empty(), "501 不假装拉取");
}

#[tokio::test]
async fn update_route_and_sse_upgrades_are_501() {
    let h = Harness::new();
    assert_eq!(
        upload(&h.app, &plugin_zip("market-brief", "1.0.0", &[]), "a.zip")
            .await
            .status(),
        StatusCode::CREATED
    );

    let update = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/market-brief/update",
        Some(raw(
            &json!({"source_url": "https://example.com/plugin.zip"}),
        )),
        Some(ALICE),
    )
    .await;
    assert_eq!(update.status(), StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        body_json(update).await["detail"]["code"],
        "source_url_unsupported"
    );

    let upgrade = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/market-brief/sse-upgrades",
        Some(b"{}".to_vec()),
        Some(ALICE),
    )
    .await;
    assert_eq!(upgrade.status(), StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        upgrade
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default(),
        "application/json",
        "未实现时不能改回 SSE（否则前端会等流）"
    );
    assert_eq!(
        body_json(upgrade).await["detail"]["code"],
        "upgrade_stream_unsupported"
    );

    // 不存在的插件先 404（比 501 更准确）。
    let missing = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/nope/sse-upgrades",
        Some(b"{}".to_vec()),
        Some(ALICE),
    )
    .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn plugins_no_longer_contribute_tools_to_the_surface() {
    let h = Harness::new();
    let bytes = plugin_zip(
        "market-brief",
        "1.0.0",
        &[
            ("skills/review/SKILL.md", skill_md("审查 diff")),
            (
                "mcp.json",
                mcp_json(&json!({
                    "mcpServers": {"github": {"type": "stdio", "command": "npx"}}
                })),
            ),
        ],
    );
    assert_eq!(
        upload(&h.app, &bytes, "market-brief.zip").await.status(),
        StatusCode::CREATED
    );

    // 插件只 fan-out 技能 / MCP，不再往工具面注入 `plugin__` 工具。
    let view = get_plugin_view(&h.app, "market-brief").await;
    assert!(view.get("tools").is_none());
    let kinds: Vec<&str> = view["components"]
        .as_array()
        .expect("组件")
        .iter()
        .map(|component| component["kind"].as_str().unwrap_or_default())
        .collect();
    assert!(kinds.iter().all(|kind| matches!(*kind, "skill" | "mcp")));

    // 真正的工具面（文件工具三件套 + 本回合可注册的工具）里没有插件命名空间。
    let fs: Arc<dyn FileSystem> = Arc::new(h.skills_fs());
    let registry = ToolRegistry::new();
    for tool in roostbot_tools::fs_tools(fs) {
        registry.register(tool);
    }
    let surface = registry.surface();
    assert!(
        surface
            .specs()
            .iter()
            .all(|spec| !spec.name.starts_with("plugin__")),
        "工具面里不该再出现 plugin__ 前缀：{:?}",
        surface
            .specs()
            .iter()
            .map(|spec| &spec.name)
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn plugins_require_a_bearer_token() {
    let h = Harness::new();
    for (method, uri, body) in [
        (Method::GET, "/api/v1/plugins", None),
        (
            Method::POST,
            "/api/v1/plugins",
            Some(raw(&json!({"source_url": "x"}))),
        ),
        (Method::DELETE, "/api/v1/plugins/market-brief", None),
    ] {
        let response = call(&h.app, method, uri, body, None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }
}

#[tokio::test]
async fn tgz_upload_works_too() {
    let h = Harness::new();
    let bytes = tgz_file(&[
        ("plugin.json", plugin_manifest("market-brief", "1.0.0")),
        ("skills/review/SKILL.md", skill_md("tar 里的技能")),
    ]);
    let response = upload(&h.app, &bytes, "market-brief.tar.gz").await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{:?}",
        body_json(response).await
    );
    let skills = h.stored_skills().await;
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].source_plugin.as_deref(), Some("market-brief"));
}

/// 组件种类枚举是公开契约的一部分（报告里用 `skill` / `mcp` / `subagent`）。
#[test]
fn component_kinds_cover_skills_mcp_and_subagents() {
    assert_eq!(ComponentKind::Skill.as_str(), "skill");
    assert_eq!(ComponentKind::Mcp.as_str(), "mcp");
    assert_eq!(ComponentKind::Subagent.as_str(), "subagent");
}

// ------------------------------------------------------------ 6. 市场

/// issue #34：目录改为编进二进制的 9 个 dsalpha 包；前端读 `entries`。
#[tokio::test]
async fn marketplace_lists_the_nine_bundled_packs() {
    let h = Harness::new();
    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/marketplace",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["configured"], json!(true));
    assert_eq!(body["source"], "bundled", "source 从 static 改为 bundled");
    assert!(
        body.get("plugins").is_none(),
        "前端读 entries；旧 plugins 键已废弃: {body}"
    );
    let entries = body["entries"].as_array().expect("entries 必须是数组");
    assert_eq!(entries.len(), 9, "9 个包必须全部出现: {body}");
    for entry in entries {
        assert!(
            entry["name"].as_str().is_some_and(|name| !name.is_empty()),
            "缺 name: {entry}"
        );
        assert!(
            entry["description"]
                .as_str()
                .is_some_and(|description| !description.is_empty()),
            "缺 description: {entry}"
        );
        assert!(
            entry["source_url"]
                .as_str()
                .is_some_and(|source| source.contains("/plugins/")),
            "缺 source_url: {entry}"
        );
        assert_eq!(entry["installed"], json!(false));
    }
}

/// 旧的 `ROOSTBOT_MARKETPLACE_FILE` / `marketplace.json` 不再参与响应：
/// issue #34 之后目录是编进二进制的，运维放的文件不会改变市场内容。
#[tokio::test]
async fn legacy_marketplace_file_is_ignored() {
    let h = Harness::new();
    std::fs::write(&h.marketplace, br#"[{"name":"legacy","version":"1.0.0"}]"#).expect("写旧清单");
    let body = body_json(
        call(
            &h.app,
            Method::GET,
            "/api/v1/marketplace",
            None,
            Some(ALICE),
        )
        .await,
    )
    .await;
    assert_eq!(body["source"], "bundled");
    assert_eq!(body["entries"].as_array().map(Vec::len), Some(9));
    assert!(
        body["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .all(|entry| entry["name"] != "legacy"),
        "旧文件不应出现在内置目录里: {body}"
    );
}

// ------------------------------------------------------------ 7. 页面插件

#[tokio::test]
async fn page_plugins_toggle_and_config_are_upserted() {
    let h = Harness::new();
    let created = call(
        &h.app,
        Method::PATCH,
        "/api/v1/page-plugins/content-desk",
        Some(raw(&json!({"enabled": true}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(created.status(), StatusCode::OK);
    let created = body_json(created).await;
    assert_eq!(created["plugin_id"], "content-desk");
    assert_eq!(created["enabled"], true);
    assert_eq!(created["config"], json!({}));

    let listed = body_json(
        call(
            &h.app,
            Method::GET,
            "/api/v1/page-plugins",
            None,
            Some(ALICE),
        )
        .await,
    )
    .await;
    assert_eq!(listed["page_plugins"].as_array().expect("数组").len(), 1);

    // 只改 config：enabled 保持不变（省略 ≠ 关闭）。
    let patched = body_json(
        call(
            &h.app,
            Method::PATCH,
            "/api/v1/page-plugins/content-desk",
            Some(raw(&json!({"config": {"layout": "wide"}}))),
            Some(ALICE),
        )
        .await,
    )
    .await;
    assert_eq!(patched["enabled"], true);
    assert_eq!(patched["config"], json!({"layout": "wide"}));

    let disabled = body_json(
        call(
            &h.app,
            Method::PATCH,
            "/api/v1/page-plugins/content-desk",
            Some(raw(&json!({"enabled": false}))),
            Some(ALICE),
        )
        .await,
    )
    .await;
    assert_eq!(disabled["enabled"], false);
}

#[tokio::test]
async fn page_plugins_reject_empty_or_malformed_patches() {
    let h = Harness::new();
    let empty = call(
        &h.app,
        Method::PATCH,
        "/api/v1/page-plugins/content-desk",
        Some(raw(&json!({}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(empty).await["detail"]["code"],
        "invalid_page_plugin_patch"
    );

    let bad_config = call(
        &h.app,
        Method::PATCH,
        "/api/v1/page-plugins/content-desk",
        Some(raw(&json!({"config": [1, 2]}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(bad_config.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(bad_config).await["detail"]["code"],
        "invalid_config"
    );

    let bad_id = call(
        &h.app,
        Method::PATCH,
        "/api/v1/page-plugins/Bad_Id",
        Some(raw(&json!({"enabled": true}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(bad_id).await["detail"]["code"],
        "invalid_plugin_id"
    );
}

// ------------------------------------------------------------ 8. 内容台

/// 默认文档（dsalpha `_default_state`）。
fn assert_default_state(state: &Value) {
    assert_eq!(state["version"], 1);
    assert_eq!(state["items"], json!([]));
    assert_eq!(state["metrics"], json!([]));
    assert_eq!(state["styles"][0]["id"], "style-default");
    assert_eq!(state["activeStyleId"], "style-default");
}

async fn post_ops(app: &Router, body: &Value) -> Response {
    call(
        app,
        Method::POST,
        "/api/v1/content-desk/ops",
        Some(raw(body)),
        Some(ALICE),
    )
    .await
}

async fn read_desk(app: &Router) -> Value {
    body_json(
        call(
            app,
            Method::GET,
            "/api/v1/content-desk/state",
            None,
            Some(ALICE),
        )
        .await,
    )
    .await
}

#[tokio::test]
async fn content_desk_state_starts_from_the_default_document() {
    let h = Harness::new();
    let first = read_desk(&h.app).await;
    assert_eq!(first["revision"], 0);
    assert_default_state(&first["state"]);

    let second = read_desk(&h.app).await;
    assert_eq!(first, second, "重复读取必须幂等（单行，不新建也不改时间）");
}

#[tokio::test]
async fn content_desk_add_item_writes_through_the_op_vocabulary() {
    let h = Harness::new();
    let response = post_ops(
        &h.app,
        &json!({
            "revision": 0,
            "ops": [{"op": "add_item", "title": "行情周报", "body": "正文", "kind": "topic"}],
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let written = body_json(response).await;
    assert_eq!(written["revision"], 1);
    let items = written["state"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["title"], "行情周报");
    assert_eq!(items[0]["kind"], "topic");
    assert!(
        items[0]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("it_")),
        "新条目要有 id"
    );

    // 写进去的东西能被下一次 GET 读到（revision 也持久化）。
    let read = read_desk(&h.app).await;
    assert_eq!(read["revision"], 1);
    assert_eq!(read["state"]["items"], written["state"]["items"]);
}

#[tokio::test]
async fn content_desk_accepts_a_single_op_object() {
    let h = Harness::new();
    let response = post_ops(
        &h.app,
        &json!({"revision": 0, "op": "add_item", "title": "单条"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let written = body_json(response).await;
    assert_eq!(written["revision"], 1);
    assert_eq!(
        written["state"]["items"].as_array().expect("items").len(),
        1
    );
}

#[tokio::test]
async fn content_desk_stale_revision_is_a_409() {
    let h = Harness::new();
    let first = post_ops(
        &h.app,
        &json!({"revision": 0, "ops": [{"op": "add_item", "title": "先写的"}]}),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(body_json(first).await["revision"], 1);

    let stale = post_ops(
        &h.app,
        &json!({"revision": 0, "ops": [{"op": "add_item", "title": "过时的"}]}),
    )
    .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let detail = body_json(stale).await;
    assert_eq!(detail["detail"]["code"], "revision_conflict");
    assert_eq!(detail["detail"]["current"], 1);

    // 409 不落库：库里仍是第一次写入的 revision / 状态。
    let read = read_desk(&h.app).await;
    assert_eq!(read["revision"], 1);
    assert_eq!(read["state"]["items"].as_array().expect("items").len(), 1);
}

#[tokio::test]
async fn content_desk_unknown_ops_are_400_with_the_seven_known_ops() {
    let h = Harness::new();
    let response = post_ops(
        &h.app,
        &json!({
            "revision": 0,
            "ops": [
                {"op": "add_item", "title": "先应用的"},
                {"op": "generate", "payload": {"topic": "行情"}}
            ],
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "unsupported_op");
    assert_eq!(detail["detail"]["op"], "generate");
    let known = detail["detail"]["known_ops"].as_array().expect("known_ops");
    assert_eq!(known.len(), 7);
    for op in [
        "add_item",
        "update_item",
        "delete_item",
        "add_style",
        "set_active_style",
        "add_metric",
        "delete_metric",
    ] {
        assert!(
            known.iter().any(|known| known.as_str() == Some(op)),
            "已知 op 里缺 {op}"
        );
    }

    // 校验在应用之前：整批都不写。
    let read = read_desk(&h.app).await;
    assert_eq!(read["revision"], 0);
    assert_default_state(&read["state"]);
}

#[tokio::test]
async fn content_desk_state_over_512_kb_is_a_413() {
    let h = Harness::new();
    let response = post_ops(
        &h.app,
        &json!({
            "revision": 0,
            "ops": [{
                "op": "add_item",
                "title": "太大",
                "draft": {"blob": "x".repeat(600_000)},
            }],
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "state_too_large");
    assert_eq!(detail["detail"]["limit_bytes"], 512_000);

    // 超限不落库。
    let read = read_desk(&h.app).await;
    assert_eq!(read["revision"], 0);
    assert_default_state(&read["state"]);
}

// ------------------------------------------------------------ 9. 计费转发

/// 假 console：返回固定原始字节，记录被打了多少次、打到哪个路径、带了什么 Bearer。
#[derive(Clone)]
struct FakeConsoleState {
    hits: Arc<AtomicUsize>,
    paths: Arc<std::sync::Mutex<Vec<String>>>,
    authorizations: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    body: &'static str,
    status: StatusCode,
}

struct FakeConsole {
    base_url: String,
    hits: Arc<AtomicUsize>,
    paths: Arc<std::sync::Mutex<Vec<String>>>,
    authorizations: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeConsole {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn console_handler(
    State(state): State<FakeConsoleState>,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    state.hits.fetch_add(1, Ordering::SeqCst);
    state
        .paths
        .lock()
        .expect("paths lock")
        .push(uri.path().to_owned());
    state.authorizations.lock().expect("auth lock").push(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
    );
    let mut response = Response::new(Body::from(state.body));
    *response.status_mut() = state.status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

async fn spawn_console(body: &'static str, status: StatusCode) -> FakeConsole {
    let hits = Arc::new(AtomicUsize::new(0));
    let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
    let authorizations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let state = FakeConsoleState {
        hits: hits.clone(),
        paths: paths.clone(),
        authorizations: authorizations.clone(),
        body,
        status,
    };
    let app = Router::new()
        .fallback(any(console_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假 console");
    let addr = listener.local_addr().expect("读地址");
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("假 console 启动");
    });
    FakeConsole {
        base_url: format!("http://{addr}"),
        hits,
        paths,
        authorizations,
        task,
    }
}

#[tokio::test]
async fn billing_unconfigured_is_503() {
    let h = Harness::new();
    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/billing/roost",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "console_unconfigured");
}

#[tokio::test]
async fn billing_forwards_the_console_response_verbatim() {
    const UPSTREAM: &str = r#"{"balance":12.5,"currency":"USD","plan":{"name":"pro","seats":3}}"#;
    let console = spawn_console(UPSTREAM, StatusCode::OK).await;
    let h = Harness::with_console(Some(console.base_url.clone()));

    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/billing/roost",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json; charset=utf-8"),
        "内容类型也要转发"
    );
    let bytes = body_bytes(response).await;
    assert_eq!(
        String::from_utf8_lossy(&bytes),
        UPSTREAM,
        "响应体必须逐字节原样返回（不重新序列化）"
    );
    assert_eq!(console.hits.load(Ordering::SeqCst), 1, "只打一次上游");
    assert_eq!(
        *console.paths.lock().expect("paths lock"),
        vec!["/api/auth/validate".to_owned()],
        "必须调用 Console validate，而不是转发同名的 /api/v1/billing/roost"
    );
    assert_eq!(
        *console.authorizations.lock().expect("auth lock"),
        vec![Some(format!("Bearer {ALICE}"))],
        "用户 Bearer 必须原样带给 Console"
    );
}

/// #234：validate 形状映射成前端 `RoostBilling` 字段，原字段保留；
/// 同时把 `access_tier` 写进进程内缓存（模型锁定用）。
#[tokio::test]
async fn billing_maps_validate_to_plan_usage_fields() {
    const UPSTREAM: &str = r#"{
        "access_tier": 2,
        "plan_display_name": "dsalpha_pro",
        "scopes": ["workspace:always_on"],
        "quota": {
            "allowed": true,
            "remaining_credits": 1234.5,
            "credit_limit": 38000,
            "used_credits": 100.5
        }
    }"#;
    let console = spawn_console(UPSTREAM, StatusCode::OK).await;
    let h = Harness::with_console(Some(console.base_url.clone()));

    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/billing/roost",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["enabled"], json!(true));
    assert_eq!(body["available"], json!(true));
    assert_eq!(body["plan"], json!("dsalpha_pro"));
    assert_eq!(body["access_tier"], json!(2));
    assert_eq!(body["remaining_credits"], json!(1234.5));
    assert_eq!(body["credit_limit"], json!(38000));
    assert_eq!(body["used_credits"], json!(100.5));
    assert_eq!(body["allowed"], json!(true));
    // 原 validate 字段仍在：旧消费方不会因为这次映射而缺字段。
    assert_eq!(body["plan_display_name"], json!("dsalpha_pro"));
    assert_eq!(body["quota"]["allowed"], json!(true));

    assert_eq!(
        h.state.tiers.get(&h.user),
        Some(2),
        "validate 的 access_tier 必须写进缓存"
    );
}

#[tokio::test]
async fn billing_passes_upstream_errors_through() {
    let console = spawn_console(r#"{"detail":"token expired"}"#, StatusCode::UNAUTHORIZED).await;
    let h = Harness::with_console(Some(console.base_url.clone()));
    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/billing/roost",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "上游 4xx 是上游的回答，不是本服务的故障"
    );
    assert_eq!(
        String::from_utf8_lossy(&body_bytes(response).await),
        r#"{"detail":"token expired"}"#
    );
}

#[tokio::test]
async fn billing_passes_a_missing_org_403_through() {
    let console = spawn_console(
        r#"{"detail":{"code":"no_org","message":"no organization"}}"#,
        StatusCode::FORBIDDEN,
    )
    .await;
    let h = Harness::with_console(Some(console.base_url.clone()));
    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/billing/roost",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "无 org 是 Console 的拒绝，必须原样给前端（页面据此禁用购买）"
    );
    assert_eq!(
        String::from_utf8_lossy(&body_bytes(response).await),
        r#"{"detail":{"code":"no_org","message":"no organization"}}"#
    );
}

#[tokio::test]
async fn billing_unreachable_console_is_502() {
    // 用一个还没监听就被关掉的端口：指向 127.0.0.1:1（连接必被拒绝）。
    let h = Harness::with_console(Some("http://127.0.0.1:1".to_owned()));
    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/billing/roost",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "console_unavailable"
    );
}

/// #234：缓存未命中时，任一已认证请求先用自己的 Bearer 刷新 Console
/// `access_tier`，模型锁定按刷新结果计算——不再等 PlanPanel 先调 billing。
#[tokio::test]
async fn authenticated_request_refreshes_tier_from_console_on_cache_miss() {
    const UPSTREAM: &str = r#"{"access_tier":2,"plan_display_name":"dsalpha_pro"}"#;
    let console = spawn_console(UPSTREAM, StatusCode::OK).await;
    let h = Harness::with_console(Some(console.base_url.clone()));

    let response = call(&h.app, Method::GET, "/api/v1/models", None, Some(ALICE)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(
        body["plan_tier"],
        json!(2),
        "缓存未命中时先用请求的 Bearer 刷新 Console 档位"
    );
    assert_eq!(h.state.tiers.get(&h.user), Some(2), "刷新结果必须写进缓存");
    assert_eq!(console.hits.load(Ordering::SeqCst), 1, "只打一次 Console");
    assert_eq!(
        *console.paths.lock().expect("paths lock"),
        vec!["/api/auth/validate".to_owned()]
    );
    assert_eq!(
        *console.authorizations.lock().expect("auth lock"),
        vec![Some(format!("Bearer {ALICE}"))],
        "刷新用这个请求自己的 Bearer"
    );
}

/// Console 不可达 / 拒绝时回退本地 `users.plan_tier`，并在冷却期内不再重试。
#[tokio::test]
async fn tier_refresh_failure_falls_back_to_local_and_backs_off() {
    let console = spawn_console(r#"{"detail":"boom"}"#, StatusCode::INTERNAL_SERVER_ERROR).await;
    let h = Harness::with_console(Some(console.base_url.clone()));

    let response = call(&h.app, Method::GET, "/api/v1/models", None, Some(ALICE)).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "刷新失败不能变成请求失败"
    );
    assert_eq!(
        body_json(response).await["plan_tier"],
        json!(0),
        "刷新失败回退本地 users.plan_tier（没有用户行 = 0）"
    );
    assert_eq!(h.state.tiers.get(&h.user), None, "失败不写入伪造档位");

    let response = call(&h.app, Method::GET, "/api/v1/models", None, Some(ALICE)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["plan_tier"], json!(0));
    assert_eq!(
        console.hits.load(Ordering::SeqCst),
        1,
        "失败冷却（TIER_REFRESH_BACKOFF）内不重复打 Console"
    );
}

/// 缓存过期后，下一次已认证请求重新刷新，不会掉回本地档位。
#[tokio::test]
async fn expired_tier_is_refreshed_before_next_use() {
    const UPSTREAM: &str = r#"{"access_tier":2,"plan_display_name":"dsalpha_pro"}"#;
    let ttl = Duration::from_secs(1);
    let console = spawn_console(UPSTREAM, StatusCode::OK).await;
    let h = Harness::with_console_and_tiers(
        Some(console.base_url.clone()),
        Some(Arc::new(TierCache::with_ttl(ttl))),
    );

    let body =
        body_json(call(&h.app, Method::GET, "/api/v1/models", None, Some(ALICE)).await).await;
    assert_eq!(body["plan_tier"], json!(2));

    tokio::time::sleep(ttl + Duration::from_millis(100)).await;
    assert_eq!(h.state.tiers.get(&h.user), None, "TTL 到期后缓存失效");

    let body =
        body_json(call(&h.app, Method::GET, "/api/v1/models", None, Some(ALICE)).await).await;
    assert_eq!(
        body["plan_tier"],
        json!(2),
        "过期后先刷新 Console，而不是直接返回本地档位 0"
    );
    assert_eq!(
        console.hits.load(Ordering::SeqCst),
        2,
        "过期后的下一次请求重新打一次 Console"
    );
}

// ------------------------------------------------------------ 10. P2 安装器（#255）

/// 写一个可执行的假 MCP server 脚本，返回绝对路径。
#[cfg(unix)]
fn fake_stdio_server(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join("fake-mcp-server.sh");
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("写假 server");
    let mut permissions = std::fs::metadata(&path).expect("stat").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).expect("chmod");
    path
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_handshake_success_installs_and_failure_rejects_the_whole_package() {
    let h = Harness::new();
    let ok = fake_stdio_server(
        h._dir.path(),
        "IFS= read -r line\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"serverInfo\":{\"name\":\"fake\",\"version\":\"1\"}}}'\nsleep 1\n",
    );
    let mcp = mcp_json(&json!({
        "mcpServers": {
            "fake": {"type": "stdio", "command": ok.to_string_lossy()}
        }
    }));
    let response = upload(
        &h.app,
        &plugin_zip("handshake-ok", "1.0.0", &[("mcp.json", mcp)]),
        "ok.zip",
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(body_json(response).await["report"]["servers_created"], 1);

    // 绝对路径命令存在但握手失败 → 422，且一个插件都不落库。
    let bad = mcp_json(&json!({
        "mcpServers": {"bad": {"type": "stdio", "command": "/bin/false"}}
    }));
    let response = upload(
        &h.app,
        &plugin_zip("handshake-bad", "1.0.0", &[("mcp.json", bad)]),
        "bad.zip",
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "mcp_handshake_failed");
    assert_eq!(detail["detail"]["component"], "bad");
    let names: Vec<String> = h
        .stored_plugins()
        .await
        .into_iter()
        .map(|plugin| plugin.name)
        .collect();
    assert_eq!(names, vec!["handshake-ok"], "失败的包不能留下插件行");
}

#[tokio::test]
async fn subagents_fan_out_and_uninstall_removes_them() {
    let h = Harness::new();
    let bytes = plugin_zip(
        "agent-pack",
        "1.0.0",
        &[(
            "agents/reviewer.md",
            "---\nname: Reviewer\ndescription: 审查代码\n---\n\n只读文件，给出审查意见。\n"
                .as_bytes()
                .to_vec(),
        )],
    );
    let response = upload(&h.app, &bytes, "agent-pack.zip").await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = body_json(response).await;
    assert_eq!(created["report"]["subagents_created"], 1);
    let subagent_component = created["report"]["components"]
        .as_array()
        .expect("组件")
        .iter()
        .find(|component| component["kind"] == "subagent")
        .expect("subagent 结果");
    assert_eq!(subagent_component["status"], "created");
    assert_eq!(subagent_component["name"], "reviewer");
    assert_eq!(subagent_component["renamed"], true);

    let view = get_plugin_view(&h.app, "agent-pack").await;
    assert_eq!(component(&view, "subagent", "reviewer")["enabled"], true);

    let deleted = call(
        &h.app,
        Method::DELETE,
        "/api/v1/plugins/agent-pack",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    let subagents = h
        .state
        .stores
        .plugins
        .list_plugin_subagents(&h.user, "agent-pack")
        .await
        .expect("读 subagent");
    assert!(subagents.is_empty(), "卸载必须删掉 subagent 行");
}

#[tokio::test]
async fn content_hash_is_recorded_and_changes_on_update() {
    let h = Harness::new();
    assert_eq!(
        upload(
            &h.app,
            &plugin_zip(
                "market-brief",
                "1.0.0",
                &[("skills/a/SKILL.md", skill_md("v1"))]
            ),
            "a.zip"
        )
        .await
        .status(),
        StatusCode::CREATED
    );
    let first = h.stored_plugins().await.pop().expect("插件行").content_hash;
    assert!(first.starts_with("sha256:"), "content_hash: {first}");

    let (content_type, body) = multipart(&[(
        "file",
        Some("market-brief.zip"),
        plugin_zip(
            "market-brief",
            "1.0.0",
            &[("skills/a/SKILL.md", skill_md("v2 changed"))],
        )
        .as_slice(),
    )]);
    let response = call_ct(
        &h.app,
        Method::POST,
        "/api/v1/plugins/market-brief/update/upload",
        Some(body),
        Some(&content_type),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let second = h.stored_plugins().await.pop().expect("插件行").content_hash;
    assert_ne!(first, second, "内容变了，hash 必须变");
}

#[tokio::test]
async fn declared_secret_requires_vault_or_upload() {
    let h = Harness::new();
    let manifest = raw(&json!({
        "name": "needs-token",
        "version": "1.0.0",
        "secrets": [{"name": "GITHUB_TOKEN", "label": "GitHub token"}],
    }));
    let bytes = zip_file(&[
        ("plugin.json", manifest),
        (
            "mcp.json",
            mcp_json(&json!({
                "mcpServers": {"github": {"type": "stdio", "command": "npx", "env": {"GITHUB_TOKEN": ""}}}
            })),
        ),
    ]);

    let refused = upload(&h.app, &bytes, "needs-token.zip").await;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let detail = body_json(refused).await;
    assert_eq!(detail["detail"]["code"], "plugin_secrets_required");
    assert_eq!(detail["detail"]["secrets"][0]["name"], "GITHUB_TOKEN");
    assert!(h.stored_plugins().await.is_empty(), "缺凭据不能落库");

    let (content_type, body) = multipart(&[
        ("file", Some("needs-token.zip"), bytes.as_slice()),
        ("secrets", None, br#"{"GITHUB_TOKEN":"ghp_test"}"#),
    ]);
    let response = call_ct(
        &h.app,
        Method::POST,
        "/api/v1/plugins/upload",
        Some(body),
        Some(&content_type),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = body_json(response).await;
    assert_eq!(
        created["report"]["secrets_created"],
        json!(["GITHUB_TOKEN"])
    );
    let vault = h
        .state
        .stores
        .mcp
        .list_user_secrets(&h.user)
        .await
        .expect("读 vault");
    assert!(vault.iter().any(|secret| secret.name == "GITHUB_TOKEN"));
}

#[tokio::test]
async fn claude_dialect_upload_is_discovered() {
    let h = Harness::new();
    let bytes = zip_file(&[
        (
            ".claude-plugin/plugin.json",
            raw(&json!({"name": "claude-pack", "version": "1.0.0"})),
        ),
        (
            ".mcp.json",
            mcp_json(&json!({
                "mcpServers": {"fake": {"type": "stdio", "command": "npx"}}
            })),
        ),
        ("skills/review/SKILL.md", skill_md("claude 方言")),
    ]);
    let response = upload(&h.app, &bytes, "claude-pack.zip").await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = body_json(response).await;
    assert_eq!(created["plugin"]["name"], "claude-pack");
    assert!(created["report"]["skills_created"].as_u64() == Some(1));
    assert!(created["report"]["servers_created"].as_u64() == Some(1));
}

#[tokio::test]
async fn unknown_mcp_field_rejects_the_package_before_any_write() {
    let h = Harness::new();
    let bytes = plugin_zip(
        "strict-pack",
        "1.0.0",
        &[(
            "mcp.json",
            mcp_json(&json!({
                "mcpServers": {"x": {"type": "stdio", "command": "npx", "surprise": true}}
            })),
        )],
    );
    let response = upload(&h.app, &bytes, "strict.zip").await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "invalid_plugin_manifest"
    );
    assert!(h.stored_plugins().await.is_empty());
}
