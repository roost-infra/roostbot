//! 图片进上下文（多模态）：`additional_context` 里的 `{type:"image"}`。
//!
//! 一条链路四步，每一步只有一件事：
//!
//! 1. **解析**（[`parse_additional_context`]）：`data:<mime>;base64,<payload>` →
//!    [`NewImage`]（已解码、已校验，还没落盘）。坏 base64 / 坏 mime / 超限 /
//!    魔数与声明不符一律 400 `invalid_image`（稳定 code，detail 带 `reason`）。
//! 2. **落盘**（[`persist_all`]）：写到 `<workspace>/.agents/uploads/<uuid>.<ext>`，
//!    文件名**永远**是服务端生成的 uuid（用户给的名字一个字符都不用，防穿越）。
//! 3. **进上下文**（[`to_message_images`]）：当前回合的图片直接编成 data URL，
//!    `Message::images` 交给 provider 组装 content parts。
//! 4. **历史回放**（[`resolve_history_images`]）：只把**最近 N 张**图片重新读成
//!    data URL（老图只留引用，给前端显示，不进 prompt），避免上下文被历史图片
//!    撑爆。
//!
//! ## 安全约束
//!
//! - base64 **不进日志、不进 Debug、不进 tracing 字段**：本模块只记
//!   `image_id` / `media_type` / `bytes` 三个数（见 [`persist_all`] 的 debug 日志，
//!   以及 [`NewImage`] 的 `Debug` 实现）；
//! - item 里只存 [`ImageRef`]（路径 + 描述），不存字节；
//! - 读回文件前校验"必须是 `.agents/uploads/` 下的单层文件名"，并 canonicalize
//!   后确认仍在工作区根目录内（历史数据被改过也读不到工作区外的文件）；
//! - 单张 ≤ 5 MiB，只收 png/jpeg/webp；一条消息最多 4 张。

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use roostbot_agent::message::{Message, MessageImage};
use roostbot_core::WorkspaceId;
use roostbot_protocol::item::ImageRef;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// 单张图片的字节上限（5 MiB）。
pub(crate) const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// 一条消息最多带几张图（与"最近 N 张"同一数量级）。
pub(crate) const MAX_IMAGES_PER_MESSAGE: usize = 4;

/// 历史回放时最多重新进上下文的图片数。
pub(crate) const MAX_CONTEXT_IMAGES: usize = 4;

/// 图片落盘目录（工作区相对路径）。
pub(crate) const UPLOAD_DIR: &str = ".agents/uploads";

/// 描述文字上限（只用于展示；防止一条 description 撑大 item）。
const MAX_DESCRIPTION_CHARS: usize = 500;

/// 一张已通过入口校验、尚未落盘的图片。
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct NewImage {
    /// 已校验的 MIME（`image/png` 等）。
    pub media_type: &'static str,
    pub bytes: Vec<u8>,
    pub description: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

impl std::fmt::Debug for NewImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewImage")
            .field("media_type", &self.media_type)
            .field("bytes", &format!("<{} 字节>", self.bytes.len()))
            .field("description", &self.description)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

/// 已落盘的图片：引用（进 item）+ 字节（当前回合直接编 data URL，不必回读）。
pub(crate) struct StoredImage {
    pub image: ImageRef,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for StoredImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredImage")
            .field("image", &self.image)
            .field("bytes", &format!("<{} 字节>", self.bytes.len()))
            .finish()
    }
}

