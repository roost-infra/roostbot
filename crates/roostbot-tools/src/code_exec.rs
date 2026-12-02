//! `execute_code`：模型写一段 Python，**在沙箱里跑**，工具调用发生在 Python 里。
//!
//! 契约：`docs/contracts/ptc.md`。三条硬边界：
//!
//! 1. **每次执行是一个新进程**（不是持久 kernel）：`python3 -I -B -c <bootstrap> <code.py>`。
//!    上一个进程的全局状态不会污染下一次；状态靠工作区里的文件。
//! 2. **只回尾部输出**：stdout / stderr 各 32 KiB 尾部进上下文，全量进
//!    `ptc_runs` 账本（[`PtcRunStore`]）。读 5000 行 CSV 的中间结果永远不进上下文。
//! 3. **安全边界是能力清单 + 沙箱，不是逐次审批**：`execute_code` 本身在 guarded
//!    集合里（调用前问一次人），脚本内部不再弹审批（脚本不是交互式会话）。
//!
//! ## 执行落点
//!
//! - 代码写在沙箱工作区的 `<workspace>/.roostbot/runs/<run_id>/code.py`，**经执行面
//!   （[`ExecServer::write_file`]）写**，控制面不直接写宿主目录：local 的沙箱路径就是
//!   宿主路径，docker 靠 bind mount，daytona / ssh 由 provider 把工作区路径映射进沙箱
//!   （issue #158）。写入路径与 `code_argv` 都由同一对根
//!   （`workspace_root` → `sandbox_workspace`）推导；
//! - cwd = 工作区在沙箱里的路径（local 是宿主路径，容器是 `/workspace`）；
//! - env **不继承控制面**：只有白名单 + 本次显式声明的 `env`（见 [`build_env`]）；
//! - 超时由 provider 终止（local：进程组 SIGKILL；docker：kill 容器），结果标
//!   `killed: true`（不是 HTTP 错误，契约 §8）。
//!
//! ## `-I` 与 `PYTHONPATH` 的矛盾
//!
//! CPython 的 `-I` 隐含 `-E -P -s`：**`PYTHONPATH` 被忽略**，脚本目录也不在 `sys.path`。
//! 契约要求的"`python -I -B code.py` + `PYTHONPATH` 注入 `sitecustomize`"两条同时做
//! 不到。这里保留 `-I -B`（隔离更重要），用一个**不修改用户代码的引导串**把 SDK 目录
//! 放进 `sys.path`，按**文件路径**执行 SDK 的 `sitecustomize.py`（chdir + 能力守卫），
//! 再用 `runpy.run_path` 执行 code.py：行号、`__future__`、traceback 都还是用户文件
//! 自己的。`sitecustomize.py` 仍然会写进 `.roostbot/sdk/`——非 `-I` 的 runner
//! （以及未来的 provider）靠 `PYTHONPATH` 就能拿到它。
//!
//! 为什么按路径而不是 `import sitecustomize`：发行版会在 site-packages 里放一个
//! `sitecustomize.py`（Ubuntu 的 `python3-apt` 等），CPython 启动时已经把它 import
//! 进 `sys.modules`；此时再 `import sitecustomize` 是 **no-op**，SDK 的钩子不执行，
//! `.agents` 也不会进 `sys.path`（CI 的 Python 3.14 就踩到这个，见 issue #32 的
//! `ptc_interop` 失败）。按文件路径执行不受已加载模块影响。
//!
//! ## 工具面（`roostbot_tools`）
//!
//! 按本回合的 [`ToolSurface`] 生成本次的 `roostbot_tools.py`：
//!
//! | 类别 | 去向 | v1 状态 |
//! |---|---|---|
//! | 沙箱本地 | `read_file` / `write_file` / `list_dir`（不在 surface 时） | ✅ 直接走文件系统 |
//! | 控制面 | surface 里的其它工具（含 control-plane 的 file 工具） | ✅ 经回环 RPC → 控制面 `Tool::call` |
//! | MCP | `mcp__*` | ⛔ 只留 `MCP_PENDING` 与 `_call_mcp_tool` 桩（批次 14） |
//!
//! `execute_code` 自己永远不进 SDK（不能递归）。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use roostbot_agent::tool::{
    Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec, ToolSurface,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_exec::{ExecError, ExecRequest, ExecResult, ExecServer};
use roostbot_policy::SandboxPolicy;

/// 工具名。审批白名单（`ROOSTBOT_GUARDED_TOOLS`）按它匹配。
pub const TOOL_NAME: &str = "execute_code";
/// 代码体积上限（64 KiB）。
pub const MAX_CODE_BYTES: usize = 64 * 1024;
/// 默认运行时长（秒）。
pub const DEFAULT_TIMEOUT_S: u64 = 120;
/// 运行时长上限（秒）：超过按上限截断。
pub const MAX_TIMEOUT_S: u64 = 900;
/// 单条流回给模型的上限（尾部）。
pub const OUTPUT_LIMIT: usize = 32 * 1024;
/// 产物：单文件上限（50 MiB）。
pub const ARTIFACT_FILE_LIMIT: u64 = 50 * 1024 * 1024;
/// 产物：单次运行上限（200 MiB）。
pub const ARTIFACT_RUN_LIMIT: u64 = 200 * 1024 * 1024;
/// 产物清单最多列多少条（超出的只计数，不逐条回）。
pub const ARTIFACT_LIST_LIMIT: usize = 200;
/// 沙箱里的 Python。固定 `python3`（与 dsalpha 一致；`python` 在多数镜像里不存在）。
pub const PYTHON: &str = "python3";
/// 工作区里的 PTC 状态目录（**不算产物**）。
pub const STATE_DIR: &str = ".roostbot";
/// 本次运行的代码目录（相对工作区）。
pub const RUNS_DIR: &str = ".roostbot/runs";
/// 生成的 SDK 目录（相对工作区）。
pub const SDK_DIR: &str = ".roostbot/sdk";
/// 沙箱内 SDK 的模块名。
pub const SDK_MODULE: &str = "roostbot_tools";
/// 能力清单环境变量。
pub const CAPABILITIES_ENV: &str = "ROOSTBOT_CAPABILITIES";
/// 工作区（沙箱内）环境变量。
pub const TURN_CWD_ENV: &str = "ROOSTBOT_TURN_CWD";
/// SDK 目录环境变量。
pub const SDK_PATH_ENV: &str = "ROOSTBOT_SDK_PATH";
/// 工作区 `.agents` 目录环境变量：MCP overlay 的 `tools` 包在这里（T3）。
///
/// 由 PTC 的 `sitecustomize` **追加**到 `sys.path` 末尾（不是 `insert(0)`）：
/// `.agents` 在沙箱里可写，放最前面就等于让 agent 用一个同名文件遮住 stdlib
/// 模块；追加后 `import tools.<server>` 仍然通，标准库优先。
pub const AGENTS_PATH_ENV: &str = "ROOSTBOT_AGENTS_PATH";
/// 控制面 RPC 地址 / bearer token 环境变量。
pub const RPC_URL_ENV: &str = "ROOSTBOT_RPC_URL";
pub const RPC_TOKEN_ENV: &str = "ROOSTBOT_RPC_TOKEN";
/// 本次运行**有没有**回连通道（`1` / `0`）。
///
/// 远端沙箱（daytona）回不到控制面的 `127.0.0.1`，而"连不上"与"没有通道"对脚本
/// 是两件事：没有通道时 SDK 立刻给一句人话，而不是等一次 `Errno 111`（issue #105）。
pub const RPC_REACHABLE_ENV: &str = "ROOSTBOT_RPC_REACHABLE";
/// 控制面回连路由的路径（主 HTTP 服务上，见 `docs/contracts/ptc.md` §7）。
pub const RPC_PATH: &str = "/api/v1/ptc/call";
/// 部署对外基址（`ROOSTBOT_PUBLIC_BASE_URL`），远端沙箱靠它回连控制面。
///
/// 缺省 = 只用回环桥（本地 / 同宿主执行面的现有行为）。
pub const PUBLIC_BASE_URL_ENV: &str = "ROOSTBOT_PUBLIC_BASE_URL";
/// 部署侧"允许联网"的能力名清单（逗号分隔），默认空 = 不联网。
pub const NET_CAPABILITIES_ENV: &str = "ROOSTBOT_PTC_NET_CAPABILITIES";
/// 能力被拒时脚本里写出的哨兵；工具据此把退出码翻成 `capability_denied`。
pub const CAPABILITY_SENTINEL: &str = "[roostbot] capability_denied";
/// 没有显式 `PATH` 时给沙箱的兜底 PATH。
pub const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
/// 一次运行允许的控制面 RPC 调用数上限（防止脚本把控制面拖死）。
pub const MAX_RPC_CALLS: usize = 1_000;
/// 单个 RPC 请求体上限。
pub const RPC_BODY_LIMIT: usize = 1024 * 1024;
/// 控制面工具结果回给脚本的上限（契约 §4.3：超过 256 KiB 就落文件、只回路径）。
pub const RPC_RESULT_LIMIT: usize = 256 * 1024;
/// 超限结果的落盘目录（相对工作区；`.roostbot/` 不算产物）。
pub const RPC_RESULTS_DIR: &str = ".roostbot/rpc-results";
/// provider 超时之外再等多久（给"收尾 + 杀进程组"的时间）。
pub const OUTER_GRACE: Duration = Duration::from_secs(30);
/// 沙箱本地文件工具（不在 surface 时由 SDK 直接实现）。
pub const LOCAL_FILE_TOOLS: [&str; 3] = ["read_file", "write_file", "list_dir"];
/// MCP 工具名前缀（沙箱内 MCP 客户端是批次 14 的事）。
pub const MCP_TOOL_PREFIX: &str = "mcp__";
/// 快照遍历的条目上限（防止在超大目录里把内存吃光）。
const SNAPSHOT_MAX_ENTRIES: usize = 5_000;
/// 快照遍历跳过的目录（噪声目录 + PTC 自己的状态目录）。
const SNAPSHOT_SKIP_DIRS: [&str; 5] = [".git", "node_modules", "target", STATE_DIR, ".agents"];

// ---------------------------------------------------------------- 能力清单

/// 一条能力。字符串形式与契约 §5.2 一致。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Capability {
    /// 只读工作区（**缺省就有**，声明不声明都存在）。
    FsRead,
    /// 写工作区。
    FsWriteWorkspace,
    /// 联网到某个具名能力（`net:market-data`）。
    Net(String),
}

impl Capability {
    /// 解析一条能力。未知 / 形状不对 → `None`（调用方翻成 `capability_denied`）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "fs:read" => Some(Self::FsRead),
            "fs:write:workspace" => Some(Self::FsWriteWorkspace),
            other => {
                let name = other.strip_prefix("net:")?.trim();
                if name.is_empty()
                    || !name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
                {
                    return None;
                }
                Some(Self::Net(name.to_owned()))
            }
        }
    }

    /// 规范字符串（写进 env / 账本）。
    #[must_use]
    pub fn as_str(&self) -> String {
        match self {
            Self::FsRead => "fs:read".to_owned(),
            Self::FsWriteWorkspace => "fs:write:workspace".to_owned(),
            Self::Net(name) => format!("net:{name}"),
        }
    }
}

/// 一组能力（集合语义）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilitySet {
    inner: BTreeSet<Capability>,
    /// 逃生门：不按集合裁剪，任何合法能力都放行（仅本地开发）。
    unlimited: bool,
}

/// 与 `roostbot-sandbox` 的逃生门同名字段；tools 不能反向依赖 sandbox，
/// 所以这里只读环境，语义保持同一套（dev/local/test + explicit flag）。
fn unsafe_full_access_from_env() -> bool {
    let enabled = matches!(
        std::env::var("ROOSTBOT_UNSAFE_FULL_ACCESS")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase()),
        Some(ref value) if matches!(value.as_str(), "1" | "true" | "yes")
    );
    enabled
        && matches!(
            std::env::var("ROOSTBOT_ENV")
                .ok()
                .map(|value| value.trim().to_ascii_lowercase())
                .as_deref(),
            Some("dev" | "local" | "test")
        )
}

impl CapabilitySet {
    /// 只读工作区（缺省能力）。
    #[must_use]
    pub fn read_only() -> Self {
        let mut set = Self::default();
        set.insert(Capability::FsRead);
        set
    }

    /// 不裁剪的集合（`ROOSTBOT_UNSAFE_FULL_ACCESS=1` 时给部署上限用）。
    #[must_use]
    pub fn unlimited() -> Self {
        Self {
            inner: BTreeSet::new(),
            unlimited: true,
        }
    }

    /// 解析显式声明。空列表 = 只读（`fs:read` 隐式存在）。
    pub fn parse(raw: &[String]) -> Result<Self, CodeExecError> {
        let mut set = Self::read_only();
        for item in raw {
            let capability = Capability::parse(item)
                .ok_or_else(|| CodeExecError::CapabilityDenied(format!("未知能力: {item}")))?;
            set.insert(capability);
        }
        Ok(set)
    }

    /// 部署允许的上限：只读 + 写工作区 + `ROOSTBOT_PTC_NET_CAPABILITIES` 列出的联网能力。
    ///
    /// **v1 没有 bot 级能力字段**（`Bot` 只有 `tools_allow` / `tools_deny` / `approval`）。
    /// "超出 bot 允许范围"落成两条：`tools_deny` 可以直接去掉 `execute_code`，
    /// 联网能力由部署配置显式放行。
    #[must_use]
    pub fn deployment_ceiling() -> Self {
        if unsafe_full_access_from_env() {
            return Self::unlimited();
        }
        let mut set = Self::default();
        set.insert(Capability::FsRead);
        set.insert(Capability::FsWriteWorkspace);
        if let Ok(raw) = std::env::var(NET_CAPABILITIES_ENV) {
            for item in raw.split(',') {
                if let Some(Capability::Net(name)) = Capability::parse(item) {
                    set.insert(Capability::Net(name));
                }
            }
        }
        set
    }

    fn insert(&mut self, capability: Capability) {
        self.inner.insert(capability);
    }

    /// 是否包含某条能力。
    #[must_use]
    pub fn contains(&self, capability: &Capability) -> bool {
        self.unlimited || self.inner.contains(capability)
    }

    /// 是否允许写工作区。
    #[must_use]
    pub fn allows_write(&self) -> bool {
        self.unlimited || self.inner.contains(&Capability::FsWriteWorkspace)
    }

    /// 是否声明了任何联网能力。
    #[must_use]
    pub fn allows_network(&self) -> bool {
        self.unlimited
            || self
                .inner
                .iter()
                .any(|capability| matches!(capability, Capability::Net(_)))
    }

    /// 规范顺序的字符串列表（账本 / env 用）。
    #[must_use]
    pub fn to_strings(&self) -> Vec<String> {
        self.inner.iter().map(Capability::as_str).collect()
    }

    /// 逗号拼接（env 用）。
    #[must_use]
    pub fn to_csv(&self) -> String {
        self.to_strings().join(",")
    }

    /// 声明是否落在上限内。
    pub fn check_within(&self, ceiling: &Self) -> Result<(), CodeExecError> {
        for capability in &self.inner {
            if !ceiling.contains(capability) {
                return Err(CodeExecError::CapabilityDenied(format!(
                    "{} 超出本次部署允许的范围（{}）",
                    capability.as_str(),
                    ceiling.to_csv()
                )));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- 错误

/// 工具层的失败形状：稳定的 `code` + 人话。
///
/// 契约 §8 的 `400 code_too_large` / `400 capability_denied` / `503 sandbox_not_ready`
/// 在 v1 没有 PTC 的 HTTP 端点，落点是**工具错误**（回合里回给模型）；`code` 仍然
/// 稳定，未来接 HTTP 面时直接映射状态码即可（[`CodeExecError::status`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeExecError {
    /// 代码超过 64 KiB。
    CodeTooLarge { bytes: usize, limit: usize },
    /// 能力未声明却使用 / 未知能力 / 超出部署允许的范围。
    CapabilityDenied(String),
    /// 沙箱不可用 / provider 报错。
    Sandbox(String),
    /// 参数形状不对（显式 env 用了保留前缀等）。
    Invalid(String),
}

impl CodeExecError {
    /// 稳定的机器码（契约 §8 的 `detail.code`）。
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::CodeTooLarge { .. } => "code_too_large",
            Self::CapabilityDenied(_) => "capability_denied",
            Self::Sandbox(_) => "sandbox_not_ready",
            Self::Invalid(_) => "invalid_args",
        }
    }

    /// 对应的 HTTP 状态码（契约 §8；v1 没有端点，留给未来的 HTTP 面）。
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::CodeTooLarge { .. } | Self::CapabilityDenied(_) | Self::Invalid(_) => 400,
            Self::Sandbox(_) => 503,
        }
    }

    /// 翻成工具错误：参数/能力类 = `InvalidArgs`（HTTP 面是 400），沙箱类 = `Failed`。
    #[must_use]
    pub fn into_tool_error(self) -> ToolError {
        match self {
            Self::Sandbox(_) => ToolError::Failed(self.to_string()),
            _ => ToolError::InvalidArgs(self.to_string()),
        }
    }
}

