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
use roostbot_core::{Env, Settings, ThreadId, WorkspaceId};
use roostbot_protocol::Thread;
use roostbot_protocol::item::ThreadSettings;
use roostbot_protocol::{Workspace, WorkspaceAccess, WorkspaceStatus};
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
        market_disabled: false,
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
                origin_thread_id: None,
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

    /// 建一个属于 `token` 的线程（queued-comments 的归属靠它）。
    async fn seed_thread(&self, token: &str) -> ThreadId {
        self.seed_thread_in(token, self.workspace_id).await
    }

    /// 在指定工作区里建一个属于 `token` 的线程（目的地可用性靠它）。
    async fn seed_thread_in(&self, token: &str, workspace_id: Uuid) -> ThreadId {
        let thread_id = ThreadId::now();
        self.state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: WorkspaceId::from_uuid(workspace_id),
                    title: Some("制品评论".to_owned()),
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: "2026-11-27T00:00:00Z".to_owned(),
                },
                &format!("user-{token}"),
            )
            .await
            .expect("内存线程存储建线程失败");
        thread_id
    }

    /// 直接种一条工作区行（`home` 判定要读到它的 name / owner）。
    async fn seed_workspace(&self, user_id: &str, name: &str) -> WorkspaceId {
        let id = WorkspaceId::now();
        let workspace = Workspace {
            id,
            owner_id: user_id.to_owned(),
            name: name.to_owned(),
            description: None,
            access: WorkspaceAccess::WorkspaceWrite,
            status: WorkspaceStatus::Ready,
            computer_id: None,
            dir_name: id.to_string(),
            root_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        self.state
            .stores
            .workspace
            .create(workspace)
            .await
            .expect("内存工作区存储建工作区失败");
        id
    }

    /// 写用户偏好（内存用户存储要先有行）。
    async fn set_preferences(&self, user_id: &str, preferences: Value) {
        self.state
            .stores
            .user
            .get_or_create(user_id)
            .await
            .expect("建测试用户失败");
        self.state
            .stores
            .user
            .put_preferences(user_id, &preferences)
            .await
            .expect("写测试偏好失败");
    }

    /// `GET /artifacts/{id}/destinations`，可带 `?beside=`。
    async fn destinations(&self, artifact_id: Uuid, beside: Option<ThreadId>) -> Value {
        let uri = match beside {
            Some(thread_id) => {
                format!(
                    "{}/destinations?beside={thread_id}",
                    artifact_uri(artifact_id)
                )
            }
            None => format!("{}/destinations", artifact_uri(artifact_id)),
        };
        let response = self.call(Method::GET, uri, OWNER_TOKEN, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        body_json(response).await
    }

    /// 通过 HTTP 建评论，返回它的 id。
    async fn seed_comment(&self, artifact_id: Uuid, token: &str, body: &str) -> Uuid {
        self.seed_comment_with(artifact_id, token, json!({ "body": body }))
            .await
    }

    /// 同 [`Self::seed_comment`]，但允许带 delivery / thread 等字段。
    async fn seed_comment_with(&self, artifact_id: Uuid, token: &str, body: Value) -> Uuid {
        let response = self
            .call(
                Method::POST,
                format!("/api/v1/artifacts/{artifact_id}/comments"),
                token,
                Some(body),
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        body_json(response).await["id"]
            .as_str()
            .expect("评论有 id")
            .parse()
            .expect("评论 id 是 UUID")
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
    // 前端读 `{versions}` 信封（P2b 形状对齐），旧裸数组不再返回。
    let versions = versions["versions"]
        .as_array()
        .expect("版本列表在 versions 信封里");
    assert_eq!(versions.len(), 1);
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
    assert_eq!(
        versions["versions"]
            .as_array()
            .expect("版本列表在 versions 信封里")
            .len(),
        1
    );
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
    let versions = &versions["versions"];
    assert_eq!(versions[0]["entry_path"], "index.md");
    assert_eq!(versions[0]["byte_len"], 10, "字节量是所有文件之和");
}

// ---------------------------------------------------------------- 绑定

#[tokio::test]
async fn binding_put_and_delete() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    // issue #239 起 binding 只接受可用目标：必须是调用方自己的、同工作区 / Home
    // 的线程（随机 UUID 不再被无校验地写进去）。
    let thread_id = harness.seed_thread(OWNER_TOKEN).await;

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
        listed["comments"]
            .as_array()
            .expect("评论列表在 comments 信封里")
            .is_empty(),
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
    let versions = versions["versions"]
        .as_array()
        .expect("版本列表在 versions 信封里");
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
    assert_eq!(
        again["versions"]
            .as_array()
            .expect("版本列表在 versions 信封里")
            .len(),
        2
    );
    assert_eq!(again["versions"][0]["sha256"], first_sha);
    assert_eq!(again["versions"][0]["byte_len"], 11);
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

// ---------------------------------------------------------------- 批次 4b：评论线程

#[tokio::test]
async fn comment_message_appends_and_is_listed_with_comment() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let comment_id = harness
        .seed_comment(artifact_id, OWNER_TOKEN, "根评论")
        .await;

    let created = harness
        .call(
            Method::POST,
            format!(
                "{}/comments/{comment_id}/messages",
                artifact_uri(artifact_id)
            ),
            OWNER_TOKEN,
            Some(json!({ "body": "第一条回复" })),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert!(
        created.headers().get(header::CONTENT_LOCATION).is_some(),
        "追加消息必须回 Content-Location"
    );
    let created = body_json(created).await;
    assert_eq!(created["body"], "根评论", "根评论正文不被回复覆盖");
    assert_eq!(created["messages"].as_array().expect("消息是数组").len(), 1);
    assert_eq!(created["messages"][0]["seq"], 1);
    assert_eq!(created["messages"][0]["body"], "第一条回复");
    assert_eq!(created["messages"][0]["author"], "user-alice");

    // 再回一条：seq 递增，GET /comments 里能看到两条。
    let second = harness
        .call(
            Method::POST,
            format!(
                "{}/comments/{comment_id}/messages",
                artifact_uri(artifact_id)
            ),
            OWNER_TOKEN,
            Some(json!({ "content": "第二条回复" })),
        )
        .await;
    assert_eq!(second.status(), StatusCode::CREATED);
    assert_eq!(body_json(second).await["messages"][1]["seq"], 2);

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
    let listed = listed["comments"]
        .as_array()
        .expect("评论列表在 comments 信封里");
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0]["messages"].as_array().expect("消息是数组").len(),
        2
    );
    assert_eq!(listed[0]["messages"][1]["body"], "第二条回复");
}

#[tokio::test]
async fn comment_message_rejects_other_author_and_unknown_comment() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let comment_id = harness
        .seed_comment(artifact_id, OWNER_TOKEN, "根评论")
        .await;

    let forbidden = harness
        .call(
            Method::POST,
            format!(
                "{}/comments/{comment_id}/messages",
                artifact_uri(artifact_id)
            ),
            OTHER_TOKEN,
            Some(json!({ "body": "插一句" })),
        )
        .await;
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(forbidden).await["detail"]["code"],
        "artifact_forbidden"
    );

    let missing = harness
        .call(
            Method::POST,
            format!(
                "{}/comments/{}/messages",
                artifact_uri(artifact_id),
                Uuid::now_v7()
            ),
            OWNER_TOKEN,
            Some(json!({ "body": "回复不存在的评论" })),
        )
        .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(missing).await["detail"], "评论不存在");

    let empty = harness
        .call(
            Method::POST,
            format!(
                "{}/comments/{comment_id}/messages",
                artifact_uri(artifact_id)
            ),
            OWNER_TOKEN,
            Some(json!({ "body": "   " })),
        )
        .await;
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn comment_read_is_idempotent_and_only_reads_one() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let first = harness
        .seed_comment(artifact_id, OWNER_TOKEN, "第一条")
        .await;
    tokio::time::sleep(Duration::from_millis(2)).await;
    let second = harness
        .seed_comment(artifact_id, OWNER_TOKEN, "第二条")
        .await;

    assert_eq!(
        harness.artifact_json(artifact_id, OWNER_TOKEN).await["unread"],
        2
    );

    let read = harness
        .call(
            Method::POST,
            format!("{}/comments/{first}/read", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(body_json(read).await["unread"], 1);

    // 重复标记幂等：未读数不会再变。
    for _ in 0..2 {
        let again = harness
            .call(
                Method::POST,
                format!("{}/comments/{first}/read", artifact_uri(artifact_id)),
                OWNER_TOKEN,
                None,
            )
            .await;
        assert_eq!(again.status(), StatusCode::OK);
        assert_eq!(body_json(again).await["unread"], 1);
    }
    assert_eq!(
        harness.artifact_json(artifact_id, OWNER_TOKEN).await["unread"],
        1,
        "只读一条，另一条仍未读"
    );

    let missing = harness
        .call(
            Method::POST,
            format!(
                "{}/comments/{}/read",
                artifact_uri(artifact_id),
                Uuid::now_v7()
            ),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(missing).await["detail"], "评论不存在");
    let _ = second;
}

// ---------------------------------------------------------------- 批次 4b：目标 / 授权

#[tokio::test]
async fn destinations_resolve_new_beside_creator_and_bound() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;

    // 没有 binding、没有 creator、没有偏好：只能新建，configured=false。
    let body = harness.destinations(artifact_id, None).await;
    assert_eq!(body["artifact_id"], artifact_id.to_string());
    assert_eq!(body["configured"], false);
    assert_eq!(body["default"]["rule"], "new");
    assert!(body["default"]["thread"].is_null());
    assert_eq!(
        body["default"]["workspace_id"],
        harness.workspace_id.to_string(),
        "新建线程落在制品自己的工作区"
    );
    assert_eq!(body["bound"], Value::Null);
    assert_eq!(body["beside"], Value::Null);
    assert_eq!(body["creator"], Value::Null);
    assert_eq!(body["destinations"], json!([]), "没有可用目标时列表为空");

    // 文件旁边有一条自己的线程 → 默认 beside。
    let beside = harness.seed_thread(OWNER_TOKEN).await;
    let body = harness.destinations(artifact_id, Some(beside)).await;
    assert_eq!(body["default"]["rule"], "beside");
    assert_eq!(body["default"]["thread"]["thread_id"], beside.to_string());
    assert_eq!(
        body["default"]["workspace_id"],
        harness.workspace_id.to_string()
    );
    assert_eq!(body["beside"]["usable"], true);
    assert_eq!(body["beside"]["home"], false);
    assert_eq!(body["configured"], true);
    assert_eq!(
        body["destinations"].as_array().map(Vec::len),
        Some(1),
        "可用候选去重后只有这条"
    );

    // 别人的线程不是目标，也不泄露。
    let other = harness.seed_thread(OTHER_TOKEN).await;
    let body = harness.destinations(artifact_id, Some(other)).await;
    assert_eq!(body["beside"], Value::Null);
    assert_eq!(body["default"]["rule"], "new");

    // Home 里的线程：不在制品工作区，但属于调用方的 Home → usable + home。
    let home = harness.seed_workspace("user-alice", "home").await;
    let home_thread = harness.seed_thread_in(OWNER_TOKEN, home.as_uuid()).await;
    let body = harness.destinations(artifact_id, Some(home_thread)).await;
    assert_eq!(body["beside"]["usable"], true);
    assert_eq!(body["beside"]["home"], true);
    assert_eq!(body["default"]["rule"], "beside");

    // 偏好 creator + 有来源线程 → 默认 creator。
    harness
        .set_preferences(
            "user-alice",
            json!({ "other_preference": { "artifact_comment_destination": "creator" } }),
        )
        .await;
    harness
        .state
        .stores
        .artifact
        .set_origin_thread(artifact_id, beside)
        .await
        .expect("写来源线程失败");
    let body = harness.destinations(artifact_id, None).await;
    assert_eq!(body["default"]["rule"], "creator");
    assert_eq!(body["default"]["thread"]["thread_id"], beside.to_string());
    assert_eq!(body["creator"]["thread_id"], beside.to_string());
    assert_eq!(body["beside"], Value::Null, "没给 ?beside= 就没有 beside");

    // 偏好 new → 默认新建；creator 仍作为候选（"To:" 菜单还能选它）。
    harness
        .set_preferences(
            "user-alice",
            json!({ "other_preference": { "artifact_comment_destination": "new" } }),
        )
        .await;
    let body = harness.destinations(artifact_id, None).await;
    assert_eq!(body["default"]["rule"], "new");
    assert!(body["default"]["thread"].is_null());
    assert_eq!(body["creator"]["thread_id"], beside.to_string());

    // binding 压过偏好：默认 bound。
    let bound = harness
        .call(
            Method::PUT,
            format!("{}/binding", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "thread_id": beside.to_string() })),
        )
        .await;
    assert_eq!(bound.status(), StatusCode::OK);
    let body = harness.destinations(artifact_id, None).await;
    assert_eq!(body["default"]["rule"], "bound");
    assert_eq!(body["default"]["thread"]["thread_id"], beside.to_string());
    assert_eq!(body["bound"]["thread_id"], beside.to_string());

    // 不存在的制品仍然 404 对象 detail。
    let missing = harness
        .call(
            Method::GET,
            format!("{}/destinations", artifact_uri(Uuid::now_v7())),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(missing).await["detail"]["code"],
        "artifact_not_found"
    );
}

