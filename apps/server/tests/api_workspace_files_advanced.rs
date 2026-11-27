//! 批次 1b 契约测试：工作区与文件（进阶）。
//!
//! 全部**不连数据库**：内存存储 + 临时 `data_dir`，文件真的落盘。
//! 覆盖分片上传（init / part / status / complete / delete）、流式下载、签名下载
//! 链接、路径解析、工作区复制/刷新/重排/事件流、文件授权、图表批注与工作区级制品。
//!
//! 断言口径：状态码 + 响应体 + 关键响应头（AGENTS.md 第 6 条）。

mod common;

use std::path::PathBuf;
use std::time::Duration;

use axum::http::{StatusCode, header};
use base64::Engine as _;
use common::{Harness, code_of, id_of};
use roostbot_core::hash::sha256_hex;
use serde_json::{Value, json};

const ALICE: &str = "Bearer alice-token";
const BOB: &str = "Bearer bob-token";

/// 默认分片大小：8 MiB（契约 §4）。
const DEFAULT_PART_SIZE: u64 = 8 * 1024 * 1024;

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// 工作区根目录：P2.2 起按用户隔离（`workspaces/<owner>/<dir_name>`），
/// 所以从详情接口拿服务端算出来的 `root_path`，不自己拼。
async fn root_of(harness: &Harness, workspace_id: &str) -> PathBuf {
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
}

async fn init_upload(
    harness: &Harness,
    workspace_id: &str,
    path: &str,
    size: u64,
    part_size: Option<u64>,
) -> (StatusCode, Value, String) {
    let mut body = json!({ "path": path, "size_bytes": size });
    if let Some(part_size) = part_size {
        body["part_size"] = json!(part_size);
    }
    let (status, _, value) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/files/uploads"),
            ALICE,
            Some(body),
        )
        .await;
    let upload_id = value["upload_id"].as_str().unwrap_or_default().to_owned();
    (status, value, upload_id)
}

async fn send_part(
    harness: &Harness,
    workspace_id: &str,
    upload_id: &str,
    part_number: i32,
    bytes: &[u8],
) -> (StatusCode, Value) {
    let (status, _, value) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/parts"),
            ALICE,
            Some(json!({ "part_number": part_number, "content_base64": b64(bytes) })),
        )
        .await;
    (status, value)
}

async fn upload_status(
    harness: &Harness,
    workspace_id: &str,
    upload_id: &str,
) -> (StatusCode, Value) {
    let (status, _, value) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}"),
            ALICE,
            None,
        )
        .await;
    (status, value)
}

async fn complete_upload(
    harness: &Harness,
    workspace_id: &str,
    upload_id: &str,
) -> (StatusCode, Value) {
    let (status, _, value) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/complete"),
            ALICE,
            None,
        )
        .await;
    (status, value)
}

// ---------------------------------------------------------------- 分片上传

#[tokio::test]
async fn chunked_upload_three_parts_merges_to_same_bytes_and_sha256() {
    let harness = Harness::new();
    let workspace = harness.create_workspace(ALICE, "chunked", None).await;
    let workspace_id = id_of(&workspace);

    let content = b"hello chunked upload!".to_vec();
    let expected_sha256 = sha256_hex(&content);
    let (status, init, upload_id) = init_upload(
        &harness,
        &workspace_id,
        "docs/chunked.bin",
        content.len() as u64,
        Some(8),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{init}");
    assert_eq!(init["part_size"], 8);
    assert_eq!(init["parts_expected"], 3);

    for (index, chunk) in content.chunks(8).enumerate() {
        let part_number = i32::try_from(index).expect("测试分片数很小") + 1;
        let (status, body) =
            send_part(&harness, &workspace_id, &upload_id, part_number, chunk).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sha256"], sha256_hex(chunk), "每片回自己的 sha256");
        assert_eq!(body["received"], part_number);
    }

    let (status, done) = complete_upload(&harness, &workspace_id, &upload_id).await;
    assert_eq!(status, StatusCode::CREATED, "{done}");
    assert_eq!(done["path"], "docs/chunked.bin");
    assert_eq!(done["bytes"], content.len());
    assert_eq!(
        done["sha256"], expected_sha256,
        "整体 sha256 必须与原文一致"
    );

    let (status, read) = harness
        .read_file(ALICE, &workspace_id, "docs/chunked.bin")
        .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["content"], "hello chunked upload!");
}

