//! 批次 1 的契约测试：workspaces CRUD + home/quota + 文件接口。
//!
//! 全部**不连数据库**：`AppState::new(settings, None)` 会落到内存存储；
//! 文件确实落在 `TempDir/workspaces/...` 里（文件不建表，读写必须是真的）。

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::{AppState, router};
use roostbot_core::{Env, Settings};
use serde_json::{Value, json};
use tower::ServiceExt;

/// 两个用户：token 派生出的 `user_id` 就是断言的归属。
const ALICE: &str = "Bearer alice-token";
const BOB: &str = "Bearer bob-token";
const ALICE_ID: &str = "user-alice-token";
/// 5 GiB（`u64`：json! 里的整数字面量默认 i32，会溢出）。
const FIVE_GIB: u64 = 5 * 1024 * 1024 * 1024;
const BOB_ID: &str = "user-bob-token";

struct Harness {
    app: axum::Router,
    /// 活着的时候目录存在，丢的时候清理。
    data_dir: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        let data_dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: data_dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
        };
        let app = router(AppState::new(settings, None));
        Self { app, data_dir }
    }

    /// 工作区根目录的父目录（`<data_dir>/workspaces`）。
    fn workspaces_dir(&self) -> PathBuf {
        self.data_dir.path().join("workspaces")
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, token);
        let body = match body {
            Some(json) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let response: Response = self
            .app
            .clone()
            .oneshot(builder.body(body).expect("构造请求"))
            .await
            .expect("路由不应 panic");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("响应体必须是 JSON")
        };
        (status, headers, json)
    }

    async fn create(&self, token: &str, name: &str, access: Option<&str>) -> Value {
        let mut body = json!({ "name": name });
        if let Some(access) = access {
            body["access"] = json!(access);
        }
        let (status, _, workspace) = self
            .send("POST", "/api/v1/workspaces", token, Some(body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "建工作区失败: {workspace}");
        workspace
    }
}

fn id_of(workspace: &Value) -> String {
    workspace["id"]
        .as_str()
        .expect("workspace 必须带 id")
        .to_owned()
}

fn code_of(body: &Value) -> &str {
    body["detail"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("错误体 detail 必须是对象: {body}"))
}

fn assert_detail_object(body: &Value, expected: &str) {
    assert_eq!(code_of(body), expected, "错误码不对: {body}");
}

fn files_uri(workspace_id: &str) -> String {
    format!("/api/v1/workspaces/{workspace_id}/files")
}

fn workspace_uri(workspace_id: &str) -> String {
    format!("/api/v1/workspaces/{workspace_id}")
}

// ---------------------------------------------------------------- CRUD