/// binding 只接受可用目标：别人的线程 404，别的工作区的线程 409。
#[tokio::test]
async fn binding_rejects_unusable_destinations() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;

    let other = harness.seed_thread(OTHER_TOKEN).await;
    let cross_user = harness
        .call(
            Method::PUT,
            format!("{}/binding", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "thread_id": other.to_string() })),
        )
        .await;
    assert_eq!(cross_user.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(cross_user).await["detail"]["code"],
        "thread_not_found"
    );

    // 同一用户、但工作区既不是制品工作区也不是 Home → 409 destination_unavailable。
    let foreign_workspace = harness.seed_workspace("user-alice", "elsewhere").await;
    let foreign_thread = harness
        .seed_thread_in(OWNER_TOKEN, foreign_workspace.as_uuid())
        .await;
    let unavailable = harness
        .call(
            Method::PUT,
            format!("{}/binding", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "thread_id": foreign_thread.to_string() })),
        )
        .await;
    assert_eq!(unavailable.status(), StatusCode::CONFLICT);
    assert_eq!(
        body_json(unavailable).await["detail"]["code"],
        "destination_unavailable"
    );

    // 目标可用时成功；解绑也要求制品归属（这里都是 owner）。
    let bound = harness.seed_thread(OWNER_TOKEN).await;
    let ok = harness
        .call(
            Method::PUT,
            format!("{}/binding", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "thread_id": bound.to_string() })),
        )
        .await;
    assert_eq!(ok.status(), StatusCode::OK);
}