#[tokio::test]
async fn chunked_upload_defaults_to_eight_mib_parts() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "defaults", None).await);

    let (status, init, _) = init_upload(&harness, &workspace_id, "a.bin", 1, None).await;
    assert_eq!(status, StatusCode::CREATED, "{init}");
    assert_eq!(init["part_size"], DEFAULT_PART_SIZE);
    assert_eq!(init["parts_expected"], 1);

    // 非法分片大小：0 与超过 16 MiB 都拒。
    for part_size in [0_u64, 16 * 1024 * 1024 + 1] {
        let (status, body, _) =
            init_upload(&harness, &workspace_id, "b.bin", 1, Some(part_size)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(code_of(&body), "part_size_invalid");
    }
}

#[tokio::test]
async fn chunked_upload_missing_part_is_409_upload_incomplete() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "missing", None).await);

    let (status, _, upload_id) = init_upload(&harness, &workspace_id, "a.bin", 10, Some(5)).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = send_part(&harness, &workspace_id, &upload_id, 1, b"12345").await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = complete_upload(&harness, &workspace_id, &upload_id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "upload_incomplete");
    assert_eq!(body["detail"]["missing_parts"], json!([2]));

    // 缺片失败后 CAS 被放回 receiving：补第 2 片就能完成。
    let (status, _) = send_part(&harness, &workspace_id, &upload_id, 2, b"67890").await;
    assert_eq!(status, StatusCode::OK);
    let (status, done) = complete_upload(&harness, &workspace_id, &upload_id).await;
    assert_eq!(status, StatusCode::CREATED, "{done}");
    assert_eq!(done["sha256"], sha256_hex(b"1234567890"));
}

#[tokio::test]
async fn chunked_upload_same_part_number_is_idempotent() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "retry", None).await);

    let (_, _, upload_id) = init_upload(&harness, &workspace_id, "retry.bin", 10, Some(5)).await;
    for _ in 0..2 {
        let (status, body) = send_part(&harness, &workspace_id, &upload_id, 1, b"12345").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["received"], 1, "重传同号不能把计数翻倍");
    }
    let (status, status_body) = upload_status(&harness, &workspace_id, &upload_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(status_body["received_parts"], json!([1]));
    assert_eq!(status_body["missing_parts"], json!([2]));
    assert_eq!(status_body["status"], "receiving");

    let (status, _) = send_part(&harness, &workspace_id, &upload_id, 2, b"67890").await;
    assert_eq!(status, StatusCode::OK);
    let (status, done) = complete_upload(&harness, &workspace_id, &upload_id).await;
    assert_eq!(status, StatusCode::CREATED, "{done}");
    assert_eq!(done["sha256"], sha256_hex(b"1234567890"));

    // 完成后再查：临时目录已清，缺片列表为空。
    let (_, after) = upload_status(&harness, &workspace_id, &upload_id).await;
    assert_eq!(after["status"], "completed");
    assert_eq!(after["missing_parts"], json!([]));
}

#[tokio::test]
async fn chunked_upload_complete_is_idempotent() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "idem", None).await);
    let (_, _, upload_id) = init_upload(&harness, &workspace_id, "idem.bin", 3, Some(3)).await;
    let (status, _) = send_part(&harness, &workspace_id, &upload_id, 1, b"abc").await;
    assert_eq!(status, StatusCode::OK);

    let (first, first_body) = complete_upload(&harness, &workspace_id, &upload_id).await;
    let (second, second_body) = complete_upload(&harness, &workspace_id, &upload_id).await;
    assert_eq!(first, StatusCode::CREATED, "{first_body}");
    assert_eq!(second, StatusCode::CREATED, "{second_body}");
    assert_eq!(first_body["sha256"], second_body["sha256"]);
    assert_eq!(second_body["bytes"], 3);
}

#[tokio::test]
async fn chunked_upload_rejects_out_of_range_part_and_wrong_length() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "parts", None).await);
    let (_, _, upload_id) = init_upload(&harness, &workspace_id, "a.bin", 10, Some(5)).await;

    // part 号从 1 开始，超过 parts_expected 一律 400。
    for part_number in [0_i32, 3] {
        let (status, body) =
            send_part(&harness, &workspace_id, &upload_id, part_number, b"12345").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(code_of(&body), "part_number_invalid");
    }

    // 非末片必须正好 part_size；末片可以短，但不能多。
    let (status, body) = send_part(&harness, &workspace_id, &upload_id, 1, b"1234").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "part_size_mismatch");
    assert_eq!(body["detail"]["expected_bytes"], 5);
}

