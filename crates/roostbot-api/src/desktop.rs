//! 桌面接管：会话仲裁、ticket、截图缓存、WS 帧流 / 键鼠回传、agent gate。
//!
//! 与 [`crate::computers`] 的分工：那边管机器生命周期，这里管"谁能看 / 谁能操作"。
//! 路由（`routes/computers.rs`）只做 HTTP 形状，规则全部在本模块。
//!
//! # 仲裁规则
//!
//! | 请求 | 规则 |
//! |---|---|
//! | `role=view` | 可多条并存（同一用户 / 不同用户都行） |
//! | `role=control` | 每台机器同时**至多一条**；已有 → 409 `desktop_control_busy` |
//! | `takeover` | 先把旧 control 结束（`end_reason="taken_over"`）再插新的 control |
//! | 释放 | `DELETE` → `end_reason="released"`；重复释放幂等 |
//! | 空置 | control 的 `last_activity_at` 超过 10 分钟 → 惰性结束（`idle_timeout`） |
//!
//! "空置"用 `last_activity_at`，不靠后台线程：任何桌面请求（开会话 / 截图 / 列表）
//! 都会先扫一遍过期 control。WS 心跳下一批接入后，心跳同样只更新这一列。
//!
//! # ticket
//!
//! 32 字节随机（base64url），TTL 60 秒；**库里只存 SHA-256**，WS 握手时用
//! `Sec-WebSocket-Protocol` 里的 ticket 反查（`desktopApi.ts` 的
//! `desktopProtocols` 把 ticket 当第二个 subprotocol 带上）。
//!
//! # 本批的传输
//!
//! `transport="screenshot"`：前端 `DesktopTransport` 允许
//! `novnc | vnc-ws | screenshot`；WS 帧流是"截图 + 键鼠"，仍如实报 `screenshot`，
//! `ws_url` 指向 `/ws/v1/computers/{id}/desktop`。noVNC 直连未做。

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use ring::rand::{SecureRandom, SystemRandom};
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use roostbot_core::{ComputerId, WorkspaceId};
use roostbot_ports::SandboxHandle;
use roostbot_ports::desktop::{DesktopError, DesktopInput, DesktopRuntime, MouseButton};
use roostbot_store::{
    CONTROL_IDLE_TIMEOUT, ComputerRecord, ComputerStatus, DESKTOP_HISTORY_LIMIT, DesktopRole,
    DesktopSession, NewDesktopSession, StoreError, TICKET_BYTES, TICKET_TTL,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::ComputerError;
use crate::state::AppState;

/// 截图接口的最低间隔（≤2fps；500ms 一次）。
pub const SCREENSHOT_MIN_INTERVAL: Duration = Duration::from_millis(500);

/// 本批唯一支持的传输方式：服务端截图 + WS 帧流（键鼠回传走同一条 WS）。
pub const DESKTOP_TRANSPORT: &str = "screenshot";

/// 桌面 WS 的路径。`ws_url` 回给前端的也是它（相对路径，前端自己换 ws/wss）。
pub const DESKTOP_WS_PATH: &str = "/ws/v1/computers/{computer_id}/desktop";

/// 握手时 `Sec-WebSocket-Protocol` 里的协议名（与前端 `desktopProtocols` 一致）。
///
/// # 为什么用 subprotocol 而不是 query token
///
/// 浏览器的 `WebSocket` 构造器**不能**设置 `Authorization` 头，ticket 必须走
/// 握手能控制的通道。`Sec-WebSocket-Protocol` 在代理 / 访问日志里通常是
/// 协议名列表（浏览器只回 `dsalpha.desktop`），不会像 `?ticket=` 那样整串进
/// URL、Referer 与网关日志；同源策略 + Origin 校验也仍然生效。因此主路径只收
/// subprotocol，**不**接受 query token（不为测试发明第二条鉴权面）。
pub const DESKTOP_PROTOCOL: &str = "dsalpha.desktop";

/// 下行帧率：2 fps（与 REST 截图缓存同一个 500ms 节拍）。
pub const DESKTOP_FPS: u32 = 2;

/// 服务端心跳间隔。客户端 45 秒没有任何消息就断开。
pub const DESKTOP_HEARTBEAT: Duration = Duration::from_secs(15);

/// 输入限流：每条连接每秒最多 30 条键鼠消息。
pub const DESKTOP_INPUT_PER_SECOND: u32 = 30;

/// 一次输入的最大坐标（虚拟屏通常是 1920x1080；32767 给缩放留余量）。
pub const DESKTOP_MAX_COORD: u32 = 32_767;

/// 键盘输入文本的上限（字符）。
pub const DESKTOP_MAX_TEXT_CHARS: usize = 2_048;

/// 单个按键 / 组合的最大长度。
pub const DESKTOP_MAX_KEY_CHARS: usize = 64;

/// agent 写操作被人持有时返回的稳定 code。
pub const DESKTOP_CONTROLLED_BY_HUMAN: &str = "desktop_controlled_by_human";

/// 会话对应 WS 的相对地址。
///
/// 由 [`DESKTOP_WS_PATH`] 生成（路由表、`ws_url`、契约文档共用同一个模板），
/// 前端按当前 origin 换 `ws` / `wss`。
#[must_use]
pub fn desktop_ws_url(computer_id: ComputerId) -> String {
    DESKTOP_WS_PATH.replace("{computer_id}", &computer_id.to_string())
}

/// `POST .../desktop/session` 的请求体。前端 `requestDesktop(id, role, false)` 发 `{role}`。
#[derive(Debug, Clone, Deserialize)]
pub struct CreateSessionBody {
    #[serde(default)]
    pub role: Option<String>,
}

/// `POST .../desktop/session` / `takeover` 的响应，对齐
/// `apps/web/src/pages/Computers/desktopApi.ts` 的 `DesktopSession`：
/// `{session_id, ticket, ws_url, transport, role}`。
#[derive(Debug, Clone, Serialize)]
pub struct DesktopSessionView {
    pub session_id: String,
    pub ticket: String,
    /// 本批固定空串（WS 下一批做）。**不编一个连不上的地址**。
    pub ws_url: String,
    pub transport: &'static str,
    pub role: DesktopRole,
}

/// `GET .../desktop/sessions` 的一条，对齐 `DesktopSessionSummary`。
#[derive(Debug, Clone, Serialize)]
pub struct DesktopSessionSummary {
    pub session_id: String,
    pub role: DesktopRole,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub end_reason: Option<String>,
}

impl From<&DesktopSession> for DesktopSessionSummary {
    fn from(session: &DesktopSession) -> Self {
        Self {
            session_id: session.session_id.to_string(),
            role: session.role,
            started_at: session.started_at.clone(),
            ended_at: session.ended_at.clone(),
            end_reason: session.end_reason.clone(),
        }
    }
}

/// 截图缓存的一帧。
#[derive(Debug, Clone)]
struct CachedFrame {
    at: Instant,
    bytes: Vec<u8>,
}

/// 进程内截图缓存：每台机器一帧。
///
/// 为什么是进程内而不是库：截图是**可丢的观测量**（下一帧就覆盖），
/// 多副本时各副本各自限频即可，不需要跨进程一致。键是 `computer_id`，
/// 归属校验已经在此之前完成。
static FRAMES: LazyLock<Mutex<HashMap<ComputerId, CachedFrame>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 缓存里这一帧是否还够新（≤2fps）。
#[must_use]
pub fn frame_is_fresh(cached_at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(cached_at) < SCREENSHOT_MIN_INTERVAL
}

fn cached_frame(computer_id: ComputerId) -> Option<Vec<u8>> {
    let frames = FRAMES.lock().ok()?;
    let frame = frames.get(&computer_id)?;
    frame_is_fresh(frame.at, Instant::now()).then(|| frame.bytes.clone())
}

fn cache_frame(computer_id: ComputerId, bytes: &[u8]) {
    if let Ok(mut frames) = FRAMES.lock() {
        frames.insert(
            computer_id,
            CachedFrame {
                at: Instant::now(),
                bytes: bytes.to_vec(),
            },
        );
    }
}

// ------------------------------------------------------------ WS 协议形状

/// ticket 是 32 字节 base64url（无 padding），固定 43 字符。
///
/// 只做**形状**校验：真正的比对在 [`DesktopService::authorize_socket`] 里用
/// SHA-256 与库中的哈希比。先形状后哈希，避免把任意长的协议头喂给哈希。
#[must_use]
pub fn is_ticket_shaped(raw: &str) -> bool {
    raw.len() == 43
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// 从 `Sec-WebSocket-Protocol` 里取出 ticket。**必须**同时带协议名。
///
/// 浏览器把 `['dsalpha.desktop', ticket]` 序列化成
/// `dsalpha.desktop, <ticket>`；顺序按客户端发送顺序，这里不依赖顺序，只要求
/// 协议名出现、ticket 形状正确且恰好一个。返回 `None` 由调用方回 401。
#[must_use]
pub fn ticket_from_protocol_header(header: Option<&str>) -> Option<String> {
    let header = header?;
    let mut protocol_seen = false;
    let mut ticket: Option<&str> = None;
    for token in header.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if token == DESKTOP_PROTOCOL {
            protocol_seen = true;
        } else if is_ticket_shaped(token) {
            if ticket.is_some() {
                // 两个候选 ticket = 畸形握手，不猜哪一个。
                return None;
            }
            ticket = Some(token);
        } else {
            // 客户端带了不认识的协议：不选它，也不把整串当 ticket。
            return None;
        }
    }
    protocol_seen.then(|| ticket.map(str::to_owned)).flatten()
}

/// PNG 的 `IHDR` 宽高。非 PNG / 截断 → `None`（该帧不发）。
///
/// 只读 24 字节头，不引入图像解码库：截图是 provider 已经解码好的 PNG，
/// 这里只需要给前端一个布局提示。
#[must_use]
pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < 24 || bytes[..8] != MAGIC || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

/// 一帧可发送的桌面画面。
#[derive(Debug, Clone)]
pub struct DesktopFrame {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub at: DateTime<Utc>,
}

/// **latest-wins** 槽：生产者只覆盖，消费者只取最新一帧。
///
/// WS 的发送速度可能慢于 2fps 采集；这里让"待发帧"恒为 1 条，绝不会为了
/// 追帧而在慢连接上堆一个无界队列。断开时未发送的帧直接随槽丢弃。
#[derive(Debug)]
pub struct LatestValue<T> {
    slot: Mutex<Option<T>>,
}

impl<T> Default for LatestValue<T> {
    fn default() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }
}