impl std::fmt::Display for CodeExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let code = self.code();
        match self {
            Self::CodeTooLarge { bytes, limit } => write!(
                f,
                "{code}: 代码 {bytes} 字节，超过上限 {limit} 字节（64 KiB）"
            ),
            Self::CapabilityDenied(message) | Self::Sandbox(message) | Self::Invalid(message) => {
                write!(f, "{code}: {message}")
            }
        }
    }
}

impl std::error::Error for CodeExecError {}

// ---------------------------------------------------------------- 产物

/// 产物是新增还是修改。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactChange {
    Created,
    Modified,
}

/// 一个产物（相对工作区根）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub path: String,
    pub change: ArtifactChange,
    pub size: u64,
}

/// 一次运行的文件快照：相对路径 → (mtime, size)。
type Snapshot = HashMap<String, (SystemTime, u64)>;

/// 遍历工作区抓一份快照（跳过噪声目录与 `.roostbot/`：PTC 自己的落盘不是产物）。
fn snapshot_workspace(root: &Path) -> std::io::Result<Snapshot> {
    let mut snapshot = Snapshot::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    let mut visited = 0usize;
    while let Some((dir, prefix)) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // 刚被删掉的目录不算错误（脚本可能正在清理）。
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        for entry in entries {
            visited += 1;
            if visited > SNAPSHOT_MAX_ENTRIES {
                return Ok(snapshot);
            }
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            if metadata.is_dir() {
                if SNAPSHOT_SKIP_DIRS.contains(&name.as_str()) || name.starts_with(".git") {
                    continue;
                }
                stack.push((entry.path(), rel));
                continue;
            }
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            snapshot.insert(rel, (modified, metadata.len()));
        }
    }
    Ok(snapshot)
}

/// 前后快照的差：新增 + 修改（删除不报——契约只要"新增/修改"）。
fn diff_snapshots(before: &Snapshot, after: &Snapshot) -> Vec<Artifact> {
    let mut artifacts = Vec::new();
    for (path, (modified, size)) in after {
        match before.get(path) {
            None => artifacts.push(Artifact {
                path: path.clone(),
                change: ArtifactChange::Created,
                size: *size,
            }),
            Some((old_modified, old_size)) => {
                if old_size != size || old_modified != modified {
                    artifacts.push(Artifact {
                        path: path.clone(),
                        change: ArtifactChange::Modified,
                        size: *size,
                    });
                }
            }
        }
    }
    artifacts.sort_by(|left, right| left.path.cmp(&right.path));
    artifacts
}

// ---------------------------------------------------------------- 账本

/// 一次运行的状态。与数据库 `ptc_runs.status` 的取值一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PtcStatus {
    Running,
    Done,
    Failed,
    Killed,
}

impl PtcStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }
}

/// 执行前要登记的一行。
#[derive(Debug, Clone)]
pub struct NewPtcRun {
    pub id: uuid::Uuid,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub turn_id: Option<TurnId>,
    pub code: String,
    pub code_bytes: usize,
    /// 显式声明 + 隐式 `fs:read` 的规范字符串。
    pub capabilities: Vec<String>,
}

/// 收口时写入的终态（**全量**输出在这里，不是尾部）。
#[derive(Debug, Clone)]
pub struct PtcRunOutcome {
    pub status: PtcStatus,
    pub exit_code: Option<i32>,
    pub killed: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub artifacts: Vec<Artifact>,
}

/// `ptc_runs` 的读写口。
///
/// 生产实现包 `roostbot_db::PtcRunRepo`（`crates/roostbot-api/src/ptc_runs.rs`）；
/// 测试与无数据库模式用 [`MemoryPtcRunStore`]。与 `CommandJobStore` 一样**不进
/// `Stores`**：它是运行账本，不是领域存储。
#[async_trait]
pub trait PtcRunStore: Send + Sync + std::fmt::Debug {
    /// 执行前登记一行 `running`。
    async fn start(&self, run: NewPtcRun) -> Result<(), ToolError>;

    /// 收口：写终态、全量输出与产物清单。
    async fn finish(&self, id: uuid::Uuid, outcome: PtcRunOutcome) -> Result<(), ToolError>;
}

/// 内存实现：测试与无数据库模式。
#[derive(Debug, Default)]
pub struct MemoryPtcRunStore {
    rows: std::sync::Mutex<Vec<StoredPtcRun>>,
}

/// 内存账本里的一行（测试断言用）。
#[derive(Debug, Clone)]
pub struct StoredPtcRun {
    pub id: uuid::Uuid,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub turn_id: Option<TurnId>,
    pub code: String,
    pub capabilities: Vec<String>,
    pub outcome: Option<PtcRunOutcome>,
}

impl MemoryPtcRunStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前所有行（按登记顺序）。
    #[must_use]
    pub fn runs(&self) -> Vec<StoredPtcRun> {
        self.rows
            .lock()
            .expect("内存 ptc_runs 表锁未被毒化")
            .clone()
    }

    /// 单条（测试断言用）。
    #[must_use]
    pub fn get(&self, id: uuid::Uuid) -> Option<StoredPtcRun> {
        self.rows
            .lock()
            .expect("内存 ptc_runs 表锁未被毒化")
            .iter()
            .find(|row| row.id == id)
            .cloned()
    }
}

#[async_trait]
impl PtcRunStore for MemoryPtcRunStore {
    async fn start(&self, run: NewPtcRun) -> Result<(), ToolError> {
        let mut rows = self.rows.lock().expect("内存 ptc_runs 表锁未被毒化");
        if rows.iter().any(|row| row.id == run.id) {
            return Err(ToolError::Conflict(format!("ptc run {} 已存在", run.id)));
        }
        rows.push(StoredPtcRun {
            id: run.id,
            thread_id: run.thread_id,
            run_id: run.run_id,
            turn_id: run.turn_id,
            code: run.code,
            capabilities: run.capabilities,
            outcome: None,
        });
        Ok(())
    }

    async fn finish(&self, id: uuid::Uuid, outcome: PtcRunOutcome) -> Result<(), ToolError> {
        let mut rows = self.rows.lock().expect("内存 ptc_runs 表锁未被毒化");
        let Some(row) = rows.iter_mut().find(|row| row.id == id) else {
            return Err(ToolError::NotFound(format!("ptc run {id} 不存在")));
        };
        row.outcome = Some(outcome);
        Ok(())
    }
}

// ---------------------------------------------------------------- 参数

/// `execute_code` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ExecuteCodeArgs {
    /// 要在沙箱里执行的 Python 代码（≤ 64 KiB）。
    pub code: String,
    /// 运行时长上限（秒），默认 120，超过 900 按 900。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u64>,
    /// 本次运行显式声明的能力：`fs:read` / `fs:write:workspace` / `net:<name>`。
    /// 缺省 = 只读工作区 + 不联网。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<String>>,
    /// 额外注入的环境变量（只注入这里显式声明的；不继承控制面环境）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
}

// ---------------------------------------------------------------- 工具

/// 在沙箱里跑一段模型写的 Python。
#[derive(Debug)]
pub struct ExecuteCode {
    server: Arc<dyn ExecServer>,
    /// 控制面看得见的工作区根目录（写 code.py / SDK，跑完对比 mtime）。
    workspace_root: PathBuf,
    /// 沙箱里工作区的路径（local = 宿主路径，容器 = 挂载点）。
    sandbox_workspace: String,
    /// 部署允许的能力上限。
    ceiling: CapabilitySet,
    /// 本回合的工具面（生成 SDK + RPC 派发用）。`None` = 没接工具面。
    surface: Option<ToolSurface>,
    /// 运行账本；`None` = 没有数据库（全量输出不落库，只回尾部）。
    runs: Option<Arc<dyn PtcRunStore>>,
    /// 默认时长（测试可以把默认压小，生产用 [`DEFAULT_TIMEOUT_S`]）。
    default_timeout_s: u64,
    /// 是否启动控制面 RPC 桥（测试可以关掉）。
    rpc: bool,
    /// 执行面与控制面的网络关系：远端 provider 只能走主 HTTP 路由（issue #105）。
    rpc_transport: RpcTransport,
    /// 覆盖 `ROOSTBOT_PUBLIC_BASE_URL`（测试 / 单测注入；`None` = 读环境）。
    rpc_base_url: Option<String>,
}

impl ExecuteCode {
    #[must_use]
    pub fn new(
        server: Arc<dyn ExecServer>,
        workspace_root: impl Into<PathBuf>,
        sandbox_workspace: impl Into<String>,
    ) -> Self {
        Self {
            server,
            workspace_root: workspace_root.into(),
            sandbox_workspace: sandbox_workspace.into(),
            ceiling: CapabilitySet::deployment_ceiling(),
            surface: None,
            runs: None,
            default_timeout_s: DEFAULT_TIMEOUT_S,
            rpc: true,
            rpc_transport: RpcTransport::Loopback,
            rpc_base_url: None,
        }
    }

    /// 接上本回合的工具面（生成 SDK、RPC 派发都靠它）。
    #[must_use]
    pub fn with_surface(mut self, surface: ToolSurface) -> Self {
        self.surface = Some(surface);
        self
    }

    /// 覆盖部署允许的能力上限。
    #[must_use]
    pub fn with_ceiling(mut self, ceiling: CapabilitySet) -> Self {
        self.ceiling = ceiling;
        self
    }

    /// 接上 `ptc_runs` 账本（全量输出落库）。
    #[must_use]
    pub fn with_runs(mut self, runs: Arc<dyn PtcRunStore>) -> Self {
        self.runs = Some(runs);
        self
    }

    /// 覆盖默认时长（秒）；测试用。
    #[must_use]
    pub fn with_default_timeout_s(mut self, seconds: u64) -> Self {
        self.default_timeout_s = seconds.max(1);
        self
    }

    /// 关闭控制面 RPC 桥（测试用）。
    #[must_use]
    pub const fn without_rpc(mut self) -> Self {
        self.rpc = false;
        self
    }

    /// 指定执行面与控制面的网络关系（API 层按沙箱 provider 判定）。
    #[must_use]
    pub const fn with_rpc_transport(mut self, transport: RpcTransport) -> Self {
        self.rpc_transport = transport;
        self
    }

    /// 覆盖回连基址（缺省读 [`PUBLIC_BASE_URL_ENV`]）。
    #[must_use]
    pub fn with_rpc_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.rpc_base_url = Some(base_url.into());
        self
    }

    /// 部署对外基址：显式覆盖优先，否则读 [`PUBLIC_BASE_URL_ENV`]。
    fn public_base_url(&self) -> Option<String> {
        self.rpc_base_url.clone().or_else(|| {
            std::env::var(PUBLIC_BASE_URL_ENV)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
    }

    /// 起本回合的回连通道。
    ///
    /// - 配了对外基址 → 主 HTTP 路由（远端 provider 的唯一选择；本地同样可用）；
    /// - 本地 / 同宿主执行面且没配基址 → 回环桥（原行为）；
    /// - 远端 provider 且没配基址 → **不起通道**，env 标 `ROOSTBOT_RPC_REACHABLE=0`，
    ///   脚本立刻拿到"本次运行没有回连通道"，而不是 `Errno 111`。
    async fn start_rpc_channel(&self, ctx: &ToolCtx) -> Option<RpcBridge> {
        if !self.rpc {
            return None;
        }
        let surface = self.surface.as_ref()?;
        if let Some(base_url) = self.public_base_url() {
            return Some(start_remote_bridge(
                &base_url,
                surface.clone(),
                ctx.clone(),
                Some(self.workspace_root.clone()),
            ));
        }
        if self.rpc_transport == RpcTransport::Remote {
            tracing::warn!(
                transport = ?self.rpc_transport,
                env = PUBLIC_BASE_URL_ENV,
                "远端沙箱没有配置回连基址：本次运行没有控制面 RPC 通道"
            );
            return None;
        }
        match start_rpc_bridge(
            surface.clone(),
            ctx.clone(),
            Some(self.workspace_root.clone()),
        )
        .await
        {
            Ok(bridge) => Some(bridge),
            Err(err) => {
                tracing::warn!(error = %err, "PTC 控制面 RPC 桥启动失败");
                None
            }
        }
    }

    /// 沙箱里的工作区相对路径 → 执行面路径。
    ///
    /// 宿主路径 → 沙箱路径的映射只有一个来源：(`workspace_root`, `sandbox_workspace`)。
    /// local 两者相同（等价身份映射），docker 是 bind mount，daytona / ssh 由 provider
    /// 把它映射进沙箱。**写入与 argv 必须共用这份推导**，否则远端沙箱里看不到当前 run
    /// 的 `code.py`（issue #158）。
    fn sandbox_path(&self, relative: &str) -> String {
        sandbox_join(&self.sandbox_workspace, relative)
    }

    /// 代码在沙箱里的路径（写进 argv，也是 `write_file` 的落点）。
    fn sandbox_code_path(&self, run_id: uuid::Uuid) -> String {
        self.sandbox_path(&format!("{RUNS_DIR}/{run_id}/code.py"))
    }

    /// SDK 在沙箱里的目录。
    fn sandbox_sdk_dir(&self) -> String {
        self.sandbox_path(SDK_DIR)
    }

    /// 写 code.py / roostbot_tools.py / sitecustomize.py。
    ///
    /// 全部经执行面写：控制面宿主目录在远端 provider 上不是沙箱视角，直接 `tokio::fs`
    /// 写只会落在控制面（issue #158 的根因）。内部文件不受本次运行的能力清单约束
    /// （能力清单约束的是脚本），用 workspace 写策略让执行面做同一套路径预检。
    async fn prepare_files(
        &self,
        run_id: uuid::Uuid,
        code: &str,
        capabilities: &CapabilitySet,
    ) -> Result<(), CodeExecError> {
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![self.sandbox_workspace.clone()],
            network_access: false,
            excluded: Vec::new(),
        };
        let sdk_source = self.surface.as_ref().map_or_else(
            || render_sdk(&ToolSurface::default(), capabilities),
            |surface| render_sdk(surface, capabilities),
        );
        let sdk_dir = self.sandbox_sdk_dir();
        let mpl_dir = self.sandbox_path(&format!("{STATE_DIR}/mpl"));
        let files = [
            (self.sandbox_code_path(run_id), code.to_owned()),
            (
                sandbox_join(&sdk_dir, &format!("{SDK_MODULE}.py")),
                sdk_source,
            ),
            (
                sandbox_join(&sdk_dir, "sitecustomize.py"),
                sitecustomize_source().to_owned(),
            ),
            // matplotlib 的缓存/配置目录（`MPLCONFIGDIR` 指到这儿）：**不算产物**。
            // 执行面没有 mkdir 原语，写一个占位文件让 `write_file` 顺手把目录建出来。
            (sandbox_join(&mpl_dir, ".keep"), String::new()),
        ];
        for (path, contents) in files {
            self.server
                .write_file(&path, &contents, &policy)
                .await
                .map_err(|err| sandbox_write(&err))?;
        }
        Ok(())
    }

    /// 采集执行前后的产物差。
    async fn artifacts_before_after(
        &self,
        before: Snapshot,
    ) -> Result<(Vec<Artifact>, bool, u64), CodeExecError> {
        let root = self.workspace_root.clone();
        let after = tokio::task::spawn_blocking(move || snapshot_workspace(&root))
            .await
            .map_err(|err| CodeExecError::Sandbox(format!("产物快照任务失败: {err}")))?
            .map_err(|err| sandbox_io(&err))?;
        let artifacts = diff_snapshots(&before, &after);
        let mut total = 0u64;
        for artifact in &artifacts {
            total = total.saturating_add(artifact.size);
        }
        let truncated = artifacts.len() > ARTIFACT_LIST_LIMIT
            || total > ARTIFACT_RUN_LIMIT
            || artifacts
                .iter()
                .any(|artifact| artifact.size > ARTIFACT_FILE_LIMIT);
        Ok((artifacts, truncated, total))
    }
}

/// 沙箱路径拼接（沙箱一律 POSIX；不走 `Path` 以免在 Windows 控制面上拼出 `\`）。
fn sandbox_join(base: &str, relative: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        relative.to_owned()
    } else {
        format!("{base}/{relative}")
    }
}

fn sandbox_io(err: &std::io::Error) -> CodeExecError {
    CodeExecError::Sandbox(format!("写工作区失败: {err}"))
}

/// 执行面写失败：文案带路径/后端原因，机器码仍是 `sandbox_not_ready`。
fn sandbox_write(err: &ExecError) -> CodeExecError {
    CodeExecError::Sandbox(format!("写工作区失败: {err}"))
}

/// 尾部截断：超长只留尾部，并标注截掉了多少字节。
fn tail_output(raw: &str, limit: usize) -> String {
    if raw.len() <= limit {
        return raw.to_owned();
    }
    let mut start = raw.len() - limit;
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    format!("…（已截断 {start} 字节）\n{}", &raw[start..])
}