#[tokio::test]
async fn chunked_upload_cancel_removes_temporary_parts() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "cancel", None).await);
    let (_, _, upload_id) = init_upload(&harness, &workspace_id, "cancel.bin", 5, Some(5)).await;
    let (status, _) = send_part(&harness, &workspace_id, &upload_id, 1, b"12345").await;
    assert_eq!(status, StatusCode::OK);
    let temporary = harness.path(&format!("uploads/{upload_id}"));
    assert!(temporary.is_dir(), "分片应落在 <data_dir>/uploads/<id>");

    let (status, _, _) = harness
        .raw(
            "DELETE",
            &format!("/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}"),
            ALICE,
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!temporary.exists(), "取消后临时目录必须被清理");

    let (status, _) = upload_status(&harness, &workspace_id, &upload_id).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 已取消的上传不能再 complete。
    let (status, body) = complete_upload(&harness, &workspace_id, &upload_id).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(code_of(&body), "upload_not_found");
}

#[tokio::test]
async fn chunked_upload_is_scoped_to_its_workspace() {
    let harness = Harness::new();
    let mine = id_of(&harness.create_workspace(ALICE, "mine", None).await);
    let (_, _, upload_id) = init_upload(&harness, &mine, "a.bin", 5, Some(5)).await;

    // 别人的工作区：404（不泄露存在性），而不是 403。
    let (status, _, _) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{mine}/files/uploads/{upload_id}"),
            BOB,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------- 下载

#[tokio::test]
async fn download_streams_file_over_eight_mib_with_content_length() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "download", None).await);
    let length = 8 * 1024 * 1024 + 13;
    let root = root_of(&harness, &workspace_id).await;
    std::fs::write(root.join("big.bin"), vec![7_u8; length]).expect("写大文件夹具");

    let (status, headers, body) = harness
        .raw(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files/download?path=big.bin"),
            ALICE,
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(length.to_string().as_str())
    );
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/octet-stream")
    );
    assert!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("big.bin")),
        "应带 Content-Disposition 文件名"
    );
    assert_eq!(body.len(), length, "流式下载的字节数必须与文件一致");
    assert!(body.iter().all(|byte| *byte == 7), "内容必须是原文件");
}

#[tokio::test]
async fn download_rejects_directories_and_traversal() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "download-bad", None).await);
    std::fs::create_dir_all(root_of(&harness, &workspace_id).await.join("docs")).unwrap();

    let (status, _, body) = harness
        .raw(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files/download?path=docs"),
            ALICE,
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
    let json = serde_json::from_slice::<Value>(&body).expect("错误体是 JSON");
    assert_eq!(code_of(&json), "download_target_is_directory");

    let (status, _, body) = harness
        .raw(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files/download?path=../../etc/passwd"),
            ALICE,
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let json = serde_json::from_slice::<Value>(&body).expect("错误体是 JSON");
    assert_eq!(code_of(&json), "path_invalid");
    assert!(
        !String::from_utf8_lossy(&body).contains(&*harness.data_dir.path().to_string_lossy()),
        "错误体不能含宿主路径"
    );
}

#[tokio::test]
async fn download_url_expires_and_never_contains_host_paths() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "signed", None).await);
    harness
        .write_file(ALICE, &workspace_id, "secret.txt", "top secret")
        .await;

    let (status, _, body) = harness
        .send(
            "GET",
            &format!(
                "/api/v1/workspaces/{workspace_id}/files/download-url?path=secret.txt&ttl_seconds=1"
            ),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let url = body["url"].as_str().expect("url").to_owned();
    let expires_at = body["expires_at"].as_str().expect("expires_at").to_owned();

    // URL 里不能出现宿主绝对路径，也不该出现工作区相对路径明文
    // （`/api/v1/workspaces/<id>/...` 是路由本身，不是泄露）。
    let data_dir = harness.data_dir.path().to_string_lossy().into_owned();
    assert!(!url.contains(&data_dir), "URL 泄露宿主路径: {url}");
    assert!(!url.contains("secret.txt"), "URL 泄露文件路径: {url}");
    assert!(
        url.starts_with("/api/v1/workspaces/"),
        "URL 应是本服务的相对路径: {url}"
    );
    assert!(!expires_at.is_empty());

    // 有效期内：不带 Bearer 也能下载。
    let (status, headers, downloaded) = harness.raw("GET", &url, "", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some("10")
    );
    assert_eq!(downloaded, b"top secret");

    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let (status, _, body) = harness.raw("GET", &url, "", None, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body:?}");
    let code = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| value["detail"]["code"].as_str().map(str::to_owned));
    assert_eq!(code.as_deref(), Some("url_expired"));
}

