//! `run_command`：在沙箱里跑一条 **shell 字符串**，长命令交棒（hand-off）。
//!
//! 三条边界（批次 10 的硬约束，见 `docs/batches/batch-10-container-exec.md`）：
//!
//! 1. **工具只认 [`ExecServer`]**。容器从哪来（docker / daytona / local）是控制面的事，
//!    这里不知道也不问；换 provider 不改这一行代码。
//! 2. **收 shell 字符串**，在沙箱里用 `/bin/bash -lc <command>` 执行：
//!    `ExecRequest.command` 是 argv，所以这里显式包一层 bash。
//!    安全靠 `ExecPolicy` + 审批（`ApprovalGate`），不靠"不给 shell"——
//!    dsalpha 的 bash 工具也是 shell 串（`tools/bash.py`）。
//! 3. **长命令必须交棒**：等到 `wait` 还没结束就写一行 `command_jobs`、立刻返回
//!    `{status:"running", job_id}`，**不杀**命令；worker 的 `command_job_watch`
//!    在命令结束后把输出回写成 `ItemKind::CommandOutput`。否则一条 `npm install`
//!    会把回合卡到工具超时。
//!
//! 取消语义：**交棒之后**取消回合不杀 job（执行 future 已经在独立任务里）；
//! **交棒之前**取消回合同样不会杀命令（`JoinHandle` 被丢掉 = 任务脱管），
//! 代价是那一段窗口里的命令没有账本行、也就没有输出回写 —— 这是"不杀"换来的。
//! 引擎侧还有一个前置条件：工具超时必须比 `wait` 长（见
//! `roostbot_api::sandbox::engine_tool_timeout`），否则永远走不到交棒。
//!
//! ## mount_guard 的边界（`docs/design/sandbox-providers.md` §8）
//!
//! 命令字符串里出现 `.agents/` / `.agents\`，或把 `.agents` 当作独立词
//! （`ls .agents`）一律拒绝：记忆与技能是 [`crate::CompositeFs`] 的挂载点，
//! 沙箱里的一次 `printf >>` 会绕过容量检查与越权检查，写出一份 UI 看不见的
//! "假记忆"；远端 provider 的沙箱里也根本没有 `.agents`，放行只会让模型看到
//! 误导性的"目录不存在"（issue #174）。
//!
//! 这是**防误写，不是安全边界**：`base64 -d | sh`、变量拼路径都能绕过字符串
//! 检查。真正的边界是"容器里没有 `.agents` 的宿主路径"与审批。

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_exec::{ExecError, ExecRequest, ExecResult, ExecServer};
use roostbot_policy::{Decision, ExecPolicy, SandboxPolicy};
use roostbot_telemetry::Telemetry;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// 工具名。审批白名单（`ROOSTBOT_GUARDED_TOOLS`）按它匹配。
pub const TOOL_NAME: &str = "run_command";
/// 记忆/技能挂载点的前缀。命令触达它就走文件工具。
pub const AGENTS_MOUNT: &str = ".agents";
/// 命令自身的时间上限（毫秒）：默认 2 分钟，最多 10 分钟。
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub const MAX_TIMEOUT_MS: u64 = 600_000;
/// 交棒等待上限的默认值（秒），`ROOSTBOT_COMMAND_WAIT_SECS` 可覆盖。
pub const DEFAULT_WAIT_SECS: u64 = 300;
pub const WAIT_ENV: &str = "ROOSTBOT_COMMAND_WAIT_SECS";
/// 单条流（stdout / stderr）回给模型的上限；超出按尾部截断。
pub const OUTPUT_LIMIT: usize = 32 * 1024;
/// 交棒后写进 `command_jobs.stdout_tail` 的上限（只留尾巴）。
pub const TAIL_LIMIT: usize = 8 * 1024;

/// 沙箱里工作区挂载点。
///
/// 控制面建容器时把工作区根目录挂到这里（`crates/roostbot-api/src/sandbox.rs`），
/// 命令默认在它里面跑，`cd x && npm test` 才有意义。
pub const WORKSPACE_MOUNT: &str = "/workspace";

/// 覆盖工作区挂载点（issue #96：roostbot-sandbox 镜像用 `/home/workspace`）。
///
/// 默认仍是 [`WORKSPACE_MOUNT`]（`/workspace`），既有部署不受影响。
pub const WORKSPACE_MOUNT_ENV: &str = "ROOSTBOT_DOCKER_WORKSPACE_MOUNT";

/// 解析挂载点覆盖值：空白/非法值回退默认并告警。
///
/// 只接受绝对 POSIX 路径：`:` 会破坏 `docker -v host:container` 的分隔，
/// NUL 无法进入 argv。
#[must_use]
pub fn workspace_mount(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return WORKSPACE_MOUNT.to_owned();
    };
    if !raw.starts_with('/') || raw.contains('\0') || raw.contains(':') {
        tracing::warn!(
            value = raw,
            "ROOSTBOT_DOCKER_WORKSPACE_MOUNT 必须是绝对 POSIX 路径（不含 ':'），回退 {WORKSPACE_MOUNT}"
        );
        return WORKSPACE_MOUNT.to_owned();
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 当前配置的工作区挂载点（读 [`WORKSPACE_MOUNT_ENV`]）。
#[must_use]
pub fn workspace_mount_from_env() -> String {
    workspace_mount(std::env::var(WORKSPACE_MOUNT_ENV).ok().as_deref())
}

/// 交棒等待上限：默认 300 秒；非法值回退默认（一个手滑的环境变量不该让工具立刻交棒）。
#[must_use]
pub fn wait_from_env() -> Duration {
    let secs = std::env::var(WAIT_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(DEFAULT_WAIT_SECS);
    Duration::from_secs(secs)
}

// ---------------------------------------------------------------- 交棒落点

/// `command_jobs.id`。
pub type CommandJobId = uuid::Uuid;

/// 一条交棒命令的状态。与数据库 `command_jobs.status` 的取值一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    Running,
    Done,
    Failed,
    Killed,
}

impl CommandStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }

    /// 数据库文本 → 状态。未知值按 `Failed`（宁可显示失败，也不要假装还在跑）。
    #[must_use]
    pub fn from_db(raw: &str) -> Self {
        match raw {
            "running" => Self::Running,
            "done" => Self::Done,
            "killed" => Self::Killed,
            _ => Self::Failed,
        }
    }

    /// 进程退出码 → 状态。非零就是失败（与 shell 的语义一致）。
    #[must_use]
    pub const fn from_exit_code(exit_code: i32) -> Self {
        if exit_code == 0 {
            Self::Done
        } else {
            Self::Failed
        }
    }

    #[must_use]
    pub const fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }
}

