//! 沙箱控制面：6 条接口（契约 `docs/batches/batch-10-container-exec.md` §3）。
//!
//! 三条边界：
//! 1. **归属**：工作区必须是当前用户的（复用 `workspaces::workspace_for`：不存在与
//!    无权查看都回 404，不泄露存在性）。
//! 2. **provider 不支持就说不支持**：预览地址拿不到时回 501 `preview_unsupported`，
//!    绝不拼一个看起来像真的 URL（`docs/design/sandbox-providers.md` §5）。
//! 3. **没配置执行面就 503**：`ROOSTBOT_SANDBOX_PROVIDER` 空白时 6 条接口统一
//!    `sandbox_not_configured`，而不是让每个 handler 各自猜"provider 去哪了"。
//!
//! `start` / `stop` 都**幂等**：`SandboxProvider::create` 按工作区派生固定名字
//! （docker 容器 / daytona 沙箱同名），重复调用是复用/唤醒；`stop` 对不存在的机器
//! 不报错（provider 契约：停机可恢复，重复调用没副作用）。

use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::Method;
use axum::routing::{get, post};
use roostbot_policy::{Decision, ExecPolicy};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::workspaces::workspace_for;
use crate::routes::{Module, Route, route};
use crate::sandbox as control;
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/start",
        || post(start_sandbox),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/stop",
        || post(stop_sandbox),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/sandbox/stats",
        || get(sandbox_stats),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/sandbox/packages",
        || post(install_packages),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/sandbox/preview-url",
        || post(preview_url),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/sandbox/preview-health",
        || post(preview_health),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 一次安装最多多少个包：只是防呆，不是业务规则。
const MAX_PACKAGES: usize = 50;
/// 安装命令的超时（毫秒）。`npm install` 在冷缓存下可以跑很久。
const PACKAGES_TIMEOUT_MS: u64 = 600_000;
/// 预览健康探测的连接超时。
const PREVIEW_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

// ---------------------------------------------------------------- start / stop

/// `POST /api/v1/workspaces/{workspace_id}/start`
///
/// 幂等：已经起来的机器直接复用（provider 的 `create` 语义）。
pub async fn start_sandbox(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let provider = control::require(&state)?;
    let handle = control::ensure_workspace(
        &state,
        workspace.id,
        &workspace.owner_id,
        &workspace.dir_name,
    )
    .await?;
    // overlay 触发点：机器起来后把工作区启用过的 MCP wrapper 装进去（幂等）。
    crate::mcp_overlay::refresh_best_effort(&state, workspace.id).await;
    let sandbox_state = provider
        .state(&handle)
        .await
        .map_err(control::exec_api_error)?;
    Ok(Json(json!({
        "workspace_id": workspace.id,
        "provider": provider.kind().as_str(),
        "handle_id": handle.id,
        "state": sandbox_state,
    })))
}

/// `POST /api/v1/workspaces/{workspace_id}/stop`
///
/// 幂等：机器不存在也算停好（provider 契约：重复调用没副作用）。
pub async fn stop_sandbox(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let provider = control::require(&state)?;
    // 注意：这里**不**调 create —— stop 不应该先把机器起来。
    let handle = provider.handle_for(&workspace.id.to_string());
    provider
        .stop(&handle)
        .await
        .map_err(control::exec_api_error)?;
    // 停机后状态由 provider 回答（docker：inspect → stopped/gone）。
    let sandbox_state = provider
        .state(&handle)
        .await
        .map_err(control::exec_api_error)?;
    Ok(Json(json!({
        "workspace_id": workspace.id,
        "provider": provider.kind().as_str(),
        "handle_id": handle.id,
        "state": sandbox_state,
    })))
}

// ---------------------------------------------------------------- stats

/// `GET /api/v1/workspaces/{workspace_id}/sandbox/stats`
pub async fn sandbox_stats(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let provider = control::require(&state)?;
    let handle = provider.handle_for(&workspace.id.to_string());
    let sandbox_state = provider
        .state(&handle)
        .await
        .map_err(control::exec_api_error)?;
    let uptime_ms = if matches!(sandbox_state, roostbot_ports::SandboxState::Ready) {
        uptime_ms(provider.as_ref(), &handle).await
    } else {
        0
    };
    Ok(Json(json!({
        "state": sandbox_state,
        "provider": provider.kind().as_str(),
        "uptime_ms": uptime_ms,
    })))
}

/// 从 provider 的元数据里读创建时间算 uptime；读不到就是 0（不猜）。
async fn uptime_ms(
    provider: &dyn roostbot_ports::SandboxProvider,
    handle: &roostbot_ports::SandboxHandle,
) -> u64 {
    let Ok(meta) = provider.metadata(handle).await else {
        return 0;
    };
    let Some(created) = meta.get("created_at").and_then(Value::as_str) else {
        return 0;
    };
    let Ok(created) = chrono::DateTime::parse_from_rfc3339(created) else {
        return 0;
    };
    let elapsed = chrono::Utc::now().signed_duration_since(created.with_timezone(&chrono::Utc));
    u64::try_from(elapsed.num_milliseconds().max(0)).unwrap_or(0)
}