impl<T> LatestValue<T> {
    /// 覆盖上一帧（未发送的旧帧被丢弃）。
    pub fn offer(&self, value: T) {
        if let Ok(mut slot) = self.slot.lock() {
            *slot = Some(value);
        }
    }

    /// 取走当前最新值；没有 → `None`。
    #[must_use]
    pub fn take(&self) -> Option<T> {
        self.slot.lock().ok().and_then(|mut slot| slot.take())
    }
}

/// 输入令牌桶：固定窗口，每秒最多 [`DESKTOP_INPUT_PER_SECOND`] 条。
#[derive(Debug)]
pub struct InputLimiter {
    window: Instant,
    used: u32,
    limit: u32,
}

impl InputLimiter {
    #[must_use]
    pub fn new(limit: u32) -> Self {
        Self {
            window: Instant::now(),
            used: 0,
            limit: limit.max(1),
        }
    }

    /// 时间注入版（测试不 sleep）。
    pub fn allow_at(&mut self, now: Instant) -> bool {
        if now.saturating_duration_since(self.window) >= Duration::from_secs(1) {
            self.window = now;
            self.used = 0;
        }
        if self.used >= self.limit {
            return false;
        }
        self.used += 1;
        true
    }

    #[must_use]
    pub fn allow(&mut self) -> bool {
        self.allow_at(Instant::now())
    }
}

/// 客户端 → 服务端的 WS 消息。未知 `type` / 字段缺失都按 `desktop_bad_message`。
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ClientMessage {
    /// `{type:"mouse", action:"move|click|down|up", x, y, button?, double?}`
    Mouse {
        action: String,
        x: u32,
        y: u32,
        #[serde(default)]
        button: Option<String>,
        #[serde(default)]
        double: bool,
    },
    /// `{type:"keyboard", action:"type|key|combo", text?|key?|keys?, modifiers?}`
    Keyboard {
        action: String,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        keys: Option<String>,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Ping,
    Pong,
}

/// 键鼠输入被拒绝的原因（稳定字符串，进 `error` 帧给前端调试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputReject {
    /// 未知 / 大小写不对的动作。
    UnknownAction,
    /// 坐标超过 [`DESKTOP_MAX_COORD`]。
    CoordinateOutOfRange,
    /// 鼠标键不在 left/right/middle 里。
    BadButton,
    /// `type` 缺文本 / 文本过长。
    BadText,
    /// `key` / `combo` 缺键 / 键过长 / 含控制字符。
    BadKey,
    /// 修饰键不在白名单里。
    BadModifier,
}

impl InputReject {
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::UnknownAction => "unknown_action",
            Self::CoordinateOutOfRange => "coordinate_out_of_range",
            Self::BadButton => "bad_button",
            Self::BadText => "bad_text",
            Self::BadKey => "bad_key",
            Self::BadModifier => "bad_modifier",
        }
    }
}

fn key_is_safe(raw: &str) -> bool {
    !raw.is_empty()
        && raw.chars().count() <= DESKTOP_MAX_KEY_CHARS
        && !raw.chars().any(char::is_control)
}

/// 校验一条鼠标消息并转成 provider 输入。
///
/// `down` / `up` 折叠成一次 [`DesktopInput::MouseClick`]：Daytona computer_use
/// 只有 `mouse/click`，没有单独的 button-down/up 端点。`down` 由调用方先记下
/// 坐标，`up` 在抬起位置点一下；这是供应商能力下最接近的语义，不假装支持
/// 长按拖拽。
pub fn validated_mouse(
    action: &str,
    x: u32,
    y: u32,
    button: Option<&str>,
    double: bool,
) -> Result<Option<DesktopInput>, InputReject> {
    let action = action.trim().to_ascii_lowercase();
    if !matches!(action.as_str(), "move" | "click" | "down" | "up") {
        return Err(InputReject::UnknownAction);
    }
    if x > DESKTOP_MAX_COORD || y > DESKTOP_MAX_COORD {
        return Err(InputReject::CoordinateOutOfRange);
    }
    let button = match button {
        None => MouseButton::Left,
        Some(raw) => MouseButton::parse(raw).ok_or(InputReject::BadButton)?,
    };
    match action.as_str() {
        "move" => Ok(Some(DesktopInput::MouseMove { x, y })),
        "click" => Ok(Some(DesktopInput::MouseClick {
            x,
            y,
            button,
            double,
        })),
        // 按下只记录；抬起由调用方在记录存在时发 click。
        "down" => Ok(None),
        "up" => Ok(Some(DesktopInput::MouseClick {
            x,
            y,
            button,
            double: false,
        })),
        _ => Err(InputReject::UnknownAction),
    }
}

/// 校验一条键盘消息并转成 provider 输入。
pub fn validated_keyboard(
    action: &str,
    text: Option<&str>,
    key: Option<&str>,
    keys: Option<&str>,
    modifiers: &[String],
) -> Result<DesktopInput, InputReject> {
    let action = action.trim().to_ascii_lowercase();
    let modifiers: Vec<String> = modifiers
        .iter()
        .map(|raw| raw.trim().to_ascii_lowercase())
        .collect();
    if modifiers
        .iter()
        .any(|modifier| !matches!(modifier.as_str(), "ctrl" | "alt" | "shift" | "cmd" | "meta"))
    {
        return Err(InputReject::BadModifier);
    }
    match action.as_str() {
        "type" => {
            let text = text.unwrap_or_default().trim_end_matches(['\r', '\n']);
            if text.is_empty()
                || text.chars().count() > DESKTOP_MAX_TEXT_CHARS
                || text.chars().any(char::is_control)
            {
                return Err(InputReject::BadText);
            }
            Ok(DesktopInput::Type {
                text: text.to_owned(),
                delay_ms: None,
            })
        }
        "key" => {
            let key = key.ok_or(InputReject::BadKey)?;
            if !key_is_safe(key) {
                return Err(InputReject::BadKey);
            }
            Ok(DesktopInput::KeyPress {
                key: key.to_owned(),
                modifiers,
            })
        }
        "combo" => {
            let keys = keys.ok_or(InputReject::BadKey)?;
            if !key_is_safe(keys) || !keys.contains('+') {
                return Err(InputReject::BadKey);
            }
            Ok(DesktopInput::KeyCombo {
                keys: keys.to_owned(),
            })
        }
        _ => Err(InputReject::UnknownAction),
    }
}

/// 下行帧 JSON：`{type:"frame", png_b64, ts, width, height}`。
#[must_use]
pub fn frame_payload(frame: &DesktopFrame) -> serde_json::Value {
    serde_json::json!({
        "type": "frame",
        "png_b64": base64::engine::general_purpose::STANDARD.encode(&frame.png),
        "ts": frame.at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "width": frame.width,
        "height": frame.height,
    })
}

// ---------------------------------------------------------------- 纯规则

fn parse_time(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// control 是否已经空置超过 [`CONTROL_IDLE_TIMEOUT`]。
///
/// 只对**活跃的 control** 成立；时间解析不了时返回 `false`（不误杀）。
#[must_use]
pub fn control_is_idle(session: &DesktopSession, now: DateTime<Utc>) -> bool {
    if !session.role.is_exclusive() || !session.is_active() {
        return false;
    }
    let Some(last) = parse_time(&session.last_activity_at) else {
        return false;
    };
    now.signed_duration_since(last)
        .to_std()
        .is_ok_and(|elapsed| elapsed >= CONTROL_IDLE_TIMEOUT)
}

/// ticket 在 `now` 是否还有效（TTL 60 秒）。
#[must_use]
pub fn ticket_is_valid(session: &DesktopSession, now: DateTime<Utc>) -> bool {
    parse_time(&session.ticket_expires_at).is_some_and(|expires| now < expires)
}

/// 32 字节随机 ticket → (原文, SHA-256 十六进制)。原文只出现在创建响应里一次。
fn mint_ticket() -> Result<(String, String), ComputerError> {
    let mut bytes = [0_u8; TICKET_BYTES];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| ComputerError::StoreUnavailable("ticket 随机数生成失败".to_owned()))?;
    let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    Ok((ticket.clone(), ticket_hash(&ticket)))
}

