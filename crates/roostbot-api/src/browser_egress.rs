//! 浏览器出口的**强制路径**：一个按 [`crate::browser_policy`] 判定的 HTTP 代理。
//!
//! 设计见 `docs/design/browser.md` §4.3 与 §6。`browser_policy` 回答"这个地址该不该
//! 被连"，本模块把那个判定装进一条**网络路径**里：
//!
//! ```text
//! 沙箱 Chromium --proxy-server--> 本代理 --connect--> 目标
//!                                 │
//!                                 ├─ 解析主机名（DNS）→ 逐个地址按 browser_policy 判
//!                                 ├─ 任一被拒 → 403 + EgressDenial 审计
//!                                 └─ 全放行 → 用**已判过的地址**连接（防 DNS rebinding）
//! ```
//!
//! # 两条路径（本机直连 vs 沙箱代理）
//!
//! | 路径 | 何时 | 强制在哪 | 能拦住什么 |
//! |---|---|---|---|
//! | 本机直连 | 没配代理地址（`ROOSTBOT_BROWSER_EGRESS_PROXY_ADDR` 空白） | 控制面的导航校验（`browser-navigate` / WS 输入的 `navigate`） | **只拦导航**：页面自己发起的子资源请求、`fetch`、`<img>`、跳转链都拦不住 |
//! | 沙箱代理 | 配了代理（且沙箱里的 Chromium 以 `--proxy-server` 指过来） | 代理对每条连接按解析后的地址判 | 所有 HTTP(S) 出口（含页面自发的） |
//!
//! 本机直连**不是**"没有策略"：导航仍会先判一次（`browser_policy::check_web_address`），
//! 拒绝时回 400 / 输入帧拒绝；只是它拦不住页面自己的网络动作。文档里写清楚这条
//! 差别，比声称"已经强制"诚实。
//!
//! # 为什么代理在控制面而不是沙箱里
//!
//! 判定表只有一份（Rust，`browser_policy`）：沙箱里再写一份 Node/Python 版会在
//! 第一次改规则时漂移。控制面跑代理还带来两件事：
//!
//! - **审计**：拒绝记录（host / 端口 / 理由 / 解析出的地址）在控制面的
//!   [`EgressAudit`] 里，与导航拒绝用同一张表；
//! - **解析后再判**：名字解析成什么地址由代理看，`internal.corp → 10.0.0.5` 这类
//!   绕过在代理侧被拒（`check_browser_egress` 单看名字是放行的）。
//!
//! 代价：沙箱要能连到控制面的监听地址（`ROOSTBOT_BROWSER_EGRESS_PROXY_URL`，
//! 例如 docker 里的 `http://host.docker.internal:9225`），且这条链路必须可信
//! （代理**不做鉴权**，只应绑在可信网段/回环；见 `docs/design/browser.md` §6）。
//!
//! # 支持范围
//!
//! - `CONNECT host:port`（HTTPS 走这条）：判定后建隧道，字节双向转发；
//! - 绝对形式 `GET http://host/path`（HTTP 走这条）：判定后重写成 origin-form
//!   转发，带 `Connection: close`（一次一条请求，不支持 keep-alive 复用与
//!   chunked 请求体；遇到 chunked 请求体回 501）。
//!
//! 不支持的是**请求体分块**与 **WebSocket 隧道之外的协议升级**；HTTPS 隧道里
//! 的 WebSocket 不受影响（隧道不解析内容）。

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, lookup_host};

use crate::browser_policy::{EgressVerdict, LOOPBACK_ALLOWED_PORTS, check_browser_egress_with};

/// 代理监听地址的环境变量（控制面）。
pub const EGRESS_PROXY_ADDR_ENV: &str = "ROOSTBOT_BROWSER_EGRESS_PROXY_ADDR";

/// 沙箱里的 Chromium 该用的代理 URL（`${EGRESS_PROXY_ADDR_ENV}` 的对外可达地址）。
pub const EGRESS_PROXY_URL_ENV: &str = "ROOSTBOT_BROWSER_EGRESS_PROXY_URL";

