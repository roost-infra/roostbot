//! GitHub REST 实现（`reqwest`）。不新增 HTTP 栈：与仓库其它集成共用 workspace 的 reqwest。
//!
//! 认证方式：调用方传 Bearer token（OAuth / fine-grained PAT / 安装 token 都可以）。
//! GitHub App 的 JWT 签发不在本阶段（见 ADR 0041 的"何时重估"）。

use async_trait::async_trait;
use reqwest::header::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    CheckRun, CheckRuns, CodingError, GitHubApi, NewComment, NewPullRequest, PostedComment,
    PullRequest, PullRequestFile, RepoSlug, ReviewComment, Viewer, git::validate_branch_name,
    validate_pr_state,
};

/// 部署配置：GitHub API 基地址（企业版 / 契约测试的本地假上游）。
pub const API_BASE_URL_ENV: &str = "ROOSTBOT_GITHUB_API_BASE_URL";

/// 默认 GitHub.com REST 基地址。
pub const DEFAULT_API_BASE_URL: &str = "https://api.github.com";

/// 单次调用最多取多少个 PR / 文件 / 评论（GitHub 的 per_page 上限）。
const PAGE_SIZE: usize = 100;
/// 评论正文上限：与本地 code review 的口径一致，避免把整篇文档塞进 PR 评论。
const MAX_COMMENT_CHARS: usize = 10_000;
/// PR 标题 / 正文上限（GitHub 的宽松口径，主要防呆）。
const MAX_PR_TITLE_CHARS: usize = 256;
const MAX_PR_BODY_CHARS: usize = 30_000;
/// HTTP 超时。连接器是交互式路径，宁可快速失败。
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// GitHub 凭据（App / PAT / installation token）允许发往的基地址。
///
/// HTTPS 一律允许；明文 HTTP **只允许回环 IP 字面量**（`127.0.0.0/8` / `::1`，
/// 契约测试 / 本地假上游）。不接受 `localhost` 等需要解析的主机名（hosts /
/// 解析器可能把它指到非回环地址）。App 传输与只读 PR / 评论客户端共用这一条
/// 规则，避免两处协议检查分叉。
pub(crate) fn base_url_allows_credentials(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    match url.scheme() {
        "https" => true,
        "http" => url.host_str().is_some_and(is_loopback_ip_literal),
        _ => false,
    }
}

/// 基地址是明文 `http://` 且主机是回环 IP 字面量（契约测试 / 本地假上游）。
///
/// 这类上游必须直连、不能继承远程代理：代理会把带 `Authorization` 的明文
/// 首跳请求转发到远端。只认 IP 字面量，不接受 `localhost` 等需要解析的主机名。
pub(crate) fn is_loopback_http_base(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    url.scheme() == "http" && url.host_str().is_some_and(is_loopback_ip_literal)
}

/// 只认回环 IP 字面量；不做任何 DNS 解析，避免 `localhost` 被 hosts 劫持。
pub(crate) fn is_loopback_ip_literal(host: &str) -> bool {
    let host = host.trim_matches(|c| c == '[' || c == ']');
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|addr| addr.is_loopback())
}

/// 真实 GitHub REST 客户端。
#[derive(Debug, Clone)]
pub struct HttpGitHubApi {
    /// 构建失败时为 `None`：`call` 返回错误，不回退到默认客户端（默认客户端
    /// 会继承远程代理，可能把 Bearer 凭据发给代理）。
    client: Option<reqwest::Client>,
    base_url: String,
}