fn ticket_hash(ticket: &str) -> String {
    let digest = Sha256::digest(ticket.as_bytes());
    digest
        .iter()
        .fold(String::with_capacity(digest.len() * 2), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        })
}

// ---------------------------------------------------------------- 服务

/// 桌面会话 / 截图的服务层。路由只调这里。
pub struct DesktopService<'a> {
    state: &'a AppState,
}

impl<'a> DesktopService<'a> {
    #[must_use]
    pub fn new(state: &'a AppState) -> Self {
        Self { state }
    }

    fn store(&self) -> &std::sync::Arc<dyn roostbot_store::DesktopSessionStore> {
        &self.state.stores.desktop
    }

    /// 桌面运行时；`None` → 501 `desktop_unavailable`（能力不存在，不是一次失败）。
    fn runtime(&self) -> Result<std::sync::Arc<dyn DesktopRuntime>, ComputerError> {
        self.state.desktop.clone().ok_or_else(|| {
            ComputerError::desktop_unavailable(
                "这个部署没有桌面运行时。Daytona 接管需要带 computeruse（X/VNC）的 snapshot；daytonaio/sandbox:0.9.0 没有桌面。",
            )
        })
    }

    /// 校验归属：不存在与不是本人都是 404（契约 §4）。
    async fn require(&self, user_id: &str, raw_id: &str) -> Result<ComputerRecord, ComputerError> {
        let computer_id: ComputerId = raw_id.parse().map_err(|_| ComputerError::NotFound)?;
        self.state
            .stores
            .computers
            .get(user_id, computer_id)
            .await?
            .ok_or(ComputerError::NotFound)
    }

    /// 桌面必须落在一台**在跑**且有 `provider_ref` 的机器上。
    fn handle(&self, computer: &ComputerRecord) -> Result<SandboxHandle, ComputerError> {
        if computer.kind == roostbot_store::ComputerKind::Ssh {
            // 自带机没有服务端桌面（用户自己连 SSH）。
            return Err(ComputerError::desktop_unavailable(
                "kind=ssh 是用户自己的机器，服务端没有它的桌面。",
            ));
        }
        if computer.status != ComputerStatus::Running {
            return Err(ComputerError::InvalidState {
                current: computer.status.as_str().to_owned(),
                action: "desktop",
            });
        }
        let provider_ref =
            computer
                .provider_ref
                .clone()
                .ok_or_else(|| ComputerError::InvalidState {
                    current: computer.status.as_str().to_owned(),
                    action: "desktop",
                })?;
        Ok(SandboxHandle::new(
            provider_ref,
            sandbox_kind(computer.kind),
        ))
    }

    /// 惰性结束空置的 control（任何桌面请求都会先扫一遍）。
    async fn expire_idle_controls(&self, computer_id: ComputerId) -> Result<(), ComputerError> {
        let now = Utc::now();
        let active = self.store().active(computer_id).await?;
        let at = now_rfc3339();
        for session in active
            .iter()
            .filter(|session| control_is_idle(session, now))
        {
            self.store()
                .end(computer_id, session.session_id, "idle_timeout", &at)
                .await?;
            tracing::info!(
                target: "roostbot::audit",
                audit = true,
                event = "desktop_control_released",
                computer_id = %computer_id,
                session_id = %session.session_id,
                reason = "idle_timeout",
                "桌面控制权因空置自动释放"
            );
        }
        Ok(())
    }

    /// 确保桌面进程已经起来（幂等；Daytona 先读状态再决定是否 POST start）。
    async fn ensure_started(
        &self,
        runtime: &std::sync::Arc<dyn DesktopRuntime>,
        handle: &SandboxHandle,
    ) -> Result<(), ComputerError> {
        runtime.start(handle).await.map_err(desktop_error)
    }

    /// 历史会话（最近 [`DESKTOP_HISTORY_LIMIT`] 条，含已结束）。
    pub async fn list_sessions(
        &self,
        user_id: &str,
        raw_id: &str,
    ) -> Result<Vec<DesktopSessionSummary>, ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        self.expire_idle_controls(computer.id).await?;
        let sessions = self
            .store()
            .recent(computer.id, DESKTOP_HISTORY_LIMIT)
            .await?;
        Ok(sessions.iter().map(DesktopSessionSummary::from).collect())
    }

    /// `POST .../desktop/session`：view 可多条，control 独占（占用中 → 409）。
    pub async fn request_session(
        &self,
        user_id: &str,
        raw_id: &str,
        role: DesktopRole,
    ) -> Result<DesktopSessionView, ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        let runtime = self.runtime()?;
        let handle = self.handle(&computer)?;
        self.ensure_started(&runtime, &handle).await?;
        self.expire_idle_controls(computer.id).await?;

        if role.is_exclusive() {
            let active = self.store().active(computer.id).await?;
            if active.iter().any(|session| session.role.is_exclusive()) {
                return Err(ComputerError::DesktopControlBusy);
            }
        }
        self.spawn_session(&computer, role).await
    }

    /// `POST .../desktop/takeover`：结束旧 control（`taken_over`）并拿一个新的 control。
    pub async fn takeover(
        &self,
        user_id: &str,
        raw_id: &str,
    ) -> Result<DesktopSessionView, ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        let runtime = self.runtime()?;
        let handle = self.handle(&computer)?;
        self.ensure_started(&runtime, &handle).await?;
        self.expire_idle_controls(computer.id).await?;
        // 先结束再插入：部分唯一索引不允许两条活跃 control 同时存在。
        self.store()
            .end_active_control(computer.id, "taken_over", &now_rfc3339())
            .await
            .map_err(store_error)?;
        self.spawn_session(&computer, DesktopRole::Control).await
    }

    /// `DELETE .../desktop/session/{sid}`：结束会话（幂等；不存在 → 404）。
    pub async fn release(
        &self,
        user_id: &str,
        raw_id: &str,
        raw_session_id: &str,
    ) -> Result<(), ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        let session_id: Uuid = raw_session_id
            .parse()
            .map_err(|_| ComputerError::NotFound)?;
        self.store()
            .end(computer.id, session_id, "released", &now_rfc3339())
            .await
            .map_err(store_error)?
            .ok_or(ComputerError::NotFound)?;
        tracing::info!(
            target: "roostbot::audit",
            audit = true,
            event = "desktop_control_released",
            computer_id = %computer.id,
            session_id = %session_id,
            reason = "released",
            "用户释放桌面控制权"
        );
        Ok(())
    }

    /// `POST .../desktop/screenshot`：PNG 字节，进程内 ≤2fps 缓存。
    pub async fn screenshot(&self, user_id: &str, raw_id: &str) -> Result<Vec<u8>, ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        self.screenshot_record(&computer).await
    }

    /// 已经拿到归属校验的截图（WS 采集循环每个 tick 复用同一台机器）。
    pub(crate) async fn screenshot_record(
        &self,
        computer: &ComputerRecord,
    ) -> Result<Vec<u8>, ComputerError> {
        let runtime = self.runtime()?;
        let handle = self.handle(computer)?;

        // 缓存命中：连 provider 都不问（2fps 限频就是在这里生效的）。
        // WS 帧流与 REST 截图共享这同一个缓存，所以两条通道不会把供应商打两倍。
        if let Some(bytes) = cached_frame(computer.id) {
            self.touch_activity(computer.id).await?;
            return Ok(bytes);
        }

        self.ensure_started(&runtime, &handle).await?;
        let bytes = runtime.screenshot(&handle).await.map_err(desktop_error)?;
        // 空帧不缓存、也不返回：前端会画出坏图。
        if bytes.is_empty() {
            return Err(ComputerError::ProviderUnavailable {
                computer_id: Some(computer.id.to_string()),
            });
        }
        cache_frame(computer.id, &bytes);
        self.expire_idle_controls(computer.id).await?;
        self.touch_activity(computer.id).await?;
        Ok(bytes)
    }

    /// WS 握手：ticket → 活跃会话（含归属 / TTL / 机器状态校验）。
    ///
    /// **不要求 `Authorization`**：浏览器的 WebSocket 不能带自定义头，ticket 就是
    /// 这条通道的凭据。ticket 只证明"这条会话是刚才 REST 发的"，机器归属与
    /// running 状态在这里再验一次（会话是快照，机器可能已经停了）。
    pub async fn authorize_socket(
        &self,
        raw_id: &str,
        ticket: &str,
    ) -> Result<DesktopSession, ComputerError> {
        let computer_id: ComputerId = raw_id.parse().map_err(|_| ComputerError::NotFound)?;
        let now = Utc::now();
        let hash = ticket_hash(ticket);
        let active = self.store().active(computer_id).await?;
        let session = active
            .into_iter()
            .find(|session| session.ticket_hash == hash && ticket_is_valid(session, now))
            .ok_or(ComputerError::DesktopTicketInvalid)?;

        // 会话里的 user_id 是会话创建时从机器行抄的；用 (user_id, computer_id)
        // 再读一次机器，能同时覆盖"机器被删 / 转移"。
        let computer = self
            .state
            .stores
            .computers
            .get(&session.user_id, computer_id)
            .await?
            .ok_or(ComputerError::DesktopTicketInvalid)?;
        let runtime = self.runtime()?;
        let handle = self.handle(&computer)?;
        self.ensure_started(&runtime, &handle).await?;
        self.expire_idle_controls(computer_id).await?;
        self.store()
            .touch(computer_id, Some(session.session_id), &now_rfc3339())
            .await
            .map_err(store_error)?;
        Ok(session)
    }

    /// 输入是否还属于一条**活跃的 control** 会话。
    ///
    /// WS 建连后会话可能被 REST 释放 / 被 takeover；每条输入都重新读一次
    /// 存储，不能只信握手时的快照。
    pub async fn control_session_active(
        &self,
        computer_id: ComputerId,
        session_id: Uuid,
    ) -> Result<bool, ComputerError> {
        let active = self.store().active(computer_id).await?;
        Ok(active
            .iter()
            .any(|session| session.session_id == session_id && session.role.is_exclusive()))
    }

    /// 结束一条会话（WS 断开清理；幂等）。
    pub async fn end_session(
        &self,
        computer_id: ComputerId,
        session_id: Uuid,
        reason: &str,
    ) -> Result<(), ComputerError> {
        self.store()
            .end(computer_id, session_id, reason, &now_rfc3339())
            .await
            .map(|_| ())
            .map_err(store_error)
    }

    /// 截图算活动：刷新该机器活跃 control 的空置计时。
    async fn touch_activity(&self, computer_id: ComputerId) -> Result<(), ComputerError> {
        self.store()
            .touch(computer_id, None, &now_rfc3339())
            .await
            .map_err(store_error)
    }

    /// 生成 ticket 并落一条会话。
    async fn spawn_session(
        &self,
        computer: &ComputerRecord,
        role: DesktopRole,
    ) -> Result<DesktopSessionView, ComputerError> {
        let (ticket, ticket_hash) = mint_ticket()?;
        // 同一个 `now` 派生 started_at 与 ticket 过期时间：分两次取时钟会让
        // "TTL 恰好 60 秒"在毫秒边界上抖动（测试与审计都靠这个等式）。
        let started = Utc::now();
        let started_at = started.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let ticket_expires_at = (started
            + chrono::Duration::from_std(TICKET_TTL).unwrap_or_default())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let session = self
            .store()
            .create(NewDesktopSession {
                session_id: Uuid::now_v7(),
                computer_id: computer.id,
                user_id: computer.user_id.clone(),
                role,
                started_at: started_at.clone(),
                last_activity_at: started_at,
                ticket_hash,
                ticket_expires_at,
            })
            .await
            .map_err(store_error)?;
        if session.role.is_exclusive() {
            tracing::info!(
                target: "roostbot::audit",
                audit = true,
                event = "desktop_control_acquired",
                computer_id = %computer.id,
                session_id = %session.session_id,
                user_id = %session.user_id,
                "用户取得桌面控制权"
            );
        }
        Ok(DesktopSessionView {
            session_id: session.session_id.to_string(),
            ticket,
            ws_url: desktop_ws_url(session.computer_id),
            transport: DESKTOP_TRANSPORT,
            role: session.role,
        })
    }
}

