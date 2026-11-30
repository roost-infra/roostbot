//! 插件 URL 安装的来源下载（issue #255）：`POST /api/v1/plugins` 的 `{source_url}`。
//!
//! 下载本身是**不可信输入到本机网络的桥**，所以这里是安装器唯一的出站闸门：
//!
//! 1. **只认 http/https**，拒绝带凭据的 URL、空 host、超长 URL（> [`MAX_SOURCE_URL_CHARS`]）；
//! 2. **拒绝内网目标**：解析出的地址（字面量或 DNS 结果）只要命中回环 / 私网 /
//!    link-local / 未指定 / 组播 / 广播 / 保留 / 文档 / ULA，整名拒绝；IPv4-mapped
//!    IPv6 按内嵌的 IPv4 判；
//! 3. **DNS 钉住**：先自己解析一次，再把这批已校验的地址通过
//!    [`reqwest::ClientBuilder::resolve_to_addrs`] 钉给请求——校验与连接之间不再
//!    发生第二次解析，避免 DNS rebinding（解析器在两次查询间换答案）；
//! 4. **不跟随重定向**（[`reqwest::redirect::Policy::none`]）：3xx 直接失败，
//!    不把"再解析一次目标"的机会交给上游；
//! 5. **不读代理环境变量**（[`reqwest::ClientBuilder::no_proxy`]）：代理会让我们
//!    校验过的目标地址失效（请求实际发往代理后由代理再解析）；
//! 6. **有界**：总超时 [`FETCH_TIMEOUT`]（DNS + 建连 + 读体），建连超时
//!    [`CONNECT_TIMEOUT`]，下载体积 ≤ [`MAX_PACKAGE_BYTES`]（先看 `Content-Length`，
//!    再对流式字节逐块累加，绝不先收到内存再判）；
//! 7. **错误不泄上游**：给用户的错误只有稳定的 `code` / `reason`（必要时带状态
//!    码），上游响应体与 reqwest 的错误原文只进日志。
//!
//! 下载器抽成 [`PluginSourceDownloader`] trait：契约测试注入假实现（返回夹具字节 /
//! 构造失败），**不依赖真实外网**；生产默认是 [`HttpPluginSourceDownloader`]。
//! 成功路径与 multipart 上传共用 [`crate::plugins_package::validate_package`] 与
//! [`crate::plugin_fanout::install`]，不另造一套安装语义。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use futures_util::StreamExt;
use reqwest::redirect::Policy;
use roostbot_store::MAX_PACKAGE_BYTES;
use serde_json::json;
use url::{Host, Url};

use crate::error::ApiError;

/// 一次下载的总超时：DNS 解析 + 建连 + 读响应体共用这一个预算。
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// 建连超时。必须小于 [`FETCH_TIMEOUT`]，否则总超时先到、建连错误会被伪装成超时。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// `source_url` 字符上限。URL 会原样写进 `plugins.source_ref`，不能让它无限长。
pub const MAX_SOURCE_URL_CHARS: usize = 2048;

/// 上游请求的 User-Agent（便于来源侧识别安装器流量）。
const USER_AGENT: &str = "roostbot-plugin-installer/0.1";

