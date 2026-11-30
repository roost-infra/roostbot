//! verify 中间件（issue #214）：编辑类工具成功后，自动跑受影响 crate 的
//! scoped check，把结果作为 tool result 的附加段回给模型。
//!
//! 设计要点：
//! - **只在编辑工具成功后触发**：`write_file` / `edit_file` / `apply_patch`。
//!   读工具、`run_command`、MCP 工具都不触发；失败的工具调用引擎根本不会
//!   走到 `after_tool`，所以也不会触发。
//! - **路径 → crate 只认 `crates/<name>/...`**：`apps/web` 与工作区里的普通
//!   文件不做 Rust 检查，也**不**退化成全 workspace（那会把一次小编辑变成
//!   一次全量构建）。
//! - **同一 crate 同步只跑一次**：同一回合同一步里连续编辑同一个 crate
//!   （模型一次响应里的多个写调用）复用第一次的结果；下一步再编辑会重跑
//!   （"修完再编辑可重跑"）。
//! - **超时不是回合失败**：`cargo check` 默认 60s，超时只追加一条
//!   `verify: timeout`，回合继续。
//! - **不新增模型调用、不改系统提示**：证据只走 tool result 文本。
//!
//! 开关：`ROOSTBOT_VERIFY`（默认开；`0/false/off/no` 关闭）与
//! `ROOSTBOT_VERIFY_TIMEOUT_SECS`（默认 60）。`ROOSTBOT_MODEL_MODE=replay`
//! 时强制关闭——回放不应该在录制机器上跑编译。fake model（测试）由装配方
//! 显式构造 [`VerifyConfig::disabled`] 或注入 fake runner。

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::message::ToolCall;
use crate::middleware::{Flow, Middleware, TurnCtx};
use crate::tool::ToolOutput;

/// 总开关：缺省 = 开；`0/false/off/no` = 关。
pub const VERIFY_ENV: &str = "ROOSTBOT_VERIFY";
/// 单次 `cargo check` 的超时（秒），默认 [`DEFAULT_TIMEOUT`]。
pub const VERIFY_TIMEOUT_ENV: &str = "ROOSTBOT_VERIFY_TIMEOUT_SECS";
/// 模型模式；`replay` 下 verify 强制关闭。
pub const MODEL_MODE_ENV: &str = "ROOSTBOT_MODEL_MODE";

/// 默认检查超时。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// 配置上限：再长就会把工具槽位拖成"看起来卡死"。
pub const MAX_TIMEOUT: Duration = Duration::from_secs(600);
/// 失败摘要保留的最大行数（避免把整份 rustc 输出灌进上下文）。
pub const DEFAULT_MAX_OUTPUT_LINES: usize = 40;
/// 失败摘要的最大字符数（二次兜底，防止超长单行）。
pub const MAX_SUMMARY_CHARS: usize = 4_000;
/// 追加到 `preview` 的 verify 段上限（`preview` 会落 `tool_result` item）。
const MAX_PREVIEW_CHARS: usize = 2_000;

/// 触发 verify 的工具名。`apply_patch` 目前只有接口占位，但契约先留好，
/// 将来工具落地不用再改中间件。
pub const EDIT_TOOL_NAMES: [&str; 3] = ["write_file", "edit_file", "apply_patch"];

/// 一次 scoped check 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    /// 退出码为 0。
    pub ok: bool,
    /// 超时（`ok` 必为 false）。
    pub timed_out: bool,
    /// 执行面不可用（`cargo` 不存在等）。这不是编译失败，按"跳过并说明"处理。
    pub unavailable: bool,
    /// 实际耗时（超时后为超时上限附近的值）。
    pub elapsed: Duration,
    /// `cargo check` 的 stderr（必要时拼上 stdout）。成功时可以为空。
    pub output: String,
}

impl CheckReport {
    fn ok(elapsed: Duration) -> Self {
        Self {
            ok: true,
            timed_out: false,
            unavailable: false,
            elapsed,
            output: String::new(),
        }
    }

    fn failed(elapsed: Duration, output: impl Into<String>) -> Self {
        Self {
            ok: false,
            timed_out: false,
            unavailable: false,
            elapsed,
            output: output.into(),
        }
    }

    fn timed_out(elapsed: Duration) -> Self {
        Self {
            ok: false,
            timed_out: true,
            unavailable: false,
            elapsed,
            output: String::new(),
        }
    }