#[tokio::test]
async fn create_then_get_workspace() {
    let harness = Harness::new();

    let (status, headers, created) = harness
        .send(
            "POST",
            "/api/v1/workspaces",
            ALICE,
            Some(json!({ "name": "研究", "description": "第一间" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let workspace_id = id_of(&created);

    // 契约：新建类接口必须在响应头回 Content-Location。
    let location = headers
        .get(header::CONTENT_LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("POST 必须带 Content-Location");
    assert_eq!(location, workspace_uri(&workspace_id));

    // 形状：契约 2.4 的超集（多 description / quota）。
    assert_eq!(created["name"], "研究");
    assert_eq!(created["description"], "第一间");
    assert_eq!(created["owner_id"], ALICE_ID);
    assert_eq!(created["access"], "workspace_write", "默认 access");
    assert_eq!(created["status"], "ready");
    assert_eq!(created["quota"]["storage_bytes"], FIVE_GIB);
    assert!(created["created_at"].as_str().is_some());
    assert!(created["updated_at"].as_str().is_some());

    // root_path 由服务端决定：<data_dir>/workspaces/<owner>/<dir_name>，且目录真的建了。
    // P2.2 起目录名是名字的规范化拼写（不再用 id）。
    let root = created["root_path"]
        .as_str()
        .expect("root_path 必须是字符串");
    assert_eq!(created["dir_name"], "研究", "新建时目录名 = 名字");
    assert!(
        root.ends_with("/研究"),
        "root_path 必须以 dir_name 结尾: {root}"
    );
    assert!(root.starts_with(&*harness.workspaces_dir().to_string_lossy()));
    assert!(Path::new(root).is_dir(), "建工作区必须建目录");

    let (status, _, fetched) = harness
        .send("GET", &workspace_uri(&workspace_id), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["id"], created["id"]);
    assert_eq!(fetched["name"], "研究");

    // 别人的工作区统一 404（不区分"不存在"与"无权查看"）。
    let (status, _, body) = harness
        .send("GET", &workspace_uri(&workspace_id), BOB, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.get("detail").is_some());

    // 非法 UUID 是 400，而不是 404。
    let (status, _, _) = harness
        .send("GET", "/api/v1/workspaces/not-a-uuid", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn list_only_returns_own_workspaces() {
    let harness = Harness::new();
    harness.create(ALICE, "a1", None).await;
    harness.create(ALICE, "a2", None).await;
    harness.create(BOB, "b1", None).await;

    let (status, _, body) = harness.send("GET", "/api/v1/workspaces", ALICE, None).await;
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().expect("items 必须是数组");
    assert_eq!(items.len(), 2, "只应看到自己的两间: {body}");
    assert!(
        items.iter().all(|item| item["owner_id"] == ALICE_ID),
        "混进了别人的工作区: {body}"
    );
    assert!(body["next_cursor"].is_null());

    let (_, _, body) = harness.send("GET", "/api/v1/workspaces", BOB, None).await;
    let items = body["items"].as_array().expect("items 必须是数组");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["owner_id"], BOB_ID);
}

#[tokio::test]
async fn update_workspace_renames_and_changes_access() {
    let harness = Harness::new();
    let created = harness.create(ALICE, "旧名字", None).await;
    let workspace_id = id_of(&created);
    let root = created["root_path"].as_str().expect("root_path").to_owned();

    let (status, _, updated) = harness
        .send(
            "PUT",
            &workspace_uri(&workspace_id),
            ALICE,
            Some(json!({
                "name": "新名字",
                "description": "改过了",
                "access": "read_only",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "新名字");
    assert_eq!(updated["description"], "改过了");
    assert_eq!(updated["access"], "read_only");
    // P2.2：改名 = 改目录，root_path 跟着目录名走。
    assert_eq!(updated["dir_name"], "新名字");
    assert!(updated["root_path"].as_str().unwrap().ends_with("/新名字"));
    assert!(!Path::new(&root).exists(), "旧目录应当被挪走");
    assert!(Path::new(updated["root_path"].as_str().unwrap()).is_dir());
    assert_eq!(updated["id"], created["id"]);

    // 名字不能是空白。
    let (status, _, body) = harness
        .send(
            "PUT",
            &workspace_uri(&workspace_id),
            ALICE,
            Some(json!({ "name": "   " })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.get("detail").is_some());
}

#[tokio::test]
async fn delete_workspace_is_204_and_hidden_from_list() {
    let harness = Harness::new();
    let created = harness.create(ALICE, "临时", None).await;
    let workspace_id = id_of(&created);
    let root = created["root_path"].as_str().unwrap().to_owned();

    let (status, _, body) = harness
        .send("DELETE", &workspace_uri(&workspace_id), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let (status, _, _) = harness
        .send("GET", &workspace_uri(&workspace_id), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, _, body) = harness.send("GET", "/api/v1/workspaces", ALICE, None).await;
    assert_eq!(body["items"].as_array().unwrap().len(), 0);

    // 契约：删除元数据不删文件（root 目录还在，文件清理由后续批次做）。
    assert!(Path::new(&root).is_dir(), "不应当递归删目录");
}

// ---------------------------------------------------------------- home / quota

#[tokio::test]
async fn home_is_created_once() {
    let harness = Harness::new();

    // 并发两次：必须只有一间 home，且两次拿到同一个 id。
    let first = harness.send("GET", "/api/v1/workspaces/home", ALICE, None);
    let second = harness.send("GET", "/api/v1/workspaces/home", ALICE, None);
    let (first, second) = tokio::join!(first, second);

    assert_eq!(first.0, StatusCode::OK, "{}", first.2);
    assert_eq!(second.0, StatusCode::OK, "{}", second.2);
    assert_eq!(first.2["name"], "home");
    assert_eq!(first.2["owner_id"], ALICE_ID);
    assert_eq!(
        first.2["id"], second.2["id"],
        "并发 ensure_home 必须返回同一间"
    );

    let (_, _, body) = harness.send("GET", "/api/v1/workspaces", ALICE, None).await;
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "home 只能有一间: {body}");

    // 别人的 home 是独立的一间。
    let (status, _, bob_home) = harness
        .send("GET", "/api/v1/workspaces/home", BOB, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(bob_home["id"], first.2["id"]);
    assert_eq!(bob_home["owner_id"], BOB_ID);
}

// ---------------------------------------------------------------- 文件

#[tokio::test]
async fn write_then_read_roundtrip() {
    let harness = Harness::new();
    let workspace = harness.create(ALICE, "文件", None).await;
    let workspace_id = id_of(&workspace);

    let (status, _, written) = harness
        .send(
            "PUT",
            &format!("{}/write", files_uri(&workspace_id)),
            ALICE,
            Some(json!({ "path": "docs/a.txt", "content": "hello\nworld\nagain\n" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{written}");
    assert_eq!(written["path"], "docs/a.txt");
    assert_eq!(written["size_bytes"], 18);

    // 文件真的落在响应里的 root_path 下。
    let on_disk = Path::new(workspace["root_path"].as_str().unwrap()).join("docs/a.txt");
    assert_eq!(
        std::fs::read_to_string(&on_disk).expect("文件应存在"),
        "hello\nworld\nagain\n"
    );

    let (status, _, read) = harness
        .send(
            "GET",
            &format!("{}/read?path=docs/a.txt", files_uri(&workspace_id)),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["path"], "docs/a.txt");
    assert_eq!(read["content"], "hello\nworld\nagain\n");
    assert_eq!(read["total_lines"], 3);
    assert_eq!(read["truncated"], false);

    // 分页读：offset=2&limit=1 只回第二行。
    let (status, _, read) = harness
        .send(
            "GET",
            &format!(
                "{}/read?path=docs/a.txt&offset=2&limit=1",
                files_uri(&workspace_id)
            ),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read["content"], "world\n");
    assert_eq!(read["truncated"], true, "没读完要标记 truncated");

    // 列目录（depth=2 递归）能看到目录与文件。
    let (status, _, listing) = harness
        .send(
            "GET",
            &format!("{}?path=.&depth=2", files_uri(&workspace_id)),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    let entries = listing["entries"].as_array().expect("entries");
    assert!(
        entries
            .iter()
            .any(|entry| entry["path"] == "docs" && entry["kind"] == "dir"),
        "缺少 docs 目录: {listing}"
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["path"] == "docs/a.txt" && entry["kind"] == "file"),
        "缺少 docs/a.txt: {listing}"
    );
    assert_eq!(listing["truncated"], false);
}

#[tokio::test]
async fn read_outside_root_is_path_invalid() {
    let harness = Harness::new();
    let workspace = harness.create(ALICE, "越界", None).await;
    let workspace_id = id_of(&workspace);

    for path in ["../../etc/passwd", "/etc/passwd", "docs/../../etc/passwd"] {
        let (status, _, body) = harness
            .send(
                "GET",
                &format!("{}/read?path={path}", files_uri(&workspace_id)),
                ALICE,
                None,
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert_detail_object(&body, "path_invalid");
        assert!(
            body["detail"]["reason"].is_string(),
            "400 必须带 reason: {body}"
        );
        assert!(
            !body.to_string().contains("root_path"),
            "不应回显服务端绝对路径: {body}"
        );
    }
}

#[tokio::test]
async fn write_denied_when_access_is_read_only() {
    let harness = Harness::new();
    let workspace = harness.create(ALICE, "只读", Some("read_only")).await;
    let workspace_id = id_of(&workspace);
    assert_eq!(workspace["access"], "read_only");

    let (status, _, body) = harness
        .send(
            "PUT",
            &format!("{}/write", files_uri(&workspace_id)),
            ALICE,
            Some(json!({ "path": "denied.txt", "content": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_detail_object(&body, "write_denied");
    assert!(
        !Path::new(workspace["root_path"].as_str().unwrap())
            .join("denied.txt")
            .exists(),
        "403 之后文件不能存在"
    );

    // 删除同样被拒（删除也是写）。
    let (status, _, body) = harness
        .send(
            "DELETE",
            &format!("{}?path=denied.txt", files_uri(&workspace_id)),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_detail_object(&body, "write_denied");
}

#[tokio::test]
async fn delete_non_empty_directory_is_409() {
    let harness = Harness::new();
    let workspace = harness.create(ALICE, "删除", None).await;
    let workspace_id = id_of(&workspace);
    let base = files_uri(&workspace_id);

    harness
        .send(
            "PUT",
            &format!("{base}/write"),
            ALICE,
            Some(json!({ "path": "d/a.txt", "content": "x" })),
        )
        .await;

    // 非空目录：409 directory_not_empty。
    let (status, _, body) = harness
        .send("DELETE", &format!("{base}?path=d"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_detail_object(&body, "directory_not_empty");
    assert!(
        Path::new(workspace["root_path"].as_str().unwrap())
            .join("d/a.txt")
            .exists(),
        "409 之后文件必须还在"
    );

    // 删文件（204）→ 目录空了可以删（204）。
    let (status, _, body) = harness
        .send("DELETE", &format!("{base}?path=d/a.txt"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _, body) = harness
        .send("DELETE", &format!("{base}?path=d"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // 删根目录永远是 400（空目录时真删会把工作区搞坏）。
    let (status, _, body) = harness
        .send("DELETE", &format!("{base}?path=."), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_detail_object(&body, "path_invalid");
}

#[tokio::test]
async fn read_missing_file_is_404() {
    let harness = Harness::new();
    let workspace = harness.create(ALICE, "缺失", None).await;
    let workspace_id = id_of(&workspace);

    let (status, _, body) = harness
        .send(
            "GET",
            &format!("{}/read?path=nope.txt", files_uri(&workspace_id)),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body.get("detail").is_some());
}

#[tokio::test]
async fn upload_writes_file_from_base64() {
    let harness = Harness::new();
    let workspace = harness.create(ALICE, "上传", None).await;
    let workspace_id = id_of(&workspace);

    // "hello" 的 base64。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("{}/upload", files_uri(&workspace_id)),
            ALICE,
            Some(json!({ "path": "up/hello.txt", "content_base64": "aGVsbG8=" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["path"], "up/hello.txt");
    assert_eq!(body["size_bytes"], 5);

    let (_, _, read) = harness
        .send(
            "GET",
            &format!("{}/read?path=up/hello.txt", files_uri(&workspace_id)),
            ALICE,
            None,
        )
        .await;
    assert_eq!(read["content"], "hello");

    // 非法 base64 是 400。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("{}/upload", files_uri(&workspace_id)),
            ALICE,
            Some(json!({ "path": "bad.txt", "content_base64": "不是 base64" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.get("detail").is_some());
}

/// 越权访问别人的工作区文件也是 404（不泄露存在性）。
#[tokio::test]
async fn other_users_files_are_404() {
    let harness = Harness::new();
    let workspace = harness.create(ALICE, "私有", None).await;
    let workspace_id = id_of(&workspace);

    let (status, _, _) = harness
        .send(
            "PUT",
            &format!("{}/write", files_uri(&workspace_id)),
            BOB,
            Some(json!({ "path": "x.txt", "content": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, _) = harness
        .send("GET", &files_uri(&workspace_id), BOB, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
