//! 浏览器帧流的**线上契约**：短期签名票据、查询参数、下行消息。
//!
//! 设计见 `docs/design/browser.md` §7.1。WS 路由（`routes/browser_stream.rs`）
//! 只做连接编排；能独立测的部分都在这里：
//!
//! 1. **票据**：`browser-view` 签一个短期（5 分钟）地址，URL 里只有令牌、
//!    工作区与用户 id 都在签名载荷里。浏览器 JS 不能给 WebSocket 设
//!    `Authorization` 头，这是唯一不把长期 Bearer 放进 URL 的办法；签法与
//!    `crate::signing`（文件下载）同源，但**用途字段不同**，一张票不能换用。
//! 2. **参数**：`maxFps` 在这里被**钳到 ≤2**（任务书的 "≤2fps" 是服务端保证，
//!    不靠客户端自觉）；`pacing=ack` 让发送端等上一帧被确认再发下一帧，慢客户端
//!    因此只丢中间帧（latest-wins），不会把内存堆满。
//! 3. **消息**：下行 `frame` / `tabs` / `error` 的形状与前端 `browserProtocol.ts`
//!    的 `readStreamMessage` 逐字段一致。
//!
//! # 票据 vs 控制租约
//!
//! 票据回答"这个连接能不能看这个工作区的浏览器"；`ControlLease` 回答"这个人
//! 现在能不能动页面"。两件事分开：观看永远允许（只读），输入要额外是当前
//! holder（`browser_input` 的校验在路由层用 `ControlLease::is_holder`）。

use std::time::Duration;

use base64::Engine as _;
use roostbot_core::WorkspaceId;

use crate::browser_frames::Frame;
use crate::secrets::SecretBox;

/// 观看地址的有效期（秒）：与前端"重连时重新 `browser-view`"的节奏匹配。
pub const STREAM_TICKET_TTL_SECS: u64 = 300;

/// 票据的用途前缀。改它等于让所有在飞票据失效（部署升级时的自然结果）。
const TICKET_PURPOSE: &str = "browser-stream";

/// 服务端的帧率上限：任务书要求 ≤2fps，客户端传更大也只按这个发。
pub const MAX_FPS: u32 = 2;

/// 客户端没传 `maxFps` 时的帧率。
pub const DEFAULT_FPS: u32 = 2;

/// 心跳间隔：WebSocket 协议层 Ping（前端看不到，代理与负载均衡看得懂）。
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);

/// `pacing=ack` 时等一帧确认的上限；客户端一直不回就继续发（不能把画面冻住）。
pub const ACK_TIMEOUT: Duration = Duration::from_secs(2);

/// 票据错误。两种都回 HTTP 401（不区分过期与篡改，避免探测签名逻辑）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StreamTicketError {
    /// 结构不对 / 签名不对 / 工作区或用户 id 解析不了。
    #[error("观看票据无效")]
    Invalid,
    /// 签名有效但已过期。
    #[error("观看票据已过期")]
    Expired,
}

impl StreamTicketError {
    /// 稳定的机器可读码。
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Invalid => "browser_stream_ticket_invalid",
            Self::Expired => "browser_stream_ticket_expired",
        }
    }
}

/// 票据里的载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamTicketClaims {
    pub workspace_id: WorkspaceId,
    pub user_id: String,
    /// Unix 秒。
    pub expires_at: i64,
}

/// 签一张观看票据。`user_id` 与 `workspace_id` 都在签名载荷里，URL 只带令牌。
#[must_use]
pub fn encode_ticket(
    secrets: &dyn SecretBox,
    workspace_id: WorkspaceId,
    user_id: &str,
    expires_at: i64,
) -> String {
    let payload = format!("v1\n{TICKET_PURPOSE}\n{workspace_id}\n{user_id}\n{expires_at}");
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
    let mac = secrets.sign(&encoded);
    format!("{encoded}.{mac}")
}