/// 交棒时要登记的一行。
#[derive(Debug, Clone)]
pub struct NewCommandJob {
    pub id: CommandJobId,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    /// 发起命令的回合；`None` 只可能来自没有回合上下文的直接调用。
    pub turn_id: Option<TurnId>,
    pub command: String,
    /// 交棒时的等待上限（秒）。watcher 用它判断"跑得比 wait 还久"。
    pub wait_secs: u64,
}

/// 从存储读回的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandJob {
    pub id: CommandJobId,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub turn_id: Option<TurnId>,
    pub command: String,
    pub status: CommandStatus,
    pub exit_code: Option<i32>,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub wait_secs: u64,
    /// **交棒时刻**（账本行写入的时间），不是命令真正开始的时刻：
    /// 命令先跑满 `wait_secs` 才被交棒，那一段账本里没有。
    pub started_at: DateTime<Utc>,
    /// 终态时刻；`running` 时一定是 `None`（收口和写 `ended_at` 是同一条 SQL）。
    pub ended_at: Option<DateTime<Utc>>,
}

/// 收口一条命令时写入的终态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutcome {
    pub status: CommandStatus,
    pub exit_code: Option<i32>,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

impl CommandOutcome {
    /// 从一次成功的执行结果收口。
    #[must_use]
    pub fn from_result(result: &ExecResult) -> Self {
        Self {
            status: CommandStatus::from_exit_code(result.exit_code),
            exit_code: Some(result.exit_code),
            stdout_tail: tail(&result.stdout, TAIL_LIMIT),
            stderr_tail: tail(&result.stderr, TAIL_LIMIT),
        }
    }

    /// 执行失败（provider 报错 / 任务 panic）：没有退出码，状态按 `failed`。
    #[must_use]
    pub fn failed(reason: impl Into<String>) -> Self {
        Self {
            status: CommandStatus::Failed,
            exit_code: None,
            stdout_tail: String::new(),
            stderr_tail: reason.into(),
        }
    }
}

/// `command_jobs` 的读写口。
///
/// 生产实现包 `roostbot_db::CommandJobRepo`（`crates/roostbot-api/src/command_jobs.rs`）；
/// 测试与无数据库模式用 [`MemoryCommandJobStore`]。**不进 `Stores`**：
/// 它是任务账本，不是领域存储（批次 11 会和 computers 一起收口）。
#[async_trait]
pub trait CommandJobStore: Send + Sync + std::fmt::Debug {
    /// 交棒：登记一行 `running`。
    async fn start(&self, job: NewCommandJob) -> Result<(), ToolError>;

    /// 收口。把状态置为终态并**重置回写标记**，让 watcher 再写一次 item。
    async fn finish(&self, id: CommandJobId, outcome: CommandOutcome) -> Result<(), ToolError>;

    /// watcher：取"已结束但还没回写 item"的行，并**原子认领**（置回写标记）。
    async fn claim_finished(&self, limit: usize) -> Result<Vec<CommandJob>, ToolError>;

    /// watcher：取"仍在跑、且已超过 `wait + grace`"的行，并原子认领。
    ///
    /// 这些行对应的回合多半已经结束（取消不杀 job），回写一个
    /// `still_running: true` 的 item 告知用户"它还在跑"，而不是让它无声无息。
    async fn claim_still_running(
        &self,
        grace: Duration,
        limit: usize,
    ) -> Result<Vec<CommandJob>, ToolError>;

    /// 某个线程的命令账本行，**新的在前**，最多 `limit` 行。
    ///
    /// 只读，不改 `notified_at`：这是 `GET /threads/{id}/commands` 的投影，
    /// 不能因为页面轮询就把 watcher 该回写的行认领掉。
    async fn list_by_thread(
        &self,
        thread_id: ThreadId,
        limit: usize,
    ) -> Result<Vec<CommandJob>, ToolError>;

    /// 按 id 取一行（详情 / stop 的存在性判定），限定在线程内；没有就是 `None`。
    async fn find_in_thread(
        &self,
        thread_id: ThreadId,
        id: CommandJobId,
    ) -> Result<Option<CommandJob>, ToolError>;
}

/// 内存实现：测试与无数据库模式（与 `roostbot-store` 的内存实现同一定位）。
#[derive(Debug, Default)]
pub struct MemoryCommandJobStore {
    rows: std::sync::Mutex<Vec<MemoryRow>>,
}

#[derive(Debug, Clone)]
struct MemoryRow {
    job: CommandJob,
    /// 单调时钟：只给 `claim_still_running` 量"跑了多久"（墙钟会跳）。
    handed_off_at: Instant,
    /// 已经回写过 item（finished）或写过"仍在运行"（running）。
    notified: bool,
}

impl MemoryCommandJobStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前所有行（测试断言用；按登记顺序）。
    #[must_use]
    pub fn jobs(&self) -> Vec<CommandJob> {
        self.rows
            .lock()
            .expect("内存 job 表锁未被毒化")
            .iter()
            .map(|row| row.job.clone())
            .collect()
    }

    /// 单条（测试断言用）。
    #[must_use]
    pub fn get(&self, id: CommandJobId) -> Option<CommandJob> {
        self.rows
            .lock()
            .expect("内存 job 表锁未被毒化")
            .iter()
            .find(|row| row.job.id == id)
            .map(|row| row.job.clone())
    }
}

