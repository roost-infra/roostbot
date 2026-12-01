//! 插件 URL 安装的来源下载（issue #255 + #312）：`POST /api/v1/plugins` 的
//! `{source_url}`。
//!
//! 下载本身是**不可信输入到本机网络的桥**，所以这里是安装器唯一的出站闸门：
//!
//! 1. **只认 https**，拒绝带凭据的 URL、空 host、超长 URL（> [`MAX_SOURCE_URL_CHARS`]）；
//! 2. **拒绝内网目标**：解析出的地址（字面量或 DNS 结果）只要命中回环 / 私网 /
//!    link-local / 未指定 / 组播 / 广播 / 保留 / 文档 / ULA，整名拒绝；IPv4-mapped
//!    IPv6 按内嵌的 IPv4 判；
//! 3. **DNS 钉住**：每跳都先自己解析一次，再把这批已校验的地址通过
//!    [`reqwest::ClientBuilder::resolve_to_addrs`] 钉给请求——校验与连接之间不再
//!    发生第二次解析，避免 DNS rebinding（解析器在两次查询间换答案）；
//! 4. **重定向逐跳校验**（[`reqwest::redirect::Policy::none`] + 手动循环）：禁用
//!    reqwest 的自动跟随，每一跳的 `Location` 都重新走 scheme / 目标地址 / DNS
//!    校验，最多 [`MAX_REDIRECTS`] 跳；不会跟到私网 / localhost；
//! 5. **不读代理环境变量**（[`reqwest::ClientBuilder::no_proxy`]）：代理会让我们
//!    校验过的目标地址失效（请求实际发往代理后由代理再解析）；
//! 6. **有界**：总超时 [`FETCH_TIMEOUT`]（DNS + 建连 + 读体），建连超时
//!    [`CONNECT_TIMEOUT`]，下载体积 ≤ [`MAX_SOURCE_PACKAGE_BYTES`]（先看
//!    `Content-Length`，再对流式字节逐块累加，绝不先收到内存再判）；
//! 7. **错误不泄上游**：给用户的错误只有稳定的 `code` / `reason`（必要时带状态
//!    码），上游响应体与 reqwest 的错误原文只进日志。
//!
//! forge URL（GitHub / GitLab / Codeberg / Bitbucket）在 [`resolve_source`] 里先
//! 归一化成对应站点的 archive 地址并解析出 `ref` / `subdir`；下载器只看最终
//! archive URL，不关心 forge 细节。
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
use serde_json::json;
use url::{Host, Url};

use crate::error::ApiError;

/// 一次下载的总超时：DNS 解析 + 建连 + 多跳重定向 + 读响应体共用这一个预算。
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// 建连超时。必须小于 [`FETCH_TIMEOUT`]，否则总超时先到、建连错误会被伪装成超时。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// 手动跟随重定向的最大跳数（GitHub / GitLab / Bitbucket 常见 1–2 跳：
/// archive 端点 → codeload / 对象存储）。
pub const MAX_REDIRECTS: usize = 5;