/// 校验票据：先验签，再判过期，最后才解字段。
///
/// # Errors
/// 结构 / 签名不对（[`StreamTicketError::Invalid`]）或已过期。
pub fn decode_ticket(
    secrets: &dyn SecretBox,
    token: &str,
) -> Result<StreamTicketClaims, StreamTicketError> {
    let (encoded, mac) = token.split_once('.').ok_or(StreamTicketError::Invalid)?;
    let expected = secrets.sign(encoded);
    if !constant_time_eq(mac.as_bytes(), expected.as_bytes()) {
        return Err(StreamTicketError::Invalid);
    }
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| StreamTicketError::Invalid)?;
    let text = String::from_utf8(raw).map_err(|_| StreamTicketError::Invalid)?;
    let mut parts = text.splitn(5, '\n');
    if parts.next() != Some("v1") || parts.next() != Some(TICKET_PURPOSE) {
        return Err(StreamTicketError::Invalid);
    }
    let workspace_id: WorkspaceId = parts
        .next()
        .ok_or(StreamTicketError::Invalid)?
        .parse()
        .map_err(|_| StreamTicketError::Invalid)?;
    let user_id = parts.next().ok_or(StreamTicketError::Invalid)?;
    if user_id.is_empty() {
        return Err(StreamTicketError::Invalid);
    }
    let expires_at: i64 = parts
        .next()
        .ok_or(StreamTicketError::Invalid)?
        .parse()
        .map_err(|_| StreamTicketError::Invalid)?;
    if expires_at <= chrono::Utc::now().timestamp() {
        return Err(StreamTicketError::Expired);
    }
    Ok(StreamTicketClaims {
        workspace_id,
        user_id: user_id.to_owned(),
        expires_at,
    })
}

/// 观看地址的路径（相对 URL：主机由反代 / 浏览器补；前端按 `window.location`
/// 解析）。`holder` 是前端会话 id，输入是否被接受由它对应的租约决定。
#[must_use]
pub fn stream_path(workspace_id: WorkspaceId, ticket: &str, holder: Option<&str>) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("ticket", ticket);
    if let Some(holder) = holder.filter(|holder| !holder.trim().is_empty()) {
        serializer.append_pair("holder", holder.trim());
    }
    let query = serializer.finish();
    format!("/ws/v1/sandbox/{workspace_id}/browser?{query}")
}

// ------------------------------------------------------------------ 参数

/// 帧的确认方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    /// 等上一帧被 `ack`（或超时）再发下一帧：慢客户端只会掉中间帧。
    Ack,
    /// 按固定间隔发。
    Interval,
}

/// 帧流的查询参数（都是可选的）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamParams {
    /// 实际帧率，已钳到 `1..=MAX_FPS`。
    pub max_fps: u32,
    pub pacing: Pacing,
}

impl Default for StreamParams {
    fn default() -> Self {
        Self {
            max_fps: DEFAULT_FPS,
            pacing: Pacing::Interval,
        }
    }
}

impl StreamParams {
    /// 从原始 query 串解析。非法值不报错（观看不该因为一个拼错的参数被拒），
    /// 一律回默认值；唯一会"收紧"的是 `maxFps` 的上限。
    #[must_use]
    pub fn parse(query: &str) -> Self {
        let mut params = Self::default();
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "maxFps" | "max_fps" => {
                    if let Ok(fps) = value.parse::<u32>() {
                        params.max_fps = fps.clamp(1, MAX_FPS);
                    }
                }
                "pacing" => {
                    params.pacing = if value == "ack" {
                        Pacing::Ack
                    } else {
                        Pacing::Interval
                    };
                }
                _ => {}
            }
        }
        params
    }

    /// 两帧之间的最小间隔（≤2fps 的落点）。
    #[must_use]
    pub const fn frame_interval(self) -> Duration {
        Duration::from_millis(1000 / self.max_fps as u64)
    }
}

// ------------------------------------------------------------------ 下行消息

/// 一帧截图的下行消息（与前端 `FrameEvent` 的读取路径一致）。
#[must_use]
pub fn frame_message(frame: &Frame) -> String {
    let data = base64::engine::general_purpose::STANDARD.encode(frame.bytes.as_ref());
    serde_json::json!({
        "type": "frame",
        "seq": frame.seq,
        "data": data,
        "mime": frame.mime,
        "metadata": frame.metadata(),
    })
    .to_string()
}

/// 页面地址变化的下行消息（前端 `readStreamMessage` 的 `tabs` 分支）。
#[must_use]
pub fn tabs_message(url: &str) -> String {
    serde_json::json!({
        "type": "tabs",
        "tabs": [{ "active": true, "url": url }],
    })
    .to_string()
}

/// 流内错误：前端不认这个 `type`（只当没收到），但日志 / 抓包能看明白为什么。
#[must_use]
pub fn error_message(code: &str, message: &str) -> String {
    serde_json::json!({
        "type": "error",
        "code": code,
        "message": message,
    })
    .to_string()
}