#[async_trait]
impl CommandJobStore for MemoryCommandJobStore {
    async fn start(&self, job: NewCommandJob) -> Result<(), ToolError> {
        let mut rows = self.rows.lock().expect("内存 job 表锁未被毒化");
        if rows.iter().any(|row| row.job.id == job.id) {
            return Err(ToolError::Conflict(format!("job {} 已存在", job.id)));
        }
        rows.push(MemoryRow {
            job: CommandJob {
                id: job.id,
                thread_id: job.thread_id,
                run_id: job.run_id,
                turn_id: job.turn_id,
                command: job.command,
                status: CommandStatus::Running,
                exit_code: None,
                stdout_tail: String::new(),
                stderr_tail: String::new(),
                wait_secs: job.wait_secs,
                started_at: Utc::now(),
                ended_at: None,
            },
            handed_off_at: Instant::now(),
            notified: false,
        });
        Ok(())
    }

    async fn finish(&self, id: CommandJobId, outcome: CommandOutcome) -> Result<(), ToolError> {
        let mut rows = self.rows.lock().expect("内存 job 表锁未被毒化");
        let Some(row) = rows.iter_mut().find(|row| row.job.id == id) else {
            return Err(ToolError::NotFound(format!("job {id} 不存在")));
        };
        row.job.status = outcome.status;
        row.job.exit_code = outcome.exit_code;
        row.job.stdout_tail = outcome.stdout_tail;
        row.job.stderr_tail = outcome.stderr_tail;
        row.job.ended_at = Some(Utc::now());
        // 终态要再回写一次 item（可能已经写过一条"仍在运行"）。
        row.notified = false;
        Ok(())
    }

    async fn claim_finished(&self, limit: usize) -> Result<Vec<CommandJob>, ToolError> {
        let mut rows = self.rows.lock().expect("内存 job 表锁未被毒化");
        let mut claimed = Vec::new();
        for row in rows.iter_mut() {
            if claimed.len() >= limit {
                break;
            }
            if row.job.status.is_running() || row.notified {
                continue;
            }
            row.notified = true;
            claimed.push(row.job.clone());
        }
        Ok(claimed)
    }

    async fn claim_still_running(
        &self,
        grace: Duration,
        limit: usize,
    ) -> Result<Vec<CommandJob>, ToolError> {
        let mut rows = self.rows.lock().expect("内存 job 表锁未被毒化");
        let mut claimed = Vec::new();
        for row in rows.iter_mut() {
            if claimed.len() >= limit {
                break;
            }
            if !row.job.status.is_running() || row.notified {
                continue;
            }
            let due = Duration::from_secs(row.job.wait_secs).saturating_add(grace);
            if row.handed_off_at.elapsed() < due {
                continue;
            }
            row.notified = true;
            claimed.push(row.job.clone());
        }
        Ok(claimed)
    }

    async fn list_by_thread(
        &self,
        thread_id: ThreadId,
        limit: usize,
    ) -> Result<Vec<CommandJob>, ToolError> {
        let mut rows: Vec<CommandJob> = self
            .rows
            .lock()
            .expect("内存 job 表锁未被毒化")
            .iter()
            .filter(|row| row.job.thread_id == thread_id)
            .map(|row| row.job.clone())
            .collect();
        // 新的在前；`started_at` 同微秒时按 id（UUIDv7 时间有序）兜底，
        // 与 Postgres 实现的 `order by started_at desc, id desc` 一致。
        rows.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        rows.truncate(limit);
        Ok(rows)
    }

    async fn find_in_thread(
        &self,
        thread_id: ThreadId,
        id: CommandJobId,
    ) -> Result<Option<CommandJob>, ToolError> {
        Ok(self
            .rows
            .lock()
            .expect("内存 job 表锁未被毒化")
            .iter()
            .find(|row| row.job.id == id && row.job.thread_id == thread_id)
            .map(|row| row.job.clone()))
    }
}

// ---------------------------------------------------------------- 工具

/// `run_command` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct RunCommandArgs {
    /// 要执行的 shell 字符串（容器里用 `/bin/bash -lc` 解释，管道/重定向都可用）。
    pub command: String,
    /// 工作目录；默认是工作区在沙箱里的挂载点 `/workspace`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// 命令自身的时间上限（毫秒），默认 120000，最大 600000。
    ///
    /// 与"交棒等待上限"是两件事：这个到点由 provider 终止命令（docker：kill），
    /// 等待上限到点只是**交棒**，命令继续跑。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// 在沙箱里跑命令。
#[derive(Debug)]
pub struct RunCommand {
    server: Arc<dyn ExecServer>,
    /// 命令前缀策略（`Forbidden` / `Prompt` / `Allow`）。
    policy: ExecPolicy,
    /// 交棒等待上限。
    wait: Duration,
    /// 命令没给 `cwd` 时的默认工作目录。
    default_cwd: Option<String>,
    /// 交棒落点；`None` = 没接 job 表（此时超时只能失败）。
    jobs: Option<Arc<dyn CommandJobStore>>,
    /// 策略判 `Prompt` 时是否视为"已由审批中间件放行"。
    ///
    /// 为什么要它：`ApprovalGate` 在 `before_tool` 里**先问人**（`run_command`
    /// 在默认 guarded 集合里），工具再因为"含 shell 元字符"拒一次，等于问完又反悔，
    /// `ls -la | head` 这种正常命令永远跑不了。默认 `false`：没有审批接线时
    /// 返回 [`ToolError::NeedsApproval`]，**不会静默执行**。
    prompt_preapproved: bool,
    /// 指标句柄（默认 disabled）：交棒后的长命令用 `command_jobs_running` 计数。
    telemetry: Telemetry,
}

impl RunCommand {
    #[must_use]
    pub fn new(server: Arc<dyn ExecServer>, policy: ExecPolicy, wait: Duration) -> Self {
        Self {
            server,
            policy,
            wait,
            default_cwd: Some(workspace_mount_from_env()),
            jobs: None,
            prompt_preapproved: false,
            telemetry: Telemetry::disabled(),
        }
    }

    /// 接入指标句柄（默认 disabled，不影响现有构造与行为）。
    ///
    /// 生产接线点：`roostbot-api` 构造 `run_command` 的地方
    /// （`.with_telemetry(state.telemetry.clone())`）。
    #[must_use]
    pub fn with_telemetry(mut self, telemetry: Telemetry) -> Self {
        self.telemetry = telemetry;
        self
    }