// ---------------------------------------------------------------- packages

#[derive(Debug, Deserialize)]
pub struct PackagesBody {
    /// `pip` | `npm`。
    pub manager: String,
    pub packages: Vec<String>,
}

/// `POST /api/v1/workspaces/{workspace_id}/sandbox/packages`
///
/// 在沙箱里跑 `pip install` / `npm install`。**同样过 [`ExecPolicy`]**：
/// `Forbidden` → 403；`Prompt` 在这里视为放行——请求本身就是已登录用户的显式动作
/// （前端点了"安装"），这与 agent 自己发起的 `run_command`（走 `ApprovalGate`）不同。
pub async fn install_packages(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<PackagesBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    control::require(&state)?;

    let manager = body.manager.trim().to_ascii_lowercase();
    let program = match manager.as_str() {
        "pip" => "pip",
        "npm" => "npm",
        other => {
            return Err(ApiError::bad_request_with(json!({
                "code": "invalid_manager",
                "manager": other,
                "hint": "支持 pip 与 npm",
            })));
        }
    };
    let packages = normalize_packages(&body.packages)?;
    // `--` 之后的一律当包名，以 `-` 开头的包名在 normalize 里已经被拒绝。
    let mut argv = vec![program.to_owned(), "install".to_owned(), "--".to_owned()];
    argv.extend(packages.iter().cloned());

    match ExecPolicy::default().evaluate(&argv).decision {
        Decision::Allow | Decision::Prompt => {}
        Decision::Forbidden => {
            return Err(ApiError::forbidden_with(json!({
                "code": "exec_forbidden",
                "argv": argv,
            })));
        }
    }

    let (server, default_cwd) = control::exec_for_workspace(
        &state,
        workspace.id,
        &workspace.owner_id,
        &workspace.dir_name,
    )
    .await?;
    let request = roostbot_ports::ExecRequest {
        command: argv,
        cwd: Some(default_cwd),
        env: Vec::new(),
        timeout_ms: PACKAGES_TIMEOUT_MS,
        // 包的安装会写工作区；隔离边界是容器，这条策略只用于审计与 local 的写判定。
        policy: roostbot_policy::SandboxPolicy::DangerFullAccess,
    };
    let result = server
        .exec(request)
        .await
        .map_err(control::exec_api_error)?;
    let ok = result.exit_code == 0;
    Ok(Json(json!({
        "manager": manager,
        "packages": packages,
        "ok": ok,
        "exit_code": result.exit_code,
        "stdout": result.stdout,
        "stderr": result.stderr,
        "duration_ms": result.duration_ms,
    })))
}

/// 包名白名单：只允许包管理器真的当成包名的字符。
///
/// 为什么不用 shell：`packages` 是 argv 元素，进来之前先拒绝空格、引号、`;`、
/// `$`、`|`、`&`、重定向与以 `-` 开头的串（那会被 pip/npm 当成选项）。这样
/// `pip install -- <pkg>` 的 `--` 只是第二道保险。
fn normalize_packages(raw: &[String]) -> Result<Vec<String>, ApiError> {
    if raw.is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "packages_empty",
            "hint": "至少给一个包名",
        })));
    }
    if raw.len() > MAX_PACKAGES {
        return Err(ApiError::bad_request_with(json!({
            "code": "packages_too_many",
            "max": MAX_PACKAGES,
        })));
    }
    let mut packages = Vec::with_capacity(raw.len());
    for package in raw {
        let package = package.trim();
        let valid = !package.is_empty()
            && !package.starts_with('-')
            && package.chars().all(|ch| {
                ch.is_ascii_alphanumeric()
                    || matches!(
                        ch,
                        '.' | '-' | '_' | '@' | '/' | '+' | '=' | ':' | '~' | '[' | ']' | ','
                    )
            });
        if !valid {
            return Err(ApiError::bad_request_with(json!({
                "code": "invalid_package",
                "package": package,
                "hint": "包名只允许字母数字与 . - _ @ / + = : ~ [ ] ,（不能以 - 开头）",
            })));
        }
        packages.push(package.to_owned());
    }
    Ok(packages)
}

// ---------------------------------------------------------------- preview

#[derive(Debug, Deserialize, Serialize)]
pub struct PortBody {
    pub port: u16,
}

/// `POST /api/v1/workspaces/{workspace_id}/sandbox/preview-url`
pub async fn preview_url(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<PortBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let provider = control::require(&state)?;
    if body.port == 0 {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_port",
            "port": body.port,
        })));
    }
    let Some(preview) = provider.preview() else {
        return Err(preview_unsupported(provider.kind().as_str(), body.port));
    };
    let handle = provider.handle_for(&workspace.id.to_string());
    match preview.preview_url(&handle, body.port).await {
        Ok(Some(url)) => Ok(Json(json!({
            "url": url.url,
            "expires_at": url.expires_at,
        }))),
        // provider 支持预览能力，但这台机器/端口没有映射：同样是"不支持"，
        // 区别只在 iface 上拿不到 URL，**不伪造**。
        Ok(None) => Err(preview_unsupported(provider.kind().as_str(), body.port)),
        Err(err) => Err(control::exec_api_error(err)),
    }
}

