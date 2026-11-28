//! 桌面接管（第一批）：会话仲裁、ticket、截图缓存。**不含 WS 传输**。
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
//! 32 字节随机（base64url），TTL 60 秒；**库里只存 SHA-256**，校验给下一批的 WS
//! 握手用（`desktopApi.ts` 的 `desktopProtocols` 把 ticket 当 subprotocol 带上）。
//!
//! # 本批的传输
//!
//! `transport="screenshot"`、`ws_url=""`：前端 `DesktopTransport` 允许
//! `novnc | vnc-ws | screenshot`，本批只有截图，所以如实报 `screenshot`。
//! noVNC 直连与 WS 在下一批。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use chrono::{DateTime, Utc};
use ring::rand::{SecureRandom, SystemRandom};
use roostbot_core::ComputerId;
use roostbot_exec::SandboxHandle;
use roostbot_sandbox::{DesktopError, DesktopRuntime};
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

/// 本批唯一支持的传输方式。WS / noVNC 在下一批。
pub const DESKTOP_TRANSPORT: &str = "screenshot";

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
        self.state
            .desktop
            .clone()
            .ok_or(ComputerError::DesktopUnavailable)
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
            return Err(ComputerError::DesktopUnavailable);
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
        Ok(())
    }

    /// `POST .../desktop/screenshot`：PNG 字节，进程内 ≤2fps 缓存。
    pub async fn screenshot(&self, user_id: &str, raw_id: &str) -> Result<Vec<u8>, ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        let runtime = self.runtime()?;
        let handle = self.handle(&computer)?;

        // 缓存命中：连 provider 都不问（2fps 限频就是在这里生效的）。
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
        Ok(DesktopSessionView {
            session_id: session.session_id.to_string(),
            ticket,
            ws_url: String::new(),
            transport: DESKTOP_TRANSPORT,
            role: session.role,
        })
    }
}

fn sandbox_kind(kind: roostbot_store::ComputerKind) -> roostbot_exec::SandboxProviderKind {
    match kind {
        roostbot_store::ComputerKind::Docker => roostbot_exec::SandboxProviderKind::Docker,
        roostbot_store::ComputerKind::Daytona => roostbot_exec::SandboxProviderKind::Daytona,
        roostbot_store::ComputerKind::E2b => roostbot_exec::SandboxProviderKind::E2b,
        roostbot_store::ComputerKind::Ssh => roostbot_exec::SandboxProviderKind::Ssh,
    }
}

/// `DesktopError` → API 错误。能力不存在是 501，其余按供应商不可用（503）报。
fn desktop_error(err: DesktopError) -> ComputerError {
    match err {
        DesktopError::Unavailable(_) => ComputerError::DesktopUnavailable,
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
    use roostbot_exec::SandboxHandle;
    use roostbot_sandbox::{DesktopError, DesktopRuntime, DesktopStatus};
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
        /// 置 true 时三个方法都回 Unavailable（模拟 docker / local）。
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
        assert_eq!(control.ws_url, "", "本批不编 ws 地址");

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
        let stale_activity = (Utc::now() - chrono::Duration::minutes(11))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let stale = state
            .stores
            .desktop
            .create(NewDesktopSession {
                session_id: Uuid::now_v7(),
                computer_id,
                user_id: "user-alice".to_owned(),
                role: DesktopRole::Control,
                started_at: stale_activity.clone(),
                last_activity_at: stale_activity,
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
            .find(|session| session.session_id == stale.session_id.to_string())
            .unwrap();
        assert_eq!(ended.end_reason.as_deref(), Some("idle_timeout"));
        assert_eq!(ended.ended_at.is_some(), true);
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
            Err(ComputerError::DesktopUnavailable)
        ));
        assert!(matches!(
            service.screenshot("user-alice", &id).await,
            Err(ComputerError::DesktopUnavailable)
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
            Err(ComputerError::DesktopUnavailable)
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
}