    /// 默认工作目录（local provider 传宿主上的工作区根目录）。
    #[must_use]
    pub fn with_default_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.default_cwd = Some(cwd.into());
        self
    }

    /// 接上 `command_jobs`（没有它就不能交棒）。
    #[must_use]
    pub fn with_jobs(mut self, jobs: Arc<dyn CommandJobStore>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    /// 声明"策略判 Prompt 时已经过审批"（只在 guarded 集合含 `run_command` 时用）。
    #[must_use]
    pub const fn with_prompt_preapproved(mut self) -> Self {
        self.prompt_preapproved = true;
        self
    }

    #[must_use]
    pub const fn wait(&self) -> Duration {
        self.wait
    }
}

/// 命令 → 沙箱里真正执行的 argv：`/bin/bash -lc <command>`。
///
/// 单独抽出来是为了让"策略判定用的 argv"和"执行的 argv"**是同一个**，
/// 不可能出现"判的是 A、跑的是 B"。
#[must_use]
pub fn shell_argv(command: &str) -> Vec<String> {
    vec!["/bin/bash".to_owned(), "-lc".to_owned(), command.to_owned()]
}

/// mount_guard：命令触达 `.agents` / `.agents/**` 就拒绝。
///
/// 只说事实与出口（用文件工具），不说"安全"——它挡不住有意绕过。
///
/// 除了带分隔符的路径（`.agents/user`、`.agents\user`），**裸引用**
/// （`ls .agents`、`cd .agents`）也算触达：远端 provider 的沙箱里没有
/// `.agents`（上传时跳过，见 `docs/design/sandbox-providers.md` §15），
/// 放行只会得到一句"目录不存在"，模型会误以为没有记忆。这里统一改成
/// "记忆在宿主挂载点，请用文件工具"的说明。
fn guard_agents_mount(command: &str) -> Result<(), ToolError> {
    if !touches_agents_mount(command) {
        return Ok(());
    }
    Err(ToolError::Refused(format!(
        "命令触达 {AGENTS_MOUNT}/（记忆 / 技能挂载点）：这些路径必须用文件工具读写，\
         否则会绕过 CompositeFs 的容量与越权检查，写出一份 UI 看不见的副本；\
         远端 provider 的沙箱里也没有 {AGENTS_MOUNT}。\
         请改用 read_file / write_file / list_dir。"
    )))
}

/// 命令里是否出现 `.agents`（带分隔符的路径、独立词，或任意绝对路径里的
/// `.agents` 目录）。
///
/// 词法按 shell 常见分隔符切分，避免把 `.agents.md`、`x.agents` 这类普通
/// 文件名误判成挂载点。
fn touches_agents_mount(command: &str) -> bool {
    // 两种分隔符都查：容器是 Linux，但模型常把 Windows 路径写法带进来。
    if command.contains(&format!("{AGENTS_MOUNT}/"))
        || command.contains(&format!("{AGENTS_MOUNT}\\"))
    {
        return true;
    }
    command
        .split(|ch: char| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    ';' | '|' | '&' | '(' | ')' | '\'' | '"' | '`' | '=' | ','
                )
        })
        .any(|token| {
            let token = token.strip_prefix("./").unwrap_or(token);
            let token = token.trim_end_matches(['/', '*']);
            if token == AGENTS_MOUNT {
                return true;
            }
            // 绝对/多级路径里的 `.agents` 目录：`/home/workspace/.agents`、
            // `$PWD/.agents`。只看**完整路径段**，`.agents.md` 不算。
            token
                .split(['/', '\\'])
                .any(|segment| segment == AGENTS_MOUNT)
        })
}

/// 上限裁剪：超长输出只留尾部，并明确标注截断了多少。
fn tail(raw: &str, limit: usize) -> String {
    if raw.len() <= limit {
        return raw.to_owned();
    }
    let mut start = raw.len() - limit;
    // 别切在多字节字符中间。
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    format!("…（已截断 {} 字节）\n{}", start, &raw[start..])
}

fn exec_error_to_tool(err: ExecError) -> ToolError {
    match err {
        ExecError::Timeout(ms) => ToolError::Failed(format!("命令超时（{ms} ms），已在沙箱侧终止")),
        ExecError::Denied(reason) => ToolError::Refused(reason),
        ExecError::PathEscapes(reason) => ToolError::Refused(format!("路径越界: {reason}")),
        // 与 `execute_code` 的契约 §8 保持同一个稳定 code：工具表按配置注册后，
        // "沙箱没起来"是**一次调用**的失败（`sandbox_not_ready`），不是工具不存在。
        ExecError::Unavailable(reason) => ToolError::Failed(format!("sandbox_not_ready: {reason}")),
        ExecError::Sandbox { kind, message } => {
            ToolError::Failed(format!("sandbox_not_ready: {kind:?}: {message}"))
        }
    }
}

/// 正常结束的形状：`{exit_code, stdout, stderr, duration_ms}`。
fn finished_output(result: &ExecResult) -> ToolOutput {
    let content = json!({
        "exit_code": result.exit_code,
        "stdout": tail(&result.stdout, OUTPUT_LIMIT),
        "stderr": tail(&result.stderr, OUTPUT_LIMIT),
        "duration_ms": result.duration_ms,
    })
    .to_string();
    let mut preview = format!("exit {} · {} ms", result.exit_code, result.duration_ms);
    if let Some(line) = result.stdout.lines().find(|line| !line.trim().is_empty()) {
        preview.push_str(" · ");
        preview.push_str(line.trim());
    }
    let preview = preview.chars().take(200).collect();
    ToolOutput {
        content,
        preview,
        events: Vec::new(),
        artifact: None,
    }
}

