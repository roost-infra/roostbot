//! 服务入口。
//!
//! 启动顺序是固定的：配置 → 日志 → 数据库（可缺省）→ 迁移 → 路由 → 监听。
//! 任何一步失败都必须**快速失败**，不要带着半初始化状态对外服务。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use roostbot_api::frame_bus::FramesSettings;
use roostbot_api::{AppState, V2SecretBox};
use roostbot_core::settings::FramesBackend;
use roostbot_core::{Integrations, Settings};
use roostbot_sandbox::{ProviderRegistry, SandboxSettings};
use roostbot_telemetry::{TelemetryConfig, TelemetryGuard};
use tokio::net::TcpListener;
use tower_http::services::{ServeDir, ServeFile};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 导出已实现的路由清单，供 contract 校验脚本使用；不启动服务。
    if std::env::args().any(|arg| arg == "--dump-routes") {
        let routes: Vec<serde_json::Value> = roostbot_api::contract::declared()
            .into_iter()
            .map(|(method, path)| serde_json::json!({ "method": method, "path": path }))
            .collect();
        println!("{}", serde_json::to_string_pretty(&routes)?);
        return Ok(());
    }

    let _ = dotenvy::dotenv();

    // `roostbot web` = 桌面/本地单用户模式：只依赖 SQLite（线程历史）+ 内存
    // frame bus，不要求 Postgres/Redis，也不默认启动 sandbox。
    // 不修改进程环境（crate 禁止 unsafe），改为覆盖 Settings 与显式传 store 路径。
    let web_mode = std::env::args().nth(1).as_deref() == Some("web");
    let mut settings = Settings::from_env().context("读取配置失败")?;
    let mut local_web_dir = None;
    if web_mode {
        let data_dir = std::env::var_os("ROOSTBOT_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("data"));
        std::fs::create_dir_all(&data_dir).context("创建本地数据目录失败")?;
        settings.env = roostbot_core::Env::Dev;
        settings.addr = "127.0.0.1:0".to_owned();
        settings.database_url = None;
        settings.data_dir = data_dir.clone();
        roostbot_api::state::set_sqlite_path(Some(data_dir.join("roostbot.sqlite")));
        roostbot_api::auth::enable_local_anonymous();
        local_web_dir = Some(default_web_dir());
    }
    // vault 加密：非 dev 环境没有 `ROOSTBOT_VAULT_KEY` 就**启动失败**（fail closed），
    // dev 缺省时用固定 dev 密钥 + WARN（见 `roostbot_api::secrets`）。
    let secrets = V2SecretBox::from_env(settings.env)
        .context("初始化 vault 加密失败（ROOSTBOT_VAULT_KEY）")?;
    // 外部集成配置（计费转发地址 / 市场静态清单）单独校验：写错了启动就失败，
    // 而不是等到第一次查计费才 503。
    let integrations = Integrations::from_env().context("读取集成配置失败")?;
    // 审批动作分类（`ROOSTBOT_GUARDED_ACTIONS`）：非法值 = 启动失败。
    // 不静默回退——运维会以为某类动作仍然弹卡，实际却没有。
    roostbot_api::bot_resolver::guarded_actions_from_env()
        .map_err(anyhow::Error::msg)
        .context("解析 ROOSTBOT_GUARDED_ACTIONS 失败")?;
    // 浏览器能力：`ROOSTBOT_BROWSER_MCP_URL` 解析与校验。写错 = 启动失败
    // （不静默回退成"能力关闭"，否则运维会以为浏览器开着，实际每次调用都没有
    // 端点）。**注册到工具面是另一个开关**：`features.browser` 或
    // `ROOSTBOT_BROWSER_ENABLED=1`（见 `browser::browser_mcp_entry`）。
    let browser_mcp = roostbot_api::browser_mcp::browser_mcp_config_from_env()
        .context("解析 ROOSTBOT_BROWSER_MCP_URL 失败")?;
    if let Some(config) = &browser_mcp {
        tracing::info!(
            endpoint = config.endpoint(),
            "浏览器 MCP 端点已校验；是否接进工具面看 features.browser / ROOSTBOT_BROWSER_ENABLED"
        );
    } else {
        tracing::info!("未配置 ROOSTBOT_BROWSER_MCP_URL：浏览器能力关闭");
    }
    // telemetry 必须在任何指标打点与 subscribers 之前初始化：
    // 未配置（两个出口都没设）时是 no-op，不会绑端口、也不会 panic。
    let telemetry = roostbot_telemetry::init(&TelemetryConfig::from_env("roostbot-api"))
        .context("初始化 telemetry 失败")?;
    init_tracing(&settings.log_filter, &telemetry);

    tracing::info!(
        env = settings.env.as_str(),
        addr = %settings.addr,
        version = env!("CARGO_PKG_VERSION"),
        "roostbot 启动中"
    );

    let db = if settings.database_url.clone().is_some() {
        let pool = roostbot_db::connect(&settings)
            .await
            .context("连接数据库失败")?;
        roostbot_db::migrate(&pool).await.context("迁移失败")?;
        tracing::info!("数据库就绪");
        Some(pool)
    } else {
        if settings.env.is_dev() {
            tracing::warn!("未配置 DATABASE_URL：以无数据库模式启动（仅 /health 与演示 SSE 可用）");
        }
        None
    };

    // 沙箱 provider 在启动时构造：配置写错（未知 provider / daytona 缺 key）
    // 必须快速失败，不能回退到 docker 让第一次开机器才发现（批次 10 的约定）。
    let sandbox_settings = SandboxSettings::from_env();
    // `ROOSTBOT_SANDBOX_PROVIDER=` 空白 = 这个部署没有执行面（纯对话/本地开发）。
    let sandbox = if sandbox_settings.provider == roostbot_sandbox::NO_PROVIDER {
        tracing::info!(
            "未配置执行面（ROOSTBOT_SANDBOX_PROVIDER 空白）：不注册 run_command/execute_code"
        );
        None
    } else {
        Some(
            ProviderRegistry::from_settings(&sandbox_settings)
                .context("构造 sandbox provider 失败")?,
        )
    };
    // 帧总线：按配置选实现（memory / redis / nats）。连不上就快速失败——
    // 绝不让第一帧才发现，否则 SSE 会在中途悄悄收不到东西。
    let frames_settings = if web_mode {
        FramesSettings {
            backend: FramesBackend::Memory,
            url: None,
        }
    } else {
        FramesSettings::from_env().context("解析帧总线配置失败")?
    };
    let frames = roostbot_api::runs::Runs::from_settings(&frames_settings)
        .await
        .context("构造帧总线失败")?;
    tracing::info!("帧总线就绪");
    let mut builder = AppState::builder(settings.clone(), db.clone())
        .with_telemetry(telemetry.telemetry())
        .with_frames(frames)
        .with_secret_box(Arc::new(secrets))
        .with_config_integrations(Arc::new(integrations));
    builder = match sandbox {
        Some(registry) => builder.with_sandbox_provider(Arc::new(registry)),
        None => builder.without_sandbox_provider(),
    };
    // 把启动时校验过的端点交给状态（避免 `build()` 再读一次环境变量）。
    if let Some(config) = browser_mcp {
        builder = builder.with_browser_mcp_config(config);
    }
    let state = builder.build();
    // DB 指标（jobs / approvals / inbox / 连接池）每 15s 采样一次；
    // 未配置 telemetry 或没有数据库时立即返回。
    roostbot_api::telemetry_sampler::spawn(&state);
    let app = roostbot_api::router(state);
    let web_dir = local_web_dir.or_else(|| std::env::var_os("ROOSTBOT_WEB_DIR").map(PathBuf::from));
    let app = if let Some(dir) = web_dir {
        let index = dir.join("index.html");
        if index.exists() {
            tracing::info!(dir = %dir.display(), "提供本地 Web UI");
            app.fallback_service(ServeDir::new(&dir).fallback(ServeFile::new(index)))
        } else {
            tracing::warn!(dir = %dir.display(), "Web 目录不存在，仅提供 API");
            app
        }
    } else {
        app
    };

    let addr: SocketAddr = settings
        .addr
        .parse()
        .context("ROOSTBOT_ADDR 不是合法地址")?;
    let listener = TcpListener::bind(addr).await.context("绑定端口失败")?;
    let bound = listener.local_addr().context("读取监听地址失败")?;
    tracing::info!(addr = %bound, "开始监听");
    if web_mode {
        open_browser(&format!("http://{bound}"));
    }

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("服务异常退出")?;

    if let Some(pool) = db {
        pool.close().await;
    }
    // flush 最后一批 span；失败只记日志（退出码不该被可观测性拖成非零）。
    if let Err(err) = telemetry.shutdown() {
        tracing::warn!(error = %err, "telemetry 关停失败");
    }
    tracing::info!("已退出");
    Ok(())
}