/// URL 下载失败。形状是**领域错误**，HTTP 映射在 [`ApiError`] 的 `From` 实现里，
/// 保证"错误只有一个出口"。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    /// 400 `invalid_source_url`：URL 本身不合法（缺字段 / 解析失败 / scheme / 凭据 / 超长）。
    #[error("来源 URL 非法: {0}")]
    InvalidUrl(&'static str),
    /// 400 `invalid_source_url`：URL 合法但目标地址不允许（回环 / 私网 / 保留 …）。
    #[error("来源地址不允许: {0}")]
    Blocked(&'static str),
    /// 413 `upload_too_large`：下载体积超过插件包上限。
    #[error("插件包超过 {limit} 字节上限")]
    TooLarge { limit: usize },
    /// 502 `fetch_failed`：DNS 解析失败。
    #[error("来源域名解析失败")]
    Dns,
    /// 502 `fetch_failed`：TCP / TLS 建连失败。
    #[error("来源连接失败")]
    Connect,
    /// 502 `fetch_failed`：总超时。
    #[error("来源下载超时")]
    Timeout,
    /// 502 `fetch_failed`：上游返回 3xx（不跟随）。
    #[error("来源返回重定向（不跟随）")]
    Redirect,
    /// 502 `fetch_failed`：上游返回非 2xx。
    #[error("来源返回状态码 {status}")]
    Status { status: u16 },
    /// 502 `fetch_failed`：读响应体失败。
    #[error("来源响应体读取失败")]
    Body,
}

impl FetchError {
    /// 稳定的 `detail.reason`（日志与测试据此断言，不出中文）。
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::InvalidUrl(reason) | Self::Blocked(reason) => reason,
            Self::TooLarge { .. } => "too_large",
            Self::Dns => "dns",
            Self::Connect => "connect",
            Self::Timeout => "timeout",
            Self::Redirect => "redirect",
            Self::Status { .. } => "upstream_status",
            Self::Body => "body",
        }
    }
}

impl From<FetchError> for ApiError {
    fn from(err: FetchError) -> Self {
        match err {
            FetchError::InvalidUrl(reason) | FetchError::Blocked(reason) => {
                Self::bad_request_with(json!({
                    "code": "invalid_source_url",
                    "field": "source_url",
                    "reason": reason,
                }))
            }
            FetchError::TooLarge { limit } => Self::payload_too_large_with(json!({
                "code": "upload_too_large",
                "limit_bytes": limit,
            })),
            FetchError::Status { status } => Self::Structured {
                status: StatusCode::BAD_GATEWAY,
                message: "插件包下载失败".to_owned(),
                detail: json!({
                    "code": "fetch_failed",
                    "reason": "upstream_status",
                    "status": status,
                }),
            },
            other => Self::Structured {
                status: StatusCode::BAD_GATEWAY,
                message: "插件包下载失败".to_owned(),
                detail: json!({
                    "code": "fetch_failed",
                    "reason": other.reason(),
                }),
            },
        }
    }
}

/// 插件包来源下载器。
///
/// trait 而非常量：契约测试注入假实现，不依赖真实外网；生产默认
/// [`HttpPluginSourceDownloader`]。实现**必须**自己做地址校验、超时与体积上限
/// （测试假实现除外）。
#[async_trait]
pub trait PluginSourceDownloader: Send + Sync {
    /// 下载 `url` 指向的插件包，返回原始字节（zip / tar.gz 由后续校验识别）。
    async fn download(&self, url: &str) -> Result<Vec<u8>, FetchError>;
}

/// 生产实现：reqwest + 手动 DNS 钉住。
#[derive(Debug, Clone, Copy, Default)]
pub struct HttpPluginSourceDownloader;

/// 默认下载器（无状态；每次请求自行解析并钉住目标地址）。
#[must_use]
pub fn default_downloader() -> Arc<dyn PluginSourceDownloader> {
    Arc::new(HttpPluginSourceDownloader)
}

#[async_trait]
impl PluginSourceDownloader for HttpPluginSourceDownloader {
    async fn download(&self, url: &str) -> Result<Vec<u8>, FetchError> {
        // 一次总预算包住 DNS + 建连 + 读体：没有它，上游可以用极慢的滴灌拖住处理线程。
        match tokio::time::timeout(FETCH_TIMEOUT, download_inner(url)).await {
            Ok(result) => result,
            Err(_) => Err(FetchError::Timeout),
        }
    }
}

