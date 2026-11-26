//! 制品 API 契约测试：全部离网、不碰真实文件系统与数据库。
//!
//! 来源与快照目录都换成内存实现（`FakeSource` / `FakeBlobs`），
//! 制品元数据走 `AppState` 默认的内存 `MemoryArtifactStore`。

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_api::artifacts::{FakeBlobs, FakeSource, is_share_code};
use roostbot_core::{Env, Settings};
use roostbot_store::NewArtifact;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const OWNER_TOKEN: &str = "alice";
const OTHER_TOKEN: &str = "bob";

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::path::PathBuf::from("./data"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

struct Harness {
    app: Router,
    state: AppState,
    source: Arc<FakeSource>,
    blobs: Arc<FakeBlobs>,
    workspace_id: Uuid,
}

impl Harness {
    fn new() -> Self {
        let source = Arc::new(FakeSource::new());
        let blobs = Arc::new(FakeBlobs::new());
        let state = AppState::builder(test_settings(), None)
            .with_artifact_source(source.clone())
            .with_artifact_blobs(blobs.clone())
            .build();
        let app = roostbot_api::router(state.clone());
        Self {
            app,
            state,
            source,
            blobs,
            workspace_id: Uuid::now_v7(),
        }
    }

    async fn seed(&self, path: &str) -> Uuid {
        let id = Uuid::now_v7();
        self.state
            .stores
            .artifact
            .create(NewArtifact {
                id,
                workspace_id: self.workspace_id,
                path: path.to_owned(),
                name: path.rsplit('/').next().unwrap_or(path).to_owned(),
                title: None,
                label: None,
                keep_updated: true,
            })
            .await
            .expect("内存制品存储建种子失败");
        id
    }

    async fn call(
        &self,
        method: Method,
        uri: impl Into<String>,
        token: &str,
        body: Option<Value>,
    ) -> Response {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri.into())
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let body = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        self.app
            .clone()
            .oneshot(builder.body(body).expect("测试请求可构造"))
            .await
            .expect("路由不应 panic")
    }

    async fn publish(&self, artifact_id: Uuid, token: &str) -> Response {
        self.call(
            Method::POST,
            format!("/api/v1/artifacts/{artifact_id}/publish"),
            token,
            None,
        )
        .await
    }

    async fn artifact_json(&self, artifact_id: Uuid, token: &str) -> Value {
        let response = self
            .call(
                Method::GET,
                format!("/api/v1/artifacts/{artifact_id}"),
                token,
                None,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        body_json(response).await
    }
}

async fn body_json(response: Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("响应体可读")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("响应体是 JSON")
}

fn artifact_uri(artifact_id: Uuid) -> String {
    format!("/api/v1/artifacts/{artifact_id}")
}

// ---------------------------------------------------------------- 发布与版本

#[tokio::test]
async fn publish_creates_version_and_share_code() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/光模块.md").await;
    harness
        .source
        .insert(harness.workspace_id, "reports/光模块.md", b"# v1".to_vec());

    let response = harness.publish(artifact_id, OWNER_TOKEN).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;

    assert_eq!(body["latest_seq"], 1);
    assert_eq!(body["shared"], true);
    assert_eq!(body["keep_updated"], true);
    let code = body["code"]
        .as_str()
        .expect("publish 必须生成分享码")
        .to_owned();
    assert!(is_share_code(&code), "分享码不符合 8 位 base32: {code}");
    assert_eq!(body["url"], format!("/public/artifacts/{code}"));
    assert_eq!(body["open_comments"], 0);
    assert_eq!(body["unread"], 0);
    assert!(body["shared_at"].is_string());

    // 快照真的复制到了 seq 1，且入口是文件名。
    assert_eq!(harness.blobs.written(artifact_id), vec![1]);
    let files = harness.blobs.files(artifact_id, 1).expect("快照缺失");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "光模块.md");
    assert_eq!(files[0].1, b"# v1");

    let versions = harness
        .call(
            Method::GET,
            format!("{}/versions", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(versions.status(), StatusCode::OK);
    let versions = body_json(versions).await;
    assert_eq!(versions.as_array().expect("版本列表是数组").len(), 1);
    assert_eq!(versions[0]["seq"], 1);
    assert_eq!(versions[0]["entry_path"], "光模块.md");
    assert_eq!(versions[0]["origin"], "owner");
    assert_eq!(versions[0]["byte_len"], 4);
}

#[tokio::test]
async fn publish_same_content_is_idempotent() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    harness
        .source
        .insert(harness.workspace_id, "reports/a.md", b"same".to_vec());

    let first = body_json(harness.publish(artifact_id, OWNER_TOKEN).await).await;
    let second = body_json(harness.publish(artifact_id, OWNER_TOKEN).await).await;

    assert_eq!(first["latest_seq"], 1);
    assert_eq!(second["latest_seq"], 1, "内容没变不应出新版本");
    assert_eq!(second["code"], first["code"], "幂等发布不换分享码");
    assert_eq!(harness.blobs.written(artifact_id), vec![1]);

    let versions = body_json(
        harness
            .call(
                Method::GET,
                format!("{}/versions", artifact_uri(artifact_id)),
                OWNER_TOKEN,
                None,
            )
            .await,
    )
    .await;
    assert_eq!(versions.as_array().expect("版本列表是数组").len(), 1);
}