/// 常数时间比较，避免按字节提前返回泄露签名前缀。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;
    use crate::secrets::V1SecretBox;

    #[test]
    fn a_ticket_round_trips_and_is_url_safe() {
        let id = WorkspaceId::now();
        let expires = chrono::Utc::now().timestamp() + 60;
        let ticket = encode_ticket(&V1SecretBox, id, "user-alice", expires);
        assert!(
            !ticket.contains(['/', '+', '=']),
            "票据必须 URL 安全: {ticket}"
        );
        let claims = decode_ticket(&V1SecretBox, &ticket).expect("应能解出载荷");
        assert_eq!(claims.workspace_id, id);
        assert_eq!(claims.user_id, "user-alice");
        assert_eq!(claims.expires_at, expires);
    }

    #[test]
    fn a_tampered_or_expired_ticket_is_refused() {
        let id = WorkspaceId::now();
        let ticket = encode_ticket(
            &V1SecretBox,
            id,
            "user-alice",
            chrono::Utc::now().timestamp() + 60,
        );
        let (payload, _) = ticket.split_once('.').expect("格式");
        assert_eq!(
            decode_ticket(&V1SecretBox, &format!("{payload}.deadbeef")),
            Err(StreamTicketError::Invalid)
        );
        assert_eq!(
            decode_ticket(&V1SecretBox, "not-a-ticket"),
            Err(StreamTicketError::Invalid)
        );
        let expired = encode_ticket(
            &V1SecretBox,
            id,
            "user-alice",
            chrono::Utc::now().timestamp() - 1,
        );
        assert_eq!(
            decode_ticket(&V1SecretBox, &expired),
            Err(StreamTicketError::Expired)
        );
        // 用途前缀不同：文件下载票不能当观看票用。
        let other = crate::signing::encode_token(
            &V1SecretBox,
            id,
            "a.md",
            chrono::Utc::now().timestamp() + 60,
        );
        assert_eq!(
            decode_ticket(&V1SecretBox, &other),
            Err(StreamTicketError::Invalid)
        );
        assert_eq!(
            StreamTicketError::Expired.code(),
            "browser_stream_ticket_expired"
        );
    }

    #[test]
    fn the_stream_path_carries_the_ticket_and_an_optional_holder() {
        let id = WorkspaceId::now();
        let path = stream_path(id, "abc.def", Some("holder-1"));
        assert!(
            path.starts_with(&format!("/ws/v1/sandbox/{id}/browser?")),
            "{path}"
        );
        assert!(path.contains("ticket=abc.def"), "{path}");
        assert!(path.contains("holder=holder-1"), "{path}");
        let bare = stream_path(id, "abc.def", Some("  "));
        assert!(!bare.contains("holder="), "{bare}");
    }

    /// `maxFps` 被钳到 ≤2（客户端要 60 也只发 2），非法值回默认；缩写也认。
    #[test]
    fn query_parameters_are_clamped_not_trusted() {
        assert_eq!(StreamParams::parse("maxFps=60").max_fps, MAX_FPS);
        assert_eq!(StreamParams::parse("maxFps=0").max_fps, 1);
        assert_eq!(StreamParams::parse("maxFps=nope").max_fps, DEFAULT_FPS);
        assert_eq!(StreamParams::parse("").max_fps, DEFAULT_FPS);
        assert_eq!(
            StreamParams::parse("maxFps=1").frame_interval(),
            Duration::from_secs(1)
        );
        assert_eq!(
            StreamParams::parse("maxFps=2").frame_interval(),
            Duration::from_millis(500)
        );
        assert_eq!(StreamParams::parse("pacing=ack").pacing, Pacing::Ack);
        assert_eq!(StreamParams::parse("pacing=loop").pacing, Pacing::Interval);
    }

    #[test]
    fn the_frame_message_matches_the_frontends_reader() {
        let frame = Frame {
            seq: 7,
            bytes: Arc::from(vec![0xFF_u8, 0xD8, 0xFF]),
            mime: "image/jpeg",
            width: 1280,
            height: 720,
            captured_at: Instant::now(),
        };
        let value: serde_json::Value =
            serde_json::from_str(&frame_message(&frame)).expect("合法 JSON");
        assert_eq!(value["type"], "frame");
        assert_eq!(value["seq"], 7);
        assert_eq!(value["data"], "/9j/");
        assert_eq!(value["metadata"]["deviceWidth"], 1280);
        assert_eq!(value["metadata"]["deviceHeight"], 720);
        let tabs: serde_json::Value =
            serde_json::from_str(&tabs_message("https://example.com/")).expect("合法 JSON");
        assert_eq!(tabs["type"], "tabs");
        assert_eq!(tabs["tabs"][0]["active"], true);
        assert_eq!(tabs["tabs"][0]["url"], "https://example.com/");
        let error: serde_json::Value =
            serde_json::from_str(&error_message("browser_failed", "页面打不开"))
                .expect("合法 JSON");
        assert_eq!(error["type"], "error");
        assert_eq!(error["code"], "browser_failed");
    }
}