    fn unavailable(elapsed: Duration, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            timed_out: false,
            unavailable: true,
            elapsed,
            output: message.into(),
        }
    }
}

/// scoped check 的执行方。抽成 trait 是为了单测能注入 fake（不真的跑 cargo），
/// 也让将来把检查搬到沙箱里时不改中间件。
#[async_trait]
pub trait ScopedCheckRunner: Send + Sync + std::fmt::Debug {
    /// 在仓库根目录跑 `cargo check -p <crate_name>`。
    async fn check(&self, crate_name: &str, timeout: Duration) -> CheckReport;
}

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

/// verify 的配置。
#[derive(Debug, Clone)]
pub struct VerifyConfig {
    enabled: bool,
    timeout: Duration,
    max_output_lines: usize,
    root: PathBuf,
}

impl VerifyConfig {
    /// 默认开启；`root` 是仓库根（`crates/<name>` 相对它解析，`cargo` 在它下面跑）。
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            enabled: true,
            timeout: DEFAULT_TIMEOUT,
            max_output_lines: DEFAULT_MAX_OUTPUT_LINES,
            root: root.into(),
        }
    }

    /// 显式关闭（测试 / fake model / 回放装配方用）。
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::new(".")
        }
    }

    /// 从环境变量装配；非法值回退默认并告警，不让一个手滑的变量把回合打成失败。
    #[must_use]
    pub fn from_env(root: impl Into<PathBuf>) -> Self {
        let mut config = Self::new(root);
        if let Some(enabled) = parse_bool_env(VERIFY_ENV) {
            config.enabled = enabled;
        }
        if is_replay_mode() {
            config.enabled = false;
        }
        config.timeout = parse_timeout_env();
        config
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.clamp(Duration::from_secs(1), MAX_TIMEOUT);
        self
    }

    #[must_use]
    pub fn with_max_output_lines(mut self, lines: usize) -> Self {
        self.max_output_lines = lines.max(1);
        self
    }

    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    #[must_use]
    pub const fn max_output_lines(&self) -> usize {
        self.max_output_lines
    }

    #[must_use]
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }
}

fn parse_bool_env(key: &str) -> Option<bool> {
    let raw = std::env::var(key).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => None,
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        other => {
            tracing::warn!(
                env = key,
                value = other,
                "verify 开关不是合法布尔值，按默认值处理"
            );
            None
        }
    }
}

fn is_replay_mode() -> bool {
    std::env::var(MODEL_MODE_ENV).is_ok_and(|mode| mode.trim().eq_ignore_ascii_case("replay"))
}

fn parse_timeout_env() -> Duration {
    let Some(raw) = std::env::var(VERIFY_TIMEOUT_ENV).ok() else {
        return DEFAULT_TIMEOUT;
    };
    let Ok(secs) = raw.trim().parse::<u64>() else {
        tracing::warn!(
            value = %raw,
            "ROOSTBOT_VERIFY_TIMEOUT_SECS 不是合法秒数，用默认 {}s",
            DEFAULT_TIMEOUT.as_secs()
        );
        return DEFAULT_TIMEOUT;
    };
    Duration::from_secs(secs.clamp(1, MAX_TIMEOUT.as_secs()))
}

/// verify 中间件。
#[derive(Debug)]
pub struct VerifyMiddleware {
    config: VerifyConfig,
    runner: Arc<dyn ScopedCheckRunner>,
    /// (run_id, crate) → 最近一次检查。`step` 用来区分"同一步合并"与
    /// "下一步重跑"。
    state: Mutex<HashMap<(roostbot_core::RunId, String), CachedCheck>>,
}

#[derive(Debug, Clone)]
struct CachedCheck {
    step: u32,
    report: CheckReport,
}

impl VerifyMiddleware {
    /// 用宿主 `cargo check` 作为执行方。
    #[must_use]
    pub fn new(config: VerifyConfig) -> Self {
        let runner = Arc::new(CargoCheckRunner::new(config.root().to_path_buf()));
        Self::with_runner(config, runner)
    }

    /// 注入执行方（单测 / 将来的沙箱检查）。
    #[must_use]
    pub fn with_runner(config: VerifyConfig, runner: Arc<dyn ScopedCheckRunner>) -> Self {
        Self {
            config,
            runner,
            state: Mutex::new(HashMap::new()),
        }
    }

    /// 配置（装配方读取开关时用）。
    #[must_use]
    pub const fn config(&self) -> &VerifyConfig {
        &self.config
    }