/// `POST /api/v1/workspaces/{workspace_id}/sandbox/preview-health`
///
/// 探一次 TCP 连通性并给延迟。地址来源与 `preview-url` 完全一致（同一条能力），
/// 所以不支持的 provider 同样是 501 —— 不能拿宿主上的端口冒充沙箱端口。
pub async fn preview_health(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<PortBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let provider = control::require(&state)?;
    if body.port == 0 {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_port",
            "port": body.port,
        })));
    }
    let Some(preview) = provider.preview() else {
        return Err(preview_unsupported(provider.kind().as_str(), body.port));
    };
    let handle = provider.handle_for(&workspace.id.to_string());
    let Some(url) = preview
        .preview_url(&handle, body.port)
        .await
        .map_err(control::exec_api_error)?
    else {
        return Err(preview_unsupported(provider.kind().as_str(), body.port));
    };
    let (ok, latency_ms) = probe(&url.url, PREVIEW_PROBE_TIMEOUT).await;
    Ok(Json(json!({ "ok": ok, "latency_ms": latency_ms })))
}

fn preview_unsupported(provider: &str, port: u16) -> ApiError {
    ApiError::not_implemented_with(json!({
        "code": "preview_unsupported",
        "provider": provider,
        "port": port,
        "hint": "这个 provider 不提供端口预览（没有发布端口的容器 / 远端 provider 未实现预览端点）",
    }))
}

/// 从 `http(s)://host:port/...` 里取 `(host, port)`；解析不了返回 `None`。
fn parse_host_port(url: &str) -> Option<(String, u16)> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    let authority = rest.split('/').next()?;
    // IPv6 字面量（`[::1]:8080`）先剥方括号，再把最后一个 `:` 当分隔符。
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (host, tail) = stripped.split_once(']')?;
        (host, tail.strip_prefix(':')?)
    } else {
        authority.rsplit_once(':')?
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_owned(), port.parse::<u16>().ok()?))
}

/// TCP 连通性探测（`OK` 只看"能连上"，不发 HTTP 请求：预览服务可能只监听非 HTTP）。
async fn probe(url: &str, timeout: Duration) -> (bool, u64) {
    let started = Instant::now();
    let Some((host, port)) = parse_host_port(url) else {
        return (false, 0);
    };
    let ok = tokio::time::timeout(
        timeout,
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    .map(|result| result.is_ok())
    .unwrap_or(false);
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    (ok, latency_ms)
}

// ---------------------------------------------------------------- 单元测试

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names_are_argv_safe() {
        assert_eq!(
            normalize_packages(&["requests".into(), "npm-pkg@1.2.3".into()]).unwrap(),
            vec!["requests".to_owned(), "npm-pkg@1.2.3".to_owned()]
        );
        // 带 scope / extras / 版本约束的合法形状。
        assert!(normalize_packages(&["@scope/pkg".into(), "pkg[extra]==1.0".into()]).is_ok());
        // 空、以 - 开头（选项注入）、含 shell 元字符/空格的都必须拒绝。
        for bad in [
            String::new(),
            "-r".to_owned(),
            "pkg --index-url http://evil".to_owned(),
            "pkg;id".to_owned(),
            "pkg|id".to_owned(),
            "pkg$(id)".to_owned(),
            "pkg`id`".to_owned(),
            "pkg&id".to_owned(),
        ] {
            assert!(
                normalize_packages(std::slice::from_ref(&bad)).is_err(),
                "必须拒绝包名 {bad:?}"
            );
        }
        assert!(normalize_packages(&[]).is_err());
    }

    #[test]
    fn preview_urls_parse_into_host_and_port() {
        assert_eq!(
            parse_host_port("http://127.0.0.1:8080"),
            Some(("127.0.0.1".to_owned(), 8080))
        );
        assert_eq!(
            parse_host_port("https://preview.daytona.work:8443/path"),
            Some(("preview.daytona.work".to_owned(), 8443))
        );
        assert_eq!(
            parse_host_port("http://[::1]:9000/x"),
            Some(("::1".to_owned(), 9000))
        );
        assert_eq!(parse_host_port("http://127.0.0.1"), None, "缺端口必须失败");
        assert_eq!(parse_host_port("http://:8080"), None, "缺主机必须失败");
    }

    #[test]
    fn preview_unsupported_is_501_with_a_code() {
        let err = preview_unsupported("docker", 3000);
        assert_eq!(err.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
        assert_eq!(err.detail_json()["code"], "preview_unsupported");
    }
}