#[tokio::test]
async fn download_url_caps_ttl_at_five_minutes_and_rejects_tampering() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "caps", None).await);
    harness.write_file(ALICE, &workspace_id, "a.txt", "a").await;

    // 请求 1 小时：必须被截到 ≤300 秒（不放宽契约）。
    let (status, _, body) = harness
        .send(
            "GET",
            &format!(
                "/api/v1/workspaces/{workspace_id}/files/download-url?path=a.txt&ttl_seconds=3600"
            ),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let expires_at =
        chrono::DateTime::parse_from_rfc3339(body["expires_at"].as_str().expect("expires_at"))
            .expect("RFC 3339");
    let remaining = (expires_at.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds();
    assert!(
        (0..=300).contains(&remaining),
        "有效期必须 ≤300 秒，实际 {remaining}"
    );

    // 篡改签名：403 url_invalid（不是 500，也不是静默放过）。
    let url = body["url"].as_str().expect("url").to_owned();
    let tampered = if url.ends_with('0') {
        format!("{}1", &url[..url.len() - 1])
    } else {
        format!("{}0", &url[..url.len() - 1])
    };
    let (status, _, body) = harness.raw("GET", &tampered, "", None, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let code = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| value["detail"]["code"].as_str().map(str::to_owned));
    assert_eq!(code.as_deref(), Some("url_invalid"));
}

// ---------------------------------------------------------------- resolve

#[tokio::test]
async fn resolve_rejects_escape_without_host_path() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "resolve", None).await);
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/files/resolve"),
            ALICE,
            Some(json!({ "path": "../../etc/passwd" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code_of(&body), "path_invalid");
    let text = body.to_string();
    assert!(
        !text.contains(&*harness.data_dir.path().to_string_lossy()),
        "错误体不能含宿主路径: {text}"
    );
}

#[tokio::test]
async fn resolve_returns_normalized_relative_path() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "resolve2", None).await);
    harness
        .write_file(ALICE, &workspace_id, "docs/a.txt", "hello")
        .await;

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/files/resolve"),
            ALICE,
            Some(json!({ "path": "./docs//a.txt" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["path"], "docs/a.txt");
    assert_eq!(body["exists"], true);
    assert_eq!(body["is_dir"], false);
    assert_eq!(body["size_bytes"], 5);

    let (_, _, missing) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/files/resolve"),
            ALICE,
            Some(json!({ "path": "nope.txt" })),
        )
        .await;
    assert_eq!(missing["exists"], false);

    // 目录也能解析（前端用它判断"能不能点进去"）。
    let (_, _, dir) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/files/resolve"),
            ALICE,
            Some(json!({ "path": "docs" })),
        )
        .await;
    assert_eq!(dir["is_dir"], true);
}

// ---------------------------------------------------------------- duplicate / refresh