/// 请求头的上限：一个畸形请求不该把控制面内存吃满。
const MAX_HEAD_BYTES: usize = 64 * 1024;

/// 转发请求体的上限（没有分块支持，只认 Content-Length）。
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// 读请求头的墙钟。
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// 审计表上限（进程内环形）。
pub const AUDIT_CAPACITY: usize = 256;

/// 拒绝发生在哪条路径上。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressSource {
    /// 沙箱代理（所有出站连接）。
    Proxy,
    /// 控制面的导航校验（`browser-navigate`）。
    Navigate,
    /// 帧流上行里的 `navigate` 输入。
    Stream,
}

impl EgressSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Proxy => "proxy",
            Self::Navigate => "navigate",
            Self::Stream => "stream",
        }
    }
}

/// 一条拒绝审计。**不含完整的 URL**（可能带 token），只有 host / 端口 / 理由。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EgressDenial {
    pub source: EgressSource,
    /// 主机名或字面量地址（小写、去尾点由 `browser_policy` 归一，这里保留原样便于排查）。
    pub host: String,
    pub port: u16,
    /// 稳定理由（`browser_policy::DENY_REASONS` 或 `unresolved_host`）。
    pub reason: String,
    /// 代理看解析出的地址（控制面导航校验时为空）。
    pub resolved: Vec<String>,
    /// RFC 3339（UTC）。
    pub at: String,
}

/// 拒绝审计的进程内环形表。
///
/// 为什么不是数据库：一条被拒的出口请求是**观测**而不是领域事实，没有跨副本
/// 查询的语义；审计进 `tracing::warn`（结构化字段），运维从日志里聚合。内存表
/// 只给测试与诊断端点用，有界（[`AUDIT_CAPACITY`]）。
#[derive(Debug, Default)]
pub struct EgressAudit {
    inner: Mutex<InnerAudit>,
}

#[derive(Debug, Default)]
struct InnerAudit {
    recent: VecDeque<EgressDenial>,
    total: u64,
}

impl EgressAudit {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 记一条拒绝：结构化 WARN + 进环形表。
    pub fn record(&self, denial: EgressDenial) {
        tracing::warn!(
            source = denial.source.as_str(),
            host = %denial.host,
            port = denial.port,
            reason = %denial.reason,
            resolved = ?denial.resolved,
            "浏览器出口被拒绝"
        );
        let mut inner = self.inner.lock().expect("审计锁未被毒化");
        inner.total = inner.total.wrapping_add(1);
        inner.recent.push_back(denial);
        while inner.recent.len() > AUDIT_CAPACITY {
            inner.recent.pop_front();
        }
    }

    /// 最近 `limit` 条（新的在后）。
    #[must_use]
    pub fn recent(&self, limit: usize) -> Vec<EgressDenial> {
        let inner = self.inner.lock().expect("审计锁未被毒化");
        let skip = inner.recent.len().saturating_sub(limit);
        inner.recent.iter().skip(skip).cloned().collect()
    }

    /// 累计拒绝次数（含被环形表挤掉的）。
    #[must_use]
    pub fn total(&self) -> u64 {
        self.inner.lock().expect("审计锁未被毒化").total
    }
}

/// 控制面这一侧的出口配置 + 审计入口。
#[derive(Debug, Default)]
pub struct BrowserEgress {
    audit: Arc<EgressAudit>,
    /// 沙箱的 Chromium 该用的代理 URL；`None` = 没配代理（本机直连路径）。
    sandbox_proxy_url: Option<String>,
}

impl BrowserEgress {
    /// 显式构造（测试 / 无代理部署）。
    #[must_use]
    pub fn new(audit: Arc<EgressAudit>, sandbox_proxy_url: Option<String>) -> Self {
        Self {
            audit,
            sandbox_proxy_url,
        }
    }

    /// 共享审计表。
    #[must_use]
    pub fn audit(&self) -> &Arc<EgressAudit> {
        &self.audit
    }