/// 沙箱里的 `python3 -I -B -c <bootstrap> <code.py>`。
///
/// 引导串不碰用户代码：只把 SDK 目录放进 `sys.path`、按路径执行 SDK 的
/// `sitecustomize.py`（chdir + 能力守卫），再 `runpy.run_path` 跑用户文件。
///
/// 按路径执行的原因见模块文档：发行版预加载的 `sitecustomize` 会让
/// `import sitecustomize` 变成 no-op。
#[must_use]
pub fn code_argv(code_path: &str, sdk_path: &str) -> Vec<String> {
    let sitecustomize = format!("{}/sitecustomize.py", sdk_path.trim_end_matches('/'));
    let bootstrap = format!(
        "import sys, runpy; sys.path.insert(0, {sdk}); \
         runpy.run_path({sitecustomize}, run_name='__roostbot_sitecustomize__'); \
         runpy.run_path(sys.argv[1], run_name='__main__')",
        sdk = python_literal(sdk_path),
        sitecustomize = python_literal(&sitecustomize),
    );
    vec![
        PYTHON.to_owned(),
        "-I".to_owned(),
        "-B".to_owned(),
        "-c".to_owned(),
        bootstrap,
        code_path.to_owned(),
    ]
}

/// 把任意字符串变成一个**合法 Python 字面量**（JSON 字符串与 Python 兼容）。
fn python_literal(raw: &str) -> String {
    serde_json::to_string(raw).unwrap_or_else(|_| "\"\"".to_owned())
}

/// 沙箱里的环境变量：白名单 + 显式声明的 `env`。**绝不继承控制面环境**。
#[must_use]
pub fn build_env(
    sandbox_workspace: &str,
    sdk_path: &str,
    capabilities: &CapabilitySet,
    rpc: Option<(&str, &str)>,
    explicit: Option<&BTreeMap<String, String>>,
) -> Vec<(String, String)> {
    let mut env = vec![
        (
            "PATH".to_owned(),
            std::env::var("PATH").unwrap_or_else(|_| DEFAULT_PATH.to_owned()),
        ),
        ("HOME".to_owned(), sandbox_workspace.to_owned()),
        (
            "LANG".to_owned(),
            std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".to_owned()),
        ),
        (TURN_CWD_ENV.to_owned(), sandbox_workspace.to_owned()),
        (SDK_PATH_ENV.to_owned(), sdk_path.to_owned()),
        (
            AGENTS_PATH_ENV.to_owned(),
            format!("{}/.agents", sandbox_workspace.trim_end_matches('/')),
        ),
        ("PYTHONPATH".to_owned(), sdk_path.to_owned()),
        (CAPABILITIES_ENV.to_owned(), capabilities.to_csv()),
        // 无显示环境下的 matplotlib：画图落文件，不进上下文（契约验收 3）。
        ("MPLBACKEND".to_owned(), "Agg".to_owned()),
        // 缓存配置也塞进 `.roostbot/`（不算产物），否则它会在工作区里
        // 生成 `~/.config/matplotlib` 并污染产物清单。
        (
            "MPLCONFIGDIR".to_owned(),
            format!(
                "{}/{STATE_DIR}/mpl",
                sandbox_workspace.trim_end_matches('/')
            ),
        ),
    ];
    if let Some((url, token)) = rpc {
        env.push((RPC_URL_ENV.to_owned(), url.to_owned()));
        env.push((RPC_TOKEN_ENV.to_owned(), token.to_owned()));
        env.push((RPC_REACHABLE_ENV.to_owned(), "1".to_owned()));
    } else {
        // 明确告诉脚本"这次没有回连通道"：远端沙箱里 `ROOSTBOT_RPC_URL` 本来就
        // 指向沙箱自己，连它只会得到 Errno 111（issue #105）。
        env.push((RPC_REACHABLE_ENV.to_owned(), "0".to_owned()));
    }
    if let Some(explicit) = explicit {
        for (key, value) in explicit {
            env.push((key.clone(), value.clone()));
        }
    }
    env
}

/// 显式 `env` 不允许覆盖控制面的保留变量（否则 `ROOSTBOT_CAPABILITIES` 能被脚本伪造）。
fn validate_explicit_env(explicit: Option<&BTreeMap<String, String>>) -> Result<(), CodeExecError> {
    let Some(explicit) = explicit else {
        return Ok(());
    };
    for key in explicit.keys() {
        if key.starts_with("ROOSTBOT_") {
            return Err(CodeExecError::Invalid(format!(
                "env 不允许覆盖保留变量 {key}（能力清单只能通过 capabilities 声明）"
            )));
        }
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            return Err(CodeExecError::Invalid(format!("env 变量名非法: {key}")));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- 控制面 RPC

/// 执行面与控制面的网络关系：决定 RPC 走**回环桥**还是**主 HTTP 路由**。
///
/// 由 API 层按沙箱 provider 判定（`crate::sandbox::ptc_rpc_transport`）：
/// 工具层只认"能不能看见控制面的回环地址"，不认 provider 名字。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RpcTransport {
    /// local / 同宿主 docker：脚本能看见控制面的 `127.0.0.1`。
    #[default]
    Loopback,
    /// daytona 这类远端 provider：回环属于沙箱自己，只能走控制面公网基址。
    Remote,
}

/// 控制面 RPC 桥：脚本经 HTTP 调 surface 里的工具（**不经过模型**）。
///
/// 两条通道，同一份派发（[`RpcSession::dispatch`]）：
/// - [`RpcTransport::Loopback`] → 本进程 `127.0.0.1:<port>/call` 的极简 HTTP 桥；
/// - [`RpcTransport::Remote`] → 主 HTTP 服务的 [`RPC_PATH`]，靠
///   `ROOSTBOT_PUBLIC_BASE_URL` 拼绝对地址（issue #105）。
///
/// 两种都是**一次性 token + 按 run 注销**：`Drop` 一执行，脚本立刻调不动控制面。
#[derive(Debug)]
pub struct RpcBridge {
    /// 脚本用的地址（回环：`http://127.0.0.1:<port>/call`；远端：`<base>/api/v1/ptc/call`）。
    url: String,
    /// 随机 bearer token：控制面之外的本机进程猜不到。
    token: String,
    /// 本次运行的会话（回环与主路由共用；`Drop` 时从注册表摘掉）。
    session: Arc<RpcSession>,
    /// 回环桥独有的监听任务；走主路由时是 `None`。
    loopback: Option<LoopbackBridge>,
}

#[derive(Debug)]
struct LoopbackBridge {
    addr: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for RpcBridge {
    fn drop(&mut self) {
        // 运行结束就撤桥：token 从注册表消失，脚本不能再调控制面。
        unregister_rpc_session(self.session.token());
        if let Some(loopback) = &self.loopback {
            loopback.task.abort();
        }
    }
}

impl RpcBridge {
    /// 测试用：回环桥实际监听的地址（走主路由时是 `None`）。
    #[must_use]
    pub fn addr(&self) -> Option<std::net::SocketAddr> {
        self.loopback.as_ref().map(|bridge| bridge.addr)
    }

    /// 测试用：bearer token。
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// 脚本用的 URL。
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }
}

/// 请求体。
#[derive(Debug, Deserialize)]
pub struct RpcRequest {
    /// 一次性 token（主 HTTP 路由也可以放在 `Authorization: Bearer`）。
    pub token: String,
    /// surface 里的工具名。
    pub tool: String,
    #[serde(default)]
    pub args: Value,
}

/// 一次派发的结局。
///
/// `body` 是回给脚本的 JSON（`{ok, result}` / `{ok, error}`，与回环桥逐字节同形）；
/// `rejection` 非空表示**通道层**拒绝（token / 白名单 / 次数），HTTP 面据此给状态码。
/// 工具自己失败（`invalid_args`、`failed`…）不是 HTTP 错误，`rejection` 为 `None`。
#[derive(Debug)]
pub struct RpcDispatch {
    pub body: Value,
    pub rejection: Option<RpcRejection>,
}

/// 通道层拒绝的原因。**状态码由 API 层决定**（工具层不认 HTTP）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcRejection {
    /// token 不认识（运行已结束、属于别的进程，或伪造）。
    Unauthorized,
    /// 请求不是合法 JSON / 缺字段。
    BadRequest,
    /// `execute_code` 递归，或工具不在本次 surface 白名单里。
    NotAuthorized,
    /// 本次运行的控制面调用次数超限。
    CallLimit,
}

/// 一次运行的 RPC 会话：回环桥与主 HTTP 路由**共用同一份派发逻辑**。
///
/// 只在运行期间存在：`execute_code` 开始前注册，结束（[`RpcBridge`] 的 `Drop`）即注销。
/// token 是 256 bit 随机值，一次运行一个。
#[derive(Debug)]
pub struct RpcSession {
    token: String,
    surface: ToolSurface,
    ctx: ToolCtx,
    calls: AtomicUsize,
    result_dir: Option<PathBuf>,
}

impl RpcSession {
    /// 本次运行的 bearer token。
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// 已经用掉的控制面调用次数（审计 / 测试）。
    #[must_use]
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// 派发一次调用（回环桥与主 HTTP 路由都走这里）。
    pub async fn dispatch(&self, request: RpcRequest) -> RpcDispatch {
        dispatch_rpc(
            request,
            &self.surface,
            &self.ctx,
            &self.token,
            &self.calls,
            self.result_dir.as_deref(),
        )
        .await
    }
}

fn new_rpc_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::now_v7().simple(),
        uuid::Uuid::now_v7().simple()
    )
}

/// 进程内的 RPC 会话表：token → 会话。
///
/// 为什么是进程内：会话捏着本次运行的 `ToolSurface` / `ToolCtx`（不可序列化），
/// 而 PTC 的脚本本来就跑在"发起这次运行的那个进程"旁边。代价见
/// `docs/adr/0021-ptc-remote-rpc.md`：多实例部署要靠 ingress 粘住同一个 run。
fn rpc_sessions() -> &'static std::sync::Mutex<HashMap<String, Arc<RpcSession>>> {
    static SESSIONS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Arc<RpcSession>>>> =
        std::sync::OnceLock::new();
    SESSIONS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// 注册一次运行的 RPC 会话。调用方负责用 [`unregister_rpc_session`] 收口
/// （[`RpcBridge`] 的 `Drop` 就是干这个的）。
#[must_use]
pub fn register_rpc_session(
    surface: ToolSurface,
    ctx: ToolCtx,
    result_dir: Option<PathBuf>,
) -> Arc<RpcSession> {
    let token = new_rpc_token();
    let session = Arc::new(RpcSession {
        token: token.clone(),
        surface,
        ctx,
        calls: AtomicUsize::new(0),
        result_dir,
    });
    rpc_sessions()
        .lock()
        .expect("RPC 会话表锁未被毒化")
        .insert(token, Arc::clone(&session));
    session
}

/// 按 token 找会话（主 HTTP 路由用）。`None` = 没有这次运行（已结束/别的进程/伪造）。
#[must_use]
pub fn rpc_session(token: &str) -> Option<Arc<RpcSession>> {
    rpc_sessions()
        .lock()
        .expect("RPC 会话表锁未被毒化")
        .get(token)
        .map(Arc::clone)
}

/// 注销会话（运行结束）。
pub fn unregister_rpc_session(token: &str) {
    rpc_sessions()
        .lock()
        .expect("RPC 会话表锁未被毒化")
        .remove(token);
}

/// 当前注册中的会话数（测试 / 诊断用）。
#[must_use]
pub fn rpc_session_count() -> usize {
    rpc_sessions().lock().expect("RPC 会话表锁未被毒化").len()
}

/// 起一个只监听 127.0.0.1 的 RPC 桥（local / 同宿主执行面）。`surface` 是本次运行
/// 允许被调用的工具集合。
pub async fn start_rpc_bridge(
    surface: ToolSurface,
    ctx: ToolCtx,
    result_dir: Option<PathBuf>,
) -> std::io::Result<RpcBridge> {
    // 先 bind 再注册会话：bind 失败就不留下没人收口的 token。
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let session = register_rpc_session(surface, ctx, result_dir);
    let token = session.token().to_owned();
    let listener_session = Arc::clone(&session);
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _peer)) = listener.accept().await else {
                break;
            };
            let session = Arc::clone(&listener_session);
            tokio::spawn(async move {
                if let Err(err) = serve_rpc(stream, session).await {
                    tracing::debug!(error = %err, "PTC 控制面 RPC 连接结束");
                }
            });
        }
    });
    Ok(RpcBridge {
        url: format!("http://{addr}/call"),
        token,
        session,
        loopback: Some(LoopbackBridge { addr, task }),
    })
}

/// 起远端回连通道：脚本直接打主 HTTP 服务的 [`RPC_PATH`]。
///
/// 不监听任何端口——回连入口就是控制面自己的 HTTP 服务（路由见
/// `roostbot-api` 的 `routes::ptc`），所以这里没有可失败的点。
pub fn start_remote_bridge(
    base_url: &str,
    surface: ToolSurface,
    ctx: ToolCtx,
    result_dir: Option<PathBuf>,
) -> RpcBridge {
    let session = register_rpc_session(surface, ctx, result_dir);
    RpcBridge {
        url: join_public_url(base_url, RPC_PATH),
        token: session.token().to_owned(),
        session,
        loopback: None,
    }
}

/// 把部署基址与路由路径拼成绝对地址（容忍基址带尾斜杠与路径前缀）。
#[must_use]
pub fn join_public_url(base_url: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

async fn serve_rpc(stream: tokio::net::TcpStream, session: Arc<RpcSession>) -> std::io::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half.take(RPC_BODY_LIMIT as u64));
    let mut line = String::new();
    let read = reader.read_line(&mut line).await?;
    let response = if read == 0 {
        rpc_error("bad_request", "空请求")
    } else {
        match serde_json::from_str::<RpcRequest>(&line) {
            Ok(request) => session.dispatch(request).await.body,
            Err(err) => rpc_error("bad_request", &format!("请求不是合法 JSON: {err}")),
        }
    };
    let mut payload = serde_json::to_vec(&response).unwrap_or_default();
    payload.push(b'\n');
    write_half.write_all(&payload).await?;
    write_half.shutdown().await?;
    Ok(())
}

async fn dispatch_rpc(
    request: RpcRequest,
    surface: &ToolSurface,
    ctx: &ToolCtx,
    token: &str,
    calls: &AtomicUsize,
    result_dir: Option<&Path>,
) -> RpcDispatch {
    if request.token != token {
        return rejected(
            RpcRejection::Unauthorized,
            rpc_error("unauthorized", "token 不匹配"),
        );
    }
    if request.tool == TOOL_NAME {
        return rejected(
            RpcRejection::NotAuthorized,
            rpc_error(
                "recursive_execute_code",
                "execute_code 不能从脚本里再调自己（每次运行都是新进程）",
            ),
        );
    }
    if calls.fetch_add(1, Ordering::SeqCst) >= MAX_RPC_CALLS {
        return rejected(
            RpcRejection::CallLimit,
            rpc_error(
                "rpc_call_limit",
                &format!("本次运行的控制面调用超过 {MAX_RPC_CALLS} 次"),
            ),
        );
    }
    let Some(tool) = surface.get(&request.tool) else {
        return rejected(
            RpcRejection::NotAuthorized,
            rpc_error(
                "tool_not_in_surface",
                &format!(
                    "{} 不在本回合工具面里（被 tools_deny 过滤或未注册）",
                    request.tool
                ),
            ),
        );
    };
    let body = match tool.call(ctx, request.args).await {
        Ok(output) => {
            let result = serde_json::from_str::<Value>(&output.content)
                .unwrap_or(Value::String(output.content));
            let result = bound_rpc_result(result, result_dir).await;
            json!({ "ok": true, "result": result })
        }
        Err(err) => rpc_error(tool_error_code(&err), &err.to_string()),
    };
    RpcDispatch {
        body,
        rejection: None,
    }
}

fn rejected(reason: RpcRejection, body: Value) -> RpcDispatch {
    RpcDispatch {
        body,
        rejection: Some(reason),
    }
}

/// 契约 §4.3：结构化结果超过 256 KiB → 落文件、只回 `{truncated, path, bytes}`。
///
/// 为什么在控制面落盘而不是脚本里：脚本可能没有 `fs:write:workspace`，
/// 而"把大结果从上下文里挪出去"是控制面的职责；落盘目录是 `.roostbot/`，
/// 不属于工作区产物（快照会跳过它）。
async fn bound_rpc_result(result: Value, result_dir: Option<&Path>) -> Value {
    let encoded = serde_json::to_vec(&result).unwrap_or_default();
    let bytes = encoded.len();
    if bytes <= RPC_RESULT_LIMIT {
        return result;
    }
    if let Some(dir) = result_dir {
        let name = format!("{}.json", uuid::Uuid::now_v7().simple());
        let path = dir.join(&name);
        let written = async {
            tokio::fs::create_dir_all(dir).await?;
            tokio::fs::write(&path, &encoded).await
        }
        .await;
        match written {
            Ok(()) => {
                return json!({
                    "truncated": true,
                    "path": format!("{RPC_RESULTS_DIR}/{name}"),
                    "bytes": bytes,
                    "note": "结果超过 256 KiB，已落到工作区；用 read_file 分段读。",
                });
            }
            Err(err) => {
                tracing::warn!(error = %err, "PTC 大结果落盘失败，改为只回摘要");
            }
        }
    }
    json!({
        "truncated": true,
        "path": Value::Null,
        "bytes": bytes,
        "note": "结果超过 256 KiB，且本次运行没有可写的结果目录；只回字节数。",
    })
}