/// 把 `additional_context` 里的图片项解析成待落盘的图片。
///
/// - `type != "image"` 的项（`skills` / `chart_selection` / 未知类型）**整项忽略**：
///   本批不处理别的上下文类型，沉默丢弃它们是既有行为（未知字段容忍）；
/// - `type == "image"` 的项严格校验，任何一项失败整条请求 400（不半途落盘）。
pub(crate) fn parse_additional_context(items: Option<&[Value]>) -> Result<Vec<NewImage>, ApiError> {
    let Some(items) = items else {
        return Ok(Vec::new());
    };
    let mut images = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            // 非对象项不是图片；未知形状按"不认识"忽略（与 serde 忽略未知字段一致）。
            continue;
        };
        let Some(kind) = object.get("type").and_then(Value::as_str) else {
            continue;
        };
        if kind != "image" {
            continue;
        }
        if images.len() >= MAX_IMAGES_PER_MESSAGE {
            return Err(invalid_image(
                "too_many",
                json!({ "max_images": MAX_IMAGES_PER_MESSAGE }),
            ));
        }
        images.push(parse_image_item(object)?);
    }
    Ok(images)
}

fn parse_image_item(object: &Map<String, Value>) -> Result<NewImage, ApiError> {
    let data = object
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_image("missing_data", json!({})))?;
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .chars()
        .take(MAX_DESCRIPTION_CHARS)
        .collect();
    let (media_type, bytes) = parse_data_url(data)?;
    let (width, height) = sniff(media_type, &bytes).ok_or_else(|| {
        invalid_image(
            "not_an_image",
            json!({ "media_type": media_type, "max_bytes": MAX_IMAGE_BYTES }),
        )
    })?;
    Ok(NewImage {
        media_type,
        bytes,
        description,
        width,
        height,
    })
}

/// `data:<mime>;base64,<payload>` → `(media_type, bytes)`。
///
/// 只接受标准 base64（带 `=` 填充）；不猜格式、不宽松解码——坏输入明确 400。
fn parse_data_url(raw: &str) -> Result<(&'static str, Vec<u8>), ApiError> {
    let raw = raw.trim();
    let Some((header, payload)) = raw.split_once(',') else {
        return Err(invalid_image("invalid_data_url", json!({})));
    };
    let Some(prefix) = header.strip_suffix(";base64") else {
        return Err(invalid_image("invalid_data_url", json!({})));
    };
    let Some(mime) = prefix.strip_prefix("data:") else {
        return Err(invalid_image("invalid_data_url", json!({})));
    };
    let media_type = match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => "image/png",
        "image/jpeg" => "image/jpeg",
        "image/webp" => "image/webp",
        other => {
            return Err(invalid_image(
                "unsupported_media_type",
                // 只回显前 64 字符：错误 detail 也是外部输入。
                json!({ "media_type": other.chars().take(64).collect::<String>() }),
            ));
        }
    };
    // base64 长度上限先于解码：不为了报"太大"先分配几十 MB。
    if payload.len() > MAX_IMAGE_BYTES / 3 * 4 + 8 {
        return Err(too_large());
    }
    let bytes = BASE64
        .decode(payload)
        .map_err(|_| invalid_image("invalid_base64", json!({})))?;
    if bytes.is_empty() {
        return Err(invalid_image("empty", json!({})));
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(too_large());
    }
    Ok((media_type, bytes))
}

fn too_large() -> ApiError {
    invalid_image("too_large", json!({ "max_bytes": MAX_IMAGE_BYTES }))
}

/// 400 `invalid_image`：稳定 code + 机器可读 `reason`（前端按 code 分支即可）。
///
/// `message` 不包含图片内容 / 原始 base64——错误体同样不能成为泄漏面。
fn invalid_image(reason: &str, extra: Value) -> ApiError {
    let mut detail = match extra {
        Value::Object(fields) => fields,
        _ => Map::new(),
    };
    detail.insert("code".to_owned(), json!("invalid_image"));
    detail.insert("reason".to_owned(), json!(reason));
    detail.insert("message".to_owned(), json!("图片无法使用"));
    ApiError::bad_request_with(Value::Object(detail))
}