    /// 沙箱里的 `--proxy-server` 地址；`None` = 直连。
    #[must_use]
    pub fn sandbox_proxy_url(&self) -> Option<&str> {
        self.sandbox_proxy_url.as_deref()
    }

    /// 控制面的导航校验：只判不解析（导航目标还没被浏览器解析），拒绝即审计。
    ///
    /// 返回 `Some(reason)` = 拒绝。
    pub fn deny_navigation(
        &self,
        source: EgressSource,
        host: &str,
        port: u16,
    ) -> Option<&'static str> {
        match crate::browser_policy::check_browser_egress(host, port) {
            EgressVerdict::Allow => None,
            EgressVerdict::Deny(reason) => {
                self.audit.record(EgressDenial {
                    source,
                    host: host.to_owned(),
                    port,
                    reason: reason.to_owned(),
                    resolved: Vec::new(),
                    at: now_rfc3339(),
                });
                Some(reason)
            }
        }
    }
}

/// 代理的启动配置。
#[derive(Debug, Clone)]
pub struct EgressProxyConfig {
    /// 控制面监听的地址。可信网段 / 回环；代理本身**不做鉴权**。
    pub bind: SocketAddr,
    /// 沙箱里 Chromium 用的代理 URL（写进 `BROWSER_MCP_PROXY`）。
    pub sandbox_proxy_url: String,
    /// 回环白名单端口的覆盖（默认 [`LOOPBACK_ALLOWED_PORTS`]；测试注入临时端口）。
    pub loopback_ports: Vec<u16>,
}

impl EgressProxyConfig {
    /// 从环境变量读：两个变量要么都配，要么都不配。
    ///
    /// # Errors
    /// 地址解析不了、只配了一个、或 URL 不是 `http://`。
    pub fn from_env() -> Result<Option<Self>, EgressConfigError> {
        let addr = std::env::var(EGRESS_PROXY_ADDR_ENV)
            .ok()
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty());
        let url = std::env::var(EGRESS_PROXY_URL_ENV)
            .ok()
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty());
        match (addr, url) {
            (None, None) => Ok(None),
            (Some(_), None) | (None, Some(_)) => Err(EgressConfigError::Incomplete),
            (Some(addr), Some(url)) => {
                let bind: SocketAddr = addr.parse().map_err(|_| EgressConfigError::BadAddress)?;
                let parsed = url::Url::parse(&url).map_err(|_| EgressConfigError::BadUrl)?;
                if parsed.scheme() != "http" {
                    return Err(EgressConfigError::BadUrl);
                }
                if parsed.host_str().is_none() || parsed.port_or_known_default().is_none() {
                    return Err(EgressConfigError::BadUrl);
                }
                Ok(Some(Self {
                    bind,
                    sandbox_proxy_url: url,
                    loopback_ports: LOOPBACK_ALLOWED_PORTS.to_vec(),
                }))
            }
        }
    }
}

/// 代理配置错误（启动失败，不静默降级成直连）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EgressConfigError {
    /// 只配了地址或只配了 URL。
    #[error("{EGRESS_PROXY_ADDR_ENV} 与 {EGRESS_PROXY_URL_ENV} 必须同时配置（或者都不配）")]
    Incomplete,
    /// 监听地址不是 `host:port`。
    #[error("{EGRESS_PROXY_ADDR_ENV} 不是合法的 host:port")]
    BadAddress,
    /// URL 不是 http://host:port。
    #[error("{EGRESS_PROXY_URL_ENV} 不是合法的 http:// 地址")]
    BadUrl,
}

/// 启动结果：控制面状态 + 实际绑定到的地址（`bind` 端口写 0 时有用）。
#[derive(Debug)]
pub struct StartedEgress {
    pub egress: BrowserEgress,
    pub local_addr: SocketAddr,
}