    fn cached_report(&self, ctx: &TurnCtx<'_>, krate: &str) -> Option<CheckReport> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // 一套中间件链通常只服务一个 run；顺手清掉别的 run，状态不会随回合增长。
        state.retain(|(run, _), _| *run == ctx.scope.run_id);
        state
            .get(&(ctx.scope.run_id, krate.to_owned()))
            .filter(|cached| cached.step == ctx.step)
            .map(|cached| cached.report.clone())
    }

    fn remember(&self, ctx: &TurnCtx<'_>, krate: &str, report: CheckReport) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.insert(
            (ctx.scope.run_id, krate.to_owned()),
            CachedCheck {
                step: ctx.step,
                report,
            },
        );
    }
}

#[async_trait]
impl Middleware for VerifyMiddleware {
    fn name(&self) -> &'static str {
        "verify"
    }

    async fn after_tool(
        &self,
        ctx: &mut TurnCtx<'_>,
        call_id: &str,
        output: &mut ToolOutput,
    ) -> Flow {
        if !self.config.enabled {
            return Flow::Continue;
        }
        // 引擎只在成功路径调用 `after_tool`；这里按 call_id 找原始参数，
        // 不改工具签名、也不要求工具额外回报"改了哪些文件"。
        let Some(call) = ctx.step_tool_calls().iter().find(|call| call.id == call_id) else {
            return Flow::Continue;
        };
        if !is_edit_tool(&call.name) {
            return Flow::Continue;
        }

        let paths = edited_paths(call);
        let mut crates = BTreeSet::new();
        let mut unattributed = Vec::new();
        for path in &paths {
            match crate_for_path(path) {
                Some(krate) => {
                    crates.insert(krate);
                }
                None => unattributed.push(path.clone()),
            }
        }

        if crates.is_empty() {
            let note = if unattributed.is_empty() {
                "verify: skipped (没有可解析的编辑路径)".to_owned()
            } else {
                format!(
                    "verify: skipped (无法归属到 rust crate: {})",
                    sample_paths(&unattributed)
                )
            };
            tracing::debug!(
                run_id = %ctx.scope.run_id,
                tool = %call.name,
                paths = ?paths,
                "verify 跳过"
            );
            append_note(output, &note);
            return Flow::Continue;
        }

        let mut notes = Vec::new();
        for krate in crates {
            let cached = self.cached_report(ctx, &krate);
            let (report, coalesced) = if let Some(report) = cached {
                (report, true)
            } else {
                let report = self.runner.check(&krate, self.config.timeout).await;
                let outcome = if report.timed_out {
                    "timeout"
                } else if report.unavailable {
                    "unavailable"
                } else if report.ok {
                    "ok"
                } else {
                    "failed"
                };
                tracing::info!(
                    run_id = %ctx.scope.run_id,
                    crate = %krate,
                    outcome,
                    elapsed_ms = report.elapsed.as_millis(),
                    "verify scoped check"
                );
                self.remember(ctx, &krate, report.clone());
                (report, false)
            };
            notes.push(render_report(
                &krate,
                &report,
                self.config.timeout,
                self.config.max_output_lines,
                coalesced,
            ));
        }
        if !unattributed.is_empty() {
            notes.push(format!(
                "verify: skipped (无法归属到 rust crate: {})",
                sample_paths(&unattributed)
            ));
        }
        append_note(output, &notes.join("\n"));
        Flow::Continue
    }
}

fn is_edit_tool(name: &str) -> bool {
    EDIT_TOOL_NAMES.contains(&name)
}

/// 从工具参数里取这次调用改到的路径。
///
/// `write_file` / `edit_file` 是单文件；`apply_patch` 可能一次改多个文件
/// （现在还没有这个工具，但补丁文本里已经能看到目标路径）。取不到的路径
/// 不是错误：后面的 crate 归属会跳过它并说明。
#[must_use]
pub fn edited_paths(call: &ToolCall) -> Vec<String> {
    match call.name.as_str() {
        "write_file" | "edit_file" => path_strings(call, &["path"]),
        "apply_patch" => {
            let mut paths = path_strings(call, &["path", "file"]);
            if let Some(files) = call.args.get("files").and_then(serde_json::Value::as_array) {
                for file in files {
                    if let Some(path) = file.as_str().map(str::to_owned).or_else(|| {
                        file.get("path")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    }) {
                        paths.push(path);
                    }
                }
            }
            if let Some(patch) = ["patch", "input", "diff"]
                .iter()
                .find_map(|key| call.args.get(*key).and_then(serde_json::Value::as_str))
            {
                for line in patch.lines() {
                    let line = line.trim();
                    if let Some(path) = ["*** Update File:", "*** Add File:", "*** Delete File:"]
                        .iter()
                        .find_map(|prefix| line.strip_prefix(prefix))
                    {
                        paths.push(path.trim().to_owned());
                    } else if let Some(path) = line.strip_prefix("+++ b/") {
                        paths.push(path.trim().to_owned());
                    }
                }
            }
            dedupe_non_empty(paths)
        }
        _ => Vec::new(),
    }
}