#[tokio::test]
async fn duplicate_copies_tree_but_not_agents_or_git() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "src", None).await);
    let root = root_of(&harness, &workspace_id).await;
    std::fs::write(root.join("a.txt"), "a").unwrap();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/b.txt"), "bb").unwrap();
    std::fs::create_dir_all(root.join(".agents/user")).unwrap();
    std::fs::write(root.join(".agents/user/memory.md"), "memory").unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join(".git/config"), "git").unwrap();

    let (status, headers, copy) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/duplicate"),
            ALICE,
            Some(json!({ "name": "src-copy" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{copy}");
    assert_eq!(copy["name"], "src-copy");
    assert!(
        headers.contains_key(header::CONTENT_LOCATION),
        "新建类接口要回 Content-Location"
    );
    let copy_id = id_of(&copy);
    let copy_root = root_of(&harness, &copy_id).await;
    assert_eq!(
        std::fs::read_to_string(copy_root.join("a.txt")).unwrap(),
        "a"
    );
    assert_eq!(
        std::fs::read_to_string(copy_root.join("sub/b.txt")).unwrap(),
        "bb"
    );
    assert!(!copy_root.join(".agents").exists(), "记忆不能随工作区复制");
    assert!(!copy_root.join(".git").exists(), "仓库历史不能随工作区复制");
    assert_eq!(copy["description"], Value::Null);
}

#[tokio::test]
async fn duplicate_over_limit_is_409_copy_too_large() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "huge", None).await);
    let root = root_of(&harness, &workspace_id).await;
    std::fs::create_dir_all(&root).unwrap();
    // 上限 5 000 文件：写 5 001 个，第 5 001 个必须触发 409。
    for index in 0..=5_000 {
        std::fs::write(root.join(format!("f{index}.txt")), "x").unwrap();
    }

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/duplicate"),
            ALICE,
            Some(json!({ "name": "huge-copy" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "copy_too_large");
    assert_eq!(body["detail"]["max_files"], 5_000);
    assert_eq!(body["detail"]["max_bytes"], 200 * 1024 * 1024);

    // 失败后不留下半个副本（列表里只有源工作区）。
    let (_, _, list) = harness.send("GET", "/api/v1/workspaces", ALICE, None).await;
    assert_eq!(list["items"].as_array().map(Vec::len), Some(1), "{list}");
}

#[tokio::test]
async fn refresh_recomputes_file_count_and_bytes() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "size", None).await);
    let root = root_of(&harness, &workspace_id).await;
    std::fs::write(root.join("a.txt"), "12345").unwrap();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/b.txt"), "123").unwrap();
    // `.agents` 是记忆挂载点，不统计进工作区体积。
    std::fs::create_dir_all(root.join(".agents/user")).unwrap();
    std::fs::write(root.join(".agents/user/m.md"), "memory").unwrap();

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/refresh"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["files"], 2);
    assert_eq!(body["bytes"], 8);
}

// ---------------------------------------------------------------- reorder / events