/// 校验声明 MIME 与文件魔数一致，并尽量读出像素宽高。
///
/// **不是完整解码**：完整解码要引 `image` crate（新编译单元 + 已知的解码器漏洞面），
/// 本批只做"魔数 + 结构头"校验，挡住"声称 png 其实是任意字节"这类输入。
/// 返回 `Some((width, height))` = 是声明的图片格式（尺寸识别不了时是 `None`）。
fn sniff(media_type: &str, bytes: &[u8]) -> Option<(Option<u32>, Option<u32>)> {
    match media_type {
        "image/png" => sniff_png(bytes),
        "image/jpeg" => sniff_jpeg(bytes),
        "image/webp" => sniff_webp(bytes),
        _ => None,
    }
}

const PNG_MAGIC: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn sniff_png(bytes: &[u8]) -> Option<(Option<u32>, Option<u32>)> {
    if bytes.len() < 24 || !bytes.starts_with(PNG_MAGIC) || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    if width == 0 || height == 0 {
        return None;
    }
    Some((Some(width), Some(height)))
}

fn sniff_jpeg(bytes: &[u8]) -> Option<(Option<u32>, Option<u32>)> {
    if bytes.len() < 4 || !bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return None;
    }
    let mut offset = 2usize;
    while offset + 4 <= bytes.len() {
        if bytes[offset] != 0xFF {
            offset += 1;
            continue;
        }
        let marker = bytes[offset + 1];
        // 无长度的独立标记：继续往后找段。
        if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) {
            offset += 2;
            continue;
        }
        // SOS 之后是熵编码数据，尺寸信息只可能在它前面。
        if marker == 0xDA {
            return Some((None, None));
        }
        let length = usize::from(u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]));
        if length < 2 {
            return Some((None, None));
        }
        // SOF0..SOF15（排除 C4=DHT / C8=JPG / CC=DAC）。
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            if offset + 9 > bytes.len() {
                return Some((None, None));
            }
            let height = u32::from(u16::from_be_bytes([bytes[offset + 5], bytes[offset + 6]]));
            let width = u32::from(u16::from_be_bytes([bytes[offset + 7], bytes[offset + 8]]));
            if width == 0 || height == 0 {
                return Some((None, None));
            }
            return Some((Some(width), Some(height)));
        }
        offset = offset.saturating_add(2 + length);
    }
    Some((None, None))
}

fn sniff_webp(bytes: &[u8]) -> Option<(Option<u32>, Option<u32>)> {
    if bytes.len() < 20 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let chunk = &bytes[12..16];
    if chunk == b"VP8X" && bytes.len() >= 30 {
        let width = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
        let height = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
        return Some((Some(width), Some(height)));
    }
    if chunk == b"VP8 " && bytes.len() >= 30 {
        let width = u32::from(u16::from_le_bytes([bytes[26], bytes[27]])) & 0x3FFF;
        let height = u32::from(u16::from_le_bytes([bytes[28], bytes[29]])) & 0x3FFF;
        if width == 0 || height == 0 {
            return Some((None, None));
        }
        return Some((Some(width), Some(height)));
    }
    if chunk == b"VP8L" && bytes.len() >= 25 && bytes[20] == 0x2F {
        let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
        let width = (bits & 0x3FFF) + 1;
        let height = ((bits >> 14) & 0x3FFF) + 1;
        return Some((Some(width), Some(height)));
    }
    // 是 WebP 容器但没有可识别的尺寸头：仍然是合法图片。
    Some((None, None))
}