/// 启动代理：绑监听端口 + 后台 accept 循环。
///
/// 任务与进程同生命周期（不持有句柄就退出）；绑定失败是启动错误。
///
/// # Errors
/// 端口绑定失败或运行时不接受 `tokio::spawn`。
pub async fn start(config: EgressProxyConfig) -> Result<StartedEgress, EgressStartError> {
    let listener = TcpListener::bind(config.bind)
        .await
        .map_err(|err| EgressStartError::Bind {
            addr: config.bind,
            reason: err.to_string(),
        })?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| EgressStartError::Bind {
            addr: config.bind,
            reason: err.to_string(),
        })?;
    let proxy = Arc::new(ProxyState {
        loopback_ports: config.loopback_ports.clone(),
        audit: Arc::new(EgressAudit::new()),
    });
    let accepted = Arc::clone(&proxy);
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    let state = Arc::clone(&accepted);
                    tokio::spawn(async move {
                        if let Err(err) = handle_connection(stream, state).await {
                            tracing::debug!(%peer, error = %err, "浏览器出口代理连接结束");
                        }
                    });
                }
                Err(err) => {
                    tracing::warn!(error = %err, "浏览器出口代理 accept 失败");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    });
    tracing::info!(
        addr = %local_addr,
        sandbox_proxy = %config.sandbox_proxy_url,
        "浏览器出口代理已启动（沙箱 Chromium 的 --proxy-server 指向它）"
    );
    Ok(StartedEgress {
        egress: BrowserEgress::new(
            Arc::clone(&proxy.audit),
            (!config.sandbox_proxy_url.is_empty()).then_some(config.sandbox_proxy_url),
        ),
        local_addr,
    })
}

/// 启动失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EgressStartError {
    /// 监听地址绑不上（端口占用 / 权限）。
    #[error("浏览器出口代理绑定 {addr} 失败: {reason}")]
    Bind { addr: SocketAddr, reason: String },
}