#[tokio::test]
async fn reorder_changes_workspace_list_order() {
    let harness = Harness::new();
    let one = id_of(&harness.create_workspace(ALICE, "one", None).await);
    let two = id_of(&harness.create_workspace(ALICE, "two", None).await);
    let three = id_of(&harness.create_workspace(ALICE, "three", None).await);

    let (status, _, _) = harness
        .send(
            "POST",
            "/api/v1/workspaces/reorder",
            ALICE,
            Some(json!({ "ids": [three, one, two] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _, list) = harness.send("GET", "/api/v1/workspaces", ALICE, None).await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<String> = list["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(ids, vec![three.clone(), one.clone(), two.clone()]);

    // 幂等：重放同一份顺序结果不变。
    harness
        .send(
            "POST",
            "/api/v1/workspaces/reorder",
            ALICE,
            Some(json!({ "ids": [three, one, two] })),
        )
        .await;
    let (_, _, again) = harness.send("GET", "/api/v1/workspaces", ALICE, None).await;
    assert_eq!(again["items"], list["items"]);
}

#[tokio::test]
async fn reorder_ignores_foreign_ids_and_rejects_bad_uuid() {
    let harness = Harness::new();
    let mine = id_of(&harness.create_workspace(ALICE, "mine", None).await);
    let theirs = id_of(&harness.create_workspace(BOB, "theirs", None).await);

    let (status, _, _) = harness
        .send(
            "POST",
            "/api/v1/workspaces/reorder",
            ALICE,
            Some(json!({ "ids": [theirs, mine] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // 别人的 id 被忽略：Alice 的列表只有自己的那一间。
    let (_, _, list) = harness.send("GET", "/api/v1/workspaces", ALICE, None).await;
    let ids: Vec<String> = list["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(ids, vec![mine]);

    let (status, _, body) = harness
        .send(
            "POST",
            "/api/v1/workspaces/reorder",
            ALICE,
            Some(json!({ "ids": ["not-a-uuid"] })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn events_are_ordered_and_paginated_by_after() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "events", None).await);
    harness.write_file(ALICE, &workspace_id, "a.txt", "a").await;
    harness.write_file(ALICE, &workspace_id, "b.txt", "b").await;
    let (status, _, _) = harness
        .raw(
            "DELETE",
            &format!("/api/v1/workspaces/{workspace_id}/files?path=b.txt"),
            ALICE,
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _, first) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/events?limit=2"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let items = first["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["kind"], "write");
    assert_eq!(items[1]["kind"], "write");
    assert_eq!(items[0]["payload"]["path"], "a.txt");
    assert!(items[0]["id"].as_i64().unwrap_or(0) < items[1]["id"].as_i64().unwrap_or(0));
    let next_after = first["next_after"].as_i64().expect("next_after");

    let (status, _, second) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/events?after={next_after}&limit=10"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let rest = second["items"].as_array().expect("items");
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0]["kind"], "delete");
    assert_eq!(rest[0]["payload"]["path"], "b.txt");
    assert!(second["next_after"].as_i64().unwrap_or(0) > next_after);
}

#[tokio::test]
async fn events_cover_upload_and_duplicate() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "events2", None).await);

    // 单次上传 → kind=upload。
    let (status, _, _) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/files/upload"),
            ALICE,
            Some(json!({ "path": "u.txt", "content_base64": b64(b"hello") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    let (_, _, copy) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/duplicate"),
            ALICE,
            Some(json!({ "name": "events2-copy" })),
        )
        .await;
    let copy_id = id_of(&copy);

    let (_, _, events) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/events"),
            ALICE,
            None,
        )
        .await;
    let kinds: Vec<&str> = events["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["kind"].as_str())
        .collect();
    assert_eq!(
        kinds,
        vec!["upload"],
        "复制事件写在**新**工作区上: {events}"
    );

    let (_, _, copy_events) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{copy_id}/events"),
            ALICE,
            None,
        )
        .await;
    let kinds: Vec<&str> = copy_events["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["kind"].as_str())
        .collect();
    assert_eq!(kinds, vec!["duplicate"], "{copy_events}");
}

// ---------------------------------------------------------------- file-grant

#[tokio::test]
async fn file_grant_rejects_directories() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "grant-dir", None).await);
    std::fs::create_dir_all(root_of(&harness, &workspace_id).await.join("docs")).unwrap();

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/file-grant"),
            ALICE,
            Some(json!({ "path": "docs", "ttl_seconds": 60 })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "grant_target_invalid");
}

#[tokio::test]
async fn file_grant_reads_exactly_one_file_and_expires() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "grant", None).await);
    harness
        .write_file(ALICE, &workspace_id, "share.txt", "readable")
        .await;
    harness
        .write_file(ALICE, &workspace_id, "other.txt", "nope")
        .await;

    let (status, _, grant) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/file-grant"),
            ALICE,
            Some(json!({ "path": "share.txt", "ttl_seconds": 60 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{grant}");
    let token = grant["token"].as_str().expect("token").to_owned();
    assert!(grant["expires_at"].as_str().is_some(), "要回过期时间");

    let (status, _, read) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files/read?path=share.txt&token={token}"),
            "",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["content"], "readable");

    // 令牌只绑一个文件：换 path 一律 403。
    let (status, _, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files/read?path=other.txt&token={token}"),
            "",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(code_of(&body), "grant_scope_mismatch");

    // 不存在的令牌：403 grant_invalid（不是 404，不给枚举信号）。
    let (status, _, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files/read?path=share.txt&token=nope"),
            "",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(code_of(&body), "grant_invalid");

    // 过期：新签一个 1 秒的令牌，等过期后 403。
    let (_, _, short) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/file-grant"),
            ALICE,
            Some(json!({ "path": "share.txt", "ttl_seconds": 1 })),
        )
        .await;
    let short_token = short["token"].as_str().expect("token").to_owned();
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let (status, _, body) = harness
        .send(
            "GET",
            &format!(
                "/api/v1/workspaces/{workspace_id}/files/read?path=share.txt&token={short_token}"
            ),
            "",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(code_of(&body), "grant_expired");
}

#[tokio::test]
async fn file_grant_cannot_write_and_caps_ttl() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "grant-w", None).await);
    harness.write_file(ALICE, &workspace_id, "a.txt", "a").await;

    // ttl 请求 1 天：被截到 ≤3600 秒。
    let (status, _, grant) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/file-grant"),
            ALICE,
            Some(json!({ "path": "a.txt", "ttl_seconds": 86_400 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{grant}");
    let expires_at =
        chrono::DateTime::parse_from_rfc3339(grant["expires_at"].as_str().expect("expires_at"))
            .expect("RFC 3339");
    let remaining = (expires_at.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds();
    assert!(
        (0..=3_600).contains(&remaining),
        "授权 ttl 上限 3600 秒，实际 {remaining}"
    );

    // 令牌只能读：写出接口不认 token（少了 Bearer 就是 401）。
    let token = grant["token"].as_str().expect("token");
    let (status, _, _) = harness
        .send(
            "PUT",
            &format!("/api/v1/workspaces/{workspace_id}/files/write?token={token}"),
            "",
            Some(json!({ "path": "a.txt", "content": "attacker" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        std::fs::read_to_string(root_of(&harness, &workspace_id).await.join("a.txt")).unwrap(),
        "a",
        "文件内容不能被令牌改动"
    );
}

// ---------------------------------------------------------------- chart annotations

#[tokio::test]
async fn chart_annotations_upsert_and_list_by_chart_id() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "charts", None).await);

    let (status, _, first) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/chart-annotations"),
            ALICE,
            Some(json!({ "chart_id": "btc-1d", "payload": { "note": "v1" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["chart_id"], "btc-1d");

    let (status, _, second) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/chart-annotations"),
            ALICE,
            Some(json!({ "chart_id": "btc-1d", "payload": { "note": "v2" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["payload"], json!({ "note": "v2" }));
    assert_eq!(
        second["id"], first["id"],
        "同一 chart_id 是整条替换，不新增行"
    );

    // 另一张图各存一条。
    harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/chart-annotations"),
            ALICE,
            Some(json!({ "chart_id": "eth-1d", "annotation": { "note": "alias" } })),
        )
        .await;

    let (status, _, list) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/chart-annotations"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().map(Vec::len), Some(2));
    assert_eq!(list["by_chart_id"]["btc-1d"]["note"], "v2");
    assert_eq!(
        list["by_chart_id"]["eth-1d"]["note"], "alias",
        "兼容 annotation 字段名"
    );
}

#[tokio::test]
async fn chart_annotations_reject_empty_chart_id() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "charts2", None).await);
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/chart-annotations"),
            ALICE,
            Some(json!({ "chart_id": "   ", "payload": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "chart_id_invalid");
}

// ---------------------------------------------------------------- workspace artifacts

#[tokio::test]
async fn workspace_artifacts_publish_from_path_and_list() {
    let harness = Harness::new();
    let workspace_id = id_of(&harness.create_workspace(ALICE, "artifacts", None).await);
    harness
        .write_file(ALICE, &workspace_id, "reports/a.md", "# hello")
        .await;

    let (status, headers, published) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/artifacts"),
            ALICE,
            Some(json!({ "path": "reports/a.md", "title": "报告" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{published}");
    assert_eq!(published["path"], "reports/a.md");
    assert_eq!(published["title"], "报告");
    assert_eq!(published["latest_seq"], 1);
    assert!(published["code"].as_str().is_some(), "发布后应有分享码");
    assert!(headers.contains_key(header::CONTENT_LOCATION));

    // 内容没变：重复发布不新增版本（复用批次 4 的发布服务函数）。
    let (status, _, again) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/artifacts"),
            ALICE,
            Some(json!({ "path": "reports/a.md" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{again}");
    assert_eq!(again["latest_seq"], 1);
    assert_eq!(again["id"], published["id"]);

    let (status, _, list) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/artifacts"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let items = list.as_array().expect("制品列表是数组");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["path"], "reports/a.md");

    // 内容变了：出新版本。
    harness
        .write_file(ALICE, &workspace_id, "reports/a.md", "# hello v2")
        .await;
    let (status, _, bumped) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/artifacts"),
            ALICE,
            Some(json!({ "path": "reports/a.md" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{bumped}");
    assert_eq!(bumped["latest_seq"], 2);
}

#[tokio::test]
async fn workspace_artifacts_are_scoped_to_the_workspace_owner() {
    let harness = Harness::new();
    let alice_ws = id_of(&harness.create_workspace(ALICE, "alice", None).await);
    harness.write_file(ALICE, &alice_ws, "a.md", "# a").await;

    // Bob 看不到 Alice 的工作区（404，不泄露存在性）。
    let (status, _, _) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{alice_ws}/artifacts"),
            BOB,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, _) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{alice_ws}/artifacts"),
            BOB,
            Some(json!({ "path": "a.md" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 路径越界同样是 400 path_invalid。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{alice_ws}/artifacts"),
            ALICE,
            Some(json!({ "path": "../../etc/passwd" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "path_invalid");
}