// ------------------------------------------------------------ WS 服务端

/// 采集任务交给主循环的一次更新。
#[derive(Debug)]
enum CaptureUpdate {
    Frame(DesktopFrame),
    Failed(String),
}

/// 一条已经通过握手的桌面连接：只处理输入，不拥有 socket 的生命周期。
struct DesktopSocketState {
    session: DesktopSession,
    runtime: Arc<dyn DesktopRuntime>,
    handle: SandboxHandle,
    limiter: InputLimiter,
    /// `mouse down` 记下的键；`up` 用它折叠成 click。
    pressed: Option<MouseButton>,
}

// `dyn DesktopRuntime` 不是 `Debug`（trait 没要求），手写一份跳过它：
// 调试时真正有用的是会话 / 机器 / 限流状态，而不是 provider 的内部字段。
impl std::fmt::Debug for DesktopSocketState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesktopSocketState")
            .field("session", &self.session)
            .field("handle", &self.handle)
            .field("limiter", &self.limiter)
            .field("pressed", &self.pressed)
            .finish_non_exhaustive()
    }
}

impl DesktopSocketState {
    fn new(
        session: DesktopSession,
        runtime: Arc<dyn DesktopRuntime>,
        handle: SandboxHandle,
    ) -> Self {
        Self {
            session,
            runtime,
            handle,
            limiter: InputLimiter::new(DESKTOP_INPUT_PER_SECOND),
            pressed: None,
        }
    }

    /// 处理一条文本消息；返回 `false` = 关闭连接（会话被释放 / 被接管）。
    async fn handle_text(
        &mut self,
        service: &DesktopService<'_>,
        socket: &mut WebSocket,
        text: &str,
    ) -> bool {
        let Ok(message) = serde_json::from_str::<ClientMessage>(text) else {
            send_error(socket, "desktop_bad_message", "不是合法的桌面消息").await;
            return true;
        };
        match message {
            ClientMessage::Ping => {
                send_json(
                    socket,
                    serde_json::json!({
                        "type": "pong",
                        "ts": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    }),
                )
                .await;
                true
            }
            ClientMessage::Pong => true,
            ClientMessage::Mouse {
                action,
                x,
                y,
                button,
                double,
            } => {
                // 视图连接永远不能注入事件；即使有人伪造了 ticket 也只看不摸。
                if !self.session.role.is_exclusive() {
                    send_error(socket, "desktop_read_only", "view 会话不能注入键鼠").await;
                    return true;
                }
                if self.rate_limited(socket).await {
                    return true;
                }
                if !self.session_still_control(service, socket).await {
                    return false;
                }
                let action = action.trim().to_ascii_lowercase();
                let validated = validated_mouse(&action, x, y, button.as_deref(), double);
                let mut input = match validated {
                    Ok(Some(input)) => input,
                    Ok(None) => {
                        // down：记录按下的键，等 up 折叠成 click。
                        let button = button
                            .as_deref()
                            .and_then(MouseButton::parse)
                            .unwrap_or(MouseButton::Left);
                        self.pressed = Some(button);
                        return true;
                    }
                    Err(reason) => {
                        send_error(socket, "desktop_bad_input", reason.reason()).await;
                        return true;
                    }
                };
                if action == "up" {
                    // `up` 可能来自一次按下（用它按下的键），也可能是独立事件。
                    if let Some(pressed) = self.pressed.take()
                        && let DesktopInput::MouseClick { button, .. } = &mut input
                    {
                        *button = pressed;
                    }
                }
                self.inject(service, socket, input).await;
                true
            }
            ClientMessage::Keyboard {
                action,
                text,
                key,
                keys,
                modifiers,
            } => {
                if !self.session.role.is_exclusive() {
                    send_error(socket, "desktop_read_only", "view 会话不能注入键鼠").await;
                    return true;
                }
                if self.rate_limited(socket).await {
                    return true;
                }
                if !self.session_still_control(service, socket).await {
                    return false;
                }
                match validated_keyboard(
                    &action,
                    text.as_deref(),
                    key.as_deref(),
                    keys.as_deref(),
                    &modifiers,
                ) {
                    Ok(input) => self.inject(service, socket, input).await,
                    Err(reason) => {
                        send_error(socket, "desktop_bad_input", reason.reason()).await;
                    }
                }
                true
            }
        }
    }

    async fn rate_limited(&mut self, socket: &mut WebSocket) -> bool {
        if self.limiter.allow() {
            return false;
        }
        send_error(
            socket,
            "desktop_input_rate_limited",
            "键鼠输入超过 30 条/秒",
        )
        .await;
        true
    }

    async fn session_still_control(
        &self,
        service: &DesktopService<'_>,
        socket: &mut WebSocket,
    ) -> bool {
        match service
            .control_session_active(self.session.computer_id, self.session.session_id)
            .await
        {
            Ok(true) => true,
            Ok(false) => {
                send_error(socket, "desktop_session_ended", "会话已释放或被接管").await;
                false
            }
            Err(err) => {
                send_error(socket, "desktop_store_unavailable", &err.to_string()).await;
                // 存储抖动不打断画面；下一条输入再判。
                true
            }
        }
    }

    async fn inject(
        &self,
        service: &DesktopService<'_>,
        socket: &mut WebSocket,
        input: DesktopInput,
    ) {
        match self.runtime.input(&self.handle, &input).await {
            Ok(()) => {
                let _ = service.touch_activity(self.session.computer_id).await;
            }
            Err(err) => {
                send_error(socket, "desktop_input_failed", &err.to_string()).await;
            }
        }
    }
}

async fn send_json(socket: &mut WebSocket, value: serde_json::Value) -> bool {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .is_ok()
}

async fn send_error(socket: &mut WebSocket, code: &str, message: &str) {
    let _ = send_json(
        socket,
        serde_json::json!({ "type": "error", "code": code, "message": message }),
    )
    .await;
}