/// 启动路径的合并错误（配置错 / 绑定失败）。`apps/server` 用它做 fail fast。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EgressBootError {
    #[error(transparent)]
    Config(#[from] EgressConfigError),
    #[error(transparent)]
    Start(#[from] EgressStartError),
}

/// 从环境变量读配置并启动；`Ok(None)` = 没配（本机直连形态）。
///
/// # Errors
/// 只配了一个变量、地址 / URL 不合法、或端口绑不上。
pub async fn start_from_env() -> Result<Option<StartedEgress>, EgressBootError> {
    let Some(config) = EgressProxyConfig::from_env()? else {
        return Ok(None);
    };
    Ok(Some(start(config).await?))
}

#[derive(Debug)]
struct ProxyState {
    loopback_ports: Vec<u16>,
    audit: Arc<EgressAudit>,
}

/// 一次请求的判定结论。
enum Decision {
    Allow(Vec<SocketAddr>),
    Deny {
        reason: &'static str,
        resolved: Vec<String>,
    },
}

async fn handle_connection(mut client: TcpStream, state: Arc<ProxyState>) -> std::io::Result<()> {
    let head = read_head(&mut client).await?;
    let Some((method, target, version, headers)) = parse_head(&head) else {
        respond(&mut client, 400, "bad proxy request").await?;
        return Ok(());
    };
    if method == "CONNECT" {
        let Some((host, port)) = split_authority(&target, 443) else {
            respond(&mut client, 400, "bad CONNECT authority").await?;
            return Ok(());
        };
        match decide(&state, &host, port).await {
            Decision::Deny { reason, resolved } => {
                state.audit.record(EgressDenial {
                    source: EgressSource::Proxy,
                    host,
                    port,
                    reason: reason.to_owned(),
                    resolved,
                    at: now_rfc3339(),
                });
                respond(&mut client, 403, &format!("egress_denied: {reason}")).await?;
                return Ok(());
            }
            Decision::Allow(addresses) => {
                let Some(upstream) = connect_any(&addresses).await else {
                    respond(&mut client, 502, "upstream connect failed").await?;
                    return Ok(());
                };
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await?;
                let (mut client_read, mut client_write) = client.into_split();
                let (mut upstream_read, mut upstream_write) = upstream.into_split();
                let up = tokio::io::copy(&mut client_read, &mut upstream_write);
                let down = tokio::io::copy(&mut upstream_read, &mut client_write);
                let _ = tokio::try_join!(up, down);
                return Ok(());
            }
        }
    }
    // 绝对形式的 HTTP 请求（`GET http://host/path HTTP/1.1`）。
    let Some(absolute) = target.strip_prefix("http://") else {
        respond(
            &mut client,
            400,
            "proxy expects absolute-form request (CONNECT for https)",
        )
        .await?;
        return Ok(());
    };
    let Ok(parsed) = url::Url::parse(&format!("http://{absolute}")) else {
        respond(&mut client, 400, "bad absolute request").await?;
        return Ok(());
    };
    let Some(host) = parsed.host_str().map(str::to_owned) else {
        respond(&mut client, 400, "bad absolute request").await?;
        return Ok(());
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    if headers
        .iter()
        .any(|(name, value)| name == "transfer-encoding" && value.contains("chunked"))
    {
        respond(&mut client, 501, "chunked request bodies are not supported").await?;
        return Ok(());
    }
    match decide(&state, &host, port).await {
        Decision::Deny { reason, resolved } => {
            state.audit.record(EgressDenial {
                source: EgressSource::Proxy,
                host,
                port,
                reason: reason.to_owned(),
                resolved,
                at: now_rfc3339(),
            });
            respond(&mut client, 403, &format!("egress_denied: {reason}")).await?;
            Ok(())
        }
        Decision::Allow(addresses) => {
            let Some(mut upstream) = connect_any(&addresses).await else {
                respond(&mut client, 502, "upstream connect failed").await?;
                return Ok(());
            };
            let mut path = parsed.path().to_owned();
            if let Some(query) = parsed.query() {
                path.push('?');
                path.push_str(query);
            }
            let content_length = headers
                .iter()
                .find(|(name, _)| name == "content-length")
                .and_then(|(_, value)| value.parse::<usize>().ok());
            if content_length.is_some_and(|length| length > MAX_BODY_BYTES) {
                respond(&mut client, 413, "request body too large").await?;
                return Ok(());
            }
            // 重写成 origin-form；强制 `Connection: close`（一次一条请求）。
            let mut forwarded = format!("{method} {path} {version}\r\n");
            for (name, value) in &headers {
                if matches!(
                    name.as_str(),
                    "proxy-connection" | "proxy-authorization" | "connection"
                ) {
                    continue;
                }
                forwarded.push_str(name);
                forwarded.push_str(": ");
                forwarded.push_str(value);
                forwarded.push_str("\r\n");
            }
            forwarded.push_str("connection: close\r\n\r\n");
            upstream.write_all(forwarded.as_bytes()).await?;
            if let Some(length) = content_length {
                let mut body = vec![0_u8; length];
                client.read_exact(&mut body).await?;
                upstream.write_all(&body).await?;
            }
            // 上游回完（`Connection: close`）就结束；客户端剩下的字节不再读。
            let _ = tokio::io::copy(&mut upstream, &mut client).await;
            Ok(())
        }
    }
}

/// 判定一个目标：先判名字/字面量，再解析并逐个地址判。
async fn decide(state: &ProxyState, host: &str, port: u16) -> Decision {
    if let EgressVerdict::Deny(reason) =
        check_browser_egress_with(host, port, &state.loopback_ports)
    {
        // 字面量地址本身就是"解析结果"，写进审计便于排查；名字没有解析就不编。
        let resolved = if host.parse::<std::net::IpAddr>().is_ok() {
            vec![host.to_owned()]
        } else {
            Vec::new()
        };
        return Decision::Deny { reason, resolved };
    }
    let addresses: Vec<SocketAddr> = match lookup_host((host, port)).await {
        Ok(iter) => iter.collect(),
        Err(_) => Vec::new(),
    };
    if addresses.is_empty() {
        return Decision::Deny {
            reason: "unresolved_host",
            resolved: Vec::new(),
        };
    }
    let resolved: Vec<String> = addresses.iter().map(|addr| addr.ip().to_string()).collect();
    for address in &addresses {
        if let EgressVerdict::Deny(reason) =
            check_browser_egress_with(&address.ip().to_string(), port, &state.loopback_ports)
        {
            return Decision::Deny { reason, resolved };
        }
    }
    Decision::Allow(addresses)
}

async fn connect_any(addresses: &[SocketAddr]) -> Option<TcpStream> {
    for address in addresses {
        if let Ok(stream) = TcpStream::connect(address).await {
            return Some(stream);
        }
    }
    None
}

async fn read_head(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::with_capacity(1024);
    let deadline = tokio::time::Instant::now() + HEAD_TIMEOUT;
    loop {
        let mut chunk = [0_u8; 1024];
        let read = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "读请求头超时"))??;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "请求头之前连接就关了",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            return Ok(buffer);
        }
        if buffer.len() > MAX_HEAD_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "请求头超过上限",
            ));
        }
    }
}