fn path_strings(call: &ToolCall, keys: &[&str]) -> Vec<String> {
    dedupe_non_empty(
        keys.iter()
            .filter_map(|key| call.args.get(*key).and_then(serde_json::Value::as_str))
            .map(str::to_owned)
            .collect(),
    )
}

fn dedupe_non_empty(paths: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    paths
        .into_iter()
        .filter(|path| !path.trim().is_empty())
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

/// 路径 → 受影响的 crate 名（`cargo -p` 的参数）。
///
/// 只认 `crates/<name>/...` 这一种形状，理由见模块文档：`apps/web` 是前端，
/// 其它路径无法仅凭字符串安全归属，宁可跳过也不跑全 workspace。
#[must_use]
pub fn crate_for_path(path: &str) -> Option<String> {
    let normalized = normalize_relative(path)?;
    let mut segments = normalized.split('/');
    if segments.next()? != "crates" {
        return None;
    }
    let name = segments.next()?;
    if !is_crate_name(name) {
        return None;
    }
    Some(name.to_owned())
}

fn normalize_relative(path: &str) -> Option<String> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    // Windows 分隔符与 Unix 一视同仁；绝对路径不归工作区管。
    let path = path.replace('\\', "/");
    if path.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            // 逃出根目录的路径不猜它属于哪个 crate。
            ".." => return None,
            _ => parts.push(segment),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn is_crate_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn render_report(
    krate: &str,
    report: &CheckReport,
    timeout: Duration,
    max_lines: usize,
    coalesced: bool,
) -> String {
    let suffix = if coalesced { ", coalesced" } else { "" };
    if report.unavailable {
        format!(
            "verify: skipped (cargo check -p {krate} 未能执行: {})",
            report.output.trim()
        )
    } else if report.timed_out {
        format!(
            "verify: timeout after {}s (cargo check -p {krate})；验证超时，本回合继续；请缩小改动范围或检查依赖。",
            timeout.as_secs()
        )
    } else if report.ok {
        format!(
            "verify: ok ({krate}, {}s{suffix})",
            report.elapsed.as_secs()
        )
    } else {
        let summary = summarize_output(&report.output, max_lines);
        format!(
            "verify: failed (cargo check -p {krate}, {}s{suffix})\n{summary}\n先修这些错误再继续。",
            report.elapsed.as_secs()
        )
    }
}

/// 从 rustc/cargo 输出里挑错误行（带 2 行上下文），再按行数/字符数封顶。
fn summarize_output(output: &str, max_lines: usize) -> String {
    let mut picked: Vec<&str> = Vec::new();
    let mut context_left = 0usize;
    for line in output.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("error") || trimmed.starts_with("-->") {
            picked.push(line);
            context_left = 2;
        } else if context_left > 0 {
            picked.push(line);
            context_left -= 1;
        }
    }
    // 没有 `error` 行（例如链接器/工具链直接失败）时退回最后 N 行。
    if picked.is_empty() {
        let lines: Vec<&str> = output.lines().collect();
        let start = lines.len().saturating_sub(max_lines);
        picked = lines[start..].to_vec();
    }
    let mut truncated = false;
    let mut text = String::new();
    for line in picked.iter().take(max_lines) {
        let line: String = line.chars().take(400).collect();
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&line);
    }
    if picked.len() > max_lines || text.chars().count() > MAX_SUMMARY_CHARS {
        truncated = true;
    }
    if text.chars().count() > MAX_SUMMARY_CHARS {
        text = text.chars().take(MAX_SUMMARY_CHARS).collect();
    }
    if truncated {
        text.push_str("\n…（输出已截断）");
    }
    if text.trim().is_empty() {
        "（cargo 没有给出可读输出）".to_owned()
    } else {
        text
    }
}