/// 工具错误 → 稳定的 RPC 错误码。
fn tool_error_code(err: &ToolError) -> &str {
    match err {
        ToolError::InvalidArgs(_) => "invalid_args",
        ToolError::Failed(_) => "failed",
        ToolError::Refused(_) => "refused",
        ToolError::NotFound(_) => "not_found",
        ToolError::MemoryScopeDenied(_) => "memory_scope_denied",
        ToolError::Conflict(_) => "conflict",
        ToolError::QuotaExceeded(_) => "quota_exceeded",
        ToolError::NeedsApproval(_) => "needs_approval",
        // MCP 直接工具等外部调用自带稳定 code（`tool_not_found` / `transport` …）。
        ToolError::Coded { code, .. } => code,
        ToolError::Timeout => "timeout",
    }
}

/// 回给脚本的错误体。主 HTTP 路由也用同一形（`roostbot-api::routes::ptc`）。
#[must_use]
pub fn rpc_error(code: &str, message: &str) -> Value {
    json!({
        "ok": false,
        "error": { "code": code, "message": message },
    })
}

// ---------------------------------------------------------------- 工具实现

#[async_trait]
impl Tool for ExecuteCode {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ExecuteCodeArgs>(
            TOOL_NAME,
            "在沙箱里执行一段 Python 代码（每次一个新进程）。代码里可以 `from roostbot_tools import ...` \
             直接调用本次运行可用的工具，做循环、聚合、画图——只有 print 的尾部结果回到上下文。\
             默认只读工作区、不联网；写文件要显式声明 fs:write:workspace，联网要声明 net:<name>。",
        )
    }

    /// 代码会改工作区：与 `run_command` 一样串行（同批并发脚本可能互相踩文件）。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: ExecuteCodeArgs = serde_json::from_value(args)
            .map_err(|err| ToolError::InvalidArgs(format!("invalid_args: {err}")))?;
        self.run(ctx, parsed)
            .await
            .map_err(CodeExecError::into_tool_error)
    }
}

impl ExecuteCode {
    async fn run(&self, ctx: &ToolCtx, args: ExecuteCodeArgs) -> Result<ToolOutput, CodeExecError> {
        // 1. 校验：代码体积 → 能力解析 → 能力上限 → 显式 env。
        let code_bytes = args.code.len();
        if code_bytes > MAX_CODE_BYTES {
            return Err(CodeExecError::CodeTooLarge {
                bytes: code_bytes,
                limit: MAX_CODE_BYTES,
            });
        }
        let capabilities = CapabilitySet::parse(args.capabilities.as_deref().unwrap_or(&[]))?;
        capabilities.check_within(&self.ceiling)?;
        validate_explicit_env(args.env.as_ref())?;

        let timeout_s = args
            .timeout_s
            .unwrap_or(self.default_timeout_s)
            .clamp(1, MAX_TIMEOUT_S);
        let run_id = uuid::Uuid::now_v7();

        // 2. 落盘：code.py + SDK + sitecustomize。
        self.prepare_files(run_id, &args.code, &capabilities)
            .await?;
        let code_path = self.sandbox_code_path(run_id);
        let sdk_path = self.sandbox_sdk_dir();

        // 3. 执行前快照（产物对比的基线）。
        //
        // 远端 provider 的宿主工作区不是沙箱视角：宿主快照永远看不到脚本在沙箱里写的
        // 文件。执行面能把宿主工作区映射到别处（daytona / ssh）就说明是远端；v1 不做
        // 伪造，产物清单直接为空（docs/contracts/ptc.md §6）。local / docker
        // （bind mount）仍然用宿主快照。
        let remote_workspace = self.server.map_path(&self.workspace_root).is_some();
        if remote_workspace {
            tracing::debug!(
                workspace = %self.workspace_root.display(),
                "PTC 运行在远端执行面：v1 不采集产物清单"
            );
        }
        let before = if remote_workspace {
            None
        } else {
            let root = self.workspace_root.clone();
            Some(
                tokio::task::spawn_blocking(move || snapshot_workspace(&root))
                    .await
                    .map_err(|err| CodeExecError::Sandbox(format!("产物快照任务失败: {err}")))?
                    .map_err(|err| sandbox_io(&err))?,
            )
        };

        // 4. 账本登记（失败只记日志：账本不该把一次运行变成失败）。
        if let Some(runs) = &self.runs {
            let run = NewPtcRun {
                id: run_id,
                thread_id: ctx.thread_id,
                run_id: ctx.run_id,
                turn_id: ctx.turn_id,
                code: args.code.clone(),
                code_bytes,
                capabilities: capabilities.to_strings(),
            };
            if let Err(err) = runs.start(run).await {
                tracing::warn!(run = %run_id, error = %err, "ptc_runs 登记失败，本次运行照常");
            }
        }

        // 5. 控制面 RPC 通道（脚本里调 surface 工具的唯一通路）。
        let bridge = self.start_rpc_channel(ctx).await;
        let rpc = bridge.as_ref().map(|bridge| (bridge.url(), bridge.token()));

        // 6. 执行。
        let mut env = build_env(
            &self.sandbox_workspace,
            &sdk_path,
            &capabilities,
            rpc,
            args.env.as_ref(),
        );
        // 配了对外基址时把它也交给脚本：`_call_control_plane` 的 URLError 提示据此
        // 判断"这是远端部署"（issue #156）。地址与 `ROOSTBOT_RPC_URL` 同源，不是秘密。
        if let Some(base_url) = self.public_base_url() {
            env.push((PUBLIC_BASE_URL_ENV.to_owned(), base_url));
        }
        let policy = if capabilities.allows_write() {
            SandboxPolicy::WorkspaceWrite {
                writable_roots: vec![self.sandbox_workspace.clone()],
                network_access: capabilities.allows_network(),
                excluded: Vec::new(),
            }
        } else {
            SandboxPolicy::ReadOnly {
                network_access: capabilities.allows_network(),
            }
        };
        let request = ExecRequest {
            command: code_argv(&code_path, &sdk_path),
            cwd: Some(self.sandbox_workspace.clone()),
            env,
            timeout_ms: timeout_s.saturating_mul(1_000),
            policy,
        };

        let started = Instant::now();
        let outcome = run_with_grace(Arc::clone(&self.server), request, timeout_s).await;
        // 先撤桥再对比产物：脚本结束后不应再有控制面调用。
        drop(bridge);
        let duration_ms = started.elapsed().as_millis() as u64;

        // 7. 产物对比。
        let (mut artifacts, artifacts_truncated, artifacts_bytes) = match before {
            Some(before) => self.artifacts_before_after(before).await?,
            // 远端执行面：v1 不做产物回传（见模块文档与 docs/contracts/ptc.md §6）。
            None => (Vec::new(), false, 0),
        };

        let (status, exit_code, killed, stdout, stderr) = match outcome {
            RunOutcome::Finished(result) => (
                if result.exit_code == 0 {
                    PtcStatus::Done
                } else {
                    PtcStatus::Failed
                },
                Some(result.exit_code),
                false,
                result.stdout,
                result.stderr,
            ),
            RunOutcome::Killed => (PtcStatus::Killed, None, true, String::new(), String::new()),
            RunOutcome::Failed(message) => {
                return Err(CodeExecError::Sandbox(message));
            }
        };

        // 8. 账本收口（全量输出在这里；回给模型的是尾部）。
        let outcome_record = PtcRunOutcome {
            status,
            exit_code,
            killed,
            duration_ms,
            stdout: stdout.clone(),
            stderr: stderr.clone(),
            artifacts: artifacts.clone(),
        };
        let settled = match &self.runs {
            Some(runs) => Some(runs.finish(run_id, outcome_record).await),
            None => None,
        };
        if let Some(Err(err)) = settled {
            tracing::warn!(run = %run_id, error = %err, "ptc_runs 收口失败");
        }

        // 9. 能力违反：先看脚本守卫生成的哨兵（进程内拦截），再看产物（进程外兜底）。
        if let Some(reason) = capability_violation(&stderr) {
            return Err(CodeExecError::CapabilityDenied(reason));
        }
        // 远端 v1 的产物清单恒为空 → 进程外兜底只在 local / docker 生效；进程内
        // sitecustomize 守卫仍是主拦截（docs/contracts/ptc.md §6）。
        if !capabilities.allows_write() && !artifacts.is_empty() {
            let names: Vec<&str> = artifacts.iter().map(|item| item.path.as_str()).collect();
            return Err(CodeExecError::CapabilityDenied(format!(
                "运行改动了工作区文件（{}），但本次运行没有声明 fs:write:workspace。\
                 重新声明该能力后再跑（这也是 approval 批准的范围）。",
                names.join(", ")
            )));
        }
        if artifacts.len() > ARTIFACT_LIST_LIMIT {
            artifacts.truncate(ARTIFACT_LIST_LIMIT);
        }

        // 10. 回给模型：尾部输出 + 产物清单。
        let artifact_count = artifacts.len();
        let stdout_truncated = stdout.len() > OUTPUT_LIMIT;
        let stderr_truncated = stderr.len() > OUTPUT_LIMIT;
        let content = json!({
            "run_id": run_id.to_string(),
            "code_path": format!("{RUNS_DIR}/{run_id}/code.py"),
            "exit_code": exit_code,
            "killed": killed,
            "stdout": tail_output(&stdout, OUTPUT_LIMIT),
            "stderr": tail_output(&stderr, OUTPUT_LIMIT),
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
            "duration_ms": duration_ms,
            "timeout_s": timeout_s,
            "capabilities": capabilities.to_strings(),
            "artifacts": artifacts,
            "artifacts_truncated": artifacts_truncated,
            "artifacts_bytes": artifacts_bytes,
            "note": "全量输出在 ptc_runs 账本；产物不会自动 publish，需要时显式调用 publish_artifact。",
        })
        .to_string();
        let preview = match exit_code {
            Some(code) => format!("exit {code} · {duration_ms} ms · {artifact_count} 个产物"),
            None => format!("killed · {duration_ms} ms"),
        };
        Ok(ToolOutput {
            content,
            preview,
            events: Vec::new(),
            artifact: None,
        })
    }
}

/// 执行结果（把三种结局拉平，方便统一走账本）。
enum RunOutcome {
    Finished(ExecResult),
    Killed,
    Failed(String),
}

/// TODO(ptc-stream): 目前 provider 一次性把全量 stdout/stderr 收进 `ExecResult`，
/// 一段 `while True: print(...)` 在超时之前就能把控制面内存吃满。真正的解法是
/// runner 侧按 32 KiB 尾部流式落账本（契约 §7 的 SSE），v1 接受这个上限。
///
/// 调 provider，并加一层"比 provider 超时再等 [`OUTER_GRACE`]"的安全网。
async fn run_with_grace(
    server: Arc<dyn ExecServer>,
    request: ExecRequest,
    timeout_s: u64,
) -> RunOutcome {
    let budget = Duration::from_millis(timeout_s.saturating_mul(1_000)) + OUTER_GRACE;
    match tokio::time::timeout(budget, server.exec(request)).await {
        Ok(Ok(result)) => RunOutcome::Finished(result),
        // provider 到点终止 / 外层兜底超时：契约 §8 —— 200 结果里 killed:true。
        Ok(Err(ExecError::Timeout(_))) | Err(_) => RunOutcome::Killed,
        Ok(Err(ExecError::Denied(reason))) => RunOutcome::Failed(format!("exec_denied: {reason}")),
        Ok(Err(ExecError::Unavailable(reason))) => {
            RunOutcome::Failed(format!("sandbox_not_ready: {reason}"))
        }
        Ok(Err(ExecError::PathEscapes(reason))) => {
            RunOutcome::Failed(format!("sandbox_path_invalid: {reason}"))
        }
        Ok(Err(ExecError::Sandbox { kind, message })) => {
            RunOutcome::Failed(format!("sandbox_not_ready: {kind:?}: {message}"))
        }
    }
}

/// 脚本守卫写出的 `[roostbot] capability_denied: ...` → 具体原因。
fn capability_violation(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .find(|line| line.contains(CAPABILITY_SENTINEL))
        .map(|line| line[line.find(CAPABILITY_SENTINEL).unwrap_or(0)..].to_owned())
}

// ---------------------------------------------------------------- SDK 生成