/// 把已校验的图片写进工作区，返回引用 + 字节。
///
/// 文件名是服务端 uuid（**不是**用户给的名字）；失败回 500（存储坏了不是 400）。
pub(crate) async fn persist_all(
    workspace_root: &Path,
    workspace_id: WorkspaceId,
    images: Vec<NewImage>,
) -> Result<Vec<StoredImage>, ApiError> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let dir = workspace_root.join(UPLOAD_DIR);
    tokio::fs::create_dir_all(&dir).await.map_err(|err| {
        tracing::warn!(error = %err, "建图片目录失败");
        ApiError::Internal("图片落盘失败".to_owned())
    })?;
    // `.agents/uploads` 可能被用户做成指向工作区外的软链：写之前把目录
    // canonicalize 一次，确认仍在工作区根目录内。写文件名虽然是 uuid，但
    // 父目录逃逸同样能把字节写到外面。
    let canonical_root = tokio::fs::canonicalize(workspace_root)
        .await
        .map_err(|err| {
            tracing::warn!(error = %err, "工作区根目录不可用");
            ApiError::Internal("图片落盘失败".to_owned())
        })?;
    let dir = tokio::fs::canonicalize(&dir).await.map_err(|err| {
        tracing::warn!(error = %err, "图片目录不可用");
        ApiError::Internal("图片落盘失败".to_owned())
    })?;
    if !dir.starts_with(&canonical_root) {
        return Err(ApiError::WriteDenied);
    }
    let mut stored = Vec::with_capacity(images.len());
    for image in images {
        let id = Uuid::now_v7();
        let filename = format!("{id}.{}", extension(image.media_type));
        let path = dir.join(&filename);
        tokio::fs::write(&path, &image.bytes).await.map_err(|err| {
            tracing::warn!(image_id = %id, error = %err, "图片写入失败");
            ApiError::Internal("图片落盘失败".to_owned())
        })?;
        let relative = format!("{UPLOAD_DIR}/{filename}");
        // 只记三个元数据：base64 / 原始字节不进日志。
        tracing::debug!(
            image_id = %id,
            media_type = image.media_type,
            bytes = image.bytes.len(),
            "图片已落盘"
        );
        stored.push(StoredImage {
            image: ImageRef {
                id: id.to_string(),
                media_type: image.media_type.to_owned(),
                path: relative.clone(),
                url: download_url(workspace_id, &relative),
                description: image.description,
                width: image.width,
                height: image.height,
            },
            bytes: image.bytes,
        });
    }
    Ok(stored)
}

fn extension(media_type: &str) -> &'static str {
    match media_type {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        _ => "png",
    }
}

fn download_url(workspace_id: WorkspaceId, path: &str) -> String {
    format!("/api/v1/workspaces/{workspace_id}/files/download?path={path}")
}

/// 当前回合的图片 → `MessageImage`（直接编 data URL，字节已在内存里）。
pub(crate) fn to_message_images(stored: &[StoredImage]) -> Vec<MessageImage> {
    stored
        .iter()
        .map(|stored| MessageImage {
            media_type: stored.image.media_type.clone(),
            path: stored.image.path.clone(),
            description: stored.image.description.clone(),
            data_url: data_url(&stored.image.media_type, &stored.bytes),
        })
        .collect()
}

fn data_url(media_type: &str, bytes: &[u8]) -> String {
    format!("data:{media_type};base64,{}", BASE64.encode(bytes))
}

/// 把历史里的图片引用解析成 data URL，**只带最近 [`MAX_CONTEXT_IMAGES`] 张**。
///
/// 从最新一条消息往回数；超出的图片只清掉 `data_url`（引用留在 item 里，前端
/// 仍然能显示），于是老图不会每回合都重新吃掉上下文预算。
///
/// 任何失败（工作区读不到 / 文件丢失 / 路径不合法）都只丢这一张，绝不拦回合：
/// 图片是增强项，没有它回合仍然要能跑。
pub(crate) async fn resolve_history_images(
    state: &AppState,
    workspace_id: WorkspaceId,
    history: &mut [Message],
) {
    let root = state.workspace_root_for_id(workspace_id).await;
    let mut remaining = MAX_CONTEXT_IMAGES;
    for message in history.iter_mut().rev() {
        if message.images.is_empty() {
            continue;
        }
        if remaining == 0 {
            message.images.clear();
            continue;
        }
        let mut resolved = Vec::new();
        for image in std::mem::take(&mut message.images) {
            if resolved.len() >= remaining {
                continue;
            }
            match read_upload(&root, &image.path).await {
                Some(bytes) => {
                    resolved.push(MessageImage {
                        data_url: data_url(&image.media_type, &bytes),
                        ..image
                    });
                }
                None => {
                    tracing::debug!(
                        path = %image.path,
                        media_type = %image.media_type,
                        "历史图片读不到，跳过（不进模型上下文）"
                    );
                }
            }
        }
        remaining = remaining.saturating_sub(resolved.len());
        message.images = resolved;
    }
}