fn sample_paths(paths: &[String]) -> String {
    const MAX: usize = 3;
    let sample: Vec<&str> = paths.iter().take(MAX).map(String::as_str).collect();
    let rest = paths.len().saturating_sub(MAX);
    let mut text = sample.join(", ");
    if rest > 0 {
        write!(text, " 等 {rest} 个").expect("写入 String 不会失败");
    }
    text
}

/// 把 verify 结果作为附加段写回 tool result。
///
/// `preview` 也写一份：`tool_result` item 落库用的是 preview，下一回合回放
/// 历史时模型还能看到上次的编译结论（与 `history::ItemKind::ToolResult` 的
/// 口径一致）。
fn append_note(output: &mut ToolOutput, note: &str) {
    if note.is_empty() {
        return;
    }
    if !output.content.is_empty() {
        output.content.push('\n');
    }
    output.content.push_str(note);
    if !output.preview.is_empty() {
        output.preview.push('\n');
    }
    output.preview.push_str(note);
    if output.preview.chars().count() > MAX_PREVIEW_CHARS {
        output.preview = output.preview.chars().take(MAX_PREVIEW_CHARS).collect();
        output.preview.push('…');
    }
}

/// 装配 helper：按环境变量构造中间件；关闭时返回 `None`。
///
/// `root` 是仓库根（装配方传工作区宿主目录）。replay / `ROOSTBOT_VERIFY=0`
/// 时这里就不装，连 `after_tool` 都不会被调用。
#[must_use]
pub fn from_env_middleware(root: impl Into<PathBuf>) -> Option<Arc<dyn Middleware>> {
    let config = VerifyConfig::from_env(root);
    if config.enabled() {
        Some(Arc::new(VerifyMiddleware::new(config)))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;
    use crate::event::AgentScope;
    use crate::sink::NullSink;
    use roostbot_core::{RunId, ThreadId};

    #[derive(Debug)]
    struct FakeRunner {
        calls: Arc<Mutex<Vec<String>>>,
        report: CheckReport,
    }

    impl FakeRunner {
        fn new(report: CheckReport) -> (Arc<Self>, Arc<Mutex<Vec<String>>>) {
            let calls = Arc::new(Mutex::new(Vec::new()));
            (
                Arc::new(Self {
                    calls: calls.clone(),
                    report,
                }),
                calls,
            )
        }
    }

    #[async_trait]
    impl ScopedCheckRunner for FakeRunner {
        async fn check(&self, crate_name: &str, _timeout: Duration) -> CheckReport {
            self.calls
                .lock()
                .expect("调用记录锁未被毒化")
                .push(crate_name.to_owned());
            self.report.clone()
        }
    }

    fn call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            args,
        }
    }

    fn output() -> ToolOutput {
        ToolOutput::text("已写入 crates/demo/src/lib.rs")
    }

    async fn run(
        middleware: &VerifyMiddleware,
        scope: AgentScope,
        calls: Vec<ToolCall>,
        call_id: &str,
        step: u32,
    ) -> (Flow, ToolOutput) {
        let sink = NullSink;
        let mut ctx = TurnCtx::new(scope, Vec::new(), &sink);
        ctx.step = step;
        ctx.set_step_tool_calls(calls);
        let mut output = output();
        let flow = middleware.after_tool(&mut ctx, call_id, &mut output).await;
        (flow, output)
    }

    fn middleware(report: CheckReport) -> (VerifyMiddleware, Arc<Mutex<Vec<String>>>) {
        let (runner, calls) = FakeRunner::new(report);
        (
            VerifyMiddleware::with_runner(VerifyConfig::new("."), runner),
            calls,
        )
    }

    #[test]
    fn paths_map_only_to_crates_members() {
        for (path, expected) in [
            (
                "crates/roostbot-agent/src/verify.rs",
                Some("roostbot-agent"),
            ),
            ("./crates/roostbot-tools/src/lib.rs", Some("roostbot-tools")),
            ("crates\\roostbot-core\\src\\id.rs", Some("roostbot-core")),
            ("crates/foo/src/a.rs", Some("foo")),
        ] {
            assert_eq!(crate_for_path(path).as_deref(), expected, "路径 {path}");
        }
        for path in [
            "apps/web/src/App.tsx",
            "apps/server/src/main.rs",
            "docs/adr/0001.md",
            "README.md",
            "crates/",
            "crates/../etc/passwd",
            "/crates/foo/src/lib.rs",
            "",
        ] {
            assert_eq!(crate_for_path(path), None, "路径 {path} 不应归属 crate");
        }
    }

    #[test]
    fn apply_patch_extracts_all_touched_paths() {
        let patch = call(
            "c1",
            "apply_patch",
            json!({ "patch": "*** Begin Patch\n*** Update File: crates/a/src/lib.rs\n*** Add File: crates/b/src/lib.rs\n*** End Patch" }),
        );
        assert_eq!(
            edited_paths(&patch),
            vec!["crates/a/src/lib.rs", "crates/b/src/lib.rs"]
        );
    }

    /// 只有编辑类工具触发；读工具 / run_command 即使参数像 crate 路径也不跑。
    #[tokio::test]
    async fn only_edit_tools_trigger() {
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let (verify, calls) = middleware(CheckReport::ok(Duration::from_secs(1)));
        let read = call(
            "r1",
            "read_file",
            json!({ "path": "crates/demo/src/lib.rs" }),
        );
        let (flow, output) = run(&verify, scope, vec![read], "r1", 1).await;
        assert!(flow.is_continue());
        assert!(calls.lock().expect("锁未被毒化").is_empty());
        assert!(!output.content.contains("verify:"));

        let write = call(
            "w1",
            "write_file",
            json!({ "path": "crates/demo/src/lib.rs" }),
        );
        let (flow, output) = run(&verify, scope, vec![write], "w1", 1).await;
        assert!(flow.is_continue());
        assert_eq!(
            calls.lock().expect("锁未被毒化").as_slice(),
            ["demo".to_owned()]
        );
        assert!(output.content.contains("verify: ok (demo, 1s)"));
    }

    /// 同一步里同一 crate 的多个写调用只跑一次；下一步再编辑会重跑。
    #[tokio::test]
    async fn same_crate_coalesces_within_a_step_and_reruns_next_step() {
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let (verify, calls) = middleware(CheckReport::ok(Duration::from_secs(2)));
        let first = call(
            "c1",
            "write_file",
            json!({ "path": "crates/demo/src/a.rs" }),
        );
        let second = call("c2", "edit_file", json!({ "path": "crates/demo/src/b.rs" }));
        let all = vec![first, second];

        let (_, first_out) = run(&verify, scope, all.clone(), "c1", 1).await;
        let (_, second_out) = run(&verify, scope, all.clone(), "c2", 1).await;
        assert_eq!(calls.lock().expect("锁未被毒化").len(), 1, "同一步合并");
        assert!(first_out.content.contains("verify: ok (demo, 2s)"));
        assert!(second_out.content.contains("coalesced"));

        let (_, third_out) = run(&verify, scope, all, "c2", 2).await;
        assert_eq!(calls.lock().expect("锁未被毒化").len(), 2, "下一步编辑重跑");
        assert!(third_out.content.contains("verify: ok (demo, 2s)"));
        assert!(!third_out.content.contains("coalesced"));
    }

    /// 一次编辑涉及多个 crate：按 crate 去重、按名字稳定顺序各跑一次。
    #[tokio::test]
    async fn multiple_crates_are_deduped() {
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let (verify, calls) = middleware(CheckReport::ok(Duration::from_secs(1)));
        let patch = call(
            "c1",
            "apply_patch",
            json!({ "files": ["crates/b/src/x.rs", "crates/a/src/y.rs", "crates/a/src/z.rs"] }),
        );
        let (_, output) = run(&verify, scope, vec![patch], "c1", 1).await;
        assert_eq!(
            calls.lock().expect("锁未被毒化").as_slice(),
            ["a".to_owned(), "b".to_owned()]
        );
        assert!(output.content.contains("verify: ok (a, 1s)"));
        assert!(output.content.contains("verify: ok (b, 1s)"));
    }

    /// 编译失败：错误摘要回给模型，并明确提示先修；回合继续。
    #[tokio::test]
    async fn failure_summary_is_fed_back_to_the_model() {
        let report = CheckReport::failed(
            Duration::from_secs(3),
            "error[E0308]: mismatched types\n --> src/lib.rs:10:5\n  |\n  | 错误上下文\nerror: could not compile `demo` (lib) due to 1 previous error",
        );
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let (verify, _) = middleware(report);
        let write = call(
            "c1",
            "write_file",
            json!({ "path": "crates/demo/src/lib.rs" }),
        );
        let (flow, output) = run(&verify, scope, vec![write], "c1", 1).await;
        assert!(flow.is_continue(), "验证失败不能打断回合");
        assert!(output.content.contains("verify: failed"));
        assert!(output.content.contains("error[E0308]"));
        assert!(output.content.contains("src/lib.rs:10:5"));
        assert!(output.content.contains("先修这些错误再继续"));
        // preview 也带上：历史投影（tool_result item）用的是 preview。
        assert!(output.preview.contains("verify: failed"));
        assert!(output.preview.contains("error[E0308]"));
    }

    /// 超时只说明原因，不把回合卡死/判失败。
    #[tokio::test]
    async fn timeout_is_reported_without_failing_the_turn() {
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let (verify, _) = middleware(CheckReport::timed_out(Duration::from_secs(60)));
        let write = call(
            "c1",
            "edit_file",
            json!({ "path": "crates/demo/src/lib.rs" }),
        );
        let (flow, output) = run(&verify, scope, vec![write], "c1", 1).await;
        assert!(flow.is_continue());
        assert!(output.content.contains("verify: timeout after 60s"));
        assert!(output.content.contains("cargo check -p demo"));
    }

    /// 运行环境没有 cargo：按"跳过并说明"回灌，不伪装成编译失败。
    #[tokio::test]
    async fn unavailable_runner_is_reported_as_skipped() {
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let (verify, _) = middleware(CheckReport::unavailable(
            Duration::from_millis(1),
            "无法启动 cargo: No such file or directory (os error 2)",
        ));
        let write = call(
            "c1",
            "edit_file",
            json!({ "path": "crates/demo/src/lib.rs" }),
        );
        let (flow, output) = run(&verify, scope, vec![write], "c1", 1).await;
        assert!(flow.is_continue());
        assert!(output.content.contains("verify: skipped"));
        assert!(output.content.contains("无法启动 cargo"));
        assert!(!output.content.contains("verify: failed"));
    }

    /// 无法归属的路径：不执行 cargo，但明确说明跳过了。
    #[tokio::test]
    async fn unattributable_path_is_skipped_with_a_note() {
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let (verify, calls) = middleware(CheckReport::ok(Duration::from_secs(1)));
        let write = call(
            "c1",
            "write_file",
            json!({ "path": "apps/web/src/App.tsx" }),
        );
        let (flow, output) = run(&verify, scope, vec![write], "c1", 1).await;
        assert!(flow.is_continue());
        assert!(calls.lock().expect("锁未被毒化").is_empty());
        assert!(output.content.contains("verify: skipped"));
        assert!(output.content.contains("apps/web/src/App.tsx"));
    }

    /// 关掉后连 `after_tool` 都不应该跑 cargo；fake model 装配方的用法。
    #[tokio::test]
    async fn disabled_config_never_runs() {
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let (runner, calls) = FakeRunner::new(CheckReport::ok(Duration::from_secs(1)));
        let verify = VerifyMiddleware::with_runner(VerifyConfig::disabled(), runner);
        let write = call(
            "c1",
            "write_file",
            json!({ "path": "crates/demo/src/lib.rs" }),
        );
        let (flow, output) = run(&verify, scope, vec![write], "c1", 1).await;
        assert!(flow.is_continue());
        assert!(calls.lock().expect("锁未被毒化").is_empty());
        assert_eq!(output.content, "已写入 crates/demo/src/lib.rs");
    }

    /// 失败输出按行数封顶，不能把整份编译日志灌进上下文。
    #[test]
    fn failure_output_is_truncated() {
        let mut long = String::new();
        for index in 0..200 {
            writeln!(long, "error[E{index:04}]: boom {index}").expect("写入 String 不会失败");
        }
        let summary = summarize_output(&long, 10);
        assert!(summary.lines().count() <= 11, "最多 10 行 + 截断提示");
        assert!(summary.contains("输出已截断"));
    }

    #[test]
    fn env_timeout_falls_back_and_clamps() {
        // 直接测解析后的归一化，不碰进程环境（仓库 `unsafe_code = forbid`）。
        let config = VerifyConfig::new(".").with_timeout(Duration::from_secs(0));
        assert_eq!(config.timeout(), Duration::from_secs(1));
        let config = VerifyConfig::new(".").with_timeout(Duration::from_secs(9_999));
        assert_eq!(config.timeout(), MAX_TIMEOUT);
    }
}