async fn download_inner(raw_url: &str) -> Result<Vec<u8>, FetchError> {
    let url = Url::parse(raw_url).map_err(|_| FetchError::InvalidUrl("malformed"))?;
    validate_url(&url)?;
    let port = url
        .port_or_known_default()
        .ok_or(FetchError::InvalidUrl("missing_port"))?;

    let (domain, pinned) = match url.host() {
        Some(Host::Domain(domain)) => {
            // 已校验：domain 非空、不是 localhost。尾点域名用去掉尾点的形式查 DNS，
            // 但两个文本形式都注册进 reqwest 的钉住表（见下）。
            let lookup_host = domain.trim_end_matches('.');
            if lookup_host.is_empty() {
                return Err(FetchError::InvalidUrl("invalid_host"));
            }
            let resolved: Vec<SocketAddr> = tokio::net::lookup_host((lookup_host, port))
                .await
                .map_err(|_| FetchError::Dns)?
                .collect();
            if resolved.is_empty() {
                return Err(FetchError::Dns);
            }
            // 任一答案被拒就整名拒绝：DNS 可以在两次查询间换答案，只挑"好"的那个
            // 等于给 rebinding 留后门。
            for addr in &resolved {
                if let Some(reason) = blocked_address_reason(addr.ip()) {
                    return Err(FetchError::Blocked(reason));
                }
            }
            (Some(domain.to_owned()), resolved)
        }
        Some(Host::Ipv4(ip)) => (None, vec![SocketAddr::new(IpAddr::V4(ip), port)]),
        Some(Host::Ipv6(ip)) => (None, vec![SocketAddr::new(IpAddr::V6(ip), port)]),
        None => return Err(FetchError::InvalidUrl("missing_host")),
    };

    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        // 重定向会把"再解析一次目标"的机会交给上游：3xx 就停。
        .redirect(Policy::none())
        // 代理会让地址校验失效（代理自己再解析域名）。
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT);
    if let Some(domain) = domain {
        // DNS 钉住：把本次已校验的答案交给 reqwest，连接时不再解析。
        // 尾点域名可能以 `example.com.` 或 `example.com` 两种文本形式查解析器，
        // 两个键都注册；缺少的那一个会让 reqwest 回退到真实 DNS（rebinding 旁路）。
        let lookup_host = domain.trim_end_matches('.').to_owned();
        builder = builder.resolve_to_addrs(&domain, &pinned);
        if lookup_host != domain {
            builder = builder.resolve_to_addrs(&lookup_host, &pinned);
        }
    }
    let client = builder.build().map_err(|_| FetchError::Connect)?;

    let response = client.get(url).send().await.map_err(map_send_error)?;

    let status = response.status();
    classify_response_status(status)?;
    // 先看声明的长度：明显超限的响应不必开始读体。
    if content_length_too_large(response.content_length()) {
        return Err(FetchError::TooLarge {
            limit: MAX_PACKAGE_BYTES,
        });
    }

    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| FetchError::Body)?;
        let total = checked_download_total(bytes.len(), chunk.len())?;
        debug_assert_eq!(total, bytes.len() + chunk.len());
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// 响应状态码的判定：3xx 一律拒绝（`Policy::none` 不跟随），非 2xx 记状态码。
///
/// 独立成纯函数是为了能在单测里覆盖"重定向拒绝"与"上游错误分类"，
/// 不需要真实上游。
fn classify_response_status(status: StatusCode) -> Result<(), FetchError> {
    if status.is_redirection() {
        return Err(FetchError::Redirect);
    }
    if !status.is_success() {
        return Err(FetchError::Status {
            status: status.as_u16(),
        });
    }
    Ok(())
}

/// `Content-Length` 声明是否已超上限。没有声明（chunked）时返回 `false`，
/// 由流式累加兜底。
fn content_length_too_large(content_length: Option<u64>) -> bool {
    content_length.is_some_and(|length| length > MAX_PACKAGE_BYTES as u64)
}

/// 流式累加的体积预算：恰好 [`MAX_PACKAGE_BYTES`] 合法，多 1 字节就 413。
fn checked_download_total(current: usize, incoming: usize) -> Result<usize, FetchError> {
    let total = current.checked_add(incoming).ok_or(FetchError::TooLarge {
        limit: MAX_PACKAGE_BYTES,
    })?;
    if total > MAX_PACKAGE_BYTES {
        return Err(FetchError::TooLarge {
            limit: MAX_PACKAGE_BYTES,
        });
    }
    Ok(total)
}

/// reqwest 发送阶段的错误 → 领域错误。**不**把原文带出去（只进日志）。
fn map_send_error(err: reqwest::Error) -> FetchError {
    let timeout = err.is_timeout();
    // 去 URL 再记日志：预签名来源把凭据放在 query，不能随 reqwest 的原文进日志。
    tracing::warn!(error = %err.without_url(), "插件包下载失败");
    if timeout {
        FetchError::Timeout
    } else {
        FetchError::Connect
    }
}