/// 读回一张已落盘的图片。
///
/// 只允许 `.agents/uploads/<单层文件名>`；canonicalize 后必须仍在工作区根目录内
/// （历史 item 被改过 / 工作区被人放软链也读不到外面）。
async fn read_upload(root: &Path, relative: &str) -> Option<Vec<u8>> {
    if !is_upload_path(relative) {
        return None;
    }
    let candidate = root.join(relative);
    let canonical = tokio::fs::canonicalize(&candidate).await.ok()?;
    let canonical_root = tokio::fs::canonicalize(root).await.ok()?;
    if !canonical.starts_with(&canonical_root) {
        return None;
    }
    let metadata = tokio::fs::metadata(&canonical).await.ok()?;
    if !metadata.is_file() || metadata.len() > MAX_IMAGE_BYTES as u64 {
        return None;
    }
    tokio::fs::read(&canonical).await.ok()
}

/// 只接受 `.agents/uploads/<单层文件名>`（uuid + 扩展名），拒绝任何其它形状。
fn is_upload_path(relative: &str) -> bool {
    let Some(name) = relative
        .strip_prefix(UPLOAD_DIR)
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return false;
    };
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::http::StatusCode;
    use roostbot_core::{Env, Settings};

    use super::*;

    // ------------------------------------------------------------ 测试图片

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(PNG_MAGIC);
        bytes.extend_from_slice(&13u32.to_be_bytes()); // IHDR 长度
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes
    }

    fn jpeg_bytes(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
        bytes
    }

    fn webp_bytes(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(b"VP8 ");
        bytes.extend_from_slice(&0u32.to_le_bytes());
        // 0..23 是 RIFF/chunk 头；26..28 宽、28..30 高（各 14 位）。
        bytes.resize(26, 0);
        let width_bytes = (width & 0x3FFF).to_le_bytes();
        let height_bytes = (height & 0x3FFF).to_le_bytes();
        bytes.extend_from_slice(&width_bytes);
        bytes.extend_from_slice(&height_bytes);
        bytes
    }

    fn data_url_of(media_type: &str, bytes: &[u8]) -> String {
        format!("data:{media_type};base64,{}", BASE64.encode(bytes))
    }

    fn image_item(data: &str, description: &str) -> Value {
        json!({ "type": "image", "data": data, "description": description })
    }

    fn settings(data_dir: &Path) -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: data_dir.to_path_buf(),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    // ------------------------------------------------------------ 解析

    /// 三种声明格式都能解析；宽高从结构头里读出来。
    #[test]
    fn parses_png_jpeg_webp_data_urls() {
        let cases = [
            ("image/png", png_bytes(1280, 720)),
            ("image/jpeg", jpeg_bytes(640, 480)),
            ("image/webp", webp_bytes(320, 200)),
        ];
        for (media_type, bytes) in cases {
            let item = image_item(&data_url_of(media_type, &bytes), "GOOGL 1D 图表");
            let parsed = parse_additional_context(Some(&[item])).expect("应解析成功");
            assert_eq!(parsed.len(), 1, "{media_type}");
            assert_eq!(parsed[0].media_type, media_type);
            assert_eq!(parsed[0].bytes, bytes);
            assert_eq!(parsed[0].description, "GOOGL 1D 图表");
            assert!(parsed[0].width.is_some(), "{media_type} 应读出宽度");
            assert!(parsed[0].height.is_some(), "{media_type} 应读出高度");
        }
    }

    fn assert_invalid(items: &[Value], reason: &str) {
        let err = parse_additional_context(Some(items)).expect_err("应 400");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        let detail = err.detail_json();
        assert_eq!(detail["code"], "invalid_image");
        assert_eq!(detail["reason"], reason, "{detail}");
        let rendered = detail.to_string();
        assert!(
            !rendered.contains("c2VjcmV0"),
            "错误 detail 不能回显 base64: {rendered}"
        );
    }

    /// 坏 base64 / 没有 `;base64,` / 缺 data → 400 `invalid_image`。
    #[test]
    fn rejects_malformed_data_urls() {
        assert_invalid(
            &[image_item("data:image/png;base64,!!!not-base64!!!", "")],
            "invalid_base64",
        );
        assert_invalid(
            &[image_item("https://example.com/a.png", "")],
            "invalid_data_url",
        );
        assert_invalid(
            &[json!({ "type": "image", "description": "没有 data" })],
            "missing_data",
        );
        assert_invalid(&[image_item("data:image/png;base64,", "")], "empty");
    }

    /// 只收 png/jpeg/webp；声明与魔数不符也不行（挡住"声称 png 的任意字节"）。
    #[test]
    fn rejects_unsupported_mime_and_mismatched_bytes() {
        assert_invalid(
            &[image_item("data:image/gif;base64,R0lGODlh", "")],
            "unsupported_media_type",
        );
        // 声明 png，内容是 jpeg。
        let jpeg = data_url_of("image/png", &jpeg_bytes(10, 10));
        assert_invalid(&[image_item(&jpeg, "")], "not_an_image");
        // 声明 png，内容只是文本。
        let text = data_url_of("image/png", b"hello world");
        assert_invalid(&[image_item(&text, "")], "not_an_image");
    }

    /// 超过 5 MiB → 400 `invalid_image`（`reason=too_large`，带 `max_bytes`）。
    #[test]
    fn rejects_images_over_five_mib() {
        let mut bytes = png_bytes(10, 10);
        bytes.resize(MAX_IMAGE_BYTES + 1, 0);
        let err =
            parse_additional_context(Some(&[image_item(&data_url_of("image/png", &bytes), "")]))
                .expect_err("超限应 400");
        let detail = err.detail_json();
        assert_eq!(detail["code"], "invalid_image");
        assert_eq!(detail["reason"], "too_large");
        assert_eq!(detail["max_bytes"], MAX_IMAGE_BYTES);
    }

    /// 一条消息最多 4 张；`skills` / 未知类型整项忽略（不报错）。
    #[test]
    fn caps_image_count_and_ignores_unknown_context_types() {
        let png = data_url_of("image/png", &png_bytes(1, 1));
        let ignored = json!({ "type": "skills", "name": "chart-annotation", "instruction": "…" });
        let unknown = json!({ "type": "chart_selection", "symbol": "GOOGL" });
        let not_object = json!("string entry");
        let one = parse_additional_context(Some(&[
            ignored.clone(),
            unknown.clone(),
            not_object.clone(),
            image_item(&png, ""),
        ]))
        .expect("其它类型忽略");
        assert_eq!(one.len(), 1);

        let items: Vec<Value> = (0..=MAX_IMAGES_PER_MESSAGE)
            .map(|_| image_item(&png, ""))
            .collect();
        assert_invalid(&items, "too_many");
    }

    // ------------------------------------------------------------ 落盘

    /// 文件名由服务端 uuid 生成，目录固定 `.agents/uploads/`，引用可按 API 读回。
    #[tokio::test]
    async fn persists_with_uuid_names_inside_the_workspace() {
        let _ = global_logs();
        let root = std::env::temp_dir().join(format!("roostbot-images-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&root).unwrap();
        let workspace_id = WorkspaceId::now();
        let bytes = png_bytes(320, 200);
        let stored = persist_all(
            &root,
            workspace_id,
            vec![NewImage {
                media_type: "image/png",
                bytes: bytes.clone(),
                description: "图表".to_owned(),
                width: Some(320),
                height: Some(200),
            }],
        )
        .await
        .expect("应落盘");

        assert_eq!(stored.len(), 1);
        let image = &stored[0].image;
        let file_name = image
            .path
            .strip_prefix(UPLOAD_DIR)
            .unwrap()
            .trim_start_matches('/');
        assert!(file_name.ends_with(".png"));
        let id_part = file_name.trim_end_matches(".png");
        assert!(
            Uuid::parse_str(id_part).is_ok(),
            "文件名必须是 uuid（不是用户输入）: {file_name}"
        );
        assert!(
            image.url.starts_with(&format!(
                "/api/v1/workspaces/{workspace_id}/files/download?path="
            )),
            "{}",
            image.url
        );
        assert_eq!(std::fs::read(root.join(&image.path)).unwrap(), bytes);
        assert_eq!(stored[0].bytes, bytes);
    }

    /// `.agents/uploads` 被做成指向工作区外的软链时拒绝写入（父目录逃逸）。
    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_to_write_through_a_symlinked_upload_dir() {
        let _ = global_logs();
        let base = std::env::temp_dir().join(format!("roostbot-images-{}", Uuid::now_v7()));
        let root = base.join("workspace");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join(".agents")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join(UPLOAD_DIR)).unwrap();

        let err = persist_all(
            &root,
            WorkspaceId::now(),
            vec![NewImage {
                media_type: "image/png",
                bytes: png_bytes(1, 1),
                description: String::new(),
                width: Some(1),
                height: Some(1),
            }],
        )
        .await
        .expect_err("不能穿过软链写到工作区外");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
        assert!(
            std::fs::read_dir(&outside).unwrap().next().is_none(),
            "工作区外不能出现图片文件"
        );
    }

    /// 路径校验：只有 `.agents/uploads/` 下的单层文件名可读，穿越/工作区外一律拒绝。
    #[test]
    fn upload_paths_cannot_escape_the_upload_dir() {
        assert!(is_upload_path(".agents/uploads/019a-abc.png"));
        for bad in [
            "../../etc/passwd",
            ".agents/uploads/../../etc/passwd",
            ".agents/uploads/a/b.png",
            ".agents/uploads/..",
            ".agents/uploads/.hidden",
            ".agents/uploads/",
            "/etc/passwd",
            ".agents/other/a.png",
            ".agents/uploads/a.png/../../../x",
        ] {
            assert!(!is_upload_path(bad), "{bad} 必须被拒绝");
        }
    }

    /// 读回时 canonicalize 后必须仍在工作区根目录内（软链到外面也读不到）。
    #[tokio::test]
    async fn read_upload_rejects_files_outside_the_workspace() {
        let base = std::env::temp_dir().join(format!("roostbot-images-{}", Uuid::now_v7()));
        let root = base.join("workspace");
        let outside = base.join("outside.png");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&outside, png_bytes(1, 1)).unwrap();
        // 工作区里的一个合法文件。
        let inside = root.join(".agents/uploads/019a-ok.png");
        std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
        std::fs::write(&inside, png_bytes(2, 2)).unwrap();

        assert!(
            read_upload(&root, ".agents/uploads/019a-ok.png")
                .await
                .is_some()
        );
        // 指向工作区外的软链（在 uploads 目录里，名字仍是单层）。
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join(".agents/uploads/019a-link.png"))
                .unwrap();
            assert!(
                read_upload(&root, ".agents/uploads/019a-link.png")
                    .await
                    .is_none(),
                "软链不能把工作区外文件读进来"
            );
        }
        assert!(read_upload(&root, "../../../etc/passwd").await.is_none());
    }

    // ------------------------------------------------------------ 历史回放

    fn message_with_images() -> MessageImage {
        MessageImage {
            media_type: "image/png".into(),
            path: format!(".agents/uploads/{}.png", Uuid::now_v7()),
            description: "图".into(),
            data_url: String::new(),
        }
    }

    /// 历史只带最近 4 张：更早的 message 里的图片引用被清空（item 里仍在）。
    #[tokio::test]
    async fn history_keeps_only_the_most_recent_four_images() {
        let base = std::env::temp_dir().join(format!("roostbot-images-{}", Uuid::now_v7()));
        let state = AppState::builder(settings(&base), None).build();
        let workspace_id = WorkspaceId::now();
        let root = state.workspace_root_for_id(workspace_id).await;
        std::fs::create_dir_all(root.join(UPLOAD_DIR)).unwrap();

        let mut history: Vec<Message> = Vec::new();
        for _ in 0..6 {
            let image = message_with_images();
            std::fs::write(root.join(&image.path), png_bytes(1, 1)).unwrap();
            history.push(Message::user_with_images("图", vec![image]));
        }
        resolve_history_images(&state, workspace_id, &mut history).await;

        let total = history
            .iter()
            .map(|message| message.images.len())
            .sum::<usize>();
        assert_eq!(total, MAX_CONTEXT_IMAGES, "只解析最近 N 张");
        // 最近 4 条有，最早 2 条没有。
        assert!(history[0].images.is_empty() && history[1].images.is_empty());
        for message in &history[2..] {
            assert_eq!(message.images.len(), 1);
            assert!(
                message.images[0]
                    .data_url
                    .starts_with("data:image/png;base64,")
            );
        }
    }

    // ------------------------------------------------------------ 日志纪律

    /// 进程级 tracing 捕获器。
    ///
    /// 用**全局** subscriber 而不是 `set_default`：`tracing` 的 callsite interest
    /// 是进程级缓存的，同进程其它测试先跑 `persist_all` 时会把 DEBUG 调用点缓存成
    /// "永不启用"，之后线程级 subscriber 也收不到事件。全局装一次 + 每个用到的
    /// 测试先 `global_logs()`，调用点第一次命中时就已经启用。
    static LOGS: std::sync::OnceLock<Arc<Mutex<Vec<u8>>>> = std::sync::OnceLock::new();

    #[derive(Debug, Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("锁未被毒化").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn global_logs() -> Arc<Mutex<Vec<u8>>> {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        let logs = LOGS
            .get_or_init(|| Arc::new(Mutex::new(Vec::new())))
            .clone();
        INSTALL.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(Capture(logs.clone()))
                .finish();
            // 其它测试用线程级 `with_default`，全局默认不会抢它们的事件。
            let _ = tracing::subscriber::set_global_default(subscriber);
        });
        logs
    }

    fn captured_text(logs: &Arc<Mutex<Vec<u8>>>) -> String {
        String::from_utf8(logs.lock().expect("锁未被毒化").clone()).expect("UTF-8")
    }

    /// 图片 base64 不进 tracing：落盘日志里只有 `image_id` / `media_type` / `bytes`。
    #[tokio::test]
    async fn image_bytes_never_reach_the_logs() {
        // 先装全局捕获器：保证 `persist_all` 的 DEBUG 调用点在本进程里第一次
        // 命中时就已启用（interest 缓存是进程级的）。
        let logs = global_logs();
        logs.lock().expect("锁未被毒化").clear();

        let root = std::env::temp_dir().join(format!("roostbot-images-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&root).unwrap();
        let marker = "c2VjcmV0LW1hcmtlcg==";
        let mut bytes = png_bytes(3, 3);
        bytes.extend_from_slice(marker.as_bytes());

        let stored = persist_all(
            &root,
            WorkspaceId::now(),
            vec![NewImage {
                media_type: "image/png",
                bytes,
                description: "带标记".to_owned(),
                width: Some(3),
                height: Some(3),
            }],
        )
        .await
        .expect("应落盘");
        assert_eq!(stored.len(), 1);

        let log = captured_text(&logs);
        assert!(log.contains("图片已落盘"), "应有落盘日志: {log}");
        assert!(log.contains("image/png"), "{log}");
        assert!(
            !log.contains(marker) && !log.contains("data:image/png"),
            "日志里出现了图片内容: {log}"
        );
    }
}