impl DesktopService<'_> {
    /// WS 连接生命周期：握手后的首帧、2fps 采集、心跳、输入与断开清理。
    pub async fn serve_socket(&self, session: DesktopSession, mut socket: WebSocket) {
        if let Err(err) = self.run_socket(&session, &mut socket).await {
            tracing::debug!(
                computer_id = %session.computer_id,
                session_id = %session.session_id,
                error = %err,
                "桌面 WS 结束"
            );
        }
        // 断开即释放：control 的 WS 一断，agent 的写操作立刻恢复；view 的
        // 历史行也不会永远停在"活跃"。重复释放 / 已被接管都是幂等的。
        if let Err(err) = self
            .end_session(session.computer_id, session.session_id, "disconnected")
            .await
        {
            tracing::warn!(
                computer_id = %session.computer_id,
                session_id = %session.session_id,
                error = %err,
                "桌面 WS 断开清理失败"
            );
        }
        tracing::info!(
            target: "roostbot::audit",
            audit = true,
            event = "desktop_control_released",
            computer_id = %session.computer_id,
            session_id = %session.session_id,
            reason = "disconnected",
            "桌面 WS 断开，会话结束"
        );
    }

    async fn run_socket(
        &self,
        session: &DesktopSession,
        socket: &mut WebSocket,
    ) -> Result<(), ComputerError> {
        let computer = self
            .state
            .stores
            .computers
            .get(&session.user_id, session.computer_id)
            .await?
            .ok_or(ComputerError::DesktopTicketInvalid)?;
        let runtime = self.runtime()?;
        let handle = self.handle(&computer)?;
        self.ensure_started(&runtime, &handle).await?;

        let ready = serde_json::json!({
            "type": "ready",
            "session_id": session.session_id.to_string(),
            "role": session.role,
            "transport": DESKTOP_TRANSPORT,
            "fps": DESKTOP_FPS,
        });
        if !send_json(socket, ready).await {
            return Ok(());
        }

        // 采集与发送解耦：采集任务只覆盖 LatestValue，主循环取最新一帧。
        // 慢连接上旧帧被覆盖，不会在 2fps 之外排队。
        let frames: Arc<LatestValue<CaptureUpdate>> = Arc::new(LatestValue::default());
        let (signal, mut changed) = tokio::sync::watch::channel(0_u64);
        let capture = {
            let frames = Arc::clone(&frames);
            let state = self.state.clone();
            let computer = computer.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(SCREENSHOT_MIN_INTERVAL);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticker.tick().await;
                    let service = DesktopService::new(&state);
                    let outcome = service.screenshot_record(&computer).await;
                    let bytes = match outcome {
                        Ok(bytes) => bytes,
                        Err(err) => {
                            frames.offer(CaptureUpdate::Failed(err.to_string()));
                            let _ = signal.send(1);
                            break;
                        }
                    };
                    let Some((width, height)) = png_dimensions(&bytes) else {
                        frames.offer(CaptureUpdate::Failed(
                            "provider 返回的不是合法 PNG".to_owned(),
                        ));
                        let _ = signal.send(1);
                        break;
                    };
                    frames.offer(CaptureUpdate::Frame(DesktopFrame {
                        png: bytes,
                        width,
                        height,
                        at: Utc::now(),
                    }));
                    signal.send_modify(|version| *version = version.wrapping_add(1));
                }
            })
        };

        let mut input_state =
            DesktopSocketState::new(session.clone(), Arc::clone(&runtime), handle.clone());
        let mut heartbeat = tokio::time::interval(DESKTOP_HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // interval 的第一次 tick 是立即的；先吃掉，第一次 ping 在 15 秒后。
        heartbeat.tick().await;
        let mut last_client = Instant::now();
        let mut close_code: u16 = 1000;

        loop {
            tokio::select! {
                update = changed.changed() => {
                    if update.is_err() {
                        break;
                    }
                    match frames.take() {
                        Some(CaptureUpdate::Frame(frame)) => {
                            if !send_json(socket, frame_payload(&frame)).await {
                                break;
                            }
                        }
                        Some(CaptureUpdate::Failed(message)) => {
                            send_error(socket, "desktop_capture_failed", &message).await;
                            close_code = 1011;
                            break;
                        }
                        None => {}
                    }
                }
                message = socket.recv() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            last_client = Instant::now();
                            if !input_state
                                .handle_text(self, socket, text.as_str())
                                .await
                            {
                                close_code = 1008;
                                break;
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(Message::Ping(payload))) => {
                            if socket.send(Message::Pong(payload)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) => last_client = Instant::now(),
                        Some(Ok(Message::Binary(_))) => {
                            send_error(socket, "desktop_bad_message", "只接受 JSON 文本帧").await;
                        }
                        Some(Err(_)) => break,
                    }
                }
                _ = heartbeat.tick() => {
                    if last_client.elapsed() >= DESKTOP_HEARTBEAT * 3 {
                        break;
                    }
                    // control 的心跳续期空置计时：页面开着就是"人还在"。
                    if session.role.is_exclusive() {
                        let _ = self
                            .store()
                            .touch(
                                session.computer_id,
                                Some(session.session_id),
                                &now_rfc3339(),
                            )
                            .await;
                    }
                    let ping = serde_json::json!({
                        "type": "ping",
                        "ts": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    });
                    if !send_json(socket, ping).await {
                        break;
                    }
                }
            }
        }

        capture.abort();
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code: close_code,
                reason: "desktop session closed".into(),
            })))
            .await;
        Ok(())
    }
}

// ------------------------------------------------------------ agent gate

/// 把"用户是否正握着这台电脑的桌面"暴露给 agent 工具层。
///
/// 语义与浏览器租约一致但**不共享状态**：桌面的 control 在 `desktop_sessions`
/// 表里，任何活跃 control 都是人开的（agent 没有桌面会话）。agent 的
/// `run_command` / `execute_code` 在装配时套一层 [`DesktopAgentGate`]：
/// 人持有时返回稳定 code [`DESKTOP_CONTROLLED_BY_HUMAN`]，释放 / 空置过期后
/// 自动恢复。
#[derive(Clone, Debug)]
pub struct DesktopAgentGate {
    store: Arc<dyn roostbot_store::DesktopSessionStore>,
    computer_id: Option<ComputerId>,
}

impl DesktopAgentGate {
    /// 从线程工作区解析出电脑。工作区没有绑定电脑（本地 / 测试）→ 恒放行。
    pub async fn for_workspace(state: &AppState, workspace_id: Option<WorkspaceId>) -> Self {
        let computer_id = match workspace_id {
            Some(workspace_id) => state
                .stores
                .workspace
                .get(workspace_id)
                .await
                .ok()
                .flatten()
                .and_then(|workspace| workspace.computer_id),
            None => None,
        };
        Self {
            store: state.stores.desktop.clone(),
            computer_id,
        }
    }

    /// 当前是否被人持有。惰性结束空置超过 10 分钟的 control（与 REST 同一规则）。
    pub async fn held_by_human(&self) -> Result<bool, roostbot_store::StoreError> {
        self.held_by_human_at(Utc::now()).await
    }

    /// 时间注入版（测试不 sleep）。
    pub async fn held_by_human_at(
        &self,
        now: DateTime<Utc>,
    ) -> Result<bool, roostbot_store::StoreError> {
        let Some(computer_id) = self.computer_id else {
            return Ok(false);
        };
        let active = self.store.active(computer_id).await?;
        let at = now_rfc3339();
        for session in active
            .iter()
            .filter(|session| control_is_idle(session, now))
        {
            self.store
                .end(computer_id, session.session_id, "idle_timeout", &at)
                .await?;
        }
        Ok(active
            .iter()
            .any(|session| session.role.is_exclusive() && !control_is_idle(session, now)))
    }

    /// 给写工具套一层门禁；没有绑定电脑时原样返回（不改变本地部署行为）。
    #[must_use]
    pub fn wrap(&self, tool: Arc<dyn Tool>) -> Arc<dyn Tool> {
        if self.computer_id.is_none() {
            return tool;
        }
        Arc::new(HumanControlGuard {
            inner: tool,
            gate: self.clone(),
        })
    }
}

#[derive(Debug)]
struct HumanControlGuard {
    inner: Arc<dyn Tool>,
    gate: DesktopAgentGate,
}

#[async_trait]
impl Tool for HumanControlGuard {
    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }

    fn supports_parallel(&self) -> bool {
        self.inner.supports_parallel()
    }

    fn requires_approval(&self) -> bool {
        self.inner.requires_approval()
    }

    fn action_kind(&self) -> roostbot_core::ActionKind {
        self.inner.action_kind()
    }

    async fn call(&self, ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        match self.gate.held_by_human().await {
            Ok(true) => {
                let spec = self.inner.spec();
                tracing::warn!(
                    target: "roostbot::audit",
                    audit = true,
                    event = "desktop_agent_blocked",
                    tool = %spec.name,
                    thread_id = %ctx.thread_id,
                    computer_id = ?self.gate.computer_id,
                    "用户持有桌面控制权，agent 写操作被拒"
                );
                Err(ToolError::coded(
                    DESKTOP_CONTROLLED_BY_HUMAN,
                    "用户正在控制这台电脑的桌面；agent 的写操作被拒绝。                     等用户释放控制权（或 control 空置 10 分钟自动过期）后再试。",
                ))
            }
            Ok(false) => self.inner.call(ctx, args).await,
            Err(err) => {
                // 协调门禁不是安全边界：存储抖动不该让所有 agent 命令失败。
                tracing::warn!(
                    target: "roostbot::audit",
                    audit = true,
                    event = "desktop_gate_unavailable",
                    thread_id = %ctx.thread_id,
                    error = %err,
                    "桌面控制状态读取失败，本次放行"
                );
                self.inner.call(ctx, args).await
            }
        }
    }
}