/// URL 下载的归档上限（issue #312）。multipart 上传仍用存储层的
/// [`roostbot_store::MAX_PACKAGE_BYTES`]（8 MiB）；forge 归档常带仓库包装目录，
/// 64 MiB 与解包上限 [`roostbot_store::MAX_UNPACKED_BYTES`] 对齐。
pub const MAX_SOURCE_PACKAGE_BYTES: usize = 64 * 1024 * 1024;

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
    /// 502 `fetch_failed`：重定向链异常（缺 `Location` / 非 https / 跳数超限）。
    /// 合法的重定向会逐跳校验后继续，不落到这个变体。
    #[error("来源重定向无法安全跟随")]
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
    let mut url = Url::parse(raw_url).map_err(|_| FetchError::InvalidUrl("malformed"))?;
    validate_url(&url)?;

    // 手动跟随重定向：reqwest 的 `Policy::none` 把每一跳交还给我们，这样
    // `Location` 也要重新过 scheme / 地址 / DNS 校验，不能借 3xx 跳到内网。
    for _ in 0..=MAX_REDIRECTS {
        let response = send_checked(&url).await?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .ok_or(FetchError::Redirect)?
                .to_str()
                .map_err(|_| FetchError::Redirect)?;
            url = redirect_target(&url, location)?;
            continue;
        }
        classify_response_status(status)?;
        // 先看声明的长度：明显超限的响应不必开始读体。
        if content_length_too_large(response.content_length()) {
            return Err(FetchError::TooLarge {
                limit: MAX_SOURCE_PACKAGE_BYTES,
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
        return Ok(bytes);
    }
    // 跳出循环说明最后一跳仍是 3xx：按不可安全跟随的重定向处理。
    Err(FetchError::Redirect)
}

/// 对一次（已校验的）目标和它的地址做 DNS 钉住，然后发出 GET。
///
/// 每一跳都重建 client：重定向后的 host 必须重新解析并重新校验，不能复用上一跳
/// 的钉住表。
async fn send_checked(url: &Url) -> Result<reqwest::Response, FetchError> {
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
        // 自动跟随会把"校验下一跳"的机会交还 reqwest；这里只拿到 3xx，自己处理。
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

    client.get(url.clone()).send().await.map_err(map_send_error)
}

/// 解析并校验一跳重定向：相对地址按当前 URL 解析，目标必须仍是 https 且是公网
/// 字面量（域名会在 [`send_checked`] 里再做 DNS 校验与钉住）。
fn redirect_target(current: &Url, location: &str) -> Result<Url, FetchError> {
    let next = current.join(location).map_err(|_| FetchError::Redirect)?;
    validate_url(&next)?;
    Ok(next)
}

/// 响应状态码的判定：3xx 视为不可直接使用的重定向（正常路径已在
/// [`download_inner`] 里逐跳处理），非 2xx 记状态码。
///
/// 独立成纯函数是为了能在单测里覆盖"上游错误分类"，不需要真实上游。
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
    content_length.is_some_and(|length| length > MAX_SOURCE_PACKAGE_BYTES as u64)
}