#[tokio::test]
async fn unshare_then_publish_generates_new_code() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    harness
        .source
        .insert(harness.workspace_id, "reports/a.md", b"same".to_vec());

    let first = body_json(harness.publish(artifact_id, OWNER_TOKEN).await).await;
    let old_code = first["code"].as_str().expect("首次发布应有码").to_owned();

    let unshared = harness
        .call(
            Method::POST,
            format!("{}/unshare", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(unshared.status(), StatusCode::OK);
    let unshared = body_json(unshared).await;
    assert_eq!(unshared["shared"], false);
    assert!(unshared["code"].is_null());
    assert!(unshared["url"].is_null());
    assert!(unshared["shared_at"].is_null());

    // 内容没变：不新增版本，但必须生成**新**分享码（撤销不能被复用绕过）。
    let again = body_json(harness.publish(artifact_id, OWNER_TOKEN).await).await;
    assert_eq!(again["latest_seq"], 1);
    let new_code = again["code"]
        .as_str()
        .expect("重新发布应生成新码")
        .to_owned();
    assert_ne!(new_code, old_code, "撤销后不能复用旧分享码");

    let stored = harness
        .state
        .stores
        .artifact
        .get(artifact_id)
        .await
        .expect("制品存在");
    assert_eq!(stored.code.as_deref(), Some(new_code.as_str()));
    assert!(stored.shared_at.is_some());
}

#[tokio::test]
async fn publish_directory_over_limit_is_400() {
    let harness = Harness::new();
    let artifact_id = harness.seed("bundle").await;
    for index in 0..201 {
        harness.source.insert(
            harness.workspace_id,
            &format!("bundle/{index:03}.txt"),
            b"x".to_vec(),
        );
    }

    let response = harness.publish(artifact_id, OWNER_TOKEN).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    assert_eq!(body["detail"]["code"], "artifact_too_large");
    assert_eq!(body["detail"]["reason"], "too_many_files");
    assert!(
        harness.blobs.written(artifact_id).is_empty(),
        "超限不应写快照"
    );
}

#[tokio::test]
async fn publish_directory_snapshots_entry_and_siblings() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/weekly").await;
    harness.source.insert(
        harness.workspace_id,
        "reports/weekly/index.md",
        b"# index".to_vec(),
    );
    harness.source.insert(
        harness.workspace_id,
        "reports/weekly/chart.png",
        b"PNG".to_vec(),
    );

    let published = body_json(harness.publish(artifact_id, OWNER_TOKEN).await).await;
    assert_eq!(published["latest_seq"], 1);

    let files = harness.blobs.files(artifact_id, 1).expect("目录快照缺失");
    assert_eq!(files.len(), 2, "目录制品要把同目录文件一起快照");
    assert_eq!(files[0].0, "chart.png");
    assert_eq!(files[1].0, "index.md");

    let versions = body_json(
        harness
            .call(
                Method::GET,
                format!("{}/versions", artifact_uri(artifact_id)),
                OWNER_TOKEN,
                None,
            )
            .await,
    )
    .await;
    assert_eq!(versions[0]["entry_path"], "index.md");
    assert_eq!(versions[0]["byte_len"], 10, "字节量是所有文件之和");
}