impl HttpGitHubApi {
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        let base_url = base_url
            .into()
            .trim()
            .trim_end_matches('/')
            .trim()
            .to_owned();
        let base_url = if base_url.is_empty() {
            DEFAULT_API_BASE_URL.to_owned()
        } else {
            base_url
        };
        let mut builder = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .user_agent("roostbot-coding");
        if is_loopback_http_base(&base_url) {
            // 明文回环上游必须直连：远程代理会把 Bearer 凭据转发出去。
            builder = builder.no_proxy();
        }
        let client = builder.build().ok();
        Self { client, base_url }
    }

    /// 从环境变量读取基地址；未配置时是 github.com。
    #[must_use]
    pub fn from_env() -> Self {
        let base = std::env::var(API_BASE_URL_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_API_BASE_URL.to_owned());
        Self::new(base)
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn call(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, CodingError> {
        if token.trim().is_empty() {
            return Err(CodingError::Unauthorized);
        }
        if !base_url_allows_credentials(&self.base_url) {
            let base_url = &self.base_url;
            return Err(CodingError::Unavailable(format!(
                "{API_BASE_URL_ENV} 必须使用 HTTPS；明文 HTTP 只允许回环 IP 字面量（当前 {base_url}）"
            )));
        }
        let Some(client) = self.client.as_ref() else {
            return Err(CodingError::Unavailable(
                "GitHub HTTP 客户端构造失败".to_owned(),
            ));
        };
        let mut request = client
            .request(method, format!("{}{}", self.base_url, path))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.map_err(|err| {
            CodingError::Unavailable(format!("连接 GitHub 失败: {}", err.without_url()))
        })?;
        let status = response.status();
        let headers = response.headers().clone();
        let text = response
            .text()
            .await
            .map_err(|err| CodingError::Unavailable(format!("读取 GitHub 回包失败: {err}")))?;

        if status.is_success() {
            if text.trim().is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_str(&text)
                .map_err(|err| CodingError::InvalidResponse(format!("JSON 解析失败: {err}")));
        }

        let message = error_message(&text);
        match status.as_u16() {
            401 => Err(CodingError::Unauthorized),
            403 if is_rate_limited(&headers)
                || is_secondary_rate_limited(&headers)
                || looks_like_secondary_rate_limit(&message)
                || is_abuse_or_secondary_limit(&text) =>
            {
                Err(CodingError::RateLimited {
                    retry_after_secs: retry_after_secs(&headers),
                })
            }
            403 => Err(CodingError::Forbidden(message)),
            404 => Err(CodingError::NotFound),
            409 => Err(CodingError::Conflict(message)),
            // 422 是 GitHub 的请求校验失败（如 PR 的 base 分支不存在）；少数是
            // 反滥用限制，不能当成参数错误让调用方改请求。
            422 if is_abuse_or_secondary_limit(&text) => Err(CodingError::RateLimited {
                retry_after_secs: retry_after_secs(&headers),
            }),
            422 => Err(CodingError::InvalidRequest(message)),
            429 => Err(CodingError::RateLimited {
                retry_after_secs: retry_after_secs(&headers),
            }),
            code => Err(CodingError::Unavailable(format!(
                "GitHub 返回 {code}: {message}"
            ))),
        }
    }

    async fn get(&self, token: &str, path: &str) -> Result<Value, CodingError> {
        self.call(token, reqwest::Method::GET, path, None).await
    }
}

pub(crate) fn error_message(text: &str) -> String {
    let parsed = serde_json::from_str::<Value>(text).ok();
    let message = parsed
        .as_ref()
        .and_then(|value| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(text)
        .trim();
    let mut message = message.chars().take(300).collect::<String>();
    if message.is_empty() {
        "上游没有给出错误说明".clone_into(&mut message);
    }
    message
}

pub(crate) fn is_rate_limited(headers: &HeaderMap) -> bool {
    headers
        .get("x-ratelimit-remaining")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim() == "0")
}

/// 二级限流（abuse detection）可能返回 403 + `Retry-After`，而主额度不为 0。
pub(crate) fn is_secondary_rate_limited(headers: &HeaderMap) -> bool {
    headers.contains_key(reqwest::header::RETRY_AFTER)
}

/// 二级限流不保证带 `Retry-After`，有时只在 message 里写明。
pub(crate) fn looks_like_secondary_rate_limit(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("secondary rate limit") || message.contains("abuse detection")
}

/// GitHub 把二级限流 / 反滥用放在 403 / 422 的顶层 `message` 里（没有限流头）。
/// 只看顶层 message：`errors` 里可能出现用户输入（例如分支名 `spam-fix`），不能
/// 因此把普通校验失败误判成限流。
fn is_abuse_or_secondary_limit(text: &str) -> bool {
    let message = serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| text.to_owned());
    let lower = message.to_ascii_lowercase();
    lower.contains("secondary rate limit") || lower.contains("abuse") || lower.contains("spam")
}

pub(crate) fn retry_after_secs(headers: &HeaderMap) -> u64 {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(60)
        .max(1)
}

// ---------------------------------------------------------------- 原始回包