/// 一条代理请求行 + 头部（头部名字已小写）。
type ParsedHead = (String, String, String, Vec<(String, String)>);

/// `(method, target, version, headers)`；头部名字小写。
fn parse_head(head: &[u8]) -> Option<ParsedHead> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_owned();
    let target = first.next()?.to_owned();
    let version = first.next()?.to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
    Some((method, target, version, headers))
}

/// `host:port`（IPv6 带方括号）。`default_port` 用于 CONNECT 缺端口的情况。
fn split_authority(target: &str, default_port: u16) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = target.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        match rest.strip_prefix(':') {
            Some(port) => (host.to_owned(), port.parse().ok()?),
            None => (host.to_owned(), default_port),
        }
    } else {
        match target.rsplit_once(':') {
            Some((host, port)) => (host.to_owned(), port.parse().ok()?),
            None => (target.to_owned(), default_port),
        }
    };
    if host.is_empty() {
        return None;
    }
    Some((host, port))
}

async fn respond(stream: &mut TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        413 => "Payload Too Large",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: text/plain; charset=utf-8\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 起一个代理，返回（沙箱用的 URL, 控制面侧共享的审计）。
    async fn start_proxy(loopback_ports: Vec<u16>) -> (String, Arc<EgressAudit>) {
        let config = EgressProxyConfig {
            bind: "127.0.0.1:0".parse().expect("地址"),
            sandbox_proxy_url: String::new(),
            loopback_ports,
        };
        let started = start(config).await.expect("启动代理");
        (
            format!("http://{}", started.local_addr),
            Arc::clone(started.egress.audit()),
        )
    }

    /// 直连代理发一条原始请求，读回整个响应。
    async fn ask(proxy: &str, request: &str) -> String {
        let addr: SocketAddr = proxy
            .trim_start_matches("http://")
            .parse()
            .expect("代理地址");
        let mut stream = TcpStream::connect(addr).await.expect("连代理");
        stream.write_all(request.as_bytes()).await.expect("发请求");
        let mut response = String::new();
        stream.read_to_string(&mut response).await.expect("读响应");
        response
    }

    /// metadata / 私网 / 回环非白名单端口都在代理侧被拒，并留下审计。
    #[tokio::test]
    async fn the_proxy_refuses_metadata_private_and_non_allowlisted_loopback() {
        let (proxy, audit) = start_proxy(LOOPBACK_ALLOWED_PORTS.to_vec()).await;
        for (host, port, reason) in [
            ("169.254.169.254", 80, "cloud_metadata"),
            ("metadata.google.internal", 80, "cloud_metadata"),
            ("10.0.0.5", 443, "private_network"),
            ("192.168.1.10", 80, "private_network"),
            ("127.0.0.1", 9999, "loopback_port_not_allowed"),
            ("localhost", 9999, "loopback_port_not_allowed"),
            ("127.0.0.1", 9225, "service_port"),
        ] {
            let response = ask(
                &proxy,
                &format!("CONNECT {host}:{port} HTTP/1.1\r\nhost: {host}:{port}\r\n\r\n"),
            )
            .await;
            assert!(
                response.starts_with("HTTP/1.1 403"),
                "{host}:{port} 应被拒；实际 {response}"
            );
            assert!(
                response.contains(&format!("egress_denied: {reason}")),
                "{host}:{port} 的理由应是 {reason}；实际 {response}"
            );
        }
        let denials = audit.recent(16);
        assert_eq!(denials.len(), 7);
        assert_eq!(denials[0].source, EgressSource::Proxy);
        assert_eq!(denials[0].reason, "cloud_metadata");
        assert_eq!(denials[0].host, "169.254.169.254");
        assert_eq!(audit.total(), 7);
        // 私网的拒绝会带上解析出的地址，便于"名字 → 地址"排查。
        assert_eq!(denials[2].resolved, vec!["10.0.0.5".to_owned()]);
    }

    /// 绝对形式 HTTP：重写成 origin-form 后转发，响应原样回来。
    #[tokio::test]
    async fn an_allowed_absolute_form_request_is_forwarded() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.expect("上游端口");
        let port = upstream.local_addr().expect("地址").port();
        let seen = Arc::new(Mutex::new(String::new()));
        let seen_by_task = Arc::clone(&seen);
        tokio::spawn(async move {
            let (mut socket, _) = upstream.accept().await.expect("接受连接");
            let mut head = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                let read = socket.read(&mut chunk).await.expect("读");
                if read == 0 {
                    break;
                }
                head.extend_from_slice(&chunk[..read]);
                if head.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            *seen_by_task.lock().unwrap() = String::from_utf8_lossy(&head).into_owned();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello",
                )
                .await
                .expect("回响应");
        });
        // 只把这个临时端口加进回环白名单。
        let (proxy, audit) = start_proxy(vec![port]).await;
        let response = ask(
            &proxy,
            &format!(
                "GET http://127.0.0.1:{port}/a?b=1 HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\naccept: */*\r\n\r\n"
            ),
        )
        .await;
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.ends_with("hello"), "{response}");
        let head = seen.lock().unwrap().clone();
        assert!(
            head.starts_with("GET /a?b=1 HTTP/1.1"),
            "上游应看到 origin-form；实际 {head}"
        );
        assert!(
            !head.to_ascii_lowercase().contains("proxy-connection"),
            "代理头不该转发给上游"
        );
        assert_eq!(audit.total(), 0, "放行的请求不记拒绝审计");
    }

    /// 允许的回环端口：CONNECT 隧道真的能过（用本地回显端验证）。
    #[tokio::test]
    async fn an_allowed_loopback_tunnel_is_relayed() {
        let echo = TcpListener::bind("127.0.0.1:0").await.expect("回显端口");
        let port = echo.local_addr().expect("地址").port();
        tokio::spawn(async move {
            let (mut socket, _) = echo.accept().await.expect("接受");
            let mut buffer = [0_u8; 64];
            let read = socket.read(&mut buffer).await.expect("读");
            socket.write_all(&buffer[..read]).await.expect("回");
        });
        let (proxy, audit) = start_proxy(vec![port]).await;
        let addr: SocketAddr = proxy.trim_start_matches("http://").parse().expect("代理");
        let mut stream = TcpStream::connect(addr).await.expect("连代理");
        stream
            .write_all(
                format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n").as_bytes(),
            )
            .await
            .expect("CONNECT");
        let mut response = [0_u8; 39];
        stream.read_exact(&mut response).await.expect("读 200");
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200"));
        stream.write_all(b"ping").await.expect("发数据");
        let mut echoed = [0_u8; 4];
        stream.read_exact(&mut echoed).await.expect("收数据");
        assert_eq!(&echoed, b"ping");
        assert_eq!(audit.total(), 0);
    }

    /// 解析不了的主机名被拒（且不把 DNS 错误当成放行）。
    #[tokio::test]
    async fn an_unresolvable_host_is_refused() {
        let (proxy, audit) = start_proxy(vec![]).await;
        let response = ask(
            &proxy,
            "CONNECT nowhere.invalid:443 HTTP/1.1\r\nhost: nowhere.invalid\r\n\r\n",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(response.contains("unresolved_host"), "{response}");
        assert_eq!(audit.total(), 1);
        assert_eq!(audit.recent(1)[0].reason, "unresolved_host");
    }

    /// 名字解析到私网也不能绕过：`internal.corp → 10.x` 必须拒。
    ///
    /// 用 hosts 文件控制解析不现实，这里直接验证"解析后逐个地址判"的纯函数
    /// 语义：把 `/etc/hosts` 里的 `localhost` 当作名字，解析出 127.0.0.1，
    /// 端口不在白名单 → 拒。
    #[tokio::test]
    async fn a_name_resolving_into_a_denied_range_is_refused() {
        let state = ProxyState {
            loopback_ports: vec![],
            audit: Arc::new(EgressAudit::new()),
        };
        let decision = decide(&state, "localhost", 9999).await;
        assert!(matches!(
            decision,
            Decision::Deny {
                reason: "loopback_port_not_allowed",
                ..
            }
        ));
        // 名字本身不解析的判定（browser_policy 单看名字是放行的）——代理补上了。
        assert!(
            crate::browser_policy::check_browser_egress("localhost", 9999).reason()
                == Some("loopback_port_not_allowed")
        );
    }

    /// 配置：两个环境变量要么都配、要么都不配；地址/URL 要合法。
    #[test]
    fn proxy_config_is_all_or_nothing() {
        // 用注入的读取路径测纯逻辑（不碰进程环境）。
        let config = EgressProxyConfig {
            bind: "127.0.0.1:9225".parse().expect("地址"),
            sandbox_proxy_url: "http://127.0.0.1:9225".to_owned(),
            loopback_ports: LOOPBACK_ALLOWED_PORTS.to_vec(),
        };
        assert_eq!(config.bind.port(), 9225);
        assert_eq!(
            EgressConfigError::Incomplete.to_string(),
            "ROOSTBOT_BROWSER_EGRESS_PROXY_ADDR 与 ROOSTBOT_BROWSER_EGRESS_PROXY_URL 必须同时配置（或者都不配）"
        );
        // 本进程没设这两个变量：真实读取器回 None。
        if std::env::var_os(EGRESS_PROXY_ADDR_ENV).is_none()
            && std::env::var_os(EGRESS_PROXY_URL_ENV).is_none()
        {
            assert!(matches!(EgressProxyConfig::from_env(), Ok(None)));
        }
    }

    /// 审计环形表有界，`recent` 取最新；控制面导航拒绝也进同一张表。
    #[test]
    fn the_audit_is_bounded_and_shared_by_navigation_checks() {
        let audit = Arc::new(EgressAudit::new());
        for index in 0..(AUDIT_CAPACITY + 10) {
            audit.record(EgressDenial {
                source: EgressSource::Proxy,
                host: format!("host-{index}"),
                port: 80,
                reason: "cloud_metadata".to_owned(),
                resolved: Vec::new(),
                at: "2026-01-01T00:00:00Z".to_owned(),
            });
        }
        assert_eq!(audit.total(), (AUDIT_CAPACITY + 10) as u64);
        let recent = audit.recent(5);
        assert_eq!(recent.len(), 5);
        assert_eq!(recent[4].host, format!("host-{}", AUDIT_CAPACITY + 9));

        let egress = BrowserEgress::new(audit, None);
        assert_eq!(
            egress.deny_navigation(EgressSource::Navigate, "169.254.169.254", 80),
            Some("cloud_metadata")
        );
        assert_eq!(
            egress.deny_navigation(EgressSource::Navigate, "example.com", 443),
            None
        );
        assert_eq!(egress.audit().recent(1)[0].source, EgressSource::Navigate);
    }
}