/// 流式累加的体积预算：恰好 [`MAX_SOURCE_PACKAGE_BYTES`] 合法，多 1 字节就 413。
fn checked_download_total(current: usize, incoming: usize) -> Result<usize, FetchError> {
    let total = current.checked_add(incoming).ok_or(FetchError::TooLarge {
        limit: MAX_SOURCE_PACKAGE_BYTES,
    })?;
    if total > MAX_SOURCE_PACKAGE_BYTES {
        return Err(FetchError::TooLarge {
            limit: MAX_SOURCE_PACKAGE_BYTES,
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

/// 用户提交来源归一化后的下载计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSource {
    /// 用户原始 URL（已通过形状 / 字面量地址校验），写 `source_ref` 用。
    pub source_url: Url,
    /// 实际下载的归档地址：forge URL 会换成本站的 archive 端点。
    pub download_url: Url,
    /// 归档格式提示；真正的格式判定仍以文件头 magic 为准。
    pub filename: Option<String>,
    /// 归档内要选中的子树：显式 `#subdir=` 优先，其次是 tree URL 的 path。
    pub subdir: Option<String>,
}

/// 把用户 URL 归一化成可下载的归档地址，并解析出 `subdir`（issue #312）。
///
/// - GitHub / GitLab / Codeberg / Bitbucket 的 repo / tree URL → 对应站点的
///   archive 端点；裸 repo 用 `HEAD`（默认分支）；
/// - 已经指向 `.zip` / `.tar.gz` / `.tgz` 的 URL（含 forge 的 release / archive
///   资源）原样下载，不做 forge 归一化；
/// - 其他 host 原样下载（与既有行为一致）；
/// - forge 上无法识别的路径（例如 GitHub 的 `blob` 页面）返回
///   [`FetchError::InvalidUrl`]，不再把 HTML 当归档下载。
pub fn resolve_source(raw: &str) -> Result<ResolvedSource, FetchError> {
    let source_url = parse_source_url(raw)?;
    let explicit_subdir = subdir_from_fragment(&source_url);
    // 先按 forge 形状识别：tree URL 的目录名可能恰好以 `.zip` 结尾，不能让它
    // 被"直接归档"分支吃掉。只有 forge 形状认不出、且路径确实像归档时才直连。
    let (archive_url, tree_subdir) = match forge_kind(&source_url) {
        Some(forge) => match forge_archive_url(forge, &source_url) {
            Ok(archive) => archive,
            Err(FetchError::InvalidUrl("unsupported_forge_path"))
                if has_archive_extension(&source_url) =>
            {
                (source_url.clone(), None)
            }
            Err(err) => return Err(err),
        },
        None => (source_url.clone(), None),
    };
    let mut download_url = archive_url;
    // fragment 只用于 `#subdir=`，不能带到 HTTP 请求 / `filename` 解析里。
    download_url.set_fragment(None);
    Ok(ResolvedSource {
        filename: filename_from_url(&download_url),
        subdir: explicit_subdir.or(tree_subdir),
        source_url,
        download_url,
    })
}

fn validate_url(url: &Url) -> Result<(), FetchError> {
    // 插件包会落进运行时；明文 HTTP 可以被中间人替换。安装器只接受 https
    // （forge 的 archive 端点、逐跳重定向目标同样适用）。
    if url.scheme() != "https" {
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

// ---------------------------------------------------------------- forge URL 归一化

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forge {
    Github,
    Gitlab,
    Codeberg,
    Bitbucket,
}

fn forge_kind(url: &Url) -> Option<Forge> {
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    match host.as_str() {
        "github.com" | "www.github.com" => Some(Forge::Github),
        "gitlab.com" | "www.gitlab.com" => Some(Forge::Gitlab),
        "codeberg.org" | "www.codeberg.org" => Some(Forge::Codeberg),
        "bitbucket.org" | "www.bitbucket.org" => Some(Forge::Bitbucket),
        _ => None,
    }
}

fn forge_archive_url(forge: Forge, url: &Url) -> Result<(Url, Option<String>), FetchError> {
    let segments = forge_path_segments(url);
    match forge {
        Forge::Github => github_archive(&segments),
        Forge::Gitlab => gitlab_archive(&segments),
        Forge::Codeberg => codeberg_archive(&segments),
        Forge::Bitbucket => bitbucket_archive(&segments),
    }
}

fn forge_path_segments(url: &Url) -> Vec<&str> {
    url.path_segments()
        .map(|segments| segments.filter(|segment| !segment.is_empty()).collect())
        .unwrap_or_default()
}

/// 直接指向归档的 URL：不经过 forge 归一化（release 资源、codeload 等）。
fn has_archive_extension(url: &Url) -> bool {
    url.path_segments()
        .and_then(|mut segments| segments.next_back())
        .is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            name.ends_with(".zip") || name.ends_with(".tar.gz") || name.ends_with(".tgz")
        })
}

fn subdir_from_fragment(url: &Url) -> Option<String> {
    let value = url.fragment()?.strip_prefix("subdir=")?;
    let value = value.trim().trim_matches('/');
    (!value.is_empty()).then(|| value.to_owned())
}

fn joined_subdir(segments: &[&str]) -> Option<String> {
    let subdir = segments.join("/");
    (!subdir.is_empty()).then_some(subdir)
}

fn strip_git_suffix(repo: &str) -> &str {
    repo.strip_suffix(".git").unwrap_or(repo)
}

fn build_https_url(base: &str, segments: &[String]) -> Result<Url, FetchError> {
    let mut url = Url::parse(base).map_err(|_| FetchError::InvalidUrl("malformed"))?;
    url.path_segments_mut()
        .map_err(|()| FetchError::InvalidUrl("invalid_host"))?
        .extend(segments);
    validate_url(&url)?;
    Ok(url)
}

/// `https://github.com/{owner}/{repo}` / `.../tree/{ref}/{path...}`。
fn github_archive(segments: &[&str]) -> Result<(Url, Option<String>), FetchError> {
    if segments.len() == 2 {
        let archive = build_https_url(
            "https://github.com",
            &[
                segments[0].to_owned(),
                strip_git_suffix(segments[1]).to_owned(),
                "archive".to_owned(),
                "HEAD.tar.gz".to_owned(),
            ],
        )?;
        return Ok((archive, None));
    }
    if segments.len() >= 4 && segments[2] == "tree" {
        let reference = segments[3];
        let archive = build_https_url(
            "https://github.com",
            &[
                segments[0].to_owned(),
                strip_git_suffix(segments[1]).to_owned(),
                "archive".to_owned(),
                format!("{reference}.tar.gz"),
            ],
        )?;
        return Ok((archive, joined_subdir(&segments[4..])));
    }
    Err(FetchError::InvalidUrl("unsupported_forge_path"))
}

/// `https://gitlab.com/{group}/{repo}/-/tree/{ref}/{path...}`（允许子组）。
fn gitlab_archive(segments: &[&str]) -> Result<(Url, Option<String>), FetchError> {
    let Some(marker) = segments.iter().position(|segment| *segment == "-") else {
        if segments.len() < 2 {
            return Err(FetchError::InvalidUrl("unsupported_forge_path"));
        }
        let project_name = strip_git_suffix(segments[segments.len() - 1]).to_owned();
        let mut parts: Vec<String> = segments
            .iter()
            .map(|segment| (*segment).to_owned())
            .collect();
        strip_git_suffix_from_last(&mut parts);
        parts.extend([
            "-".to_owned(),
            "archive".to_owned(),
            "HEAD".to_owned(),
            format!("{project_name}-HEAD.tar.gz"),
        ]);
        return Ok((build_https_url("https://gitlab.com", &parts)?, None));
    };
    if marker < 2 || segments.get(marker + 1) != Some(&"tree") {
        return Err(FetchError::InvalidUrl("unsupported_forge_path"));
    }
    let reference_index = marker + 2;
    let Some(reference) = segments.get(reference_index).copied() else {
        return Err(FetchError::InvalidUrl("unsupported_forge_path"));
    };
    let project_name = strip_git_suffix(segments[marker - 1]).to_owned();
    let mut parts: Vec<String> = segments[..marker]
        .iter()
        .map(|segment| (*segment).to_owned())
        .collect();
    strip_git_suffix_from_last(&mut parts);
    parts.extend([
        "-".to_owned(),
        "archive".to_owned(),
        reference.to_owned(),
        format!("{project_name}-{reference}.tar.gz"),
    ]);
    let subdir = joined_subdir(&segments[reference_index + 1..]);
    Ok((build_https_url("https://gitlab.com", &parts)?, subdir))
}

fn strip_git_suffix_from_last(parts: &mut [String]) {
    if let Some(last) = parts.last_mut() {
        let stripped = strip_git_suffix(last).to_owned();
        *last = stripped;
    }
}

/// `https://codeberg.org/{owner}/{repo}` /
/// `.../src/{branch|tag|commit}/{ref}/{path...}`。
fn codeberg_archive(segments: &[&str]) -> Result<(Url, Option<String>), FetchError> {
    if segments.len() == 2 {
        let archive = build_https_url(
            "https://codeberg.org",
            &[
                segments[0].to_owned(),
                strip_git_suffix(segments[1]).to_owned(),
                "archive".to_owned(),
                "HEAD.tar.gz".to_owned(),
            ],
        )?;
        return Ok((archive, None));
    }
    if segments.len() >= 5
        && segments[2] == "src"
        && matches!(segments[3], "branch" | "tag" | "commit")
    {
        let reference = segments[4];
        let archive = build_https_url(
            "https://codeberg.org",
            &[
                segments[0].to_owned(),
                strip_git_suffix(segments[1]).to_owned(),
                "archive".to_owned(),
                format!("{reference}.tar.gz"),
            ],
        )?;
        return Ok((archive, joined_subdir(&segments[5..])));
    }
    Err(FetchError::InvalidUrl("unsupported_forge_path"))
}

/// `https://bitbucket.org/{owner}/{repo}` / `.../src/{ref}/{path...}`。
fn bitbucket_archive(segments: &[&str]) -> Result<(Url, Option<String>), FetchError> {
    if segments.len() == 2 {
        let archive = build_https_url(
            "https://bitbucket.org",
            &[
                segments[0].to_owned(),
                strip_git_suffix(segments[1]).to_owned(),
                "get".to_owned(),
                "HEAD.tar.gz".to_owned(),
            ],
        )?;
        return Ok((archive, None));
    }
    if segments.len() >= 4 && segments[2] == "src" {
        let reference = segments[3];
        let archive = build_https_url(
            "https://bitbucket.org",
            &[
                segments[0].to_owned(),
                strip_git_suffix(segments[1]).to_owned(),
                "get".to_owned(),
                format!("{reference}.tar.gz"),
            ],
        )?;
        return Ok((archive, joined_subdir(&segments[4..])));
    }
    Err(FetchError::InvalidUrl("unsupported_forge_path"))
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
    fn accepts_https_only() {
        assert!(parse_source_url("https://example.com/plugin.zip").is_ok());
        assert!(parse_source_url(" https://example.com/a.zip ").is_ok());
        assert!(parse_source_url("https://93.184.216.34/plugin.zip").is_ok());
        assert!(parse_source_url("https://[2606:4700:4700::1111]/p.zip").is_ok());
        assert!(parse_source_url("https://[::ffff:8.8.8.8]/p.zip").is_ok());
        // 明文 HTTP 可以被中间人替换插件包：安装器只收 https。
        assert_eq!(
            reason("http://example.com/plugin.zip"),
            "unsupported_scheme"
        );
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
            ("https://127.0.0.1/p.zip", "loopback"),
            ("https://[::1]/p.zip", "loopback"),
            ("https://localhost/p.zip", "loopback"),
            ("https://api.localhost/p.zip", "loopback"),
            ("https://10.1.2.3/p.zip", "private"),
            ("https://172.16.0.1/p.zip", "private"),
            ("https://192.168.1.1/p.zip", "private"),
            ("https://169.254.169.254/latest/meta-data", "link_local"),
            ("https://[fe80::1]/p.zip", "link_local"),
            ("https://0.0.0.0/p.zip", "unspecified"),
            ("https://[::]/p.zip", "unspecified"),
            ("https://224.0.0.1/p.zip", "multicast"),
            ("https://[ff02::1]/p.zip", "multicast"),
            ("https://255.255.255.255/p.zip", "broadcast"),
            ("https://100.64.0.1/p.zip", "reserved"),
            ("https://[fc00::1]/p.zip", "unique_local"),
            ("https://[2001:db8::1]/p.zip", "documentation"),
            ("https://[2002:7f00:1::1]/p.zip", "reserved"),
            ("https://[2001:0:4136:e378::1]/p.zip", "reserved"),
            ("https://[::ffff:127.0.0.1]/p.zip", "loopback"),
            ("https://[::ffff:10.0.0.1]/p.zip", "private"),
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
        // 恰好 64 MiB 是合法包；64 MiB + 1 字节拒绝；加法溢出也拒绝。
        assert_eq!(
            checked_download_total(MAX_SOURCE_PACKAGE_BYTES - 1, 1).expect("恰好到上限"),
            MAX_SOURCE_PACKAGE_BYTES
        );
        assert!(matches!(
            checked_download_total(MAX_SOURCE_PACKAGE_BYTES, 1),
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
            u64::try_from(MAX_SOURCE_PACKAGE_BYTES).expect("64 MiB 在 u64 范围内")
        )));
        assert!(content_length_too_large(Some(
            u64::try_from(MAX_SOURCE_PACKAGE_BYTES + 1).expect("64 MiB + 1 在 u64 范围内")
        )));
    }

    #[test]
    fn timeouts_are_bounded() {
        // 总预算必须能兜住请求，建连预算必须更紧（否则建连错误会被总超时遮住）。
        assert!(CONNECT_TIMEOUT < FETCH_TIMEOUT);
        assert_eq!(FETCH_TIMEOUT, Duration::from_secs(30));
    }

    #[test]
    fn redirect_statuses_are_classified_but_not_auto_followed() {
        // `download_inner` 自己处理 3xx；这个纯函数只兜住"漏网的 3xx"。
        for status in [301, 302, 303, 307, 308] {
            let status = StatusCode::from_u16(status).expect("合法状态码");
            assert!(
                matches!(classify_response_status(status), Err(FetchError::Redirect)),
                "{status} 必须拒绝而不是交给 reqwest 跟随"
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
    fn redirect_targets_are_revalidated() {
        let base = parsed("https://example.com/path/plugin.zip");
        // 相对 Location 按当前 URL 解析。
        assert_eq!(
            redirect_target(&base, "/a/plugin.zip").expect("相对重定向"),
            parsed("https://example.com/a/plugin.zip")
        );
        // 跨 host（GitHub archive → codeload）允许，但仍必须是 https。
        assert_eq!(
            redirect_target(&base, "https://codeload.github.com/o/r/tar.gz/main")
                .expect("跨 host 重定向"),
            parsed("https://codeload.github.com/o/r/tar.gz/main")
        );
        // 降级到 http、跳内网、坏 Location 全部拒绝。
        assert_eq!(
            redirect_target(&base, "http://example.com/plugin.zip"),
            Err(FetchError::InvalidUrl("unsupported_scheme"))
        );
        assert_eq!(
            redirect_target(&base, "https://127.0.0.1/plugin.zip"),
            Err(FetchError::Blocked("loopback"))
        );
        assert_eq!(
            redirect_target(&base, "https://10.0.0.1/plugin.zip"),
            Err(FetchError::Blocked("private"))
        );
        assert_eq!(
            redirect_target(&base, "https://[::1]/plugin.zip"),
            Err(FetchError::Blocked("loopback"))
        );
        assert_eq!(
            redirect_target(&base, "http://[::1"),
            Err(FetchError::Redirect)
        );
    }

    fn resolved(raw: &str) -> ResolvedSource {
        resolve_source(raw).expect("测试来源必须能解析")
    }

    #[test]
    fn github_tree_url_becomes_archive_plus_subdir() {
        let source =
            resolved("https://github.com/roost-infra/roostbot/tree/main/assets/plugins/a-share");
        assert_eq!(
            source.download_url.as_str(),
            "https://github.com/roost-infra/roostbot/archive/main.tar.gz"
        );
        assert_eq!(source.subdir.as_deref(), Some("assets/plugins/a-share"));
        assert_eq!(source.filename.as_deref(), Some("main.tar.gz"));
        assert_eq!(
            source.source_url.as_str(),
            "https://github.com/roost-infra/roostbot/tree/main/assets/plugins/a-share"
        );

        // tree 的目录名恰好以 .zip 结尾时仍按 tree 归一化，而不是直连 HTML。
        let zipped = resolved("https://github.com/owner/repo/tree/main/plugins/foo.zip");
        assert_eq!(
            zipped.download_url.as_str(),
            "https://github.com/owner/repo/archive/main.tar.gz"
        );
        assert_eq!(zipped.subdir.as_deref(), Some("plugins/foo.zip"));
    }

    #[test]
    fn gitlab_tree_url_becomes_archive_plus_subdir() {
        let source = resolved("https://gitlab.com/group/sub/repo/-/tree/main/plugins/foo");
        assert_eq!(
            source.download_url.as_str(),
            "https://gitlab.com/group/sub/repo/-/archive/main/repo-main.tar.gz"
        );
        assert_eq!(source.subdir.as_deref(), Some("plugins/foo"));

        let bare = resolved("https://gitlab.com/group/sub/repo");
        assert_eq!(
            bare.download_url.as_str(),
            "https://gitlab.com/group/sub/repo/-/archive/HEAD/repo-HEAD.tar.gz"
        );
        assert_eq!(bare.subdir, None);
    }

    #[test]
    fn codeberg_tree_url_becomes_archive_plus_subdir() {
        let source = resolved("https://codeberg.org/owner/repo/src/branch/main/plugins/foo");
        assert_eq!(
            source.download_url.as_str(),
            "https://codeberg.org/owner/repo/archive/main.tar.gz"
        );
        assert_eq!(source.subdir.as_deref(), Some("plugins/foo"));
        assert_eq!(source.filename.as_deref(), Some("main.tar.gz"));

        let tag = resolved("https://codeberg.org/owner/repo/src/tag/v1.2.0");
        assert_eq!(
            tag.download_url.as_str(),
            "https://codeberg.org/owner/repo/archive/v1.2.0.tar.gz"
        );
        assert_eq!(tag.subdir, None);
    }

    #[test]
    fn bitbucket_tree_url_becomes_archive_plus_subdir() {
        let source = resolved("https://bitbucket.org/owner/repo/src/main/plugins/foo");
        assert_eq!(
            source.download_url.as_str(),
            "https://bitbucket.org/owner/repo/get/main.tar.gz"
        );
        assert_eq!(source.subdir.as_deref(), Some("plugins/foo"));
    }

    #[test]
    fn bare_repositories_use_head_default_branch() {
        for (raw, expected) in [
            (
                "https://github.com/owner/repo",
                "https://github.com/owner/repo/archive/HEAD.tar.gz",
            ),
            (
                "https://github.com/owner/repo.git",
                "https://github.com/owner/repo/archive/HEAD.tar.gz",
            ),
            (
                "https://codeberg.org/owner/repo",
                "https://codeberg.org/owner/repo/archive/HEAD.tar.gz",
            ),
            (
                "https://bitbucket.org/owner/repo",
                "https://bitbucket.org/owner/repo/get/HEAD.tar.gz",
            ),
        ] {
            let source = resolved(raw);
            assert_eq!(source.download_url.as_str(), expected, "{raw}");
            assert_eq!(source.subdir, None, "{raw}");
        }
    }

    #[test]
    fn fragment_subdir_wins_over_tree_path() {
        let source =
            resolved("https://github.com/owner/repo/tree/main/plugins/foo#subdir=packages/bar");
        assert_eq!(
            source.download_url.as_str(),
            "https://github.com/owner/repo/archive/main.tar.gz"
        );
        assert_eq!(source.subdir.as_deref(), Some("packages/bar"));
        // fragment 不进 HTTP 请求，也不进 source_ref（由调用方裁剪）。
        assert!(source.download_url.fragment().is_none());
    }

    #[test]
    fn direct_archive_urls_are_downloaded_as_is() {
        for raw in [
            "https://example.com/plugins/p.zip?X-Amz-Signature=secret",
            "https://example.com/plugins/p.tar.gz",
            "https://example.com/plugins/p.tgz",
            "https://github.com/owner/repo/archive/refs/heads/main.tar.gz",
            "https://github.com/owner/repo/releases/download/v1/pack.zip",
            "https://codeload.github.com/owner/repo/tar.gz/main",
        ] {
            let source = resolved(raw);
            assert_eq!(source.download_url.as_str(), raw, "{raw}");
            assert_eq!(source.subdir, None, "{raw}");
        }

        let fragment = resolved("https://example.com/bundle.zip#subdir=two");
        assert_eq!(
            fragment.download_url.as_str(),
            "https://example.com/bundle.zip"
        );
        assert_eq!(fragment.subdir.as_deref(), Some("two"));
    }

    #[test]
    fn forge_html_and_unknown_paths_are_rejected() {
        for raw in [
            "https://github.com/owner/repo/blob/main/plugin.json",
            "https://github.com/owner/repo/issues",
            "https://github.com/owner",
            "https://gitlab.com/group/repo/-/blob/main/plugin.json",
            "https://codeberg.org/owner/repo/src/branch",
            "https://bitbucket.org/owner/repo/commits/main",
        ] {
            match resolve_source(raw) {
                Err(FetchError::InvalidUrl("unsupported_forge_path")) => {}
                other => panic!("{raw} 应该被拒绝，实际: {other:?}"),
            }
        }
    }

    #[test]
    fn forge_urls_still_go_through_ssrf_checks() {
        assert_eq!(
            resolve_source("https://127.0.0.1/owner/repo"),
            Err(FetchError::Blocked("loopback"))
        );
        assert_eq!(
            resolve_source("http://github.com/owner/repo"),
            Err(FetchError::InvalidUrl("unsupported_scheme"))
        );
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
            limit: MAX_SOURCE_PACKAGE_BYTES,
        }
        .into();
        assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(too_large.detail_json()["code"], "upload_too_large");
        assert_eq!(
            too_large.detail_json()["limit_bytes"],
            u64::try_from(MAX_SOURCE_PACKAGE_BYTES).expect("64 MiB 在 u64 范围内")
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