/// 开发时从仓库根启动，打包后可以从可执行文件旁边找 `web/`。
fn default_web_dir() -> PathBuf {
    if let Some(explicit) = std::env::var_os("ROOSTBOT_WEB_DIR") {
        return PathBuf::from(explicit);
    }
    let cwd = Path::new("apps/web/dist");
    if cwd.exists() {
        return cwd.to_path_buf();
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("web")))
        .unwrap_or_else(|| PathBuf::from("web"))
}

/// 本地模式启动后打开默认浏览器；失败只记日志，不阻断服务。
fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let command = "open";
    #[cfg(target_os = "windows")]
    let command = "cmd";
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let command = "xdg-open";

    #[cfg(target_os = "windows")]
    let mut cmd = std::process::Command::new(command);
    #[cfg(target_os = "windows")]
    cmd.args(["/C", "start", "", url]);
    #[cfg(not(target_os = "windows"))]
    let mut cmd = std::process::Command::new(command);
    #[cfg(not(target_os = "windows"))]
    cmd.arg(url);

    match cmd.spawn() {
        Ok(_) => tracing::info!(%url, "已打开浏览器"),
        Err(err) => tracing::warn!(%url, error = %err, "打开浏览器失败，请手动访问"),
    }
}

/// JSON 日志（stdout，Promtail 采集）+ 可选的 OTel 层。
///
/// 实现在 `roostbot-telemetry`：未配置 trace 时与原来的 `fmt().json()` 等价。
fn init_tracing(filter: &str, telemetry: &TelemetryGuard) {
    roostbot_telemetry::init_tracing(filter, telemetry);
}

/// Ctrl-C 或 SIGTERM 时开始优雅关停：停止接受新连接，等在途请求结束。
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.expect("注册 Ctrl-C 失败");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("注册 SIGTERM 失败")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => tracing::info!("收到 Ctrl-C，开始关停"),
        () = terminate => tracing::info!("收到 SIGTERM，开始关停"),
    }
}