/// 评论省略 delivery / thread 时按默认目标排队；显式字段单条覆盖。
#[tokio::test]
async fn comment_delivery_defaults_follow_the_destinations() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let thread_id = harness.seed_thread(OWNER_TOKEN).await;

    // 偏好 creator + 来源线程：缺省投递排到来源线程。
    harness
        .set_preferences(
            "user-alice",
            json!({ "other_preference": { "artifact_comment_destination": "creator" } }),
        )
        .await;
    harness
        .state
        .stores
        .artifact
        .set_origin_thread(artifact_id, thread_id)
        .await
        .expect("写来源线程失败");
    let defaulted = harness
        .call(
            Method::POST,
            format!("{}/comments", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "body": "按默认目标" })),
        )
        .await;
    assert_eq!(defaulted.status(), StatusCode::CREATED);
    let defaulted = body_json(defaulted).await;
    assert_eq!(defaulted["delivery"], "queued");
    assert_eq!(defaulted["thread_id"], thread_id.to_string());

    // 显式 thread_id：单条覆盖默认目标。
    let other_thread = harness.seed_thread(OWNER_TOKEN).await;
    let overridden = harness
        .call(
            Method::POST,
            format!("{}/comments", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "body": "换一条线程", "thread_id": other_thread.to_string() })),
        )
        .await;
    assert_eq!(overridden.status(), StatusCode::CREATED);
    assert_eq!(
        body_json(overridden).await["thread_id"],
        other_thread.to_string()
    );

    // 显式 note：留在文件上，不进队列。
    let note = harness
        .call(
            Method::POST,
            format!("{}/comments", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "body": "留在文件", "delivery": "note" })),
        )
        .await;
    assert_eq!(note.status(), StatusCode::CREATED);
    let note = body_json(note).await;
    assert_eq!(note["delivery"], "note");
    assert!(note["thread_id"].is_null());
}