// ---------------------------------------------------------------- URL / 地址校验

/// 解析并校验用户提交的 `source_url`。
///
/// 这里能判的只有 URL 形状与**字面量**地址；域名解析发生在下载时（同样校验，
/// 并通过 DNS 钉住把校验结果用到连接上）。
pub fn parse_source_url(raw: &str) -> Result<Url, FetchError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(FetchError::InvalidUrl("missing"));
    }
    if raw.chars().count() > MAX_SOURCE_URL_CHARS {
        return Err(FetchError::InvalidUrl("too_long"));
    }
    let url = Url::parse(raw).map_err(|_| FetchError::InvalidUrl("malformed"))?;
    validate_url(&url)?;
    Ok(url)
}

fn validate_url(url: &Url) -> Result<(), FetchError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(FetchError::InvalidUrl("unsupported_scheme"));
    }
    // 带凭据的 URL 会把秘密写进 `plugins.source_ref`，而且没有安装器需要的用途。
    if !url.username().is_empty() || url.password().is_some() {
        return Err(FetchError::InvalidUrl("credentials_not_allowed"));
    }
    match url.host() {
        None => Err(FetchError::InvalidUrl("missing_host")),
        Some(Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.');
            if domain.is_empty() {
                return Err(FetchError::InvalidUrl("missing_host"));
            }
            // `localhost` 一律按回环处理（解析前就拒，连 DNS 都不发）。
            if domain.eq_ignore_ascii_case("localhost")
                || domain.to_ascii_lowercase().ends_with(".localhost")
            {
                return Err(FetchError::Blocked("loopback"));
            }
            Ok(())
        }
        Some(Host::Ipv4(ip)) => match blocked_ipv4_reason(ip) {
            Some(reason) => Err(FetchError::Blocked(reason)),
            None => Ok(()),
        },
        Some(Host::Ipv6(ip)) => match blocked_address_reason(IpAddr::V6(ip)) {
            Some(reason) => Err(FetchError::Blocked(reason)),
            None => Ok(()),
        },
    }
}

/// 一个地址的拒绝理由；`None` = 公网可路由地址。
#[must_use]
pub fn blocked_address_reason(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(ip) => blocked_ipv4_reason(ip),
        IpAddr::V6(ip) => {
            // IPv4-mapped 按内嵌 IPv4 判：`::ffff:127.0.0.1` 是回环。
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return blocked_ipv4_reason(mapped);
            }
            blocked_ipv6_reason(ip)
        }
    }
}

fn blocked_ipv4_reason(ip: Ipv4Addr) -> Option<&'static str> {
    if ip.is_unspecified() {
        return Some("unspecified");
    }
    if ip.is_loopback() {
        return Some("loopback");
    }
    if ip.is_multicast() {
        return Some("multicast");
    }
    if ip.is_broadcast() {
        return Some("broadcast");
    }
    if ip.is_link_local() {
        return Some("link_local");
    }
    if ip.is_private() {
        return Some("private");
    }
    if ip.is_documentation() {
        return Some("documentation");
    }
    let [a, b, c, _] = ip.octets();
    // 0.0.0.0/8「本网络」。（0.0.0.0 本身已在 unspecified 分支。）
    if a == 0 {
        return Some("reserved");
    }
    // 100.64.0.0/10 CGNAT（从外部访问运营商内网）。
    if a == 100 && (b & 0xc0) == 64 {
        return Some("reserved");
    }
    // 192.0.0.0/24（IETF 协议分配）与 192.88.99.0/24（6to4 relay）。
    if a == 192 && b == 0 && c == 0 {
        return Some("reserved");
    }
    if a == 192 && b == 88 && c == 99 {
        return Some("reserved");
    }
    // 198.18.0.0/15（基准测试）。
    if a == 198 && (b & 0xfe) == 18 {
        return Some("reserved");
    }
    // 240.0.0.0/4（保留，含 255.255.255.255；广播已在上面单独判）。
    if a >= 240 {
        return Some("reserved");
    }
    None
}

