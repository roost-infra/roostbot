//! 宿主 `cargo check` 执行器（数据面）。
//!
//! verify 中间件的**判断**在 harness（`roostbot_agent::verify`：要不要查、查哪个 crate、
//! 结果怎么塞进 tool result），**执行**在这里——因为跑 `cargo check` 就是在宿主上起进程。
//!
//! 这条边界是编译期保证的：`roostbot-agent` 没有 `tokio/process`，
//! 想在 harness 里起进程会直接编不过（`check-boundaries.mjs` 另有结构检查兜底）。
//!
//! 装配：由装配方注入 `VerifyMiddleware::with_runner(config, Arc::new(CargoCheckRunner::new(root)))`。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use roostbot_agent::verify::{CheckReport, ScopedCheckRunner};

/// 宿主 `cargo check` 实现：在 `root` 下跑，超时即 kill。
#[derive(Debug, Clone)]
pub struct CargoCheckRunner {
    root: PathBuf,
}

impl CargoCheckRunner {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

#[async_trait]
impl ScopedCheckRunner for CargoCheckRunner {
    async fn check(&self, crate_name: &str, timeout: Duration) -> CheckReport {
        let started = Instant::now();
        let mut command = tokio::process::Command::new("cargo");
        command
            .arg("check")
            .arg("-p")
            .arg(crate_name)
            .current_dir(&self.root)
            // 颜色转义会污染回给模型的文本。
            .env("CARGO_TERM_COLOR", "never")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // 超时后 drop future 时把子进程一起带走，不留孤儿 cargo。
            .kill_on_drop(true);
        let child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return CheckReport::unavailable(
                    started.elapsed(),
                    format!("无法启动 cargo: {err}"),
                );
            }
        };
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Err(_) => CheckReport::timed_out(started.elapsed()),
            Ok(Err(err)) => {
                CheckReport::failed(started.elapsed(), format!("等待 cargo 失败: {err}"))
            }
            Ok(Ok(output)) => {
                let mut text = String::from_utf8_lossy(&output.stderr).into_owned();
                let stdout = String::from_utf8_lossy(&output.stdout);
                if !stdout.trim().is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&stdout);
                }
                let elapsed = started.elapsed();
                if output.status.success() {
                    CheckReport::ok(elapsed)
                } else {
                    CheckReport::failed(elapsed, text)
                }
            }
        }
    }
}