#[tokio::test]
async fn grant_is_read_only_expiring_and_idempotent() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;

    let created = harness
        .call(
            Method::POST,
            format!("{}/grant", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = body_json(created).await;
    assert_eq!(created["permission"], "read");
    assert!(created["user_id"].is_null(), "无 user_id = 匿名授权");
    let code = created["code"].as_str().expect("授权有码").to_owned();
    assert!(is_share_code(&code), "授权码同分享码字符集: {code}");
    assert!(created["expires_in"].as_i64().expect("有过期秒数") > 0);
    assert!(created["expires_at"].is_string());
    let grant_id = created["grant_id"]
        .as_str()
        .expect("有 grant_id")
        .to_owned();

    // 重复授权幂等：同一把码、同一个 grant_id，200 而不是 201。
    let repeated = harness
        .call(
            Method::POST,
            format!("{}/grant", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(repeated.status(), StatusCode::OK);
    let repeated = body_json(repeated).await;
    assert_eq!(repeated["grant_id"], grant_id);
    assert_eq!(repeated["code"], code);

    let write = harness
        .call(
            Method::POST,
            format!("{}/grant", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "permission": "write" })),
        )
        .await;
    assert_eq!(write.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(write).await["detail"]["code"], "grant_read_only");

    for bad in [
        json!({ "expires_in": 0 }),
        json!({ "expires_in": 30 * 24 * 3600 + 1 }),
    ] {
        let response = harness
            .call(
                Method::POST,
                format!("{}/grant", artifact_uri(artifact_id)),
                OWNER_TOKEN,
                Some(bad),
            )
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await["detail"]["code"],
            "grant_expiry_invalid"
        );
    }
}

#[tokio::test]
async fn grant_to_user_requires_existing_user() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    harness
        .state
        .stores
        .user
        .get_or_create("user-bob")
        .await
        .expect("内存用户存储建用户失败");

    let first = harness
        .call(
            Method::POST,
            format!("{}/grant", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "user_id": "user-bob", "expires_in": 600 })),
        )
        .await;
    assert_eq!(first.status(), StatusCode::CREATED);
    let first = body_json(first).await;
    assert_eq!(first["user_id"], "user-bob");
    assert!(first["expires_in"].as_i64().expect("有过期秒数") <= 600);

    let again = harness
        .call(
            Method::POST,
            format!("{}/grant", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "user_id": "user-bob", "expires_in": 600 })),
        )
        .await;
    assert_eq!(again.status(), StatusCode::OK);
    assert_eq!(body_json(again).await["code"], first["code"]);

    let ghost = harness
        .call(
            Method::POST,
            format!("{}/grant", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "user_id": "user-ghost" })),
        )
        .await;
    assert_eq!(ghost.status(), StatusCode::NOT_FOUND);
    let ghost = body_json(ghost).await;
    assert_eq!(ghost["detail"]["code"], "user_not_found");
    assert_eq!(ghost["detail"]["user_id"], "user-ghost");
}

// ---------------------------------------------------------------- 批次 4b：排除清单 / 状态