fn blocked_ipv6_reason(ip: Ipv6Addr) -> Option<&'static str> {
    if ip.is_unspecified() {
        return Some("unspecified");
    }
    if ip.is_loopback() {
        return Some("loopback");
    }
    if ip.is_multicast() {
        return Some("multicast");
    }
    if ip.is_unique_local() {
        return Some("unique_local");
    }
    if ip.is_unicast_link_local() {
        return Some("link_local");
    }
    let segments = ip.segments();
    // 2001:db8::/32 文档地址（RFC 3849）；3fff::/20 文档地址（RFC 9637）。
    if segments[0] == 0x2001 && segments[1] == 0x0db8 {
        return Some("documentation");
    }
    if segments[0] == 0x3fff && (segments[1] & 0xf000) == 0 {
        return Some("documentation");
    }
    // 2002::/16 6to4（内嵌 IPv4，判定会被绕过）。
    if segments[0] == 0x2002 {
        return Some("reserved");
    }
    // 2001:0::/32 Teredo（内嵌 IPv4）。
    if segments[0] == 0x2001 && segments[1] == 0 {
        return Some("reserved");
    }
    // 100::/64 discard-only。
    if segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0 {
        return Some("reserved");
    }
    // 64:ff9b::/96 与 64:ff9b:1::/48 NAT64（内嵌 IPv4）。
    if segments[0] == 0x0064 && segments[1] == 0xff9b {
        return Some("reserved");
    }
    // 2001:2::/48 基准测试；2001:10::/28 与 2001:20::/28 ORCHID。
    if segments[0] == 0x2001 && matches!(segments[1], 0x0002 | 0x0010 | 0x0020) {
        return Some("reserved");
    }
    // 只放行全球单播 2000::/3；其余（含已废弃的 IPv4-compatible `::a.b.c.d`）拒绝。
    if (segments[0] & 0xe000) != 0x2000 {
        return Some("reserved");
    }
    None
}

/// 从 URL 路径取一个文件名给归档格式识别用（`plugin.zip` / `plugin.tar.gz`）。
///
/// 取不到（以 `/` 结尾 / 空段）时返回 `None`；此时 `validate_package` 只能靠
/// 文件头 magic 识别格式，识别不出来就是 422 `invalid_archive`。
#[must_use]
pub(crate) fn filename_from_url(url: &Url) -> Option<String> {
    let segment = url.path_segments()?.next_back()?;
    if segment.is_empty() || segment.len() > 255 {
        return None;
    }
    Some(segment.to_owned())
}