/// 渲染本次运行的 `roostbot_tools.py`。
///
/// 导出：`read_file` / `write_file` / `list_dir`（沙箱本地；若在 surface 里则改走控制面），
/// 以及 surface 里其它非 MCP 工具（控制面 RPC）。`execute_code` 永不导出。
#[must_use]
pub fn render_sdk(surface: &ToolSurface, capabilities: &CapabilitySet) -> String {
    let mut exported = String::new();
    let mut mcp_pending: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut used: BTreeSet<String> = BTreeSet::new();
    let surface_names: Vec<String> = surface
        .specs()
        .iter()
        .map(|spec| spec.name.clone())
        .collect();

    for spec in surface.specs() {
        if spec.name == TOOL_NAME {
            continue;
        }
        if spec.name.starts_with(MCP_TOOL_PREFIX) {
            mcp_pending.push(spec.name.clone());
            continue;
        }
        let mut ident = python_ident(&spec.name);
        if used.contains(&ident) {
            // 冲突：用完整名字（含前缀）的 snake_case，这是契约 §4.2 的"加模块前缀"。
            ident = python_ident(&spec.name.replace("__", "_"));
        }
        while used.contains(&ident) {
            ident.push('_');
        }
        used.insert(ident.clone());
        names.push(ident.clone());
        exported.push_str(&render_wrapper(&ident, spec));
        exported.push('\n');
    }

    // 沙箱本地的文件工具：surface 没给就用 SDK 自带的实现（这是"只读工作区"的默认能力）。
    let mut local_primitives = String::new();
    for tool in LOCAL_FILE_TOOLS {
        if surface_names.iter().any(|name| name == tool) || used.contains(tool) {
            continue;
        }
        used.insert(tool.to_owned());
        names.push(tool.to_owned());
        local_primitives.push_str(&render_local_primitive(tool));
    }
    // surface 里的 file 工具已经作为 RPC 包装导出；名字要进 __all__。

    let mut out = String::new();
    out.push_str(&sdk_header(capabilities));
    out.push_str(SDK_COMMON);
    out.push_str(&local_primitives);
    out.push_str(&exported);
    let pending = serde_json::to_string(&mcp_pending).unwrap_or_else(|_| "[]".to_owned());
    writeln!(out, "\nMCP_PENDING = {pending}").expect("写 String 不会失败");
    out.push_str(SDK_MCP_STUB);
    names.sort();
    names.dedup();
    let all = names
        .iter()
        .map(|name| format!("{name:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(out, "\n__all__ = [{all}]").expect("写 String 不会失败");
    out
}

fn sdk_header(capabilities: &CapabilitySet) -> String {
    format!(
        "\"\"\"roostbot_tools — 本次运行（execute_code）可用的工具面。\n\n\
         由控制面按本回合的 ToolSurface 生成，**只导出本次运行可用的工具**：\n\
         被 tools_deny 过滤掉的工具不在这里，也不能从本模块导入。\n\n\
         能力清单: {caps}\n\
         缺省能力是只读工作区（fs:read）+ 不联网。写文件要声明 fs:write:workspace。\n\n\
         三类去向：沙箱本地（read_file / write_file / list_dir 直接走文件系统）、\n\
         控制面（其余工具经 ROOSTBOT_RPC_URL 回调控制面）、MCP（v1 未实现，见 MCP_PENDING）。\n\
         \"\"\"\n\n",
        caps = capabilities.to_csv()
    )
}

/// SDK 的公共部分（静态，无插值：避免 `format!` 的大括号地狱）。
const SDK_COMMON: &str = r#"
import json
import os
import sys
import urllib.error
import urllib.request
from typing import Any, Optional

_WORKSPACE = os.path.realpath(os.environ.get("ROOSTBOT_TURN_CWD") or os.getcwd())
_CAPABILITIES = frozenset(
    part for part in os.environ.get("ROOSTBOT_CAPABILITIES", "fs:read").split(",") if part
)


def _deny(reason):
    sys.stderr.write("\n[roostbot] capability_denied: " + reason + "\n")
    sys.stderr.flush()
    raise PermissionError(reason)


def _require_write():
    if "fs:write:workspace" not in _CAPABILITIES:
        _deny("fs:write:workspace 未在 capabilities 中声明（本次运行只读工作区）")


def _workspace_path(path):
    raw = os.fspath(path)
    target = os.path.realpath(raw if os.path.isabs(raw) else os.path.join(_WORKSPACE, raw))
    if target != _WORKSPACE and not target.startswith(_WORKSPACE + os.sep):
        raise ValueError("路径越界（只允许工作区内）: " + raw)
    return target


def _rpc_error_payload(response):
    try:
        raw = response.read().decode("utf-8", "replace")
        payload = json.loads(raw)
    except Exception:  # 非 JSON 的拒绝体只保留状态码
        payload = None
    if not isinstance(payload, dict) or "ok" not in payload:
        reason = getattr(response, "reason", "") or ""
        status = getattr(response, "code", 0) or 0
        payload = {
            "ok": False,
            "error": {"code": "rpc_http_error", "message": "HTTP " + str(status) + " " + str(reason)},
        }
    return payload


def _call_control_plane(tool, args):
    url = os.environ.get("ROOSTBOT_RPC_URL")
    token = os.environ.get("ROOSTBOT_RPC_TOKEN")
    if os.environ.get("ROOSTBOT_RPC_REACHABLE") == "0" or not url or not token:
        raise RuntimeError(
            "控制面 RPC 不可用：本次运行没有回连通道"
            "（远端沙箱需要部署配置 ROOSTBOT_PUBLIC_BASE_URL，见 docs/contracts/ptc.md §7）"
        )
    body = json.dumps({"token": token, "tool": tool, "args": args or {}}).encode("utf-8")
    request = urllib.request.Request(
        url,
        data=body,
        headers={"Content-Type": "application/json", "Authorization": "Bearer " + token},
    )
    try:
        with urllib.request.urlopen(request, timeout=120) as response:
            payload = json.loads(response.read().decode("utf-8"))
    except urllib.error.HTTPError as error:
        # 主 HTTP 路由用状态码表达"通道层拒绝"（401/403/429），体与回环桥同形。
        payload = _rpc_error_payload(error)
    except urllib.error.URLError as error:
        # 部署配了对外基址 = 远端沙箱（daytona）：连不上大概率是沙箱出网被白名单挡了
        # （issue #156）。本地 / 同宿主执行面也适用，但只加一句提示，不改失败语义。
        hint = ""
        if os.environ.get("ROOSTBOT_PUBLIC_BASE_URL"):
            hint = "；远端沙箱可能受 Daytona 网络白名单限制，见 docs/design/sandbox-providers.md"
        raise RuntimeError("控制面 RPC 失败: " + str(error) + hint) from error
    if not payload.get("ok"):
        detail = payload.get("error") or {}
        raise RuntimeError(str(detail.get("code", "rpc_error")) + ": " + str(detail.get("message", "")))
    return payload.get("result")


"#;

/// MCP 桩（静态）。
const SDK_MCP_STUB: &str = r#"
def _call_mcp_tool(server, tool, args=None):
    """TODO(ptc-mcp): 沙箱内 MCP 客户端（批次 14）。

    v1 **不假装支持**：MCP_PENDING 列出了本次运行属于 MCP 的工具名，
    调用一律抛 NotImplementedError（相当于 501），而不是返回一个假结果。
    这些工具仍可让模型直接调用（那是控制面的一次工具调用）。
    """
    raise NotImplementedError(
        "ptc-mcp: 沙箱内 MCP 客户端未实现（501）；请改用模型工具调用。"
        "MCP_PENDING 列出的是本应由沙箱内 MCP 客户端承担的工具。"
    )

"#;

fn render_local_primitive(tool: &str) -> String {
    match tool {
        "read_file" => r#"
def read_file(path, offset=0, limit=None):
    """读取工作区内的文本文件。offset 从 0 开始，limit 默认 2000 行。"""
    target = _workspace_path(path)
    with open(target, "r", encoding="utf-8", errors="replace") as handle:
        lines = handle.readlines()
    limit = 2000 if limit is None else int(limit)
    return "".join(lines[int(offset):int(offset) + limit])

"#
        .to_owned(),
        "write_file" => r#"
def write_file(path, contents):
    """写工作区内的文本文件（需要 fs:write:workspace）。"""
    _require_write()
    target = _workspace_path(path)
    parent = os.path.dirname(target)
    if parent:
        os.makedirs(parent, exist_ok=True)
    tmp = target + ".roostbot-tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        handle.write(contents)
    os.replace(tmp, target)
    return {"path": os.path.relpath(target, _WORKSPACE), "bytes": len(contents.encode("utf-8"))}

"#
        .to_owned(),
        "list_dir" => r#"
def list_dir(path="."):
    """列工作区内的目录（路径是相对工作区根的）。"""
    target = _workspace_path(path)
    entries = []
    for name in sorted(os.listdir(target)):
        full = os.path.join(target, name)
        is_dir = os.path.isdir(full)
        entries.append({
            "path": os.path.relpath(full, _WORKSPACE),
            "kind": "dir" if is_dir else "file",
            "size": 0 if is_dir else os.path.getsize(full),
        })
    return entries

"#
        .to_owned(),
        other => format!("\n# 未知的本地文件工具 {other}\n"),
    }
}

/// 一个控制面工具的 Python 包装：签名由 JSON Schema 生成，调用走 RPC。
fn render_wrapper(ident: &str, spec: &ToolSpec) -> String {
    let (params, call) = python_signature(spec);
    let doc = escape_docstring(&spec.description);
    format!(
        "def {ident}({params}):\n    \"\"\"{doc}\n\n    经控制面 RPC 调用工具 `{name}`。\n    \"\"\"\n    return _call_control_plane(\"{name}\", {call})\n",
        name = spec.name
    )
}

/// 从 JSON Schema 生成 `(参数列表, 调用字典)`。
fn python_signature(spec: &ToolSpec) -> (String, String) {
    let properties = spec
        .parameters
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if properties.is_empty() {
        return ("**kwargs".to_owned(), "dict(**kwargs)".to_owned());
    }
    let required: BTreeSet<String> = spec
        .parameters
        .get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    // Python 不允许「有默认值的参数」出现在「没有默认值的参数」前面。JSON
    // Schema 的 `properties` 是字母序，`required` 与可选参数会交错——按原序
    // 生成会得到 `def create_bot(model=None, name: str)` 这种 SyntaxError，
    // 整个 SDK 都 import 不了。所以先排 required，再排可选（两者内部保持
    // 字母序，输出仍然确定）。
    let mut required_params = Vec::new();
    let mut optional_params = Vec::new();
    let mut call = Vec::new();
    for (key, property) in &properties {
        let ident = python_ident(key);
        let annotation = python_annotation(property);
        if required.contains(key) {
            required_params.push(format!("{ident}: {annotation}"));
        } else {
            let default = property
                .get("default")
                .map_or_else(|| "None".to_owned(), json_default_as_python);
            optional_params.push(format!("{ident}: Optional[{annotation}] = {default}"));
        }
        call.push(format!("{key:?}: {ident}"));
    }
    required_params.extend(optional_params);
    (
        required_params.join(", "),
        format!("{{{}}}", call.join(", ")),
    )
}

/// JSON Schema 的 `default` → Python 字面量。
///
/// 不能直接 `Value::to_string()`：JSON 的 `false`/`true`/`null` 在 Python 里是
/// `NameError`（`def f(x: Optional[bool] = false)` 整份 SDK 就 import 不了），
/// 字符串的引号/转义规则也不同。这里按 JSON 值类型逐层翻成 Python 字面量。
fn json_default_as_python(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned()),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(json_default_as_python).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(key, item)| {
                    let key = serde_json::to_string(key).unwrap_or_default();
                    format!("{key}: {}", json_default_as_python(item))
                })
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

fn python_annotation(property: &Value) -> String {
    match property.get("type").and_then(Value::as_str) {
        Some("string") => "str".to_owned(),
        Some("integer") => "int".to_owned(),
        Some("number") => "float".to_owned(),
        Some("boolean") => "bool".to_owned(),
        Some("array") => "list".to_owned(),
        Some("object") => "dict".to_owned(),
        _ => "Any".to_owned(),
    }
}

/// 合法的 Python 标识符（`snake_case` 保留，非法字符换 `_`）。
#[must_use]
pub fn python_ident(raw: &str) -> String {
    let mut ident: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if ident.is_empty() {
        return "_tool".to_owned();
    }
    if ident.starts_with(|ch: char| ch.is_ascii_digit()) {
        ident.insert(0, '_');
    }
    ident
}

fn escape_docstring(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace("\"\"\"", "'''")
        .replace('\n', "\n    ")
}

/// 生成 `sitecustomize.py`：chdir 到工作区 + 能力守卫（只读工作区时拦写入）。
///
/// 由引导串显式 import（`-I` 会忽略 `PYTHONPATH`，见模块文档），同时留在
/// `.roostbot/sdk/` 里给非 `-I` 的 runner 用。
#[must_use]
pub fn sitecustomize_source() -> &'static str {
    SITECUSTOMIZE
}

const SITECUSTOMIZE: &str = r#""""PTC 解释器启动钩子：进工作区 + 按能力清单守住文件系统。