// ---------------------------------------------------------------- 绑定

#[tokio::test]
async fn binding_put_and_delete() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let thread_id = Uuid::now_v7();

    let bound = harness
        .call(
            Method::PUT,
            format!("{}/binding", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "thread_id": thread_id.to_string() })),
        )
        .await;
    assert_eq!(bound.status(), StatusCode::OK);
    let bound = body_json(bound).await;
    assert_eq!(bound["bound_thread_id"], thread_id.to_string());

    let unbound = harness
        .call(
            Method::DELETE,
            format!("{}/binding", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(unbound.status(), StatusCode::OK);
    let unbound = body_json(unbound).await;
    assert!(unbound["bound_thread_id"].is_null());
}

// ---------------------------------------------------------------- 评论

#[tokio::test]
async fn comment_create_update_delete_soft() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;

    let created = harness
        .call(
            Method::POST,
            format!("{}/comments", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "body": "这里是问题" })),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert!(
        created.headers().get(header::CONTENT_LOCATION).is_some(),
        "新建类接口必须回 Content-Location"
    );
    let created = body_json(created).await;
    let comment_id = created["id"].as_str().expect("评论有 id").to_owned();
    assert_eq!(created["author"], "user-alice");
    assert!(created["deleted_at"].is_null());

    // 别人不能改。
    let forbidden = harness
        .call(
            Method::PATCH,
            format!("{}/comments/{comment_id}", artifact_uri(artifact_id)),
            OTHER_TOKEN,
            Some(json!({ "body": "篡改" })),
        )
        .await;
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(forbidden).await["detail"]["code"],
        "artifact_forbidden"
    );

    let patched = harness
        .call(
            Method::PATCH,
            format!("{}/comments/{comment_id}", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "body": "改一下" })),
        )
        .await;
    assert_eq!(patched.status(), StatusCode::OK);
    assert_eq!(body_json(patched).await["body"], "改一下");

    let deleted = harness
        .call(
            Method::DELETE,
            format!("{}/comments/{comment_id}", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(deleted.status(), StatusCode::OK);
    assert!(
        body_json(deleted).await["deleted_at"].is_string(),
        "DELETE 必须是软删"
    );

    let listed = body_json(
        harness
            .call(
                Method::GET,
                format!("{}/comments", artifact_uri(artifact_id)),
                OWNER_TOKEN,
                None,
            )
            .await,
    )
    .await;
    assert!(
        listed.as_array().expect("评论列表是数组").is_empty(),
        "软删的评论不出现在列表里"
    );
}

#[tokio::test]
async fn comments_read_marks_unread_zero() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    harness
        .call(
            Method::POST,
            format!("{}/comments", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "body": "未读" })),
        )
        .await;

    let before = harness.artifact_json(artifact_id, OWNER_TOKEN).await;
    assert_eq!(before["unread"], 1);
    assert_eq!(before["open_comments"], 1);

    // 让 last_read_at 严格晚于评论时间（内存实现按字符串比较）。
    tokio::time::sleep(Duration::from_millis(2)).await;
    let read = harness
        .call(
            Method::POST,
            format!("{}/comments/read", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(body_json(read).await, json!({ "unread": 0 }));

    let after = harness.artifact_json(artifact_id, OWNER_TOKEN).await;
    assert_eq!(after["unread"], 0);
    assert_eq!(after["open_comments"], 1, "已读不删评论");
}

// ---------------------------------------------------------------- 字段修改

#[tokio::test]
async fn patch_title_and_label() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;

    let patched = harness
        .call(
            Method::PATCH,
            artifact_uri(artifact_id),
            OWNER_TOKEN,
            Some(json!({ "title": "光模块周报", "label": "v1", "keep_updated": false })),
        )
        .await;
    assert_eq!(patched.status(), StatusCode::OK);
    let patched = body_json(patched).await;
    assert_eq!(patched["title"], "光模块周报");
    assert_eq!(patched["label"], "v1");
    assert_eq!(patched["keep_updated"], false);

    // 省略 label 与显式 null 的语义不同：省略保留，null 清空。
    let cleared = body_json(
        harness
            .call(
                Method::PATCH,
                artifact_uri(artifact_id),
                OWNER_TOKEN,
                Some(json!({ "title": null })),
            )
            .await,
    )
    .await;
    assert!(cleared["title"].is_null());
    assert_eq!(cleared["label"], "v1", "省略的字段不能被清空");

    let fetched = harness.artifact_json(artifact_id, OWNER_TOKEN).await;
    assert!(fetched["title"].is_null());
    assert_eq!(fetched["label"], "v1");
    assert_eq!(fetched["keep_updated"], false);
}