/// 写进 `plugins.source_ref` 的来源描述：URL 去掉 query / fragment。
///
/// 预签名 URL 会把凭据放进 query（`?X-Amz-Signature=…`）；插件装好之后不需要
/// 再回源，所以没有理由把这类敏感串持久化进库。
#[must_use]
pub(crate) fn source_ref_from_url(url: &Url) -> String {
    // `AfterPath` = path 结束、query/fragment 之前（`BeforeQuery` 会把 `?` 也保留）。
    url[..url::Position::AfterPath].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(raw: &str) -> Url {
        Url::parse(raw).expect("测试 URL 必须能解析")
    }

    fn reason(raw: &str) -> &'static str {
        match parse_source_url(raw) {
            Err(FetchError::InvalidUrl(reason) | FetchError::Blocked(reason)) => reason,
            other => panic!("{raw} 应该被拒绝，实际: {other:?}"),
        }
    }

    #[test]
    fn accepts_http_and_https() {
        assert!(parse_source_url("https://example.com/plugin.zip").is_ok());
        assert!(parse_source_url("http://example.com/plugin.zip").is_ok());
        assert!(parse_source_url(" https://example.com/a.zip ").is_ok());
        assert!(parse_source_url("https://93.184.216.34/plugin.zip").is_ok());
        assert!(parse_source_url("https://[2606:4700:4700::1111]/p.zip").is_ok());
        assert!(parse_source_url("https://[::ffff:8.8.8.8]/p.zip").is_ok());
    }

    #[test]
    fn rejects_bad_shapes() {
        assert_eq!(reason(""), "missing");
        assert_eq!(reason("   "), "missing");
        assert_eq!(reason("not a url"), "malformed");
        assert_eq!(reason("ftp://example.com/p.zip"), "unsupported_scheme");
        assert_eq!(reason("file:///etc/passwd"), "unsupported_scheme");
        assert_eq!(
            reason("data:application/zip;base64,AAAA"),
            "unsupported_scheme"
        );
        assert_eq!(
            reason("https://user:pass@example.com/p.zip"),
            "credentials_not_allowed"
        );
        let long = format!("https://example.com/{}", "a".repeat(MAX_SOURCE_URL_CHARS));
        assert_eq!(reason(&long), "too_long");
    }

    #[test]
    fn rejects_loopback_and_private_literals() {
        for (raw, expected) in [
            ("http://127.0.0.1/p.zip", "loopback"),
            ("http://[::1]/p.zip", "loopback"),
            ("http://localhost/p.zip", "loopback"),
            ("http://api.localhost/p.zip", "loopback"),
            ("http://10.1.2.3/p.zip", "private"),
            ("http://172.16.0.1/p.zip", "private"),
            ("http://192.168.1.1/p.zip", "private"),
            ("http://169.254.169.254/latest/meta-data", "link_local"),
            ("http://[fe80::1]/p.zip", "link_local"),
            ("http://0.0.0.0/p.zip", "unspecified"),
            ("http://[::]/p.zip", "unspecified"),
            ("http://224.0.0.1/p.zip", "multicast"),
            ("http://[ff02::1]/p.zip", "multicast"),
            ("http://255.255.255.255/p.zip", "broadcast"),
            ("http://100.64.0.1/p.zip", "reserved"),
            ("http://[fc00::1]/p.zip", "unique_local"),
            ("http://[2001:db8::1]/p.zip", "documentation"),
            ("http://[2002:7f00:1::1]/p.zip", "reserved"),
            ("http://[2001:0:4136:e378::1]/p.zip", "reserved"),
            ("http://[::ffff:127.0.0.1]/p.zip", "loopback"),
            ("http://[::ffff:10.0.0.1]/p.zip", "private"),
        ] {
            assert_eq!(reason(raw), expected, "{raw}");
        }
    }

    #[test]
    fn classifies_public_addresses_as_allowed() {
        for raw in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            let ip: IpAddr = raw.parse().expect("测试地址");
            assert_eq!(blocked_address_reason(ip), None, "{raw}");
        }
        for raw in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "198.18.0.1",
            "240.0.0.1",
            "192.0.2.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "ff02::1",
            "2001:db8::1",
            "2002::1",
        ] {
            let ip: IpAddr = raw.parse().expect("测试地址");
            assert!(blocked_address_reason(ip).is_some(), "{raw}");
        }
    }

    #[test]
    fn filename_comes_from_the_last_path_segment() {
        assert_eq!(
            filename_from_url(&parsed("https://example.com/a/plugin.zip")).as_deref(),
            Some("plugin.zip")
        );
        assert_eq!(
            filename_from_url(&parsed("https://example.com/plugin.tar.gz?x=1")).as_deref(),
            Some("plugin.tar.gz")
        );
        assert_eq!(filename_from_url(&parsed("https://example.com/")), None);
        assert_eq!(filename_from_url(&parsed("https://example.com/a/")), None);
        assert_eq!(
            filename_from_url(&parsed("https://example.com/a/file")).as_deref(),
            Some("file")
        );
    }

    #[test]
    fn source_ref_drops_query_and_fragment() {
        // 预签名 URL 的凭据在 query；source_ref 只留 origin + path。
        assert_eq!(
            source_ref_from_url(&parsed(
                "https://example.com/a/plugin.zip?X-Amz-Signature=secret#x"
            )),
            "https://example.com/a/plugin.zip"
        );
        assert_eq!(
            source_ref_from_url(&parsed("https://example.com/a/plugin.zip")),
            "https://example.com/a/plugin.zip"
        );
    }

    #[test]
    fn size_limit_is_inclusive() {
        // 恰好 8 MiB 是合法包；8 MiB + 1 字节拒绝；加法溢出也拒绝。
        assert_eq!(
            checked_download_total(MAX_PACKAGE_BYTES - 1, 1).expect("恰好到上限"),
            MAX_PACKAGE_BYTES
        );
        assert!(matches!(
            checked_download_total(MAX_PACKAGE_BYTES, 1),
            Err(FetchError::TooLarge { .. })
        ));
        assert!(matches!(
            checked_download_total(usize::MAX, 1),
            Err(FetchError::TooLarge { .. })
        ));
    }

    #[test]
    fn content_length_over_limit_is_rejected_early() {
        assert!(!content_length_too_large(None));
        assert!(!content_length_too_large(Some(0)));
        assert!(!content_length_too_large(Some(
            u64::try_from(MAX_PACKAGE_BYTES).expect("8 MiB 在 u64 范围内")
        )));
        assert!(content_length_too_large(Some(
            u64::try_from(MAX_PACKAGE_BYTES + 1).expect("8 MiB + 1 在 u64 范围内")
        )));
    }

    #[test]
    fn timeouts_are_bounded() {
        // 总预算必须能兜住请求，建连预算必须更紧（否则建连错误会被总超时遮住）。
        assert!(CONNECT_TIMEOUT < FETCH_TIMEOUT);
        assert!(FETCH_TIMEOUT <= Duration::from_secs(10));
    }

    #[test]
    fn redirects_are_never_followed() {
        for status in [301, 302, 303, 307, 308] {
            let status = StatusCode::from_u16(status).expect("合法状态码");
            assert!(
                matches!(classify_response_status(status), Err(FetchError::Redirect)),
                "{status} 必须拒绝而不是跟随"
            );
        }
        for status in [StatusCode::OK, StatusCode::NO_CONTENT] {
            assert!(classify_response_status(status).is_ok(), "{status}");
        }
        for status in [StatusCode::NOT_FOUND, StatusCode::INTERNAL_SERVER_ERROR] {
            assert_eq!(
                classify_response_status(status),
                Err(FetchError::Status {
                    status: status.as_u16()
                }),
                "{status}"
            );
        }
    }

    #[test]
    fn fetch_errors_map_to_contract_codes() {
        let bad_url: ApiError = FetchError::InvalidUrl("unsupported_scheme").into();
        assert_eq!(bad_url.status(), StatusCode::BAD_REQUEST);
        assert_eq!(bad_url.detail_json()["code"], "invalid_source_url");
        assert_eq!(bad_url.detail_json()["reason"], "unsupported_scheme");

        let blocked: ApiError = FetchError::Blocked("loopback").into();
        assert_eq!(blocked.status(), StatusCode::BAD_REQUEST);
        assert_eq!(blocked.detail_json()["code"], "invalid_source_url");

        let too_large: ApiError = FetchError::TooLarge {
            limit: MAX_PACKAGE_BYTES,
        }
        .into();
        assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(too_large.detail_json()["code"], "upload_too_large");
        assert_eq!(
            too_large.detail_json()["limit_bytes"],
            u64::try_from(MAX_PACKAGE_BYTES).expect("8 MiB 在 u64 范围内")
        );

        for (err, expected_reason) in [
            (FetchError::Dns, "dns"),
            (FetchError::Connect, "connect"),
            (FetchError::Timeout, "timeout"),
            (FetchError::Redirect, "redirect"),
            (FetchError::Body, "body"),
        ] {
            let mapped: ApiError = err.into();
            assert_eq!(mapped.status(), StatusCode::BAD_GATEWAY);
            assert_eq!(mapped.detail_json()["code"], "fetch_failed");
            assert_eq!(mapped.detail_json()["reason"], expected_reason);
        }

        let status: ApiError = FetchError::Status { status: 404 }.into();
        assert_eq!(status.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(status.detail_json()["code"], "fetch_failed");
        assert_eq!(status.detail_json()["reason"], "upstream_status");
        assert_eq!(status.detail_json()["status"], 404);
    }

    #[test]
    fn fetch_error_display_never_contains_the_url() {
        let err = FetchError::Status { status: 500 };
        assert!(!err.to_string().contains("http"));
    }
}