由 execute_code 的引导串显式 import；也在 .roostbot/sdk/ 里给非 -I 的 runner 用。
这里只做**进程内**的防误写（审计钩子），真正的边界是沙箱与能力清单：
子进程写文件、`base64|sh` 之类的绕过由运行后的产物对比兜底。
"""

import os
import sys

_SDK = os.environ.get("ROOSTBOT_SDK_PATH")
if _SDK and _SDK not in sys.path:
    sys.path.insert(0, _SDK)

# 工作区 MCP overlay：`import tools.<server>`（T3）。追加到末尾而不是插到最前，
# 因为 `.agents/` 在沙箱里可写——放到 stdlib 前面会被同名文件遮住。
_AGENTS = os.environ.get("ROOSTBOT_AGENTS_PATH")
if _AGENTS and os.path.isdir(_AGENTS) and _AGENTS not in sys.path:
    sys.path.append(_AGENTS)

_CWD = os.environ.get("ROOSTBOT_TURN_CWD")
if _CWD:
    try:
        os.chdir(_CWD)
    except OSError:
        pass

_CAPABILITIES = frozenset(
    part for part in os.environ.get("ROOSTBOT_CAPABILITIES", "fs:read").split(",") if part
)
_SENTINEL = "[roostbot] capability_denied"
_WRITE_EVENTS = frozenset({
    "os.remove", "os.rename", "os.rmdir", "os.mkdir", "os.link", "os.symlink",
    "os.chmod", "os.chown", "os.utime", "os.truncate", "shutil.rmtree",
})
_LOOPBACK = frozenset({"127.0.0.1", "::1", "localhost"})
# 声明了任意 `net:<name>` 就放行出网：域名级别的白名单在部署侧
# （`ROOSTBOT_PTC_NET_CAPABILITIES`）与沙箱策略里，进程内只做"声明过没有"。
_HAS_NET = any(part.startswith("net:") for part in _CAPABILITIES)

# 控制面回连端点（issue #151）：RPC 回连是控制面通道，**不是**用户声明的网络能力。
# 远端基址（隧道 / 公网域名）不在 `_LOOPBACK` 里；而且 `socket.connect` 审计事件
# 看到的是**解析后的 IP**，所以按 (host, port) 匹配域名，并把该域名解析出的地址
# 也认作控制面（同 host / 同 IP 的其它端口仍然受限）。`ROOSTBOT_RPC_URL` 缺省或
# 解析不了时 `_RPC_ENDPOINT` 为 None，守卫行为与以前完全一致。
_RPC_PARSED = False
_RPC_ENDPOINT = None
_RPC_PEERS = None


def _rpc_endpoint():
    """本次运行的控制面 RPC 端点 `(host, port)`；没有可解析的回连地址就 None。"""
    global _RPC_PARSED, _RPC_ENDPOINT
    if _RPC_PARSED:
        return _RPC_ENDPOINT
    _RPC_PARSED = True
    raw = os.environ.get("ROOSTBOT_RPC_URL") or ""
    if not raw:
        return None
    try:
        import urllib.parse
        parts = urllib.parse.urlsplit(raw)
        host = parts.hostname
        port = parts.port
        if port is None:
            port = {"http": 80, "https": 443}.get((parts.scheme or "").lower())
        if host and port:
            _RPC_ENDPOINT = (host.lower(), port)
    except (ImportError, ValueError):
        _RPC_ENDPOINT = None
    return _RPC_ENDPOINT


def _rpc_peers():
    """控制面域名解析出的地址（只增不减）：审计事件里看到的是 IP。"""
    global _RPC_PEERS
    endpoint = _rpc_endpoint()
    if not endpoint:
        return frozenset()
    try:
        import socket
        infos = socket.getaddrinfo(endpoint[0], endpoint[1], type=socket.SOCK_STREAM)
    except OSError:
        # DNS 暂时不通：保留上次的缓存（没有就空），下一次连接再试。
        return _RPC_PEERS or frozenset()
    resolved = frozenset(item[4][0].lower() for item in infos if item[4])
    _RPC_PEERS = resolved if _RPC_PEERS is None else (_RPC_PEERS | resolved)
    return _RPC_PEERS


def _is_control_plane_rpc(host, port):
    """`host:port` 是不是本次运行的控制面回连端点。"""
    endpoint = _rpc_endpoint()
    if not endpoint or port != endpoint[1]:
        return False
    target = host.lower()
    if target == endpoint[0]:
        return True
    if _RPC_PEERS is not None and target in _RPC_PEERS:
        return True
    # 审计事件给的是**解析后的 IP**；重新解析一次也能兜住 DNS 轮换 / 多 A 记录。
    return target in _rpc_peers()


def _deny(reason):
    sys.stderr.write("\n" + _SENTINEL + ": " + reason + "\n")
    sys.stderr.flush()
    raise PermissionError(reason)


def _guard(event, args):
    if event == "open" and len(args) >= 2:
        target, mode = args[0], args[1]
        # 只审"按路径打开"：`open(fd: int, "w")` 是把一个已经打开的 fd 包一层，
        # subprocess 的管道就是这么写的。该 fd 的权限在最初 open(path) 时已经审过；
        # 按 fd 再审会把所有 stdio 子进程（MCP server 就是）误判成写文件。
        if isinstance(target, int):
            return
        if isinstance(mode, str) and any(flag in mode for flag in "wax+"):
            if "fs:write:workspace" not in _CAPABILITIES:
                _deny("fs:write:workspace 未在 capabilities 中声明（本次运行只读工作区）")
        return
    if event in _WRITE_EVENTS:
        if "fs:write:workspace" not in _CAPABILITIES:
            _deny("fs:write:workspace 未在 capabilities 中声明（本次运行只读工作区）")
        return
    if event == "socket.connect" and len(args) >= 2:
        address = args[1]
        host = address[0] if isinstance(address, tuple) and address else None
        port = address[1] if isinstance(address, tuple) and len(address) >= 2 else None
        if host in _LOOPBACK or _HAS_NET:
            return
        if isinstance(host, str) and _is_control_plane_rpc(host, port):
            return
        _deny("本次运行没有声明 net:<name> 能力（只有控制面 RPC 通道可以连）")


sys.addaudithook(_guard)
"#;

// ---------------------------------------------------------------- 小助手

/// 给 registry 注册 `execute_code`（接线用；测试也可以直接用）。
pub fn with_execute_code(registry: ToolRegistry, tool: ExecuteCode) -> ToolRegistry {
    registry.register(Arc::new(tool));
    registry
}

/// 本回合工具面里是否有 `execute_code`（用来判断是否要二次装配 SDK）。
#[must_use]
pub fn surface_has_execute_code(surface: &ToolSurface) -> bool {
    surface.specs().iter().any(|spec| spec.name == TOOL_NAME)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use roostbot_agent::tool::ToolRegistry;
    use roostbot_core::{RunId, ThreadId, TurnId};
    use serde_json::json;

    use super::*;

    // ------------------------------------------------------------ 夹具

    #[derive(Debug, Clone)]
    enum FakeOutcome {
        Finished(ExecResult),
        Timeout(u64),
        Unavailable(String),
    }

    /// 回放用的假执行器：记录请求、按配置结束 / 超时，可选地在工作区里"留下产物"。
    #[derive(Debug)]
    struct FakeExec {
        requests: Mutex<Vec<ExecRequest>>,
        outcome: FakeOutcome,
        /// 相对 workspace 的文件（`exec` 时写进去，模拟脚本落盘）。
        touch: Vec<String>,
        delay: Duration,
        workspace: PathBuf,
    }

    impl FakeExec {
        fn new(workspace: &Path, outcome: FakeOutcome) -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                outcome,
                touch: Vec::new(),
                delay: Duration::ZERO,
                workspace: workspace.to_path_buf(),
            })
        }

        fn ok(workspace: &Path) -> Arc<Self> {
            Self::new(workspace, finished(0, "", ""))
        }

        fn with_touch(mut self: Arc<Self>, path: &str) -> Arc<Self> {
            // 构造后还要改，只能用 Arc::get_mut；测试里独一无二，可以。
            Arc::get_mut(&mut self)
                .expect("唯一引用")
                .touch
                .push(path.to_owned());
            self
        }

        fn with_delay(mut self: Arc<Self>, delay: Duration) -> Arc<Self> {
            Arc::get_mut(&mut self).expect("唯一引用").delay = delay;
            self
        }

        fn requests(&self) -> Vec<ExecRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ExecServer for FakeExec {
        async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
            self.requests.lock().unwrap().push(request.clone());
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            for relative in &self.touch {
                let path = self.workspace.join(relative);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::write(path, b"artifact").unwrap();
            }
            match &self.outcome {
                FakeOutcome::Finished(result) => Ok(result.clone()),
                FakeOutcome::Timeout(ms) => Err(ExecError::Timeout(*ms)),
                FakeOutcome::Unavailable(message) => Err(ExecError::Unavailable(message.clone())),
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
            path: &str,
            contents: &str,
            _policy: &SandboxPolicy,
        ) -> Result<(), ExecError> {
            // 本地语义：执行面路径就是宿主路径（fixture 根目录）。
            let path = std::path::Path::new(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|err| ExecError::Unavailable(format!("建目录失败: {err}")))?;
            }
            std::fs::write(path, contents)
                .map_err(|err| ExecError::Unavailable(format!("写文件失败: {err}")))
        }

        async fn list(&self, _path: &str) -> Result<Vec<roostbot_exec::FileInfo>, ExecError> {
            Err(ExecError::Unavailable("测试不列目录".to_owned()))
        }
    }

    /// 真在宿主上跑的测试执行器（离网；只用本机 python3）。
    #[derive(Debug)]
    struct HostExec;

    #[async_trait]
    impl ExecServer for HostExec {
        async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
            let Some((program, rest)) = request.command.split_first() else {
                return Err(ExecError::Unavailable("空 argv".to_owned()));
            };
            let started = Instant::now();
            let mut command = tokio::process::Command::new(program);
            command
                .args(rest)
                .env_clear()
                .envs(request.env.iter().map(|(key, value)| (key, value)))
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true);
            if let Some(cwd) = request.cwd.as_deref() {
                command.current_dir(cwd);
            }
            if !request.env.iter().any(|(key, _)| key == "PATH") {
                command.env("PATH", DEFAULT_PATH);
            }
            match tokio::time::timeout(Duration::from_millis(request.timeout_ms), command.output())
                .await
            {
                Ok(Ok(output)) => Ok(ExecResult {
                    exit_code: output.status.code().unwrap_or(-1),
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    denial: None,
                }),
                Ok(Err(err)) => Err(ExecError::Unavailable(format!("无法启动进程: {err}"))),
                Err(_) => Err(ExecError::Timeout(request.timeout_ms)),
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
            path: &str,
            contents: &str,
            _policy: &SandboxPolicy,
        ) -> Result<(), ExecError> {
            // 本地语义：执行面路径就是宿主路径，真写到磁盘（python 进程要能读到）。
            let path = std::path::Path::new(path);
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|err| ExecError::Unavailable(format!("建目录失败: {err}")))?;
            }
            tokio::fs::write(path, contents)
                .await
                .map_err(|err| ExecError::Unavailable(format!("写文件失败: {err}")))
        }

        async fn list(&self, _path: &str) -> Result<Vec<roostbot_exec::FileInfo>, ExecError> {
            Err(ExecError::Unavailable("测试不列目录".to_owned()))
        }
    }

    /// 假远端执行器：`host_root` → `sandbox_root` 的映射与 daytona / ssh 同语义。
    ///
    /// 写入的是**沙箱路径**（记录在案），宿主目录一个字节都不落——这正是远端
    /// provider 的行为，也是 issue #158 的回归点。
    #[derive(Debug)]
    struct FakeRemote {
        host_root: PathBuf,
        sandbox_root: String,
        writes: Mutex<Vec<(String, String)>>,
        requests: Mutex<Vec<ExecRequest>>,
    }

    impl FakeRemote {
        fn new(host_root: &Path, sandbox_root: impl Into<String>) -> Arc<Self> {
            Arc::new(Self {
                host_root: host_root.to_path_buf(),
                sandbox_root: sandbox_root.into(),
                writes: Mutex::new(Vec::new()),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn writes(&self) -> Vec<(String, String)> {
            self.writes.lock().unwrap().clone()
        }

        fn requests(&self) -> Vec<ExecRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ExecServer for FakeRemote {
        fn map_path(&self, host: &Path) -> Option<String> {
            let relative = host.strip_prefix(&self.host_root).ok()?;
            Some(sandbox_join(
                &self.sandbox_root,
                &relative.to_string_lossy(),
            ))
        }

        async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
            self.requests.lock().unwrap().push(request);
            Ok(ExecResult {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 1,
                denial: None,
            })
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
            path: &str,
            contents: &str,
            _policy: &SandboxPolicy,
        ) -> Result<(), ExecError> {
            self.writes
                .lock()
                .unwrap()
                .push((path.to_owned(), contents.to_owned()));
            Ok(())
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

    fn finished(exit_code: i32, stdout: &str, stderr: &str) -> FakeOutcome {
        FakeOutcome::Finished(ExecResult {
            exit_code,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
            duration_ms: 7,
            denial: None,
        })
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        runs: Arc<MemoryPtcRunStore>,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("临时目录");
        let root = dir.path().to_path_buf();
        Fixture {
            _dir: dir,
            root,
            runs: Arc::new(MemoryPtcRunStore::new()),
        }
    }

    fn tool(server: Arc<dyn ExecServer>, fixture: &Fixture) -> ExecuteCode {
        ExecuteCode::new(
            server,
            fixture.root.clone(),
            fixture.root.to_string_lossy().into_owned(),
        )
        .with_runs(Arc::clone(&fixture.runs) as Arc<dyn PtcRunStore>)
        .with_ceiling(CapabilitySet::deployment_ceiling())
    }

    /// 远端语义的实例：宿主根与沙箱根不是同一个路径（daytona / ssh）。
    fn remote_tool(
        server: Arc<dyn ExecServer>,
        fixture: &Fixture,
        sandbox_root: &str,
    ) -> ExecuteCode {
        ExecuteCode::new(server, fixture.root.clone(), sandbox_root)
            .with_runs(Arc::clone(&fixture.runs) as Arc<dyn PtcRunStore>)
            .with_ceiling(CapabilitySet::deployment_ceiling())
    }

    fn parse(output: &ToolOutput) -> Value {
        serde_json::from_str(&output.content).expect("工具输出必须是 JSON")
    }

    fn python_available() -> bool {
        std::process::Command::new(PYTHON)
            .arg("-V")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn skip_without_python(test: &str) -> bool {
        if python_available() {
            return false;
        }
        eprintln!("跳过 {test}：本机没有 {PYTHON}");
        true
    }

    // ------------------------------------------------------------ 执行

    /// 1：`print(1+1)` → stdout `2`（真跑本机 python；没有 python 就跳过）。
    #[tokio::test]
    async fn print_one_plus_one_returns_two() {
        if skip_without_python("print_one_plus_one_returns_two") {
            return;
        }
        let fixture = fixture();
        let exec = tool(Arc::new(HostExec), &fixture);
        let output = exec
            .call(&ctx(), json!({ "code": "print(1 + 1)" }))
            .await
            .expect("应执行成功");
        let body = parse(&output);
        assert_eq!(body["exit_code"], 0);
        assert_eq!(body["stdout"], "2\n");
        assert_eq!(body["killed"], false);
    }

    /// 2：读 5000 行 CSV 聚合 → 只有聚合结果回上下文，且 < 8 KiB。
    #[tokio::test]
    async fn csv_aggregation_returns_small_context() {
        if skip_without_python("csv_aggregation_returns_small_context") {
            return;
        }
        let fixture = fixture();
        let mut csv = String::from("amount\n");
        for index in 0..5_000 {
            writeln!(csv, "{}.0", index % 100).expect("写 String 不会失败");
        }
        std::fs::write(fixture.root.join("data.csv"), csv).unwrap();

        let code = r#"
import csv
rows = 0
total = 0.0
with open("data.csv", newline="") as handle:
    for row in csv.DictReader(handle):
        rows += 1
        total += float(row["amount"])
print(f"rows={rows} total={total:.1f} mean={total / rows:.3f}")
"#;
        let exec = tool(Arc::new(HostExec), &fixture);
        let output = exec
            .call(&ctx(), json!({ "code": code }))
            .await
            .expect("应执行成功");
        assert!(output.content.len() < 8 * 1024, "上下文必须很小");
        let body = parse(&output);
        assert_eq!(body["exit_code"], 0);
        assert!(body["stdout"].as_str().unwrap().contains("rows=5000"));
    }

    /// 两个并发运行：run_id / 进程目录互不干扰（同一个 tool 实例）。
    #[tokio::test]
    async fn concurrent_runs_use_distinct_run_directories() {
        let fixture = fixture();
        let fake = FakeExec::new(&fixture.root, finished(0, "ok\n", ""))
            .with_delay(Duration::from_millis(40));
        let exec = Arc::new(tool(fake.clone(), &fixture));
        let ctx = ctx();
        let (first, second) = tokio::join!(
            exec.call(&ctx, json!({ "code": "print(1)" })),
            exec.call(&ctx, json!({ "code": "print(2)" })),
        );
        assert!(first.is_ok() && second.is_ok());
        let runs = fixture.runs.runs();
        assert_eq!(runs.len(), 2);
        assert_ne!(runs[0].id, runs[1].id);
        let mut ids: Vec<String> = runs.iter().map(|run| run.id.to_string()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 2, "两次运行必须是两个 run_id");

        // 每次运行各自的 code.py 都在自己的目录里。
        for run in &runs {
            let path = fixture
                .root
                .join(RUNS_DIR)
                .join(run.id.to_string())
                .join("code.py");
            assert_eq!(std::fs::read_to_string(path).unwrap(), run.code);
        }
    }

    /// 7：超时 → `killed: true`（契约 §8：不是错误，是结果的一部分）。
    #[tokio::test]
    async fn timeout_is_reported_as_killed() {
        let fixture = fixture();
        let fake = FakeExec::new(&fixture.root, FakeOutcome::Timeout(1_000));
        let exec = tool(fake, &fixture);
        let body = parse(
            &exec
                .call(
                    &ctx(),
                    json!({ "code": "while True: pass", "timeout_s": 1 }),
                )
                .await
                .expect("超时不是工具错误"),
        );
        assert_eq!(body["killed"], true);
        assert!(body["exit_code"].is_null());
        let run = fixture.runs.runs().pop().expect("应有账本行");
        assert_eq!(run.outcome.unwrap().status, PtcStatus::Killed);
    }

    /// 8：stderr 超限只回尾部；全量进账本。
    #[tokio::test]
    async fn stderr_is_truncated_to_the_tail_but_full_output_goes_to_the_ledger() {
        let fixture = fixture();
        let mut stderr = "x".repeat(64 * 1024);
        stderr.push_str("TAIL\n");
        let fake = FakeExec::new(&fixture.root, finished(1, "", &stderr));
        let exec = tool(fake, &fixture);
        let body = parse(
            &exec
                .call(&ctx(), json!({ "code": "raise SystemExit(1)" }))
                .await
                .expect("非零退出码是正常结果"),
        );
        let returned = body["stderr"].as_str().unwrap();
        assert!(returned.len() < OUTPUT_LIMIT + 64, "只回尾部");
        assert!(returned.ends_with("TAIL\n"));
        assert!(returned.contains("已截断"));
        assert_eq!(body["stderr_truncated"], true);

        let run = fixture.runs.runs().pop().unwrap();
        let outcome = run.outcome.unwrap();
        assert_eq!(outcome.stderr.len(), 64 * 1024 + 5, "账本要全量");
        assert_eq!(outcome.status, PtcStatus::Failed);
    }

    /// 9：env 是白名单——控制面的 `ROOSTBOT_MARKET_BASE_URL` 不会泄漏进沙箱。
    #[tokio::test]
    async fn env_whitelist_excludes_control_plane_secrets() {
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root);
        let exec = tool(fake.clone(), &fixture);
        exec.call(&ctx(), json!({ "code": "print(1)" }))
            .await
            .unwrap();
        let request = &fake.requests()[0];
        let keys: Vec<&str> = request.env.iter().map(|(key, _)| key.as_str()).collect();
        for required in [
            "PATH",
            "HOME",
            "LANG",
            TURN_CWD_ENV,
            SDK_PATH_ENV,
            AGENTS_PATH_ENV,
            CAPABILITIES_ENV,
        ] {
            assert!(keys.contains(&required), "缺 {required}: {keys:?}");
        }
        assert!(
            !keys.iter().any(|key| key.contains("MARKET")),
            "控制面市场变量不能继承: {keys:?}"
        );
        assert!(
            request
                .env
                .iter()
                .any(|(key, value)| key == CAPABILITIES_ENV && value == "fs:read"),
            "缺省能力必须只有 fs:read"
        );
    }

    /// 显式 `env` 不能覆盖 `ROOSTBOT_*`（否则脚本能伪造能力清单）。
    #[tokio::test]
    async fn explicit_env_cannot_override_reserved_variables() {
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root);
        let exec = tool(fake.clone(), &fixture);
        let err = exec
            .call(
                &ctx(),
                json!({
                    "code": "print(1)",
                    "env": { "ROOSTBOT_CAPABILITIES": "fs:write:workspace" },
                }),
            )
            .await
            .expect_err("保留变量必须拒绝");
        assert!(err.to_string().contains("invalid_args"), "{err}");
        assert!(fake.requests().is_empty(), "校验失败不能进沙箱");
    }

    // ------------------------------------------------------------ 能力

    /// 3：未声明 `fs:write:workspace` 却改了文件 → capability_denied（400）。
    #[tokio::test]
    async fn writing_without_the_capability_is_denied() {
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root).with_touch("note.txt");
        let exec = tool(fake, &fixture);
        let err = exec
            .call(&ctx(), json!({ "code": "open('note.txt','w').write('x')" }))
            .await
            .expect_err("产物变化必须被能力检查拦下");
        assert!(err.to_string().contains("capability_denied"), "{err}");
    }

    /// 声明了写能力 → 同样的产物变化不再报错，并进产物清单。
    #[tokio::test]
    async fn writing_with_the_capability_lists_artifacts() {
        let fixture = fixture();
        std::fs::write(fixture.root.join("old.txt"), "old").unwrap();
        let fake = FakeExec::ok(&fixture.root)
            .with_touch("note.txt")
            .with_touch("old.txt");
        let exec = tool(fake, &fixture);
        let body = parse(
            &exec
                .call(
                    &ctx(),
                    json!({
                        "code": "open('note.txt','w').write('x')",
                        "capabilities": ["fs:write:workspace"],
                    }),
                )
                .await
                .expect("应执行成功"),
        );
        let artifacts = body["artifacts"].as_array().unwrap();
        let names: Vec<&str> = artifacts
            .iter()
            .map(|item| item["path"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"note.txt"), "{names:?}");
        assert!(names.contains(&"old.txt"), "{names:?}");
        let note = artifacts
            .iter()
            .find(|item| item["path"] == "note.txt")
            .unwrap();
        assert_eq!(note["change"], "created");
        let old = artifacts
            .iter()
            .find(|item| item["path"] == "old.txt")
            .unwrap();
        assert_eq!(old["change"], "modified");
    }

    /// 4：声明了部署未放行的 `net:*` → capability_denied（400）。
    #[tokio::test]
    async fn capability_outside_the_ceiling_is_denied() {
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root);
        let exec = tool(fake.clone(), &fixture).with_ceiling(CapabilitySet::read_only());
        let err = exec
            .call(
                &ctx(),
                json!({
                    "code": "print(1)",
                    "capabilities": ["net:market-data"],
                }),
            )
            .await
            .expect_err("超出上限必须拒绝");
        assert!(err.to_string().contains("capability_denied"), "{err}");
        assert!(fake.requests().is_empty());
    }

    /// 未知能力同样拒绝，且不执行。
    #[tokio::test]
    async fn unknown_capability_is_denied() {
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root);
        let exec = tool(fake.clone(), &fixture);
        let err = exec
            .call(
                &ctx(),
                json!({ "code": "print(1)", "capabilities": ["fs:delete:/"] }),
            )
            .await
            .expect_err("未知能力必须拒绝");
        assert!(err.to_string().contains("capability_denied"), "{err}");
        assert!(fake.requests().is_empty());
    }

    // ------------------------------------------------------------ 限制

    /// 6：代码 65 KiB → code_too_large（400），连沙箱都不进。
    #[tokio::test]
    async fn code_over_64_kib_is_rejected() {
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root);
        let exec = tool(fake.clone(), &fixture);
        let code = "x".repeat(65 * 1024);
        let err = exec
            .call(&ctx(), json!({ "code": code }))
            .await
            .expect_err("超限必须拒绝");
        assert!(err.to_string().contains("code_too_large"), "{err}");
        assert!(fake.requests().is_empty(), "超限的代码不能进沙箱");
    }

    /// 沙箱不可用 → `sandbox_not_ready`（契约 §8 的 503；v1 落在工具错误里）。
    #[tokio::test]
    async fn unavailable_sandbox_is_reported_as_sandbox_not_ready() {
        let fixture = fixture();
        let fake = FakeExec::new(
            &fixture.root,
            FakeOutcome::Unavailable("no docker daemon".to_owned()),
        );
        let exec = tool(fake, &fixture);
        let err = exec
            .call(&ctx(), json!({ "code": "print(1)" }))
            .await
            .expect_err("沙箱不可用必须失败");
        assert!(err.to_string().contains("sandbox_not_ready"), "{err}");
    }

    /// 超时上限 900s、默认 120s。
    #[tokio::test]
    async fn timeout_defaults_and_clamps() {
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root);
        let exec = tool(fake.clone(), &fixture);
        exec.call(&ctx(), json!({ "code": "print(1)" }))
            .await
            .unwrap();
        exec.call(&ctx(), json!({ "code": "print(1)", "timeout_s": 5_000 }))
            .await
            .unwrap();
        let requests = fake.requests();
        assert_eq!(requests[0].timeout_ms, DEFAULT_TIMEOUT_S * 1_000);
        assert_eq!(requests[1].timeout_ms, MAX_TIMEOUT_S * 1_000);
    }

    /// 进程怎么起：`python3 -I -B -c <bootstrap> <code.py>`；cwd 是工作区。
    #[tokio::test]
    async fn python_is_started_isolated_in_the_workspace() {
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root);
        let exec = tool(fake.clone(), &fixture);
        exec.call(&ctx(), json!({ "code": "print(1)" }))
            .await
            .unwrap();
        let request = &fake.requests()[0];
        assert_eq!(request.command[0], PYTHON);
        assert_eq!(request.command[1], "-I");
        assert_eq!(request.command[2], "-B");
        assert_eq!(request.command[3], "-c");
        let code_path = request.command.last().unwrap();
        assert!(code_path.ends_with("/code.py"), "{code_path}");
        assert!(
            request.command[4].contains("runpy.run_path"),
            "引导串不能修改用户代码"
        );
        assert_eq!(
            request.cwd.as_deref(),
            Some(fixture.root.to_string_lossy().as_ref())
        );
    }

    /// issue #158：远端执行面下，code.py / SDK / sitecustomize / MPL 目录都经
    /// `ExecServer::write_file` 写成**沙箱路径**；argv / cwd / env 用同一份映射推导。
    /// 控制面宿主目录不该出现任何 PTC 文件——那正是远端沙箱找不到 code.py 的根因。
    #[tokio::test]
    async fn remote_execution_surface_writes_the_mapped_paths_that_argv_uses() {
        let fixture = fixture();
        let sandbox_root = "/home/workspace/ws";
        let host_root = fixture.root.clone();
        let fake = FakeRemote::new(&host_root, sandbox_root);
        let exec = remote_tool(fake.clone(), &fixture, sandbox_root);
        let body = parse(
            &exec
                .call(&ctx(), json!({ "code": "print(1 + 1)" }))
                .await
                .expect("远端执行面下应执行成功"),
        );

        let run_id = body["run_id"].as_str().unwrap();
        let code_path = format!("{sandbox_root}/.roostbot/runs/{run_id}/code.py");
        let sdk_dir = format!("{sandbox_root}/.roostbot/sdk");
        let writes = fake.writes();
        let written: Vec<&str> = writes.iter().map(|(path, _)| path.as_str()).collect();
        assert!(written.contains(&code_path.as_str()), "{written:?}");
        assert_eq!(
            writes
                .iter()
                .find(|(path, _)| path == &code_path)
                .map(|(_, contents)| contents.as_str()),
            Some("print(1 + 1)")
        );
        let sdk_module = format!("{sdk_dir}/roostbot_tools.py");
        let sitecustomize = format!("{sdk_dir}/sitecustomize.py");
        let mpl_keep = format!("{sandbox_root}/.roostbot/mpl/.keep");
        assert!(written.contains(&sdk_module.as_str()), "{written:?}");
        assert!(written.contains(&sitecustomize.as_str()), "{written:?}");
        assert!(
            written.contains(&mpl_keep.as_str()),
            "MPLCONFIGDIR 目录也要经执行面建出来: {written:?}"
        );

        // argv / cwd / env 与写入用的是同一份映射。
        let request = &fake.requests()[0];
        assert_eq!(
            request.command.last().map(String::as_str),
            Some(code_path.as_str())
        );
        assert_eq!(request.cwd.as_deref(), Some(sandbox_root));
        assert!(
            request.command[4].contains(&sdk_dir),
            "{}",
            request.command[4]
        );
        let home = request
            .env
            .iter()
            .find(|(key, _)| key == "HOME")
            .expect("HOME");
        assert_eq!(home.1, sandbox_root);
        let mpl = request
            .env
            .iter()
            .find(|(key, _)| key == "MPLCONFIGDIR")
            .expect("MPLCONFIGDIR");
        assert_eq!(mpl.1, format!("{sandbox_root}/.roostbot/mpl"));

        // 写入路径 = 宿主路径映射后的路径（与 argv 一致）。
        let host_code = host_root.join(RUNS_DIR).join(run_id).join("code.py");
        assert_eq!(fake.map_path(&host_code), Some(code_path));

        // 远端 v1 不伪造产物清单（docs/contracts/ptc.md §6）。
        assert_eq!(body["artifacts"].as_array().unwrap().len(), 0);
        assert_eq!(body["artifacts_bytes"], 0);

        // 控制面宿主上不该有 PTC 文件：文件全在"沙箱"侧。
        assert!(
            !host_root.join(STATE_DIR).exists(),
            "控制面宿主不该有 .roostbot"
        );
        assert!(!host_root.join(RUNS_DIR).exists());
    }

    // ------------------------------------------------------------ SDK

    fn registry_with(names: &[&str]) -> ToolRegistry {
        let registry = ToolRegistry::new();
        for name in names {
            registry.register(Arc::new(NamedTool {
                name: (*name).to_owned(),
            }));
        }
        registry
    }

    #[derive(Debug)]
    struct NamedTool {
        name: String,
    }

    #[async_trait]
    impl Tool for NamedTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.clone(),
                description: "测试工具".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": { "query": { "type": "string" } },
                    "required": ["query"],
                }),
            }
        }

        async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text(json!({ "echo": args }).to_string()))
        }
    }

    /// 5 / 7（契约验收）：SDK 里有允许的工具；被过滤的工具不出现；执行完落盘。
    #[tokio::test]
    async fn sdk_is_written_with_the_allowed_tool_surface() {
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root);
        let registry = registry_with(&["read_file", "search_filings", TOOL_NAME]);
        let exec = tool(fake, &fixture).with_surface(registry.surface());
        exec.call(&ctx(), json!({ "code": "print(1)" }))
            .await
            .unwrap();

        let sdk_path = fixture.root.join(SDK_DIR).join("roostbot_tools.py");
        let sdk = std::fs::read_to_string(&sdk_path).unwrap();
        assert!(sdk.contains("def search_filings("), "允许的工具要导出");
        assert!(
            sdk.contains("_call_control_plane(\"search_filings\""),
            "{sdk}"
        );
        assert!(
            sdk.contains("def read_file("),
            "surface 里的 file 工具走控制面"
        );
        assert!(
            sdk.contains("_call_control_plane(\"read_file\""),
            "file 工具在 surface 里时应走控制面 RPC"
        );
        assert!(!sdk.contains("def execute_code("), "execute_code 不能递归");
        assert!(sdk.contains("__all__"), "要显式列出导出");
        assert!(
            fixture.root.join(SDK_DIR).join("sitecustomize.py").exists(),
            "sitecustomize 必须落盘"
        );
    }

    /// 6：SDK 里不含被 deny 的工具（deny 已经在 surface 之前生效）。
    #[tokio::test]
    async fn sdk_does_not_contain_tools_outside_the_surface() {
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root);
        let registry = registry_with(&["read_file"]);
        let surface = registry.surface();
        let sdk = {
            let exec = tool(fake, &fixture).with_surface(surface);
            exec.call(&ctx(), json!({ "code": "print(1)" }))
                .await
                .unwrap();
            std::fs::read_to_string(fixture.root.join(SDK_DIR).join("roostbot_tools.py")).unwrap()
        };
        assert!(!sdk.contains("search_filings"), "surface 外的工具不能出现");
        assert!(sdk.contains("write_file"), "缺省文件原语仍然可用");
    }

    /// JSON Schema 的 `properties` 是字母序，required 与可选参数会交错；
    /// Python 不允许默认值参数排在无默认值参数前面。生成器必须把 required
    /// 全部排前面（`create_bot(model=None, name: str)` 是 SyntaxError）。
    #[test]
    fn sdk_signature_puts_required_parameters_before_optional_ones() {
        let spec = ToolSpec {
            name: "create_bot".to_owned(),
            description: "建一个 bot".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "model": { "type": "string" },
                    "name": { "type": "string" },
                    "persona": { "type": "string" },
                },
                "required": ["name"],
            }),
        };
        let (params, call) = python_signature(&spec);
        let name_at = params.find("name: str").expect("required 参数在签名里");
        let model_at = params.find("model:").expect("optional 参数在签名里");
        assert!(
            name_at < model_at,
            "required 必须排在 optional 前面: {params}"
        );
        assert!(
            call.contains("\"name\": name") && call.contains("\"model\": model"),
            "调用字典仍按 JSON 键转发表: {call}"
        );
    }

    /// JSON 的 `default` 必须翻成 Python 字面量：`false` → `False`、
    /// `null` → `None`、数组/对象递归。直接 `Value::to_string()` 会生成
    /// `def f(x: Optional[bool] = false)` → 整份 SDK import 失败（Daytona 实测）。
    #[tokio::test]
    async fn sdk_defaults_are_python_literals_and_the_module_imports() {
        let spec = ToolSpec {
            name: "delegate_to_analyst".to_owned(),
            description: "委派".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "bot": { "type": "string" },
                    "task": { "type": "string" },
                    "fork_context": { "type": "boolean", "default": false },
                    "mode": { "type": "string", "default": "auto" },
                    "limits": { "type": "array", "default": [1, 2] },
                },
                "required": ["bot", "task"],
            }),
        };
        let registry = ToolRegistry::new();
        registry.register(Arc::new(SpecTool { spec }));
        let sdk = render_sdk(&registry.surface(), &CapabilitySet::read_only());
        assert!(sdk.contains("= False"), "bool default 必须是 False: {sdk}");
        assert!(sdk.contains("= \"auto\""), "string default 要带引号");
        assert!(sdk.contains("= [1, 2]"), "array default 递归转换");
        assert!(!sdk.contains("= false"), "不能出现 JSON 的 false");

        if skip_without_python("sdk_defaults_are_python_literals_and_the_module_imports") {
            return;
        }
        let dir = std::env::temp_dir().join(format!("roostbot-sdk-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("roostbot_tools.py"), &sdk).unwrap();
        let output = tokio::process::Command::new(PYTHON)
            .arg("-I")
            .arg("-c")
            .arg(format!(
                "import sys; sys.path.insert(0, {:?}); import roostbot_tools; print('ok')",
                dir.to_string_lossy()
            ))
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "SDK import 失败: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[derive(Debug)]
    struct SpecTool {
        spec: ToolSpec,
    }

    #[async_trait]
    impl Tool for SpecTool {
        fn spec(&self) -> ToolSpec {
            self.spec.clone()
        }

        async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text(json!({ "echo": args }).to_string()))
        }
    }

    /// MCP 只留接口 + TODO，不假装支持。
    #[test]
    fn mcp_tools_are_pending_not_exported() {
        let registry = registry_with(&["mcp__market__get_stock_data"]);
        let sdk = render_sdk(&registry.surface(), &CapabilitySet::read_only());
        assert!(sdk.contains("MCP_PENDING"), "{sdk}");
        assert!(sdk.contains("mcp__market__get_stock_data"));
        assert!(
            !sdk.contains("def mcp__market__get_stock_data("),
            "不能导出假实现"
        );
        assert!(sdk.contains("def _call_mcp_tool("), "留桩接口");
        assert!(sdk.contains("NotImplementedError"));
    }

    /// 生成的 SDK 在语法上是合法 Python（本机 python 可用时）。
    #[tokio::test]
    async fn generated_sdk_is_valid_python() {
        if skip_without_python("generated_sdk_is_valid_python") {
            return;
        }
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root);
        let registry = registry_with(&["search_filings", "plan"]);
        let exec = tool(fake, &fixture).with_surface(registry.surface());
        exec.call(&ctx(), json!({ "code": "print(1)" }))
            .await
            .unwrap();
        let sdk = fixture.root.join(SDK_DIR).join("roostbot_tools.py");
        let output = tokio::process::Command::new(PYTHON)
            .arg("-I")
            .arg("-c")
            .arg(format!(
                "import sys; sys.path.insert(0, {:?}); import roostbot_tools; print(len(roostbot_tools.__all__))",
                fixture.root.join(SDK_DIR).to_string_lossy()
            ))
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "SDK 语法/导入失败: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(sdk.exists());
    }

    /// issue #156：`_call_control_plane` 的 `URLError` 分支——配了对外基址才追加
    /// 「远端沙箱可能受 Daytona 网络白名单限制」这句提示，失败类型不变。
    #[test]
    fn sdk_rpc_url_error_hints_at_the_daytona_allowlist_when_a_base_url_is_configured() {
        if skip_without_python(
            "sdk_rpc_url_error_hints_at_the_daytona_allowlist_when_a_base_url_is_configured",
        ) {
            return;
        }
        let dir = tempfile::tempdir().expect("临时目录");
        let sdk = render_sdk(
            &registry_with(&["read_file"]).surface(),
            &CapabilitySet::read_only(),
        );
        std::fs::write(dir.path().join("roostbot_tools.py"), sdk).expect("写 SDK");
        let sdk_path = serde_json::to_string(&dir.path().to_string_lossy().into_owned())
            .expect("SDK 路径字面量");
        let probe = format!(
            r#"
import sys
sys.path.insert(0, {sdk_path})
import roostbot_tools

try:
    roostbot_tools._call_control_plane("read_file", {{"path": "x.txt"}})
except RuntimeError as error:
    print(str(error))
else:
    raise SystemExit("应当抛 RuntimeError")
"#
        );
        let base = vec![
            (
                RPC_URL_ENV.to_owned(),
                "http://127.0.0.1:1/api/v1/ptc/call".to_owned(),
            ),
            (RPC_TOKEN_ENV.to_owned(), "token".to_owned()),
            (RPC_REACHABLE_ENV.to_owned(), "1".to_owned()),
            // macOS 的 urllib 会读系统代理（_scproxy），把 127.0.0.1:1 也代理走；
            // env_clear 之后显式 no_proxy，保证这里测的是"连接被拒"的 URLError。
            ("no_proxy".to_owned(), "*".to_owned()),
            ("NO_PROXY".to_owned(), "*".to_owned()),
        ];

        // 没配对外基址：只有原来的失败信息。
        let output = run_python_probe(&base, &probe);
        assert!(
            output.status.success(),
            "probe 失败: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("控制面 RPC 失败"), "{text}");
        assert!(!text.contains("网络白名单"), "没有基址时不该提示: {text}");

        // 配了 = 远端部署：追加白名单提示（文案钉死，文档路径可点）。
        let mut with_base = base;
        with_base.push((
            PUBLIC_BASE_URL_ENV.to_owned(),
            "https://ptc.example.test".to_owned(),
        ));
        let output = run_python_probe(&with_base, &probe);
        assert!(
            output.status.success(),
            "probe 失败: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("控制面 RPC 失败"), "{text}");
        assert!(
            text.contains("远端沙箱可能受 Daytona 网络白名单限制"),
            "{text}"
        );
        assert!(text.contains("docs/design/sandbox-providers.md"), "{text}");
    }

    /// issue #156：配了对外基址时把它交进沙箱 env（上面那条提示的判定条件）。
    #[tokio::test]
    async fn run_exports_the_public_base_url_into_the_sandbox_env() {
        let fixture = fixture();
        let fake = FakeExec::ok(&fixture.root);
        let exec = tool(fake.clone(), &fixture)
            .with_surface(registry_with(&["read_file"]).surface())
            .with_rpc_transport(RpcTransport::Remote)
            .with_rpc_base_url("https://ptc.example.test");
        exec.call(&ctx(), json!({ "code": "print(1)" }))
            .await
            .unwrap();

        let request = fake.requests().pop().expect("一次 exec");
        let env: std::collections::BTreeMap<String, String> = request.env.into_iter().collect();
        assert_eq!(
            env.get(PUBLIC_BASE_URL_ENV).map(String::as_str),
            Some("https://ptc.example.test")
        );
        assert_eq!(
            env.get(RPC_URL_ENV).map(String::as_str),
            Some("https://ptc.example.test/api/v1/ptc/call"),
            "回连地址仍由基址拼出（提示与实际请求同源）"
        );
    }

    /// 脚本里 `from roostbot_tools import read_file` 真的可用（真实 python）。
    #[tokio::test]
    async fn sdk_local_file_tools_are_importable_and_usable() {
        if skip_without_python("sdk_local_file_tools_are_importable_and_usable") {
            return;
        }
        let fixture = fixture();
        std::fs::write(fixture.root.join("input.txt"), "hello\nworld\n").unwrap();
        let code = r#"
from roostbot_tools import list_dir, read_file, write_file

print(read_file("input.txt").strip())
print([entry["path"] for entry in list_dir(".") if entry["kind"] == "file"])
"#;
        let exec = tool(Arc::new(HostExec), &fixture);
        let body = parse(
            &exec
                .call(&ctx(), json!({ "code": code }))
                .await
                .expect("应执行成功"),
        );
        assert_eq!(body["exit_code"], 0);
        assert!(body["stdout"].as_str().unwrap().contains("hello"), "{body}");
        // 没声明写能力：write_file 必须被守卫拦下（脚本里抛 PermissionError）。
        let write_code = r#"
from roostbot_tools import write_file
write_file("out.txt", "x")
"#;
        let err = exec
            .call(&ctx(), json!({ "code": write_code }))
            .await
            .expect_err("未声明写能力必须拦下");
        assert!(err.to_string().contains("capability_denied"), "{err}");
    }

    // ------------------------------------------------------------ RPC

    /// 控制面 RPC：脚本能调 surface 里的工具（派发到 `Tool::call`）。
    #[tokio::test]
    async fn rpc_bridge_dispatches_control_plane_tools() {
        let registry = registry_with(&["read_file", "search_filings"]);
        let bridge = start_rpc_bridge(registry.surface(), ctx(), None)
            .await
            .unwrap();
        let response = rpc_roundtrip(
            bridge.addr().expect("回环桥有地址"),
            &json!({
                "token": bridge.token(),
                "tool": "search_filings",
                "args": { "query": "AAPL" },
            }),
        )
        .await;
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["result"]["echo"]["query"], "AAPL");
    }

    /// RPC：token 不对 / 调 `execute_code` 自己 → 明确的错误码。
    #[tokio::test]
    async fn rpc_bridge_rejects_bad_tokens_and_recursion() {
        let registry = registry_with(&[TOOL_NAME, "read_file"]);
        let bridge = start_rpc_bridge(registry.surface(), ctx(), None)
            .await
            .unwrap();

        let bad = rpc_roundtrip(
            bridge.addr().expect("回环桥有地址"),
            &json!({ "token": "nope", "tool": "read_file", "args": {} }),
        )
        .await;
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["error"]["code"], "unauthorized");

        let recursive = rpc_roundtrip(
            bridge.addr().expect("回环桥有地址"),
            &json!({ "token": bridge.token(), "tool": TOOL_NAME, "args": {} }),
        )
        .await;
        assert_eq!(recursive["error"]["code"], "recursive_execute_code");
    }

    /// 契约 §4.3：控制面返回 > 256 KiB → 落文件，只回 `{truncated, path, bytes}`。
    #[tokio::test]
    async fn oversized_rpc_results_are_spilled_to_a_file() {
        #[derive(Debug)]
        struct BigTool;

        #[async_trait]
        impl Tool for BigTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec::from_schema::<serde_json::Value>(
                    "big_result",
                    "返回一个超大结果（测试 256 KiB 上限）",
                )
            }

            async fn call(&self, _ctx: &ToolCtx, _args: Value) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput::text(
                    json!({ "blob": "x".repeat(300 * 1024) }).to_string(),
                ))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let results = dir.path().join(RPC_RESULTS_DIR);
        let registry = ToolRegistry::new();
        registry.register(Arc::new(BigTool));
        let bridge = start_rpc_bridge(registry.surface(), ctx(), Some(results.clone()))
            .await
            .unwrap();
        let response = rpc_roundtrip(
            bridge.addr().expect("回环桥有地址"),
            &json!({ "token": bridge.token(), "tool": "big_result", "args": {} }),
        )
        .await;
        assert_eq!(response["ok"], true, "{response}");
        let result = &response["result"];
        assert_eq!(result["truncated"], true, "{result}");
        assert!(
            result["bytes"].as_u64().unwrap() as usize > RPC_RESULT_LIMIT,
            "{result}"
        );
        let path = result["path"].as_str().expect("要回工作区相对路径");
        assert!(path.starts_with(RPC_RESULTS_DIR), "{path}");

        // 文件真的落盘，且是全量结果（回给脚本的只有路径）。
        let file = results.join(path.rsplit('/').next().unwrap());
        let raw = std::fs::read_to_string(&file).unwrap();
        assert!(raw.len() > RPC_RESULT_LIMIT, "落盘的是全量结果");
        assert!(raw.contains("blob"));
    }

    async fn rpc_roundtrip(addr: std::net::SocketAddr, request: &Value) -> Value {
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut payload = serde_json::to_vec(request).unwrap();
        payload.push(b'\n');
        write_half.write_all(&payload).await.unwrap();
        write_half.shutdown().await.unwrap();
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    // ------------------------------------------------------------ 杂项

    #[test]
    fn identifiers_and_tails() {
        assert_eq!(python_ident("get_stock_data"), "get_stock_data");
        assert_eq!(python_ident("plugin__a__b"), "plugin__a__b");
        assert_eq!(python_ident("1weird-name"), "_1weird_name");
        assert_eq!(tail_output("abc", 10), "abc");
        assert!(tail_output(&"a".repeat(100), 10).contains("已截断 90 字节"));
    }

    /// `-I` 下发行版会在启动时预加载它自己的 `sitecustomize`；再 `import
    /// sitecustomize` 是 no-op，SDK 的钩子不执行。引导串必须按**文件路径**执行。
    #[test]
    fn code_argv_loads_the_sdk_sitecustomize_by_path() {
        let argv = code_argv("/w/code.py", "/w/.roostbot/sdk");
        assert_eq!(&argv[..4], ["python3", "-I", "-B", "-c"]);
        assert_eq!(argv[5], "/w/code.py", "用户代码作为 argv[1] 交给 runpy");
        let bootstrap = &argv[4];
        assert!(
            bootstrap.contains(
                "runpy.run_path(\"/w/.roostbot/sdk/sitecustomize.py\", \
                 run_name='__roostbot_sitecustomize__')"
            ),
            "bootstrap = {bootstrap}"
        );
        assert!(
            !bootstrap.contains("import sitecustomize"),
            "按名字 import 会被发行版预加载的同名模块吞掉: {bootstrap}"
        );
        assert!(bootstrap.contains("runpy.run_path(sys.argv[1], run_name='__main__')"));
    }

    #[test]
    fn capability_parse_accepts_the_documented_shapes() {
        assert_eq!(Capability::parse("fs:read"), Some(Capability::FsRead));
        assert_eq!(
            Capability::parse("fs:write:workspace"),
            Some(Capability::FsWriteWorkspace)
        );
        assert_eq!(
            Capability::parse("net:market-data"),
            Some(Capability::Net("market-data".to_owned()))
        );
        assert_eq!(Capability::parse("net:"), None);
        assert_eq!(Capability::parse("gpu:1"), None);
        assert!(CapabilitySet::parse(&[]).unwrap().to_csv() == "fs:read");

        let unlimited = CapabilitySet::unlimited();
        assert!(unlimited.contains(&Capability::Net("anything".to_owned())));
        assert!(unlimited.allows_write());
        assert!(unlimited.allows_network());
    }

    #[test]
    fn error_codes_match_the_contract() {
        let too_large = CodeExecError::CodeTooLarge { bytes: 1, limit: 2 };
        assert_eq!(too_large.code(), "code_too_large");
        assert_eq!(too_large.status(), 400);
        assert_eq!(
            CodeExecError::CapabilityDenied("x".to_owned()).code(),
            "capability_denied"
        );
        assert_eq!(CodeExecError::Sandbox("x".to_owned()).status(), 503);
    }

    #[test]
    fn sitecustomize_guards_writes_and_network() {
        let source = sitecustomize_source();
        assert!(source.contains("fs:write:workspace"));
        assert!(source.contains("addaudithook"));
        assert!(source.contains("socket.connect"));
        assert!(
            source.contains("_HAS_NET"),
            "声明了 net:<name> 就要放行出网（否则能力形同虚设）"
        );
        assert!(source.contains("ROOSTBOT_SDK_PATH"));
        // T3：`tools` 包在 `.agents` 上；追加而不是插到最前（可写目录不能遮 stdlib）。
        assert!(source.contains("ROOSTBOT_AGENTS_PATH"));
        assert!(source.contains("sys.path.append(_AGENTS)"));
        // stdio MCP server 要 spawn 子进程：按 fd 包一层的 open 不能算写文件。
        assert!(
            source.contains("isinstance(target, int)"),
            "把 pipe fd 的 open 当写文件会禁掉所有 stdio MCP 子进程"
        );
    }

    /// #151：远端 RPC 基址不在 `_LOOPBACK` 里，但它是**控制面通道**、不是用户网络能力，
    /// 没声明 `net:<name>` 也必须放行。
    #[tokio::test]
    async fn sitecustomize_allows_the_remote_rpc_endpoint_without_net() {
        if skip_without_python("sitecustomize_allows_the_remote_rpc_endpoint_without_net") {
            return;
        }
        let fixture = fixture();
        // `192.0.2.1` 是 TEST-NET-1（不会被真路由）：连接失败无所谓，只要不是
        // 进程内守卫拒绝——守卫在 connect 系统调用之前触发。
        let exec = tool(Arc::new(HostExec), &fixture)
            .with_surface(registry_with(&["read_file"]).surface())
            .with_rpc_base_url("http://192.0.2.1:8443");
        let code = r#"
import socket
try:
    socket.create_connection(("192.0.2.1", 8443), timeout=0.25).close()
except OSError:
    pass
print("allowed")
"#;
        let body = parse(
            &exec
                .call(&ctx(), json!({ "code": code }))
                .await
                .expect("控制面 RPC 回连不应被能力守卫拒绝"),
        );
        assert_eq!(body["exit_code"], 0, "{body}");
        assert!(
            body["stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("allowed"),
            "{body}"
        );
    }

    /// #151：只放行控制面端点的 (host, port)。同 host 其它端口、其它公网 host
    /// 在没声明 `net:<name>` 时仍然 `capability_denied`。
    #[tokio::test]
    async fn sitecustomize_still_denies_non_rpc_targets() {
        if skip_without_python("sitecustomize_still_denies_non_rpc_targets") {
            return;
        }
        let fixture = fixture();
        let exec = tool(Arc::new(HostExec), &fixture)
            .with_surface(registry_with(&["read_file"]).surface())
            .with_rpc_base_url("http://192.0.2.1:8443");
        for (label, host, port) in [
            ("同 host 其它端口", "192.0.2.1", 8444),
            ("其它公网 host", "198.51.100.7", 8443),
        ] {
            let host = serde_json::to_string(host).expect("host 字面量");
            let code = format!(
                "import socket\nsocket.create_connection(({host}, {port}), timeout=0.25)\n"
            );
            let err = exec
                .call(&ctx(), json!({ "code": code }))
                .await
                .expect_err(label);
            assert!(
                err.to_string().contains("capability_denied"),
                "{label}: {err}"
            );
        }
    }

    /// 回归：没配远端基址时仍是回环桥，脚本连它必须照旧放行。
    #[tokio::test]
    async fn sitecustomize_still_allows_the_loopback_bridge() {
        if skip_without_python("sitecustomize_still_allows_the_loopback_bridge") {
            return;
        }
        let fixture = fixture();
        let exec = tool(Arc::new(HostExec), &fixture)
            .with_surface(registry_with(&["read_file"]).surface());
        let code = r#"
import os, socket, urllib.parse

parts = urllib.parse.urlsplit(os.environ["ROOSTBOT_RPC_URL"])
with socket.create_connection((parts.hostname, parts.port), timeout=5):
    pass
print("loopback-ok")
"#;
        let body = parse(
            &exec
                .call(&ctx(), json!({ "code": code }))
                .await
                .expect("回环桥回连应放行"),
        );
        assert_eq!(body["exit_code"], 0, "{body}");
        assert!(
            body["stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("loopback-ok"),
            "{body}"
        );
    }

    fn run_python_probe(env: &[(String, String)], probe: &str) -> std::process::Output {
        let mut command = std::process::Command::new(PYTHON);
        command.args(["-I", "-B", "-c", probe]).env_clear();
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().expect("启动 python probe")
    }

    /// 守卫的判定细节（离线）：`socket.connect` 审计事件在**解析之后**给的是 IP，
    /// 所以端点要按 (host, port) 匹配，并把域名解析出的地址也认作控制面。
    #[test]
    fn sitecustomize_rpc_guard_matches_host_port_and_resolved_peers() {
        if skip_without_python("sitecustomize_rpc_guard_matches_host_port_and_resolved_peers") {
            return;
        }
        let dir = tempfile::tempdir().expect("临时目录");
        let script = dir.path().join("sitecustomize.py");
        std::fs::write(&script, sitecustomize_source()).expect("写 sitecustomize");
        let path = serde_json::to_string(&script.to_string_lossy().into_owned()).expect("路径");

        let probe = format!(
            r#"
import contextlib, io, runpy, socket

ns = runpy.run_path({path}, run_name="__roostbot_sitecustomize_probe__")
# runpy 的命名空间与函数 globals 是同一份；直接问探针命名空间里的实现。
assert ns["_rpc_endpoint"]() == ("ptc.example.test", 9443), ns["_rpc_endpoint"]()

# 离线：假装域名解析到 TEST-NET-3 的地址（真 DNS 是解释器的事）。
# 第二次解析换一个 IP，顺便钉住 DNS 轮换 / 多 A 记录也能放行。
answers = iter(["203.0.113.9", "203.0.113.10"])
socket.getaddrinfo = lambda *args, **kwargs: [
    (socket.AF_INET, socket.SOCK_STREAM, 6, "", (next(answers, "203.0.113.10"), 9443)),
]
guard = ns["_guard"]


def allowed(target):
    try:
        with contextlib.redirect_stderr(io.StringIO()):
            guard("socket.connect", (None, target))
    except PermissionError:
        return False
    return True


assert allowed(("ptc.example.test", 9443)), "控制面域名应放行"
assert allowed(("203.0.113.9", 9443)), "控制面域名解析出的 IP 应放行"
assert allowed(("203.0.113.10", 9443)), "DNS 轮换后的新 IP 也应放行"
assert not allowed(("ptc.example.test", 443)), "同域名其它端口仍要拒绝"
assert not allowed(("203.0.113.9", 443)), "同地址其它端口仍要拒绝"
assert not allowed(("198.51.100.7", 9443)), "其它公网 host 仍要拒绝"
assert allowed(("127.0.0.1", 1))
assert allowed(("::1", 1))
print("guard-ok")
"#
        );
        let env = build_env(
            &dir.path().to_string_lossy(),
            &dir.path().join("sdk").to_string_lossy(),
            &CapabilitySet::read_only(),
            Some(("https://ptc.example.test:9443/api/v1/ptc/call", "token")),
            None,
        );
        let output = run_python_probe(&env, &probe);
        assert!(
            output.status.success(),
            "probe 失败: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "guard-ok");
    }

    /// `ROOSTBOT_RPC_URL` 缺省（没有回连通道）时，守卫行为与之前完全一致。
    #[test]
    fn sitecustomize_without_rpc_url_keeps_the_old_guard() {
        if skip_without_python("sitecustomize_without_rpc_url_keeps_the_old_guard") {
            return;
        }
        let dir = tempfile::tempdir().expect("临时目录");
        let script = dir.path().join("sitecustomize.py");
        std::fs::write(&script, sitecustomize_source()).expect("写 sitecustomize");
        let path = serde_json::to_string(&script.to_string_lossy().into_owned()).expect("路径");
        let probe = format!(
            r#"
import contextlib, io, runpy

ns = runpy.run_path({path}, run_name="__roostbot_sitecustomize_probe__")
assert ns["_rpc_endpoint"]() is None, ns["_rpc_endpoint"]()
guard = ns["_guard"]


def allowed(target):
    try:
        with contextlib.redirect_stderr(io.StringIO()):
            guard("socket.connect", (None, target))
    except PermissionError:
        return False
    return True


assert allowed(("127.0.0.1", 1))
assert allowed(("localhost", 1))
assert not allowed(("198.51.100.7", 8443))
print("guard-ok")
"#
        );
        let env = build_env(
            &dir.path().to_string_lossy(),
            &dir.path().join("sdk").to_string_lossy(),
            &CapabilitySet::read_only(),
            None,
            None,
        );
        let output = run_python_probe(&env, &probe);
        assert!(
            output.status.success(),
            "probe 失败: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "guard-ok");
    }
}