#[tokio::test]
async fn left_out_lists_publish_exclusions() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/bundle").await;
    harness.source.insert(
        harness.workspace_id,
        "reports/bundle/index.md",
        b"# index".to_vec(),
    );
    harness.source.insert(
        harness.workspace_id,
        "reports/bundle/note.md",
        b"note".to_vec(),
    );
    harness.source.insert(
        harness.workspace_id,
        "reports/bundle/.agents/state.json",
        b"{}".to_vec(),
    );
    harness.source.insert(
        harness.workspace_id,
        "reports/bundle/blob.bin",
        b"\x00\x01binary".to_vec(),
    );
    harness.source.insert(
        harness.workspace_id,
        "reports/bundle/big.txt",
        vec![b'x'; 10 * 1024 * 1024 + 1],
    );

    let published = harness.publish(artifact_id, OWNER_TOKEN).await;
    assert_eq!(published.status(), StatusCode::OK);

    // 排除项确实没进快照。
    let files = harness.blobs.files(artifact_id, 1).expect("快照缺失");
    let names: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(names, vec!["index.md", "note.md"]);

    let response = harness
        .call(
            Method::POST,
            format!("{}/left-out", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["artifact_id"], artifact_id.to_string());
    assert_eq!(body["version_seq"], 1);
    let left_out = body["left_out"].as_array().expect("排除清单是数组");
    assert_eq!(left_out.len(), 3);
    assert_eq!(
        left_out
            .iter()
            .map(|entry| (
                entry["path"].as_str().unwrap(),
                entry["reason"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        vec![
            (".agents/state.json", "agent_state"),
            ("big.txt", "too_large"),
            ("blob.bin", "binary"),
        ]
    );
}

#[tokio::test]
async fn left_out_is_empty_before_publish() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/bundle").await;
    harness.source.insert(
        harness.workspace_id,
        "reports/bundle/index.md",
        b"#".to_vec(),
    );

    let response = harness
        .call(
            Method::POST,
            format!("{}/left-out", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert!(body["version_seq"].is_null());
    assert_eq!(body["left_out"], json!([]));
}

#[tokio::test]
async fn status_is_ready_after_publish() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    harness
        .source
        .insert(harness.workspace_id, "reports/a.md", b"# v1".to_vec());
    harness.publish(artifact_id, OWNER_TOKEN).await;

    let response = harness
        .call(
            Method::POST,
            format!("{}/status", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["state"], "ready");
    assert!(body["error"].is_null());
    assert_eq!(body["version"]["seq"], 1);
    assert_eq!(body["version"]["origin"], "owner");
    assert!(body["updated_at"].is_string());
}

#[tokio::test]
async fn status_failed_when_version_is_missing() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;

    let response = harness
        .call(
            Method::POST,
            format!("{}/status", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["state"], "failed", "v1 没有版本就是 failed");
    assert_eq!(body["error"], "version_missing");
    assert!(body["version"].is_null());

    let missing = harness
        .call(
            Method::POST,
            format!("{}/status", artifact_uri(Uuid::now_v7())),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------- 批次 4b：待处理评论

#[tokio::test]
async fn queued_comments_paginate_by_after_cursor() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let thread_id = harness.seed_thread(OWNER_TOKEN).await;
    let bound = harness
        .call(
            Method::PUT,
            format!("{}/binding", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "thread_id": thread_id.to_string() })),
        )
        .await;
    assert_eq!(bound.status(), StatusCode::OK);

    let mut ids = Vec::new();
    for index in 0..3 {
        ids.push(
            harness
                .seed_comment(artifact_id, OWNER_TOKEN, &format!("评论 {index}"))
                .await,
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    let first = harness
        .call(
            Method::GET,
            format!("/api/v1/artifacts/threads/{thread_id}/queued-comments?limit=2"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(first.status(), StatusCode::OK);
    let first = body_json(first).await;
    let comments = first["comments"].as_array().expect("评论是数组");
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[0]["id"], ids[0].to_string(), "按创建时间升序");
    assert_eq!(comments[0]["artifact_path"], "reports/a.md");
    assert_eq!(
        comments[0]["workspace_id"],
        harness.workspace_id.to_string()
    );
    assert!(comments[0]["messages"].is_array());
    let next_after = first["next_after"]
        .as_str()
        .expect("取满一页必须给游标")
        .to_owned();

    let second = harness
        .call(
            Method::GET,
            format!(
                "/api/v1/artifacts/threads/{thread_id}/queued-comments?limit=2&after={next_after}"
            ),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(second.status(), StatusCode::OK);
    let second = body_json(second).await;
    let comments = second["comments"].as_array().expect("评论是数组");
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["id"], ids[2].to_string());
    assert!(second["next_after"].is_null(), "没取满 = 没有下一页");
}

#[tokio::test]
async fn queued_comments_skips_read_and_unbound_artifacts() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let unbound = harness.seed("reports/b.md").await;
    let thread_id = harness.seed_thread(OWNER_TOKEN).await;
    harness
        .call(
            Method::PUT,
            format!("{}/binding", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            Some(json!({ "thread_id": thread_id.to_string() })),
        )
        .await;

    // 显式 delivery、不写 thread：走"绑定的旧口径"（未读才进队列），
    // 这是这条断言要验证的分支。
    let first = harness
        .seed_comment_with(
            artifact_id,
            OWNER_TOKEN,
            json!({ "body": "会读", "delivery": "queued" }),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(2)).await;
    harness
        .seed_comment_with(
            artifact_id,
            OWNER_TOKEN,
            json!({ "body": "没读", "delivery": "queued" }),
        )
        .await;
    harness
        .seed_comment_with(
            unbound,
            OWNER_TOKEN,
            json!({ "body": "别的制品", "delivery": "queued" }),
        )
        .await;

    harness
        .call(
            Method::POST,
            format!("{}/comments/{first}/read", artifact_uri(artifact_id)),
            OWNER_TOKEN,
            None,
        )
        .await;

    let response = harness
        .call(
            Method::GET,
            format!("/api/v1/artifacts/threads/{thread_id}/queued-comments"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let comments = body["comments"].as_array().expect("评论是数组");
    assert_eq!(comments.len(), 1, "已读的、未绑定线程的都不出现");
    assert_eq!(comments[0]["body"], "没读");
}

#[tokio::test]
async fn queued_comments_cross_user_and_bad_cursor_are_404_or_400() {
    let harness = Harness::new();
    let thread_id = harness.seed_thread(OWNER_TOKEN).await;

    let cross_user = harness
        .call(
            Method::GET,
            format!("/api/v1/artifacts/threads/{thread_id}/queued-comments"),
            OTHER_TOKEN,
            None,
        )
        .await;
    assert_eq!(cross_user.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(cross_user).await["detail"]["code"],
        "thread_not_found"
    );

    let unknown = harness
        .call(
            Method::GET,
            format!(
                "/api/v1/artifacts/threads/{}/queued-comments",
                Uuid::now_v7()
            ),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    let bad_cursor = harness
        .call(
            Method::GET,
            format!("/api/v1/artifacts/threads/{thread_id}/queued-comments?after=not-a-time"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(bad_cursor.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(bad_cursor).await["detail"]["code"],
        "invalid_after"
    );
}

// ---------------------------------------------------------- 评论锚点（issue #198）

/// 7 种 anchor：各自创建，读回来逐字段相同（round-trip 的"字段不丢"）。
#[tokio::test]
async fn every_anchor_kind_round_trips_through_the_api() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/光模块.md").await;
    let cases = [
        json!({
            "kind": "element",
            "path": "div#root > p:nth-child(2)",
            "label": "第三段",
            "quote": "这一段要改",
            "prefix": "前面的话",
            "suffix": "后面的话",
            "detail": "高亮：这一段要改",
            "point": { "x": 0.25, "y": 0.75 }
        }),
        json!({
            "kind": "text",
            "quote": "选中的文字",
            "label": "光模块",
            "lines": "14-15",
            "prefix": "之前的字",
            "suffix": "之后的字"
        }),
        json!({ "kind": "named", "label": "光模块出货量", "quote": "图 3" }),
        json!({
            "kind": "area",
            "elements": [
                { "lines": "7", "label": "标题", "quote": "光模块" },
                { "path": "p:nth-child(4)", "quote": "出货量" }
            ],
            "count": 4,
            "label": "标题, 出货量",
            "rect": { "x": 0.05, "y": 0.1, "w": 0.9, "h": 0.3 }
        }),
        json!({ "kind": "block", "lines": "14-15", "label": "需求", "quote": "光模块需求翻倍" }),
        json!({
            "kind": "cells",
            "sheet": "Model",
            "ranges": [{ "range": "D3:D6", "values": "1\n2\n3\n4" }],
            "point": { "x": 0.4, "y": 0.2 }
        }),
        json!({
            "kind": "region",
            "label": "出货量图",
            "boxes": [
                { "page": 2, "x": 0.1, "y": 0.2, "w": 0.3, "h": 0.4 },
                { "page": 2, "x": 0.5, "y": 0.5, "w": 0.2, "h": 0.2 }
            ]
        }),
    ];
    for anchor in cases {
        let kind = anchor["kind"].as_str().expect("kind 是字符串").to_owned();
        let response = harness
            .call(
                Method::POST,
                format!("/api/v1/artifacts/{artifact_id}/comments"),
                OWNER_TOKEN,
                Some(json!({ "body": format!("{kind} 的评论"), "anchor": anchor.clone() })),
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED, "{kind} 建评论失败");
        let created = body_json(response).await;
        assert_eq!(
            created["anchor"], anchor,
            "{kind}: 建评论的响应里锚点必须逐字段相同"
        );

        // 列表读回来也一样（走的是落库 → 读回的那条路）。
        let response = harness
            .call(
                Method::GET,
                format!("/api/v1/artifacts/{artifact_id}/comments"),
                OWNER_TOKEN,
                None,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let stored = body["comments"]
            .as_array()
            .expect("评论是数组")
            .iter()
            .find(|comment| comment["id"] == created["id"])
            .expect("刚建的评论在列表里");
        assert_eq!(stored["anchor"], anchor, "{kind}: 读回来锚点必须一致");
        assert_eq!(stored["delivery"], "queued", "{kind}: 缺省投递方式是队列");
        assert!(stored["thread_id"].is_null(), "{kind}: 没指定线程");
    }
}

/// 迁移前的评论没有锚点：`anchor: null`，投递方式是队列（旧行为）。
#[tokio::test]
async fn a_comment_without_an_anchor_reads_back_null() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let response = harness
        .call(
            Method::POST,
            format!("/api/v1/artifacts/{artifact_id}/comments"),
            OWNER_TOKEN,
            Some(json!({ "body": "只有正文" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = body_json(response).await;
    assert!(created["anchor"].is_null(), "{created}");
    assert_eq!(created["delivery"], "queued");
    assert!(created["file_sha256"].is_null());
    assert!(created["title"].is_null());
}

/// 非法锚点一律 400 `invalid_anchor`，且 reason 指出是哪儿不对。
#[tokio::test]
async fn invalid_anchors_are_rejected_with_a_code() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let cases = [
        // area 只有一个元素。
        json!({ "kind": "area", "elements": [{ "quote": "只有一个" }], "count": 1 }),
        // cells 的 ranges 为空。
        json!({ "kind": "cells", "ranges": [] }),
        // point 越界。
        json!({ "kind": "element", "quote": "q", "point": { "x": 1.5, "y": 0.5 } }),
        // 文本超长（quote 上限 2000）。
        json!({ "kind": "text", "quote": "字".repeat(2001) }),
        // block 少了 lines。
        json!({ "kind": "block", "label": "没有行号" }),
        // region 的框越出自己的面。
        json!({ "kind": "region", "boxes": [{ "x": 0.8, "y": 0.1, "w": 0.5, "h": 0.1 }] }),
        // 别的 kind 的字段。
        json!({ "kind": "element", "quote": "q", "lines": "7" }),
    ];
    for anchor in cases {
        let response = harness
            .call(
                Method::POST,
                format!("/api/v1/artifacts/{artifact_id}/comments"),
                OWNER_TOKEN,
                Some(json!({ "body": "坏的锚点", "anchor": anchor.clone() })),
            )
            .await;
        let status = response.status();
        let body = body_json(response).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "非法 anchor 应该 400：{anchor} → {body}"
        );
        assert_eq!(
            body["detail"]["code"], "invalid_anchor",
            "{anchor} → {body}"
        );
        assert!(
            body["detail"]["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "reason 要指出哪儿不对：{anchor} → {body}"
        );
    }
    // 被拒的请求不留评论。
    let response = harness
        .call(
            Method::GET,
            format!("/api/v1/artifacts/{artifact_id}/comments"),
            OWNER_TOKEN,
            None,
        )
        .await;
    let body = body_json(response).await;
    assert_eq!(body["comments"].as_array().map(Vec::len), Some(0), "{body}");
}

/// 投递去向：`note` 不进队列，`queued` + 线程进该线程的队列，`sent` 客户端不能给。
#[tokio::test]
async fn comment_delivery_controls_the_queue() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let thread_id = harness.seed_thread(OWNER_TOKEN).await;

    let note = harness
        .call(
            Method::POST,
            format!("/api/v1/artifacts/{artifact_id}/comments"),
            OWNER_TOKEN,
            Some(json!({ "body": "留在文件上", "delivery": "note" })),
        )
        .await;
    assert_eq!(note.status(), StatusCode::CREATED);
    assert_eq!(body_json(note).await["delivery"], "note");

    let queued = harness
        .call(
            Method::POST,
            format!("/api/v1/artifacts/{artifact_id}/comments"),
            OWNER_TOKEN,
            Some(json!({
                "body": "排到线程",
                "delivery": "queued",
                "thread_id": thread_id.to_string()
            })),
        )
        .await;
    assert_eq!(queued.status(), StatusCode::CREATED);
    let queued_body = body_json(queued).await;
    assert_eq!(queued_body["delivery"], "queued");
    assert_eq!(queued_body["thread_id"], thread_id.to_string());

    // 队列里只有排队的那条：`note` 不进任何队列。
    let response = harness
        .call(
            Method::GET,
            format!("/api/v1/artifacts/threads/{thread_id}/queued-comments"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let comments = body["comments"].as_array().expect("评论是数组");
    assert_eq!(comments.len(), 1, "{body}");
    assert_eq!(comments[0]["body"], "排到线程");
    assert_eq!(comments[0]["delivery"], "queued");

    // 客户端不能自己说"已经送过了"。
    let sent = harness
        .call(
            Method::POST,
            format!("/api/v1/artifacts/{artifact_id}/comments"),
            OWNER_TOKEN,
            Some(json!({ "body": "我说送过了", "delivery": "sent" })),
        )
        .await;
    assert_eq!(sent.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(sent).await["detail"]["code"], "invalid_delivery");

    // 排到别人的线程 = 404（不泄露存在性）。
    let cross = harness
        .call(
            Method::POST,
            format!("/api/v1/artifacts/{artifact_id}/comments"),
            OTHER_TOKEN,
            Some(json!({
                "body": "别人的线程",
                "delivery": "queued",
                "thread_id": thread_id.to_string()
            })),
        )
        .await;
    assert_eq!(cross.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(cross).await["detail"]["code"], "thread_not_found");
}

/// PATCH 改投递去向（前端"留在文件上"就是这个请求）；PATCH 只改正文的行为不变。
#[tokio::test]
async fn patch_moves_a_comment_out_of_the_queue() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let thread_id = harness.seed_thread(OWNER_TOKEN).await;
    let comment_id = harness
        .seed_comment(artifact_id, OWNER_TOKEN, "排队中")
        .await;

    // 未读 + 绑定了线程 = 在队列里。
    harness
        .call(
            Method::PUT,
            format!("/api/v1/artifacts/{artifact_id}/binding"),
            OWNER_TOKEN,
            Some(json!({ "thread_id": thread_id.to_string() })),
        )
        .await;
    let response = harness
        .call(
            Method::GET,
            format!("/api/v1/artifacts/threads/{thread_id}/queued-comments"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(
        body_json(response).await["comments"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    // 改正文（老行为）。
    let response = harness
        .call(
            Method::PATCH,
            format!("/api/v1/artifacts/{artifact_id}/comments/{comment_id}"),
            OWNER_TOKEN,
            Some(json!({ "body": "改过的正文" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["body"], "改过的正文");

    // 留在文件上 = 退出队列。
    let response = harness
        .call(
            Method::PATCH,
            format!("/api/v1/artifacts/{artifact_id}/comments/{comment_id}"),
            OWNER_TOKEN,
            Some(json!({ "delivery": "note" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["delivery"], "note");
    assert!(body["thread_id"].is_null(), "{body}");
    let response = harness
        .call(
            Method::GET,
            format!("/api/v1/artifacts/threads/{thread_id}/queued-comments"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(
        body_json(response).await["comments"]
            .as_array()
            .map(Vec::len),
        Some(0),
        "留在文件上的评论不该还在队列里"
    );
}

/// 显式排队的评论按**投递意图**算，不按"读没读过"算：读过、投递过、又被重新
/// 排队的评论必须能再次进队列（否则 PATCH 回 `queued` 会静默地永远送不出去）。
#[tokio::test]
async fn a_read_or_delivered_comment_can_be_queued_again() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let thread_id = harness.seed_thread(OWNER_TOKEN).await;

    let created = harness
        .call(
            Method::POST,
            format!("/api/v1/artifacts/{artifact_id}/comments"),
            OWNER_TOKEN,
            Some(json!({
                "body": "排到线程",
                "delivery": "queued",
                "thread_id": thread_id.to_string()
            })),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let comment_id: Uuid = body_json(created).await["id"]
        .as_str()
        .expect("评论有 id")
        .parse()
        .expect("评论 id 是 UUID");

    let queue = || async {
        let response = harness
            .call(
                Method::GET,
                format!("/api/v1/artifacts/threads/{thread_id}/queued-comments"),
                OWNER_TOKEN,
                None,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        body_json(response).await["comments"]
            .as_array()
            .map(Vec::len)
    };

    assert_eq!(queue().await, Some(1));

    // 读过之后仍然是"排队中"（已读 ≠ 不想送了）。
    let read = harness
        .call(
            Method::POST,
            format!("/api/v1/artifacts/{artifact_id}/comments/{comment_id}/read"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(queue().await, Some(1), "读过的排队评论不该掉出队列");

    // 留在文件上 → 出队；再排回去 → 又进队列（这一次它还带着已读记录）。
    let note = harness
        .call(
            Method::PATCH,
            format!("/api/v1/artifacts/{artifact_id}/comments/{comment_id}"),
            OWNER_TOKEN,
            Some(json!({ "delivery": "note" })),
        )
        .await;
    assert_eq!(note.status(), StatusCode::OK);
    assert_eq!(queue().await, Some(0));

    let requeued = harness
        .call(
            Method::PATCH,
            format!("/api/v1/artifacts/{artifact_id}/comments/{comment_id}"),
            OWNER_TOKEN,
            Some(json!({ "delivery": "queued", "thread_id": thread_id.to_string() })),
        )
        .await;
    assert_eq!(requeued.status(), StatusCode::OK);
    assert_eq!(
        queue().await,
        Some(1),
        "重新排队的评论带着旧的已读记录，必须仍然能投递"
    );
}

/// PATCH 里投递去哪不合法时，正文也不能被写进去（一个请求要么都生效要么都不生效）。
#[tokio::test]
async fn a_rejected_delivery_does_not_save_the_body() {
    let harness = Harness::new();
    let artifact_id = harness.seed("reports/a.md").await;
    let response = harness
        .call(
            Method::POST,
            format!("/api/v1/artifacts/{artifact_id}/comments"),
            OWNER_TOKEN,
            Some(json!({ "body": "原文" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let comment_id: Uuid = body_json(response).await["id"]
        .as_str()
        .expect("评论有 id")
        .parse()
        .expect("评论 id 是 UUID");

    let patched = harness
        .call(
            Method::PATCH,
            format!("/api/v1/artifacts/{artifact_id}/comments/{comment_id}"),
            OWNER_TOKEN,
            Some(json!({ "body": "改过的正文", "delivery": "sent" })),
        )
        .await;
    assert_eq!(patched.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(patched).await["detail"]["code"],
        "invalid_delivery"
    );

    // 正文没被写进去。
    let response = harness
        .call(
            Method::GET,
            format!("/api/v1/artifacts/{artifact_id}/comments"),
            OWNER_TOKEN,
            None,
        )
        .await;
    let body = body_json(response).await;
    assert_eq!(body["comments"][0]["body"], "原文", "{body}");
}