// ---------------------------------------------------------------- 版本顺序与不可变

#[tokio::test]
async fn versions_list_is_ordered_and_immutable() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;

    harness.source.insert(
        harness.workspace_id,
        "reports/a.md",
        b"version one".to_vec(),
    );
    body_json(harness.publish(artifact_id, OWNER_TOKEN).await).await;

    harness.source.insert(
        harness.workspace_id,
        "reports/a.md",
        b"version two!".to_vec(),
    );
    let second = body_json(harness.publish(artifact_id, OWNER_TOKEN).await).await;
    assert_eq!(second["latest_seq"], 2);

    let versions = body_json(
        harness
            .call(
                Method::GET,
                format!("{}/versions", artifact_uri(artifact_id)),
                OWNER_TOKEN,
                None,
            )
            .await,
    )
    .await;
    let versions = versions.as_array().expect("版本列表是数组");
    assert_eq!(versions.len(), 2, "两次发布 = 两个版本");
    assert_eq!(versions[0]["seq"], 1);
    assert_eq!(versions[1]["seq"], 2);
    assert_eq!(versions[0]["byte_len"], 11);
    assert_eq!(versions[1]["byte_len"], 12);
    let first_sha = versions[0]["sha256"]
        .as_str()
        .expect("有 sha256")
        .to_owned();
    let second_sha = versions[1]["sha256"]
        .as_str()
        .expect("有 sha256")
        .to_owned();
    assert_ne!(first_sha, second_sha);

    // 再次发布相同内容：不新增版本，旧版本行原样保留（快照不可变）。
    let idempotent = body_json(harness.publish(artifact_id, OWNER_TOKEN).await).await;
    assert_eq!(idempotent["latest_seq"], 2);
    let again = body_json(
        harness
            .call(
                Method::GET,
                format!("{}/versions", artifact_uri(artifact_id)),
                OWNER_TOKEN,
                None,
            )
            .await,
    )
    .await;
    assert_eq!(again.as_array().expect("版本列表是数组").len(), 2);
    assert_eq!(again[0]["sha256"], first_sha);
    assert_eq!(again[0]["byte_len"], 11);
    assert_eq!(harness.blobs.written(artifact_id), vec![1, 2]);
}

// ---------------------------------------------------------------- 404 形状

#[tokio::test]
async fn unknown_artifact_is_404_with_object_detail() {
    let harness = Harness::new();
    let missing = Uuid::now_v7();
    let response = harness
        .call(Method::GET, artifact_uri(missing), OWNER_TOKEN, None)
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = body_json(response).await;
    assert_eq!(body["detail"]["code"], "artifact_not_found");
    assert_eq!(body["detail"]["artifact_id"], missing.to_string());
}