fn sandbox_kind(kind: roostbot_store::ComputerKind) -> roostbot_ports::SandboxProviderKind {
    match kind {
        roostbot_store::ComputerKind::Docker => roostbot_ports::SandboxProviderKind::Docker,
        roostbot_store::ComputerKind::Daytona => roostbot_ports::SandboxProviderKind::Daytona,
        roostbot_store::ComputerKind::E2b => roostbot_ports::SandboxProviderKind::E2b,
        roostbot_store::ComputerKind::Ssh => roostbot_ports::SandboxProviderKind::Ssh,
    }
}

/// `DesktopError` → API 错误。能力不存在是 501，其余按供应商不可用（503）报。
fn desktop_error(err: DesktopError) -> ComputerError {
    match err {
        DesktopError::Unavailable(reason) => ComputerError::desktop_unavailable(reason),
        DesktopError::Gone(message) => {
            tracing::warn!(error = %message, "桌面会话的沙箱已不存在");
            ComputerError::ProviderUnavailable { computer_id: None }
        }
        DesktopError::Failed(message) => {
            tracing::warn!(error = %message, "桌面操作失败");
            ComputerError::ProviderUnavailable { computer_id: None }
        }
    }
}

/// 存储错误 → API 错误。control 唯一索引冲突翻译成 409 `desktop_control_busy`。
fn store_error(err: StoreError) -> ComputerError {
    match err {
        StoreError::Conflict(message) if message.contains("desktop_control_busy") => {
            ComputerError::DesktopControlBusy
        }
        other => ComputerError::from(other),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! 路由测试与仲裁测试共用的夹具：假桌面（记录调用次数）+ 一台在跑的机器。

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use roostbot_core::{ComputerId, Env, Settings};
    use roostbot_ports::SandboxHandle;
    use roostbot_ports::desktop::{DesktopError, DesktopRuntime, DesktopStatus};
    use roostbot_store::{
        ComputerKind, ComputerStatus, ComputerStore, MemoryComputerStore, NewComputer, ResourceTier,
    };
    use serde_json::json;
    use uuid::Uuid;

    use crate::state::AppState;

    /// 不碰数据库、不碰网络的最小配置。
    pub fn test_settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-desktop-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    /// 内存电脑存储 + 内存会话存储 + 指定桌面运行时，并种一台 running 的 Daytona 机器。
    pub async fn fixture(desktop: Option<Arc<dyn DesktopRuntime>>) -> (AppState, ComputerId) {
        let computers: Arc<dyn ComputerStore> = Arc::new(MemoryComputerStore::new());
        let mut builder = AppState::builder(test_settings(), None).with_computer_store(computers);
        builder = match desktop {
            Some(runtime) => builder.with_desktop_runtime(runtime),
            None => builder.without_desktop_runtime(),
        };
        let state = builder.build();
        let computer_id = seed_running_computer(&state, "user-alice").await;
        (state, computer_id)
    }

    /// 直接落一行 `running` + 有 `provider_ref` 的机器（跳过状态机）。
    pub async fn seed_running_computer(state: &AppState, owner: &str) -> ComputerId {
        let mut computer = state
            .stores
            .computers
            .create(NewComputer {
                id: ComputerId::now(),
                user_id: owner.to_owned(),
                kind: ComputerKind::Daytona,
                name: format!("pc-{}", Uuid::now_v7()),
                description: None,
                resource_tier: ResourceTier::Standard,
                is_always_on: false,
                os_platform: None,
                os_image: None,
                region: None,
                root_dir: "/home/agent".to_owned(),
                provider_config: json!({}),
            })
            .await
            .expect("建机器");
        computer.status = ComputerStatus::Running;
        computer.provider_ref = Some(format!("sb-{}", Uuid::now_v7()));
        state
            .stores
            .computers
            .update(&computer)
            .await
            .expect("机器在跑");
        computer.id
    }

    /// 一张 1x1 PNG。
    pub const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00,
    ];

    #[derive(Debug, Default)]
    pub struct FakeDesktopRuntime {
        pub start_calls: AtomicUsize,
        pub status_calls: AtomicUsize,
        pub screenshot_calls: AtomicUsize,
        pub input_calls: AtomicUsize,
        /// 按到达顺序记录输入（断言 gate 之后的注入形状）。
        pub inputs: std::sync::Mutex<Vec<roostbot_ports::desktop::DesktopInput>>,
        /// 置 true 时所有方法都回 Unavailable（模拟 docker / local）。
        pub unavailable: bool,
    }

    impl FakeDesktopRuntime {
        pub fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        pub fn unavailable() -> Arc<Self> {
            Arc::new(Self {
                unavailable: true,
                ..Self::default()
            })
        }

        pub fn screenshot_calls(&self) -> usize {
            self.screenshot_calls.load(Ordering::SeqCst)
        }

        pub fn start_calls(&self) -> usize {
            self.start_calls.load(Ordering::SeqCst)
        }

        pub fn input_calls(&self) -> usize {
            self.input_calls.load(Ordering::SeqCst)
        }

        pub fn inputs(&self) -> Vec<roostbot_ports::desktop::DesktopInput> {
            self.inputs.lock().expect("输入记录锁未被毒化").clone()
        }
    }

    fn unavailable_error() -> DesktopError {
        DesktopError::Unavailable("fake: 没有桌面".to_owned())
    }

    #[async_trait]
    impl DesktopRuntime for FakeDesktopRuntime {
        async fn start(&self, _handle: &SandboxHandle) -> Result<(), DesktopError> {
            self.start_calls.fetch_add(1, Ordering::SeqCst);
            if self.unavailable {
                return Err(unavailable_error());
            }
            Ok(())
        }

        async fn status(&self, _handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError> {
            self.status_calls.fetch_add(1, Ordering::SeqCst);
            if self.unavailable {
                return Err(unavailable_error());
            }
            Ok(DesktopStatus::active())
        }

        async fn screenshot(&self, _handle: &SandboxHandle) -> Result<Vec<u8>, DesktopError> {
            self.screenshot_calls.fetch_add(1, Ordering::SeqCst);
            if self.unavailable {
                return Err(unavailable_error());
            }
            Ok(TINY_PNG.to_vec())
        }

        async fn input(
            &self,
            _handle: &SandboxHandle,
            input: &roostbot_ports::desktop::DesktopInput,
        ) -> Result<(), DesktopError> {
            self.input_calls.fetch_add(1, Ordering::SeqCst);
            if self.unavailable {
                return Err(unavailable_error());
            }
            self.inputs
                .lock()
                .expect("输入记录锁未被毒化")
                .push(input.clone());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::test_support::{FakeDesktopRuntime, fixture, seed_running_computer};

    /// 1) view 可多条；control 独占（第二条 409）。
    #[tokio::test]
    async fn views_stack_and_a_second_control_is_rejected() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let service = DesktopService::new(&state);
        let id = computer_id.to_string();

        service
            .request_session("user-alice", &id, DesktopRole::View)
            .await
            .expect("view 1");
        service
            .request_session("user-alice", &id, DesktopRole::View)
            .await
            .expect("view 2");

        let control = service
            .request_session("user-alice", &id, DesktopRole::Control)
            .await
            .expect("control");
        assert_eq!(control.role, DesktopRole::Control);
        assert_eq!(control.transport, "screenshot");
        assert_eq!(
            control.ws_url,
            format!("/ws/v1/computers/{computer_id}/desktop"),
            "ws_url 必须是相对路径；前端自己换 ws/wss"
        );

        let err = service
            .request_session("user-alice", &id, DesktopRole::Control)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ComputerError::DesktopControlBusy),
            "第二条 control 必须 409: {err:?}"
        );

        let history = service.list_sessions("user-alice", &id).await.unwrap();
        assert_eq!(history.len(), 3, "两条 view + 一条 control");
        assert_eq!(history.iter().filter(|s| s.ended_at.is_none()).count(), 3);
    }

    /// 2) takeover：旧 control 结束（taken_over），新的接管。
    #[tokio::test]
    async fn takeover_ends_the_previous_control() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let service = DesktopService::new(&state);
        let id = computer_id.to_string();
        let old = service
            .request_session("user-alice", &id, DesktopRole::Control)
            .await
            .unwrap();

        let new = service.takeover("user-alice", &id).await.unwrap();
        assert_ne!(old.session_id, new.session_id);

        let history = service.list_sessions("user-alice", &id).await.unwrap();
        let old_view = history
            .iter()
            .find(|session| session.session_id == old.session_id)
            .expect("旧会话还在历史里");
        assert!(old_view.ended_at.is_some(), "旧 control 必须被结束");
        assert_eq!(old_view.end_reason.as_deref(), Some("taken_over"));
        let active: Vec<&DesktopSessionSummary> = history
            .iter()
            .filter(|session| session.ended_at.is_none())
            .collect();
        assert_eq!(active.len(), 1, "同时只能有一条活跃 control");
        assert_eq!(active[0].session_id, new.session_id);
    }

    /// 3) 释放：结束原因 released；重复释放幂等；别人的 session 404。
    #[tokio::test]
    async fn release_ends_the_session_and_unknown_ids_are_404() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let service = DesktopService::new(&state);
        let id = computer_id.to_string();
        let session = service
            .request_session("user-alice", &id, DesktopRole::View)
            .await
            .unwrap();

        service
            .release("user-alice", &id, &session.session_id)
            .await
            .unwrap();
        // 重复释放：行还在（幂等），不会 404。
        service
            .release("user-alice", &id, &session.session_id)
            .await
            .unwrap();
        let history = service.list_sessions("user-alice", &id).await.unwrap();
        assert_eq!(history[0].end_reason.as_deref(), Some("released"));

        assert!(matches!(
            service
                .release("user-alice", &id, &Uuid::now_v7().to_string())
                .await,
            Err(ComputerError::NotFound)
        ));
        assert!(matches!(
            service.release("user-alice", &id, "not-a-uuid").await,
            Err(ComputerError::NotFound)
        ));
    }

    /// 4) 空置 10 分钟：旧 control 惰性结束，新 control 能拿到。
    #[tokio::test]
    async fn an_idle_control_is_expired_before_a_new_control() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let service = DesktopService::new(&state);
        let id = computer_id.to_string();

        // 直接落一条 11 分钟前活动的 control（模拟前端一直没动）。
        let activity_at = (Utc::now() - chrono::Duration::minutes(11))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let stale_session = state
            .stores
            .desktop
            .create(NewDesktopSession {
                session_id: Uuid::now_v7(),
                computer_id,
                user_id: "user-alice".to_owned(),
                role: DesktopRole::Control,
                started_at: activity_at.clone(),
                last_activity_at: activity_at,
                ticket_hash: "stale".to_owned(),
                ticket_expires_at: now_rfc3339(),
            })
            .await
            .unwrap();

        // 新 control 请求：先惰性结束旧 control，再成功。
        let new = service
            .request_session("user-alice", &id, DesktopRole::Control)
            .await
            .expect("空置的 control 不该挡住新会话");
        let history = service.list_sessions("user-alice", &id).await.unwrap();
        let ended = history
            .iter()
            .find(|session| session.session_id == stale_session.session_id.to_string())
            .unwrap();
        assert_eq!(ended.end_reason.as_deref(), Some("idle_timeout"));
        assert!(ended.ended_at.is_some());
        let active = history
            .iter()
            .filter(|session| session.ended_at.is_none())
            .count();
        assert_eq!(active, 1);
        assert_eq!(
            history
                .iter()
                .find(|session| session.ended_at.is_none())
                .unwrap()
                .session_id,
            new.session_id
        );
    }

    /// 5) ticket：32 字节随机、TTL 60 秒、库里只有哈希。
    #[tokio::test]
    async fn tickets_are_32_random_bytes_with_a_60s_ttl_and_only_the_hash_is_stored() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let service = DesktopService::new(&state);
        let id = computer_id.to_string();
        let view = service
            .request_session("user-alice", &id, DesktopRole::View)
            .await
            .unwrap();

        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&view.ticket)
            .expect("ticket 是 base64url");
        assert_eq!(raw.len(), TICKET_BYTES);

        let session = state
            .stores
            .desktop
            .recent(computer_id, 1)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(session.ticket_hash, ticket_hash(&view.ticket));
        assert_ne!(session.ticket_hash, view.ticket, "库里不能有 ticket 原文");
        assert_eq!(session.ticket_hash.len(), 64, "SHA-256 十六进制");

        let started = parse_time(&session.started_at).unwrap();
        let expires = parse_time(&session.ticket_expires_at).unwrap();
        assert_eq!(expires - started, chrono::Duration::seconds(60));

        assert!(ticket_is_valid(
            &session,
            started + chrono::Duration::seconds(59)
        ));
        assert!(!ticket_is_valid(
            &session,
            started + chrono::Duration::seconds(61)
        ));
        assert!(session.is_active());
    }

    /// 6) 别人的机器：一律 404（不泄露存在性）。
    #[tokio::test]
    async fn another_users_computer_is_404() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let service = DesktopService::new(&state);
        let id = computer_id.to_string();

        assert!(matches!(
            service.list_sessions("bob", &id).await,
            Err(ComputerError::NotFound)
        ));
        assert!(matches!(
            service.request_session("bob", &id, DesktopRole::View).await,
            Err(ComputerError::NotFound)
        ));
        assert!(matches!(
            service.takeover("bob", &id).await,
            Err(ComputerError::NotFound)
        ));
        assert!(matches!(
            service.screenshot("bob", &id).await,
            Err(ComputerError::NotFound)
        ));
        assert!(matches!(
            service
                .release("bob", &id, &Uuid::now_v7().to_string())
                .await,
            Err(ComputerError::NotFound)
        ));
    }

    /// 7) 没有桌面运行时：501（不建伪会话）。
    #[tokio::test]
    async fn no_desktop_runtime_is_a_501() {
        let (state, computer_id) = fixture(None).await;
        let service = DesktopService::new(&state);
        let id = computer_id.to_string();
        assert!(matches!(
            service
                .request_session("user-alice", &id, DesktopRole::View)
                .await,
            Err(ComputerError::DesktopUnavailable { .. })
        ));
        assert!(matches!(
            service.screenshot("user-alice", &id).await,
            Err(ComputerError::DesktopUnavailable { .. })
        ));
        // 历史是纯存储：没有桌面运行时也能看（用于前端展示"曾经连过"）。
        assert!(
            service
                .list_sessions("user-alice", &id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// docker / local 这类"有注册表但能力不可用"也回 501。
    #[tokio::test]
    async fn an_unavailable_runtime_maps_to_501() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::unavailable())).await;
        let service = DesktopService::new(&state);
        let id = computer_id.to_string();
        assert!(matches!(
            service
                .request_session("user-alice", &id, DesktopRole::View)
                .await,
            Err(ComputerError::DesktopUnavailable { .. })
        ));
    }

    /// 8) 截图 ≤2fps：500ms 内第二次直接吃缓存，不再打 provider。
    #[tokio::test]
    async fn screenshots_are_cached_at_two_fps() {
        let runtime = FakeDesktopRuntime::new();
        let (state, computer_id) = fixture(Some(runtime.clone())).await;
        let service = DesktopService::new(&state);
        let id = computer_id.to_string();

        let first = service.screenshot("user-alice", &id).await.unwrap();
        let second = service.screenshot("user-alice", &id).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(
            runtime.screenshot_calls(),
            1,
            "500ms 内的第二次截图必须命中缓存"
        );
        assert_eq!(runtime.start_calls(), 1, "缓存命中时不该再 ensure_started");

        // 另一台机器的缓存互不影响。
        let other = seed_running_computer(&state, "user-alice").await;
        service
            .screenshot("user-alice", &other.to_string())
            .await
            .unwrap();
        assert_eq!(runtime.screenshot_calls(), 2);
    }

    /// 缓存新鲜度是纯函数：边界 500ms。
    #[test]
    fn frame_freshness_boundary_is_500ms() {
        let now = Instant::now();
        assert!(frame_is_fresh(now, now));
        assert!(frame_is_fresh(now, now + Duration::from_millis(499)));
        assert!(!frame_is_fresh(now, now + Duration::from_millis(500)));
    }

    /// 9) 机器不在 running → 409 invalid_state（不是 501）。
    #[tokio::test]
    async fn a_stopped_computer_is_a_conflict() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let mut computer = state
            .stores
            .computers
            .get("user-alice", computer_id)
            .await
            .unwrap()
            .unwrap();
        computer.status = ComputerStatus::Stopped;
        state.stores.computers.update(&computer).await.unwrap();

        let err = DesktopService::new(&state)
            .request_session("user-alice", &computer_id.to_string(), DesktopRole::View)
            .await
            .unwrap_err();
        assert!(matches!(err, ComputerError::InvalidState { .. }), "{err:?}");
    }

    /// control 空置判定只对活跃 control 生效。
    #[test]
    fn idle_rule_ignores_views_and_finished_sessions() {
        let base = DesktopSession {
            session_id: Uuid::now_v7(),
            computer_id: ComputerId::now(),
            user_id: "user-alice".to_owned(),
            role: DesktopRole::Control,
            started_at: "2026-01-01T00:00:00.000Z".to_owned(),
            last_activity_at: "2026-01-01T00:00:00.000Z".to_owned(),
            ended_at: None,
            end_reason: None,
            ticket_hash: "hash".to_owned(),
            ticket_expires_at: "2026-01-01T00:01:00.000Z".to_owned(),
        };
        let now = parse_time("2026-01-01T00:11:00.000Z").unwrap();
        assert!(control_is_idle(&base, now));

        let mut view = base.clone();
        view.role = DesktopRole::View;
        assert!(!control_is_idle(&view, now));

        let mut ended = base.clone();
        ended.ended_at = Some("2026-01-01T00:05:00.000Z".to_owned());
        assert!(!control_is_idle(&ended, now));

        let mut fresh = base;
        fresh.last_activity_at = "2026-01-01T00:09:00.000Z".to_owned();
        assert!(!control_is_idle(&fresh, now));
    }

    // ---------------------------------------------------------- WS 协议

    #[test]
    fn ticket_header_requires_the_protocol_and_exactly_one_ticket() {
        let ticket = "A".repeat(43);
        assert_eq!(
            ticket_from_protocol_header(Some(&format!("dsalpha.desktop, {ticket}"))).as_deref(),
            Some(ticket.as_str())
        );
        // 顺序不敏感，但协议名必须在。
        assert_eq!(
            ticket_from_protocol_header(Some(&format!("{ticket}, dsalphA.desktop"))),
            None,
            "协议名拼错必须拒绝"
        );
        assert_eq!(ticket_from_protocol_header(Some(&ticket)), None);
        assert_eq!(ticket_from_protocol_header(Some("dsalpha.desktop")), None);
        assert_eq!(
            ticket_from_protocol_header(Some(&format!("{ticket}, {}", "B".repeat(43)))),
            None,
            "两个 ticket 不猜"
        );
        assert_eq!(ticket_from_protocol_header(None), None);
        assert!(!is_ticket_shaped("short"));
        assert!(is_ticket_shaped(&ticket));
    }

    #[test]
    fn png_dimensions_reads_ihdr_and_rejects_garbage() {
        assert_eq!(png_dimensions(test_support::TINY_PNG), Some((1, 1)));
        assert_eq!(png_dimensions(b"not a png"), None);
        assert_eq!(png_dimensions(&test_support::TINY_PNG[..20]), None);
    }

    #[test]
    fn latest_value_keeps_only_the_newest_frame() {
        let slot = LatestValue::default();
        assert!(slot.take().is_none());
        slot.offer(1_u32);
        slot.offer(2_u32);
        slot.offer(3_u32);
        assert_eq!(slot.take(), Some(3), "慢连接只发最新帧");
        assert_eq!(slot.take(), None, "取走即空");
    }

    #[test]
    fn input_limiter_is_a_fixed_one_second_window() {
        let mut limiter = InputLimiter::new(3);
        // 基准取限流器自己的窗口起点：`new` 内部的 `Instant::now()` 与测试里
        // 另一次采样差几纳秒，用外部时间会让"1 秒后翻篇"变成偶发失败。
        let start = limiter.window;
        assert!(limiter.allow_at(start));
        assert!(limiter.allow_at(start + Duration::from_millis(100)));
        assert!(limiter.allow_at(start + Duration::from_millis(200)));
        assert!(
            !limiter.allow_at(start + Duration::from_millis(900)),
            "1 秒内第四条拒绝"
        );
        assert!(limiter.allow_at(start + Duration::from_secs(1)), "窗口翻篇");
    }

    #[test]
    fn mouse_validation_collapses_down_up_and_rejects_out_of_range() {
        // down 只记录，返回 None。
        assert_eq!(validated_mouse("down", 10, 20, None, false).unwrap(), None);
        // up 折叠成一次 click。
        assert_eq!(
            validated_mouse("up", 10, 20, Some("right"), false).unwrap(),
            Some(DesktopInput::MouseClick {
                x: 10,
                y: 20,
                button: MouseButton::Right,
                double: false,
            })
        );
        assert!(matches!(
            validated_mouse("move", DESKTOP_MAX_COORD + 1, 0, None, false),
            Err(InputReject::CoordinateOutOfRange)
        ));
        assert!(matches!(
            validated_mouse("click", 1, 1, Some("back"), false),
            Err(InputReject::BadButton)
        ));
        assert!(matches!(
            validated_mouse("wiggle", 1, 1, None, false),
            Err(InputReject::UnknownAction)
        ));
    }

    #[test]
    fn keyboard_validation_checks_text_keys_and_modifiers() {
        assert_eq!(
            validated_keyboard("type", Some("hello"), None, None, &[]).unwrap(),
            DesktopInput::Type {
                text: "hello".to_owned(),
                delay_ms: None,
            }
        );
        assert!(matches!(
            validated_keyboard("type", Some("\u{0007}"), None, None, &[]),
            Err(InputReject::BadText)
        ));
        assert_eq!(
            validated_keyboard("key", None, Some("Enter"), None, &[]).unwrap(),
            DesktopInput::KeyPress {
                key: "Enter".to_owned(),
                modifiers: vec![],
            }
        );
        assert_eq!(
            validated_keyboard("combo", None, None, Some("ctrl+c"), &[]).unwrap(),
            DesktopInput::KeyCombo {
                keys: "ctrl+c".to_owned(),
            }
        );
        assert!(matches!(
            validated_keyboard("combo", None, None, Some("c"), &[]),
            Err(InputReject::BadKey)
        ));
        assert!(matches!(
            validated_keyboard("key", None, Some("a"), None, &["hyper".to_owned()]),
            Err(InputReject::BadModifier)
        ));
    }

    /// 握手：有效 ticket 换到会话；未知 / 过期 / 错误机器一律 401（失败关闭）。
    #[tokio::test]
    async fn socket_tickets_redeem_and_expire() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let service = DesktopService::new(&state);
        let id = computer_id.to_string();
        let view = service
            .request_session("user-alice", &id, DesktopRole::View)
            .await
            .unwrap();

        let session = service
            .authorize_socket(&id, &view.ticket)
            .await
            .expect("有效 ticket");
        assert_eq!(session.session_id.to_string(), view.session_id);

        // 未知 ticket。
        let unknown = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7_u8; TICKET_BYTES]);
        assert!(matches!(
            service.authorize_socket(&id, &unknown).await,
            Err(ComputerError::DesktopTicketInvalid)
        ));
        // 别的机器路径。
        let other = seed_running_computer(&state, "user-alice").await;
        assert!(matches!(
            service
                .authorize_socket(&other.to_string(), &view.ticket)
                .await,
            Err(ComputerError::DesktopTicketInvalid)
        ));
        // 过期：直接落一条 TTL 已过的 view。
        let (ticket, hash) = mint_ticket().unwrap();
        let past = (Utc::now() - chrono::Duration::minutes(2))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        state
            .stores
            .desktop
            .create(NewDesktopSession {
                session_id: Uuid::now_v7(),
                computer_id,
                user_id: "user-alice".to_owned(),
                role: DesktopRole::View,
                started_at: past.clone(),
                last_activity_at: past,
                ticket_hash: hash,
                ticket_expires_at: (Utc::now() - chrono::Duration::minutes(1))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            })
            .await
            .unwrap();
        assert!(matches!(
            service.authorize_socket(&id, &ticket).await,
            Err(ComputerError::DesktopTicketInvalid)
        ));
    }

    // ---------------------------------------------------------- agent gate

    #[derive(Debug, Default)]
    struct CountingTool {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "probe_write".to_owned(),
                description: "测试用写工具".to_owned(),
                parameters: serde_json::json!({ "type": "object" }),
            }
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolOutput::text("ran"))
        }
    }

    fn tool_ctx() -> ToolCtx {
        ToolCtx {
            thread_id: roostbot_core::ThreadId::now(),
            run_id: roostbot_core::RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: Some(roostbot_core::TurnId::now()),
            preapproved: false,
        }
    }

    /// 人持有 control：写工具拒绝且**一次都没执行**；释放后恢复。
    #[tokio::test]
    async fn the_agent_gate_blocks_writes_while_a_human_holds_control() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let gate = DesktopAgentGate {
            store: state.stores.desktop.clone(),
            computer_id: Some(computer_id),
        };
        let tool = std::sync::Arc::new(CountingTool::default());
        let guarded = gate.wrap(tool.clone());
        assert!(!gate.held_by_human().await.unwrap());

        let control = DesktopService::new(&state)
            .request_session("user-alice", &computer_id.to_string(), DesktopRole::Control)
            .await
            .unwrap();
        assert!(gate.held_by_human().await.unwrap());

        let err = guarded
            .call(&tool_ctx(), serde_json::json!({}))
            .await
            .unwrap_err();
        match err {
            ToolError::Coded { code, .. } => assert_eq!(code, DESKTOP_CONTROLLED_BY_HUMAN),
            other => panic!("必须带稳定 code: {other:?}"),
        }
        assert_eq!(
            tool.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "被拒时不能执行"
        );

        DesktopService::new(&state)
            .release("user-alice", &computer_id.to_string(), &control.session_id)
            .await
            .unwrap();
        assert!(!gate.held_by_human().await.unwrap());
        guarded
            .call(&tool_ctx(), serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(
            tool.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "释放后恢复"
        );
    }

    /// 空置 control 超过 10 分钟：gate 自己惰性结束它，不永久卡住 agent。
    #[tokio::test]
    async fn the_agent_gate_ignores_an_idle_control() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let activity_at = (Utc::now() - chrono::Duration::minutes(11))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        state
            .stores
            .desktop
            .create(NewDesktopSession {
                session_id: Uuid::now_v7(),
                computer_id,
                user_id: "user-alice".to_owned(),
                role: DesktopRole::Control,
                started_at: activity_at.clone(),
                last_activity_at: activity_at,
                ticket_hash: "stale".to_owned(),
                ticket_expires_at: now_rfc3339(),
            })
            .await
            .unwrap();
        let gate = DesktopAgentGate {
            store: state.stores.desktop.clone(),
            computer_id: Some(computer_id),
        };
        assert!(!gate.held_by_human().await.unwrap(), "空置 10 分钟视为释放");
        assert!(
            state
                .stores
                .desktop
                .active(computer_id)
                .await
                .unwrap()
                .is_empty(),
            "gate 必须把空置 control 落成 idle_timeout"
        );
    }
}