#[derive(Debug, Deserialize)]
struct RawUser {
    login: String,
}

#[derive(Debug, Deserialize)]
struct RawRef {
    #[serde(rename = "ref")]
    ref_name: String,
    sha: String,
}

#[derive(Debug, Deserialize)]
struct RawPullRequest {
    number: u64,
    title: String,
    state: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    user: Option<RawUser>,
    #[serde(default)]
    body: Option<String>,
    head: RawRef,
    base: RawRef,
    html_url: String,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    merged_at: Option<String>,
}

impl From<RawPullRequest> for PullRequest {
    fn from(raw: RawPullRequest) -> Self {
        Self {
            number: raw.number,
            title: raw.title,
            state: raw.state,
            draft: raw.draft,
            author: raw.user.map(|user| user.login),
            body: raw.body,
            head_ref: raw.head.ref_name,
            head_sha: raw.head.sha,
            base_ref: raw.base.ref_name,
            html_url: raw.html_url,
            created_at: raw.created_at,
            updated_at: raw.updated_at,
            merged_at: raw.merged_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawFile {
    filename: String,
    #[serde(default)]
    previous_filename: Option<String>,
    status: String,
    #[serde(default)]
    additions: u32,
    #[serde(default)]
    deletions: u32,
    #[serde(default)]
    changes: u32,
    #[serde(default)]
    patch: Option<String>,
}

impl From<RawFile> for PullRequestFile {
    fn from(raw: RawFile) -> Self {
        Self {
            path: raw.filename,
            previous_path: raw.previous_filename,
            status: raw.status,
            additions: raw.additions,
            deletions: raw.deletions,
            changes: raw.changes,
            patch: raw.patch,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawComment {
    id: u64,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    original_line: Option<u32>,
    #[serde(default)]
    side: Option<String>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    user: Option<RawUser>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    in_reply_to_id: Option<u64>,
}

impl From<RawComment> for ReviewComment {
    fn from(raw: RawComment) -> Self {
        Self {
            id: raw.id,
            path: raw.path,
            line: raw.line,
            original_line: raw.original_line,
            side: raw.side,
            body: raw.body,
            author: raw.user.map(|user| user.login),
            html_url: raw.html_url,
            created_at: raw.created_at,
            in_reply_to_id: raw.in_reply_to_id,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawPostedComment {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    body: String,
}

impl From<RawPostedComment> for PostedComment {
    fn from(raw: RawPostedComment) -> Self {
        Self {
            id: raw.id,
            html_url: raw.html_url,
            path: raw.path,
            line: raw.line,
            body: raw.body,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawCheckRun {
    name: String,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    details_url: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawCheckRuns {
    #[serde(default)]
    total_count: u64,
    #[serde(default)]
    check_runs: Vec<RawCheckRun>,
}

fn decode<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, CodingError> {
    serde_json::from_value(value)
        .map_err(|err| CodingError::InvalidResponse(format!("形状不符合预期: {err}")))
}

// ---------------------------------------------------------------- trait 实现

#[async_trait]
impl GitHubApi for HttpGitHubApi {
    async fn viewer(&self, token: &str) -> Result<Viewer, CodingError> {
        let value = self.get(token, "/user").await?;
        let raw: RawUser = decode(value)?;
        Ok(Viewer { login: raw.login })
    }

    async fn list_pull_requests(
        &self,
        token: &str,
        repo: &RepoSlug,
        state: &str,
        limit: usize,
    ) -> Result<Vec<PullRequest>, CodingError> {
        let state = validate_pr_state(state)?;
        let limit = limit.clamp(1, PAGE_SIZE);
        let path = format!(
            "/repos/{}/{}/pulls?state={state}&per_page={limit}",
            repo.owner(),
            repo.name()
        );
        let value = self.get(token, &path).await?;
        let raw: Vec<RawPullRequest> = decode(value)?;
        Ok(raw.into_iter().map(PullRequest::from).collect())
    }

    async fn pull_request(
        &self,
        token: &str,
        repo: &RepoSlug,
        number: u64,
    ) -> Result<PullRequest, CodingError> {
        let value = self
            .get(
                token,
                &format!("/repos/{}/{}/pulls/{number}", repo.owner(), repo.name()),
            )
            .await?;
        decode::<RawPullRequest>(value).map(PullRequest::from)
    }

    async fn pull_request_files(
        &self,
        token: &str,
        repo: &RepoSlug,
        number: u64,
    ) -> Result<Vec<PullRequestFile>, CodingError> {
        let value = self
            .get(
                token,
                &format!(
                    "/repos/{}/{}/pulls/{number}/files?per_page={PAGE_SIZE}",
                    repo.owner(),
                    repo.name()
                ),
            )
            .await?;
        let raw: Vec<RawFile> = decode(value)?;
        Ok(raw.into_iter().map(PullRequestFile::from).collect())
    }

    async fn review_comments(
        &self,
        token: &str,
        repo: &RepoSlug,
        number: u64,
    ) -> Result<Vec<ReviewComment>, CodingError> {
        let value = self
            .get(
                token,
                &format!(
                    "/repos/{}/{}/pulls/{number}/comments?per_page={PAGE_SIZE}",
                    repo.owner(),
                    repo.name()
                ),
            )
            .await?;
        let raw: Vec<RawComment> = decode(value)?;
        Ok(raw.into_iter().map(ReviewComment::from).collect())
    }

    async fn check_runs(
        &self,
        token: &str,
        repo: &RepoSlug,
        sha: &str,
    ) -> Result<CheckRuns, CodingError> {
        if sha.is_empty() || sha.len() > 64 || !sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(CodingError::InvalidRequest(
                "commit sha 非法（只接受十六进制）".to_owned(),
            ));
        }
        let value = self
            .get(
                token,
                &format!(
                    "/repos/{}/{}/commits/{sha}/check-runs?per_page={PAGE_SIZE}",
                    repo.owner(),
                    repo.name()
                ),
            )
            .await?;
        let raw: RawCheckRuns = decode(value)?;
        let checks = raw
            .check_runs
            .into_iter()
            .map(|check| CheckRun {
                name: check.name,
                status: check.status,
                conclusion: check.conclusion,
                details_url: check.details_url,
                html_url: check.html_url,
            })
            .collect();
        Ok(CheckRuns::from_checks(raw.total_count, checks))
    }

    async fn create_comment(
        &self,
        token: &str,
        repo: &RepoSlug,
        number: u64,
        input: NewComment<'_>,
    ) -> Result<PostedComment, CodingError> {
        let body = input.body.trim();
        if body.is_empty() {
            return Err(CodingError::InvalidRequest("评论不能为空".to_owned()));
        }
        if body.chars().count() > MAX_COMMENT_CHARS {
            return Err(CodingError::InvalidRequest(format!(
                "评论不能超过 {MAX_COMMENT_CHARS} 字符"
            )));
        }

        let (path, body_json) = match (input.path, input.line) {
            (Some(path), Some(line)) => {
                if line == 0 {
                    return Err(CodingError::InvalidRequest("line 必须大于 0".to_owned()));
                }
                validate_path(path)?;
                let commit_id = match input.commit_id {
                    Some(sha) => sha.to_owned(),
                    None => self.pull_request(token, repo, number).await?.head_sha,
                };
                (
                    format!(
                        "/repos/{}/{}/pulls/{number}/comments",
                        repo.owner(),
                        repo.name()
                    ),
                    json!({
                        "body": body,
                        "commit_id": commit_id,
                        "path": path,
                        "line": line,
                        "side": input.side.unwrap_or("RIGHT"),
                    }),
                )
            }
            (None, None) => (
                format!(
                    "/repos/{}/{}/issues/{number}/comments",
                    repo.owner(),
                    repo.name()
                ),
                json!({ "body": body }),
            ),
            _ => {
                return Err(CodingError::InvalidRequest(
                    "行内评论必须同时给出 path 与 line".to_owned(),
                ));
            }
        };

        let value = self
            .call(token, reqwest::Method::POST, &path, Some(body_json))
            .await?;
        decode::<RawPostedComment>(value).map(PostedComment::from)
    }

    async fn create_pull_request(
        &self,
        token: &str,
        repo: &RepoSlug,
        input: NewPullRequest<'_>,
    ) -> Result<PullRequest, CodingError> {
        let title = input.title.trim();
        if title.is_empty() || title.chars().count() > MAX_PR_TITLE_CHARS {
            return Err(CodingError::InvalidRequest(format!(
                "PR 标题不能为空且不能超过 {MAX_PR_TITLE_CHARS} 字符"
            )));
        }
        validate_branch_name(input.base)?;
        validate_branch_name(input.head)?;
        if input.base == input.head {
            return Err(CodingError::InvalidRequest(
                "PR 的 base 与 head 不能相同".to_owned(),
            ));
        }
        let body = input.body.unwrap_or_default().trim();
        if body.chars().count() > MAX_PR_BODY_CHARS {
            return Err(CodingError::InvalidRequest(format!(
                "PR 正文不能超过 {MAX_PR_BODY_CHARS} 字符"
            )));
        }
        let value = self
            .call(
                token,
                reqwest::Method::POST,
                &format!("/repos/{}/{}/pulls", repo.owner(), repo.name()),
                Some(json!({
                    "title": title,
                    "body": body,
                    "head": input.head,
                    "base": input.base,
                })),
            )
            .await?;
        decode::<RawPullRequest>(value).map(PullRequest::from)
    }
}

fn validate_path(path: &str) -> Result<(), CodingError> {
    if path.is_empty()
        || path.len() > 1_000
        || path.starts_with('/')
        || path.contains("..")
        || path.contains('\\')
    {
        return Err(CodingError::InvalidRequest("path 非法".to_owned()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_does_not_keep_trailing_slash() {
        let api = HttpGitHubApi::new("https://github.example/api/v3/");
        assert_eq!(api.base_url(), "https://github.example/api/v3");
        let api = HttpGitHubApi::new("  ");
        assert_eq!(api.base_url(), DEFAULT_API_BASE_URL);
    }

    #[test]
    fn rate_limit_headers_are_classified() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-remaining", "0".parse().expect("头值"));
        headers.insert(reqwest::header::RETRY_AFTER, "17".parse().expect("头值"));
        assert!(is_rate_limited(&headers));
        assert_eq!(retry_after_secs(&headers), 17);

        // 二级限流：主额度未耗尽，但带 Retry-After。
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-remaining", "42".parse().expect("头值"));
        headers.insert(reqwest::header::RETRY_AFTER, "30".parse().expect("头值"));
        assert!(!is_rate_limited(&headers));
        assert!(is_secondary_rate_limited(&headers));

        // 二级限流也可能不带 Retry-After，只在 message 里声明。
        assert!(looks_like_secondary_rate_limit(
            "You have exceeded a secondary rate limit. Please wait a few minutes."
        ));
        assert!(looks_like_secondary_rate_limit(
            "You have triggered an abuse detection mechanism."
        ));
        assert!(!looks_like_secondary_rate_limit(
            "Resource not accessible by integration"
        ));
    }

    #[tokio::test]
    async fn plaintext_non_loopback_base_is_rejected_before_sending_credentials() {
        let api = HttpGitHubApi::new("http://ghe.example.com/api/v3");
        let err = api
            .call("secret-token", reqwest::Method::GET, "/user", None)
            .await
            .expect_err("明文非回环必须拒绝");
        let message = err.to_string();
        assert!(message.contains("HTTPS"), "{message}");
        assert!(!message.contains("secret-token"), "错误消息不能泄露凭据");
    }

    #[test]
    fn client_is_built_for_valid_configuration() {
        let api = HttpGitHubApi::new(DEFAULT_API_BASE_URL);
        assert!(api.client.is_some(), "有效基地址应能构造客户端");
    }

    #[test]
    fn path_validation_blocks_traversal() {
        assert!(validate_path("src/lib.rs").is_ok());
        assert!(validate_path("../secret").is_err());
        assert!(validate_path("/etc/passwd").is_err());
    }

    #[test]
    fn secondary_rate_limit_is_not_a_validation_error() {
        assert!(is_abuse_or_secondary_limit(
            r#"{"message":"You have exceeded a secondary rate limit"}"#
        ));
        assert!(is_abuse_or_secondary_limit(
            r#"{"message":"abuse detection mechanism"}"#
        ));
        assert!(!is_abuse_or_secondary_limit(
            r#"{"message":"Validation Failed","errors":[{"resource":"PullRequest"}]}"#
        ));
        // 用户输入里出现 spam 不是限流：只看顶层 message。
        assert!(!is_abuse_or_secondary_limit(
            r#"{"message":"Validation Failed","errors":[{"field":"head","code":"missing","message":"spam-fix not found"}]}"#
        ));
    }
}