#[async_trait]
impl Tool for RunCommand {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<RunCommandArgs>(
            TOOL_NAME,
            "在工作区沙箱里执行一条 shell 命令（bash -lc），返回退出码、stdout、stderr。\
             适合 git / npm / ls 这类命令；读写文件请用文件工具。\
             超过等待上限的命令会转到后台并返回 job_id，输出稍后回到会话里。",
        )
    }

    /// 命令会改文件：与 `write_file` 一样串行，避免同批命令互相踩。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: RunCommandArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let command = parsed.command.trim().to_owned();
        if command.is_empty() {
            return Err(ToolError::InvalidArgs("command 不能为空".to_owned()));
        }
        guard_agents_mount(&command)?;

        let timeout_ms = parsed
            .timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(1, MAX_TIMEOUT_MS);
        let exec_argv = shell_argv(&command);

        // 判定用的是**执行的同一个 argv**（见 `shell_argv` 的文档）。
        let verdict = self.policy.evaluate(&exec_argv);
        match verdict.decision {
            Decision::Forbidden => {
                return Err(ToolError::Refused(format!(
                    "命令被 ExecPolicy 禁止：{}",
                    verdict
                        .justification
                        .unwrap_or_else(|| "命中禁止规则".to_owned())
                )));
            }
            Decision::Prompt if !self.prompt_preapproved => {
                return Err(ToolError::NeedsApproval(format!(
                    "{TOOL_NAME}（{}）",
                    verdict
                        .justification
                        .unwrap_or_else(|| "命令策略要求人工确认".to_owned())
                )));
            }
            Decision::Allow | Decision::Prompt => {}
        }

        let cwd = parsed.cwd.or_else(|| self.default_cwd.clone());
        let request = ExecRequest {
            command: exec_argv,
            cwd: cwd.clone(),
            // 不继承宿主环境：沙箱里的环境变量只有控制面显式下发的（`ExecRequest` 的约定）。
            env: Vec::new(),
            timeout_ms,
            // provider 的 `exec` 不看这条策略（容器/远端机器本身就是边界，
            // 见 `docs/design/sandbox-providers.md` §1）；它只用于 local 的写判定与审计。
            policy: SandboxPolicy::WorkspaceWrite {
                writable_roots: vec![cwd.clone().unwrap_or_else(|| WORKSPACE_MOUNT.to_owned())],
                // npm/pip 要出网；隔离边界是容器，不是这条策略。
                network_access: true,
                excluded: Vec::new(),
            },
        };

        // 先把执行放进独立任务：等待上限到点时**不 abort**，命令继续跑（交棒的前提）。
        let server = Arc::clone(&self.server);
        let mut handle = tokio::spawn(async move { server.exec(request).await });
        let wait = self.wait;

        match tokio::time::timeout(wait, &mut handle).await {
            // 在等待上限内结束：正常返回。
            Ok(joined) => match joined {
                Ok(Ok(result)) => Ok(finished_output(&result)),
                Ok(Err(err)) => Err(exec_error_to_tool(err)),
                Err(join_err) => Err(ToolError::Failed(format!("命令任务异常结束: {join_err}"))),
            },
            // 超时：交棒。**不 abort** `handle`，把它交给后台等待器。
            Err(_) => self.hand_off(ctx, command, timeout_ms, handle).await,
        }
    }
}

impl RunCommand {
    /// 交棒：写 `command_jobs`，返回 `{status:"running", job_id}`，命令继续跑。
    ///
    /// 后台等待器是一个**独立任务**：回合取消（工具任务被 abort / 整个回合结束）
    /// 不会带走它，这正是"取消回合不杀 job"的落点。代价写在
    /// `docs/design/sandbox-providers.md` §8 与 ADR 0014：进程重启会丢等待器，
    /// 这样的行会停在 `running`；watcher 只回写"仍在运行"，**不猜**终态。
    async fn hand_off(
        &self,
        ctx: &ToolCtx,
        command: String,
        timeout_ms: u64,
        handle: tokio::task::JoinHandle<Result<ExecResult, ExecError>>,
    ) -> Result<ToolOutput, ToolError> {
        let Some(jobs) = self.jobs.clone() else {
            // 没有 job 表：宁可明确失败，也不要假装"还在跑"却永远没有结果。
            return Err(ToolError::Failed(format!(
                "命令在 {} 秒内没有结束，且本部署没有配置 command_jobs（无法交棒）；\
                 请缩小命令范围或加 timeout_ms",
                self.wait.as_secs()
            )));
        };

        let id = uuid::Uuid::now_v7();
        let wait_secs = self.wait.as_secs().max(1);
        jobs.start(NewCommandJob {
            id,
            thread_id: ctx.thread_id,
            run_id: ctx.run_id,
            turn_id: ctx.turn_id,
            command: command.clone(),
            wait_secs,
        })
        .await?;

        // 账本行已落库：从这一刻起这是一条"正在跑的长命令"。
        // 守卫跟着 waiter 任务走，任务结束（成功 / 失败 / panic unwind）一定 Drop；
        // 进程被 kill 时 gauge 随进程消失，重启从 0 计（没有 DB 对账，见
        // `docs/design/observability.md` §口径与近似）。
        let gauge = CommandJobGauge::started(self.telemetry.clone());

        let waiter = Arc::clone(&jobs);
        tokio::spawn(async move {
            // 先绑定再跑：任何退出路径（含 `?` / panic）都会 drop 它。
            let _gauge = gauge;
            let outcome = match handle.await {
                Ok(Ok(result)) => CommandOutcome::from_result(&result),
                Ok(Err(err)) => CommandOutcome::failed(err.to_string()),
                Err(join_err) => CommandOutcome::failed(format!("命令任务异常结束: {join_err}")),
            };
            if let Err(err) = waiter.finish(id, outcome).await {
                tracing::warn!(job = %id, error = %err, "交棒命令收口失败");
            }
        });

        let content = json!({
            "status": CommandStatus::Running.as_str(),
            "job_id": id,
            "command": command,
            "wait_secs": wait_secs,
            "timeout_ms": timeout_ms,
            "note": "命令仍在沙箱里跑，结束后输出会以 command_output 出现在会话里；\
                     回合取消不会杀掉它。",
        })
        .to_string();
        Ok(ToolOutput {
            content,
            preview: format!("running · job {id}"),
            events: Vec::new(),
            artifact: None,
        })
    }
}

/// `command_jobs_running` 的生命周期守卫：交棒落账后 +1，Drop 时 -1。
///
/// 为什么用 RAII 而不是在 waiter 里手写 dec：waiter 有成功 / 失败 / panic unwind
/// 三条退出路径，手写 dec 迟早漏一条；guard 被 move 进任务，任务 future 一被丢弃
/// （包括运行时关停）就减。绝不泄漏。
///
/// 口径：这是**交棒后仍在跑**的长命令数，不是"所有 run_command 调用数"；
/// 进程重启时从 0 重新计（in-process gauge，无 DB 对账）。
#[derive(Debug)]
struct CommandJobGauge {
    telemetry: Telemetry,
}

impl CommandJobGauge {
    fn started(telemetry: Telemetry) -> Self {
        telemetry.command_job_inc();
        Self { telemetry }
    }
}

impl Drop for CommandJobGauge {
    fn drop(&mut self) {
        self.telemetry.command_job_dec();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use roostbot_core::{RunId, ThreadId, TurnId};
    use roostbot_policy::PrefixRule;
    use serde_json::json;

    use super::*;

    /// 回放用的假执行器：记录 argv，按配置"结束 / 永远挂着"。
    #[derive(Debug, Default)]
    struct FakeExec {
        requests: Mutex<Vec<ExecRequest>>,
        /// `None` = 永远不返回（模拟长命令）。
        result: Mutex<Option<ExecResult>>,
        /// 执行 future 被**中途丢弃**（= 被 kill）时置 true。
        aborted: AtomicBool,
        /// 已经正常返回过。
        finished: AtomicBool,
        exec_calls: AtomicUsize,
    }

    impl FakeExec {
        fn completing(result: ExecResult) -> Arc<Self> {
            let fake = Self::default();
            *fake.result.lock().unwrap() = Some(result);
            Arc::new(fake)
        }

        fn pending() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn requests(&self) -> Vec<ExecRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    /// 丢掉 future 时判定"被中止"；正常返回前先置 `finished`，不算中止。
    struct AbortGuard<'a> {
        finished: &'a AtomicBool,
        aborted: &'a AtomicBool,
    }

    impl Drop for AbortGuard<'_> {
        fn drop(&mut self) {
            if !self.finished.load(Ordering::SeqCst) {
                self.aborted.store(true, Ordering::SeqCst);
            }
        }
    }

    #[async_trait]
    impl ExecServer for FakeExec {
        async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
            let _guard = AbortGuard {
                finished: &self.finished,
                aborted: &self.aborted,
            };
            self.exec_calls.fetch_add(1, Ordering::SeqCst);
            self.requests.lock().unwrap().push(request);
            let result = self.result.lock().unwrap().clone();
            match result {
                Some(result) => {
                    self.finished.store(true, Ordering::SeqCst);
                    Ok(result)
                }
                None => std::future::pending().await,
            }
        }

        async fn read_file(
            &self,
            _path: &str,
            _policy: &SandboxPolicy,
        ) -> Result<String, ExecError> {
            Err(ExecError::Unavailable("测试不读文件".to_owned()))
        }

        async fn write_file(
            &self,
            _path: &str,
            _contents: &str,
            _policy: &SandboxPolicy,
        ) -> Result<(), ExecError> {
            Err(ExecError::Unavailable("测试不写文件".to_owned()))
        }

        async fn list(&self, _path: &str) -> Result<Vec<roostbot_exec::FileInfo>, ExecError> {
            Err(ExecError::Unavailable("测试不列目录".to_owned()))
        }
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: Some(TurnId::now()),
            preapproved: false,
        }
    }

    fn result(exit_code: i32, stdout: &str, stderr: &str) -> ExecResult {
        ExecResult {
            exit_code,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
            duration_ms: 12,
            denial: None,
        }
    }

    fn tool(server: Arc<dyn ExecServer>, wait: Duration) -> RunCommand {
        RunCommand::new(server, ExecPolicy::default(), wait)
    }

    fn parse(output: &ToolOutput) -> serde_json::Value {
        serde_json::from_str(&output.content).expect("工具输出必须是 JSON")
    }

    /// 1 + 2：正常执行，且 shell 串被包成 `/bin/bash -lc`。
    #[tokio::test]
    async fn replay_result_and_wrap_the_command_in_bash() {
        let fake = FakeExec::completing(result(0, "hi\n", ""));
        let output = tool(fake.clone(), Duration::from_secs(5))
            .call(&ctx(), json!({ "command": "echo hi" }))
            .await
            .expect("应执行成功");

        let body = parse(&output);
        assert_eq!(body["exit_code"], 0);
        assert_eq!(body["stdout"], "hi\n");
        assert_eq!(body["stderr"], "");
        assert_eq!(body["duration_ms"], 12);
        assert!(output.preview.contains("exit 0"), "{}", output.preview);

        let requests = fake.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].command,
            vec!["/bin/bash", "-lc", "echo hi"],
            "shell 串必须显式包成 bash -lc"
        );
        // 默认工作目录 = 工作区挂载点；默认超时 120s。
        assert_eq!(requests[0].cwd.as_deref(), Some(WORKSPACE_MOUNT));
        assert_eq!(requests[0].timeout_ms, DEFAULT_TIMEOUT_MS);
    }

    /// 非零退出码原样回给模型（不当作工具错误）。
    #[tokio::test]
    async fn non_zero_exit_code_is_a_normal_result() {
        let fake = FakeExec::completing(result(2, "", "no such file\n"));
        let output = tool(fake, Duration::from_secs(5))
            .call(&ctx(), json!({ "command": "ls /nope" }))
            .await
            .unwrap();
        let body = parse(&output);
        assert_eq!(body["exit_code"], 2);
        assert_eq!(body["stderr"], "no such file\n");
    }

    /// 3：`.agents/` 直接拒绝，**连 ExecServer 都不碰**；裸 `.agents` 也一样
    /// （issue #174：沙箱里没有这个目录，放行只会得到误导性的"目录不存在"）。
    #[tokio::test]
    async fn agents_mount_is_refused_before_exec() {
        let fake = FakeExec::completing(result(0, "", ""));
        let tool = tool(fake.clone(), Duration::from_secs(5));

        for command in [
            "echo x >> .agents/user/memory.md",
            "cat .agents\\skills\\a.md",
            "printf hi > .agents/workspace/notes.md",
            "ls .agents",
            "ls -la ./.agents",
            "cd .agents && pwd",
            "ls '.agents'",
            "ls /home/workspace/.agents",
            "ls $PWD/.agents",
            "cat /workspace/home/.agents",
        ] {
            let err = tool
                .call(&ctx(), json!({ "command": command }))
                .await
                .expect_err("触达 .agents 必须拒绝");
            assert!(matches!(err, ToolError::Refused(_)), "{command}: {err:?}");
            let message = err.to_string();
            assert!(
                message.contains("read_file"),
                "提示必须指向文件工具: {message}"
            );
        }
        assert!(
            fake.requests().is_empty(),
            "被 mount_guard 拒绝的命令不能进入执行后端"
        );
    }

    /// 普通文件名里出现 `agents`（`.agents.md` / `x.agents`）不算触达挂载点。
    #[tokio::test]
    async fn agents_named_regular_files_are_not_refused() {
        let fake = FakeExec::completing(result(0, "", ""));
        let tool = tool(fake.clone(), Duration::from_secs(5));

        for command in [
            ".agents.md",
            "cat notes/.agents.md",
            "echo x.agents",
            "ls /home/workspace/.agents.md",
        ] {
            tool.call(&ctx(), json!({ "command": command }))
                .await
                .unwrap_or_else(|err| panic!("{command} 不应被 mount_guard 拒绝: {err:?}"));
        }
    }

    /// 4：策略 Forbidden → 不执行。
    #[tokio::test]
    async fn forbidden_command_is_not_executed() {
        let fake = FakeExec::completing(result(0, "", ""));
        let policy = ExecPolicy::new(vec![
            PrefixRule::new(
                vec![
                    vec!["/bin/bash".to_owned()],
                    vec!["-lc".to_owned()],
                    vec!["rm -rf /".to_owned()],
                ],
                Decision::Forbidden,
            )
            .with_justification("禁止递归删除根目录"),
        ]);
        let tool = RunCommand::new(fake.clone(), policy, Duration::from_secs(5));

        let err = tool
            .call(&ctx(), json!({ "command": "rm -rf /" }))
            .await
            .expect_err("Forbidden 必须拒绝");
        assert!(matches!(err, ToolError::Refused(_)), "{err:?}");
        assert!(fake.requests().is_empty(), "被禁止的命令不能执行");
    }

    /// 5：策略 Prompt → `NeedsApproval`（明确的"要人点头"形状），且不执行。
    ///
    /// 默认策略下"含 shell 元字符"就降级为 Prompt（`ExecPolicy` 的安全默认），
    /// 所以 `ls -la | head` 是这条路径最典型的输入。
    #[tokio::test]
    async fn prompt_command_needs_approval_and_does_not_execute() {
        let fake = FakeExec::completing(result(0, "", ""));
        let tool = tool(fake.clone(), Duration::from_secs(5));

        let err = tool
            .call(&ctx(), json!({ "command": "ls -la | head" }))
            .await
            .expect_err("Prompt 在未接审批时必须拒绝");
        assert!(
            matches!(err, ToolError::NeedsApproval(_)),
            "应是 NeedsApproval（可重试），得到 {err:?}"
        );
        assert!(fake.requests().is_empty(), "未审批的命令不能执行");
    }

    /// Prompt + 已由审批中间件放行（`with_prompt_preapproved`）→ 真的执行。
    #[tokio::test]
    async fn prompt_command_runs_once_approved() {
        let fake = FakeExec::completing(result(0, "a\nb\n", ""));
        let tool = tool(fake.clone(), Duration::from_secs(5)).with_prompt_preapproved();
        tool.call(&ctx(), json!({ "command": "ls -la | head" }))
            .await
            .expect("审批过之后应执行");
        assert_eq!(fake.requests().len(), 1);
    }

    /// 6：超过等待上限 → 交棒：写账本、返回 job_id、**不杀**命令。
    #[tokio::test]
    async fn long_command_is_handed_off_without_killing_it() {
        let fake = FakeExec::pending();
        let jobs = Arc::new(MemoryCommandJobStore::new());
        let ctx = ctx();
        let tool = RunCommand::new(
            fake.clone(),
            ExecPolicy::default(),
            Duration::from_millis(30),
        )
        .with_jobs(jobs.clone());

        let output = tool
            .call(&ctx, json!({ "command": "sleep 1000" }))
            .await
            .expect("交棒本身不是错误");
        let body = parse(&output);
        assert_eq!(body["status"], "running");
        let job_id: uuid::Uuid = body["job_id"]
            .as_str()
            .expect("必须返回 job_id")
            .parse()
            .expect("job_id 必须是 UUID");
        assert!(output.preview.contains("running"));

        let rows = jobs.jobs();
        assert_eq!(rows.len(), 1, "必须写一行 command_jobs");
        assert_eq!(rows[0].id, job_id);
        assert_eq!(rows[0].thread_id, ctx.thread_id);
        assert_eq!(rows[0].run_id, ctx.run_id);
        assert_eq!(rows[0].turn_id, ctx.turn_id, "交棒行要带回合归属");
        assert_eq!(rows[0].status, CommandStatus::Running);
        assert_eq!(rows[0].wait_secs, 1, "等待上限不足 1 秒按 1 秒记");

        // 命令仍在跑：执行 future 没有被 drop（= 没被杀）。
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !fake.aborted.load(Ordering::SeqCst),
            "交棒不能终止命令（abort 会把 docker exec 的 CLI 一起带走）"
        );
        assert_eq!(jobs.get(job_id).unwrap().status, CommandStatus::Running);
    }

    /// 交棒后命令自然结束 → 等待器把终态写回账本（watcher 的输入）。
    #[tokio::test]
    async fn handed_off_command_finishes_in_the_background() {
        // 先挂着、随后由测试手动"放行"的假执行器。
        #[derive(Debug, Default)]
        struct GatedExec {
            release: tokio::sync::Notify,
            result: Mutex<Option<ExecResult>>,
        }

        #[async_trait]
        impl ExecServer for GatedExec {
            async fn exec(&self, _request: ExecRequest) -> Result<ExecResult, ExecError> {
                self.release.notified().await;
                let result = self.result.lock().unwrap().clone();
                result.ok_or_else(|| ExecError::Unavailable("没有预置结果".to_owned()))
            }

            async fn read_file(
                &self,
                _path: &str,
                _policy: &SandboxPolicy,
            ) -> Result<String, ExecError> {
                Err(ExecError::Unavailable("n/a".to_owned()))
            }

            async fn write_file(
                &self,
                _path: &str,
                _contents: &str,
                _policy: &SandboxPolicy,
            ) -> Result<(), ExecError> {
                Err(ExecError::Unavailable("n/a".to_owned()))
            }

            async fn list(&self, _path: &str) -> Result<Vec<roostbot_exec::FileInfo>, ExecError> {
                Err(ExecError::Unavailable("n/a".to_owned()))
            }
        }

        let gated = Arc::new(GatedExec::default());
        *gated.result.lock().unwrap() = Some(result(0, "done\n", ""));
        let jobs = Arc::new(MemoryCommandJobStore::new());
        let tool = RunCommand::new(
            gated.clone(),
            ExecPolicy::default(),
            Duration::from_millis(20),
        )
        .with_jobs(jobs.clone())
        // 观测层接线不改变交棒/收口行为（disabled = 全 no-op）。
        .with_telemetry(Telemetry::disabled());

        let body = parse(
            &tool
                .call(&ctx(), json!({ "command": "make build" }))
                .await
                .unwrap(),
        );
        let job_id: uuid::Uuid = body["job_id"].as_str().unwrap().parse().unwrap();
        assert_eq!(jobs.get(job_id).unwrap().status, CommandStatus::Running);

        gated.release.notify_waiters();
        // 等后台等待器收口（最多 2 秒，避免用固定 sleep 撞 CI 抖动）。
        for _ in 0..200 {
            if jobs.get(job_id).unwrap().status == CommandStatus::Done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let row = jobs.get(job_id).unwrap();
        assert_eq!(row.status, CommandStatus::Done);
        assert_eq!(row.exit_code, Some(0));
        assert_eq!(row.stdout_tail, "done\n");
    }

    /// 8：**取消回合不杀 job** —— abort 掉工具任务（引擎取消就是 abort），
    /// 执行 future 仍在独立任务里跑，也不会凭空写出一行账本。
    #[tokio::test]
    async fn cancelling_the_tool_task_does_not_kill_the_command() {
        let fake = FakeExec::pending();
        let jobs = Arc::new(MemoryCommandJobStore::new());
        let tool = Arc::new(
            RunCommand::new(fake.clone(), ExecPolicy::default(), Duration::from_secs(30))
                .with_jobs(jobs.clone()),
        );
        let ctx = ctx();
        let task =
            tokio::spawn(async move { tool.call(&ctx, json!({ "command": "sleep 999" })).await });

        // 等命令真的开始（请求已记录），此时回合还没到交棒点。
        for _ in 0..200 {
            if !fake.requests().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        task.abort();
        let _ = task.await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(
            !fake.aborted.load(Ordering::SeqCst),
            "取消回合不能把沙箱里的命令一起杀掉"
        );
        assert!(
            jobs.jobs().is_empty(),
            "还没到等待上限就取消：不写账本（没有交棒，就没有 job）"
        );
    }

    /// 没接账本时超时只能明确失败，不能假装"还在跑"。
    #[tokio::test]
    async fn timeout_without_a_job_store_is_an_explicit_failure() {
        let fake = FakeExec::pending();
        let err = tool(fake, Duration::from_millis(20))
            .call(&ctx(), json!({ "command": "sleep 1" }))
            .await
            .expect_err("没有 command_jobs 时超时必须报错");
        assert!(matches!(err, ToolError::Failed(_)), "{err:?}");
        assert!(err.to_string().contains("command_jobs"));
    }

    /// 超长输出按尾部截断，并标出截掉了多少（模型要能看出被截断）。
    #[test]
    fn long_output_is_truncated_from_the_front() {
        let raw = "a".repeat(10);
        assert_eq!(tail(&raw, 100), raw, "没超上限就不动");
        let cut = tail(&raw, 4);
        assert!(cut.contains("已截断 6 字节"), "{cut}");
        assert!(cut.ends_with("aaaa"));
    }

    /// `command_jobs_running` 的 RAII 守卫：构造/释放不 panic，且不会因为提前 Drop 泄漏。
    #[test]
    fn command_job_gauge_is_released_on_drop() {
        let gauge = CommandJobGauge::started(Telemetry::disabled());
        drop(gauge);
        // 重复构造/释放（不同 job）自然支持。
        drop(CommandJobGauge::started(Telemetry::disabled()));
    }

    #[test]
    fn status_mapping_follows_the_exit_code() {
        assert_eq!(CommandStatus::from_exit_code(0), CommandStatus::Done);
        assert_eq!(CommandStatus::from_exit_code(1), CommandStatus::Failed);
        assert_eq!(CommandStatus::from_db("running"), CommandStatus::Running);
        assert_eq!(CommandStatus::from_db("killed"), CommandStatus::Killed);
        assert_eq!(
            CommandStatus::from_db("unknown-thing"),
            CommandStatus::Failed,
            "未知状态按失败处理，不假装还在跑"
        );
    }

    #[test]
    fn wait_defaults_to_five_minutes() {
        // 不打环境变量（测试并行时改 env 会互相踩），只钉常量与解析兜底。
        assert_eq!(DEFAULT_WAIT_SECS, 300);
        assert!(wait_from_env().as_secs() >= 1);
    }

    #[test]
    fn workspace_mount_defaults_and_overrides() {
        // 未配置 / 空白：保持旧默认，部署不用改。
        assert_eq!(workspace_mount(None), "/workspace");
        assert_eq!(workspace_mount(Some("   ")), "/workspace");
        // roostbot-sandbox 镜像。
        assert_eq!(workspace_mount(Some("/home/workspace")), "/home/workspace");
        // 尾斜杠归一；根保留。
        assert_eq!(workspace_mount(Some("/home/workspace/")), "/home/workspace");
        assert_eq!(workspace_mount(Some("/")), "/");
        // 非法值回退默认（`: ` 会破坏 docker -v，相对路径会挂错机器目录）。
        assert_eq!(workspace_mount(Some("relative/path")), "/workspace");
        assert_eq!(workspace_mount(Some("/bad:path")), "/workspace");
        assert_eq!(workspace_mount(Some("/bad\0path")), "/workspace");
    }
}
