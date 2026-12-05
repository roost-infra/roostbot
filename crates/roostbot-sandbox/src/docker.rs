//! Docker provider：`docker` CLI + `tokio::process`，不走 docker API socket。
//!
//! 为什么是 CLI：宿主上 docker CLI 已经是运维事实标准，出问题时人手能复现**同一条**
//! 命令；而 socket 客户端多一层 API 版本协商。我们只用到 6 个动词：
//! `run / exec / inspect / stop / kill / rm`。
//!
//! 命令构造全部是**纯函数**（[`create_args`]、[`exec_args`]…），不碰 daemon：
//! 因此参数顺序、注入防护、幂等决策都能离网单测（见文件末尾 `mod tests`）。
//! 真正需要 daemon 的只有一个集成测试，见 [`tests::docker_daemon_smoke`]。

use std::process::Stdio;
use std::time::{Duration, Instant};

use roostbot_policy::SandboxPolicy;
use roostbot_ports::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, PreviewProvider, PreviewUrl,
    SandboxFailureKind, SandboxHandle, SandboxProvider, SandboxProviderKind, SandboxSpec,
    SandboxState, classify_exec_error,
};
use serde_json::Value;

/// 容器名前缀。名字必须能由 `workspace_id` 稳定派生，`create` 才能幂等。
pub const CONTAINER_PREFIX: &str = "roostbot-ws-";
/// 名字里保留的 `workspace_id` 字符数。
pub const CONTAINER_SUFFIX_LEN: usize = 12;
/// workspace_id 里不属于 docker 名字字符集的字符替换成它。
const NAME_FILLER: char = '-';
/// 容器入口：镜像自己的 CMD 会被它覆盖（见 `create_args` 文档）。
const KEEPALIVE: [&str; 2] = ["sleep", "infinity"];

/// `workspace_id` → 稳定的容器名：`roostbot-ws-<前 12 个安全字符>`。
///
/// 非法字符（docker 只允许 `[A-Za-z0-9_.-]`）替换为 `-`；空 id 得到 `roostbot-ws-unknown`。
/// 前缀保证首字符一定是字母（docker 要求名字以字母或数字开头）。
#[must_use]
pub fn container_name(workspace_id: &str) -> String {
    let mut suffix = String::with_capacity(CONTAINER_SUFFIX_LEN);
    for ch in workspace_id.chars().take(CONTAINER_SUFFIX_LEN) {
        suffix.push(
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                NAME_FILLER
            },
        );
    }
    if suffix.is_empty() {
        suffix.push_str("unknown");
    }
    format!("{CONTAINER_PREFIX}{suffix}")
}

// ---------------------------------------------------------------- 命令构造

fn fatal(message: impl Into<String>) -> ExecError {
    ExecError::Sandbox {
        kind: SandboxFailureKind::Fatal,
        message: message.into(),
    }
}

/// 校验一个会出现在 argv **值位置**的字符串：NUL 无法进入 argv。
fn validate_value(context: &str, value: &str) -> Result<(), ExecError> {
    if value.contains('\0') {
        return Err(fatal(format!("{context} 含 NUL 字节，无法作为 argv 传递")));
    }
    Ok(())
}

/// 校验容器名：`-` 开头的名字会被 docker CLI 当成 flag。
fn validate_name(name: &str) -> Result<(), ExecError> {
    validate_value("容器名", name)?;
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(fatal("容器名为空"));
    };
    if !first.is_ascii_alphanumeric() {
        return Err(fatal(format!("容器名必须以字母或数字开头: {name:?}")));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
    {
        return Err(fatal(format!("容器名含 docker 不接受的字符: {name:?}")));
    }
    Ok(())
}

fn validate_env(env: &[(String, String)]) -> Result<(), ExecError> {
    for (key, value) in env {
        validate_value("环境变量名", key)?;
        validate_value("环境变量值", value)?;
        if key.is_empty() {
            return Err(fatal("环境变量名为空"));
        }
        // `docker run -e K=V`：K 里再有 `=` 会把值截断；`-` 开头会被当成 flag。
        if key.contains('=') {
            return Err(fatal(format!("环境变量名不能含 '=': {key:?}")));
        }
        if key.starts_with('-') {
            return Err(fatal(format!("环境变量名不能以 '-' 开头: {key:?}")));
        }
    }
    Ok(())
}

/// `-v host:container` 用 `:` 分隔，所以两侧都不能含 `:`。
fn validate_mounts(mounts: &[(String, String)]) -> Result<(), ExecError> {
    for (host, container) in mounts {
        validate_value("挂载宿主路径", host)?;
        validate_value("挂载容器路径", container)?;
        if host.is_empty() || container.is_empty() {
            return Err(fatal(format!(
                "挂载两侧都不能为空: {host:?} -> {container:?}"
            )));
        }
        if host.contains(':') || container.contains(':') {
            return Err(fatal(format!(
                "挂载路径不能含 ':'（会破坏 -v host:container 的分隔）: {host:?} -> {container:?}"
            )));
        }
    }
    Ok(())
}

/// `docker run -d …` 的完整 argv。
///
/// 参数顺序是**契约**（单测钉住）：名字与标签 → 资源上限 → `-e`（按 spec 顺序）
/// → `-v`（按 spec 顺序）→ 镜像 → 入口命令。
///
/// 入口命令固定 `sleep infinity`：骨架阶段容器只是执行宿主，没有自己的服务进程。
/// 将来 runner 进容器时，这里换成镜像的 CMD（`SandboxSpec` 加 `command` 字段），
/// 否则会覆盖镜像想跑的东西。
///
/// **不用 `--rm`**：`stop` 必须可恢复（`docker stop` + 再 `start`），而 `--rm` 会让
/// stop 直接把容器连文件一起删掉；销毁走 [`rm_args`]。
pub fn create_args(
    spec: &SandboxSpec,
    name: &str,
    default_image: &str,
) -> Result<Vec<String>, ExecError> {
    validate_name(name)?;
    validate_env(&spec.env)?;
    validate_mounts(&spec.mounts)?;
    let image = spec.image.as_deref().unwrap_or(default_image);
    validate_value("镜像名", image)?;
    if image.is_empty() {
        return Err(fatal("镜像名为空"));
    }
    if spec
        .cpus
        .is_some_and(|cpus| !(cpus.is_finite() && cpus > 0.0))
    {
        return Err(fatal(format!("cpus 必须是正数: {:?}", spec.cpus)));
    }
    if spec.memory_mb.is_some_and(|mb| mb == 0) {
        return Err(fatal("memory_mb 必须是正数"));
    }

    let mut args: Vec<String> = vec!["run".to_owned(), "-d".to_owned()];
    args.push("--name".to_owned());
    args.push(name.to_owned());
    args.push("--label".to_owned());
    args.push(format!("roostbot.workspace_id={}", spec.workspace_id));
    if let Some(cpus) = spec.cpus {
        args.push("--cpus".to_owned());
        args.push(cpus.to_string());
    }
    if let Some(memory_mb) = spec.memory_mb {
        args.push("--memory".to_owned());
        args.push(format!("{memory_mb}m"));
    }
    for (key, value) in &spec.env {
        args.push("-e".to_owned());
        args.push(format!("{key}={value}"));
    }
    for (host, container) in &spec.mounts {
        args.push("-v".to_owned());
        args.push(format!("{host}:{container}"));
    }
    args.push(image.to_owned());
    args.extend(KEEPALIVE.iter().map(|part| (*part).to_owned()));
    Ok(args)
}

/// `docker exec` 的 argv：`exec -i [-w <cwd>] [-e K=V]… <name> <argv…>`。
///
/// **不拼 shell**：`request.command` 的每个元素是一个独立 argv 元素，原样传给容器，
/// 因此 `["sh", "-c", "echo hi; rm -rf /"]` 里那个 `;` 只对容器里的 `sh` 有意义，
/// 不会被宿主或 docker 解释。反过来说，需要 shell 的调用方要自己显式写 `sh -c`。
pub fn exec_args(name: &str, request: &ExecRequest) -> Result<Vec<String>, ExecError> {
    validate_name(name)?;
    validate_env(&request.env)?;
    if request.command.is_empty() {
        return Err(fatal("argv 为空：没有可执行的程序"));
    }
    for (index, arg) in request.command.iter().enumerate() {
        validate_value(&format!("argv[{index}]"), arg)?;
    }
    let mut args: Vec<String> = vec!["exec".to_owned(), "-i".to_owned()];
    if let Some(cwd) = request.cwd.as_deref() {
        validate_value("cwd", cwd)?;
        if cwd.is_empty() {
            return Err(fatal("cwd 为空"));
        }
        args.push("-w".to_owned());
        args.push(cwd.to_owned());
    }
    for (key, value) in &request.env {
        args.push("-e".to_owned());
        args.push(format!("{key}={value}"));
    }
    args.push(name.to_owned());
    args.extend(request.command.iter().cloned());
    Ok(args)
}

/// `docker exec <name> cat -- <path>`：`--` 让以 `-` 开头的文件名不被当成选项。
#[must_use]
pub fn read_file_args(name: &str, path: &str) -> Vec<String> {
    vec![
        "exec".to_owned(),
        name.to_owned(),
        "cat".to_owned(),
        "--".to_owned(),
        path.to_owned(),
    ]
}

/// 用 stdin 写文件：父目录与路径都不是拼进脚本的字符串，而是 `sh` 的位置参数
/// `$1` / `$2`。
///
/// `sh -c 'mkdir -p -- "$1" && cat > "$2"' roostbot <parent> <path>`：`$0` 是
/// `roostbot`，所以路径里的空格、引号、`$()` 都只是字面量。写之前建父目录是执行面
/// 的约定（local / daytona / ssh 的 `write_file` 都这么做）：PTC 的
/// `.roostbot/runs/<id>/` 是新目录，不建就会写失败（issue #158），
/// `SandboxFs::write_file` 的新目录写入也靠这条。
#[must_use]
pub fn write_file_args(name: &str, path: &str) -> Vec<String> {
    let parent = path
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .filter(|parent| !parent.is_empty())
        .unwrap_or(".");
    vec![
        "exec".to_owned(),
        "-i".to_owned(),
        name.to_owned(),
        "sh".to_owned(),
        "-c".to_owned(),
        r#"mkdir -p -- "$1" && cat > "$2""#.to_owned(),
        "roostbot".to_owned(),
        parent.to_owned(),
        path.to_owned(),
    ]
}

/// `find <dir> -mindepth 1 -maxdepth 1 -printf '%y\t%s\t%p\n'`。
///
/// 用 `find -printf` 而不是解析 `ls -l`：输出是固定列，且能区分文件与目录。
#[must_use]
pub fn list_dir_args(name: &str, dir: &str) -> Vec<String> {
    vec![
        "exec".to_owned(),
        name.to_owned(),
        "find".to_owned(),
        dir.to_owned(),
        "-mindepth".to_owned(),
        "1".to_owned(),
        "-maxdepth".to_owned(),
        "1".to_owned(),
        "-printf".to_owned(),
        r"%y\t%s\t%p\n".to_owned(),
    ]
}

#[must_use]
pub fn inspect_args(name: &str) -> Vec<String> {
    vec!["inspect".to_owned(), name.to_owned()]
}

#[must_use]
pub fn start_args(name: &str) -> Vec<String> {
    vec!["start".to_owned(), name.to_owned()]
}

#[must_use]
pub fn stop_args(name: &str) -> Vec<String> {
    // 默认 10s 优雅期，和 docker CLI 一致。
    vec!["stop".to_owned(), name.to_owned()]
}

#[must_use]
pub fn kill_args(name: &str) -> Vec<String> {
    vec!["kill".to_owned(), name.to_owned()]
}

#[must_use]
pub fn rm_args(name: &str) -> Vec<String> {
    vec![
        "rm".to_owned(),
        "-f".to_owned(),
        "-v".to_owned(),
        name.to_owned(),
    ]
}

// ---------------------------------------------------------------- 解析

/// 同名容器已存在时 `create` 该做什么（幂等复用的决策，纯函数便于单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingContainer {
    /// 已经在跑：直接复用。
    Reuse,
    /// 停着（`exited`/`paused`）：`docker start` 起来，文件还在。
    Restart,
    /// 已经死了（`dead`/异常状态）：删掉重建。
    Recreate,
}

#[must_use]
pub const fn existing_container_action(state: SandboxState) -> ExistingContainer {
    match state {
        SandboxState::Ready => ExistingContainer::Reuse,
        SandboxState::Stopped => ExistingContainer::Restart,
        SandboxState::Starting | SandboxState::Gone | SandboxState::Archived => {
            ExistingContainer::Recreate
        }
    }
}

/// `docker inspect <name>` 的结果（容器对象）→ 状态。
///
/// 只看 `State.Status`（`Info` 里的 `running/paused/exited/created/restarting/removing/dead`）。
/// 不认识的状态按 `Gone` 处理：**宁可重建，也不要对一台状态不明的机器继续派活**。
#[must_use]
pub fn state_from_inspect(info: &Value) -> SandboxState {
    let status = info
        .get("State")
        .and_then(|state| state.get("Status"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match status {
        "running" => SandboxState::Ready,
        "paused" | "exited" => SandboxState::Stopped,
        "created" | "restarting" => SandboxState::Starting,
        _ => SandboxState::Gone,
    }
}

/// `find -printf '%y\t%s\t%p\n'` 的输出 → 文件列表。
#[must_use]
pub fn parse_find_output(raw: &str) -> Vec<FileInfo> {
    raw.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let kind = parts.next()?;
            let size = parts.next()?.parse::<u64>().unwrap_or(0);
            let path = parts.next()?;
            if path.is_empty() {
                return None;
            }
            Some(FileInfo {
                path: path.to_owned(),
                size,
                is_dir: kind == "d",
            })
        })
        .collect()
}

/// `docker inspect` 对不存在的容器报 `Error: No such object`.
#[must_use]
pub fn is_not_found(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("no such object") || lower.contains("no such container")
}

/// `docker run` 撞名时报 `Conflict. The container name "/x" is already in use`.
#[must_use]
pub fn is_already_exists(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("already in use") || lower.contains("conflict")
}

// ---------------------------------------------------------------- provider

/// 跑一条 docker CLI 命令，返回原始输出（退出码由调用方判断）。
///
/// 只把"CLI 都拉不起来 / 卡住"当错误：`docker` 自己报的失败由调用方按 stderr 判断，
/// 因为 `inspect`/`stop`/`rm` 对"不存在"的容忍度各不相同。
async fn run_cli(
    binary: &str,
    args: &[String],
    timeout_ms: u64,
) -> Result<std::process::Output, ExecError> {
    let child = tokio::process::Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(Duration::from_millis(timeout_ms), child).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(err)) => Err(ExecError::Sandbox {
            kind: SandboxFailureKind::HostUnavailable,
            message: format!("无法执行 docker CLI（{binary}）: {err}"),
        }),
        Err(_) => Err(ExecError::Timeout(timeout_ms)),
    }
}

/// 一个 docker daemon 上的机器。
///
/// `create` 幂等：容器名由 `workspace_id` 派生，已存在就复用/重启/重建，
/// 不会因为一次重试多出一台机器。
#[derive(Debug, Clone)]
pub struct DockerProvider {
    binary: String,
    image: String,
    cpus: Option<f32>,
    memory_mb: Option<u32>,
}

impl DockerProvider {
    #[must_use]
    pub fn new(image: impl Into<String>) -> Self {
        Self {
            binary: "docker".to_owned(),
            image: image.into(),
            cpus: None,
            memory_mb: None,
        }
    }

    /// 换 docker CLI 的名字/路径（测试或 podman 兼容层用）。
    #[must_use]
    pub fn with_binary(mut self, binary: impl Into<String>) -> Self {
        self.binary = binary.into();
        self
    }

    /// 默认资源上限；`spec` 里的值优先。
    #[must_use]
    pub fn with_resources(mut self, cpus: Option<f32>, memory_mb: Option<u32>) -> Self {
        self.cpus = cpus;
        self.memory_mb = memory_mb;
        self
    }

    /// 跑一条 docker CLI 命令，返回原始输出（退出码由调用方判断）。
    async fn cli(
        &self,
        args: &[String],
        timeout_ms: u64,
    ) -> Result<std::process::Output, ExecError> {
        let child = tokio::process::Command::new(&self.binary)
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(Duration::from_millis(timeout_ms), child).await {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(err)) => Err(ExecError::Sandbox {
                kind: SandboxFailureKind::HostUnavailable,
                message: format!("无法执行 docker CLI（{}）: {err}", self.binary),
            }),
            Err(_) => Err(ExecError::Timeout(timeout_ms)),
        }
    }

    /// `docker inspect` → 容器对象；不存在返回 `None`。
    async fn inspect(&self, name: &str) -> Result<Option<Value>, ExecError> {
        let output = self.cli(&inspect_args(name), 30_000).await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if is_not_found(&stderr) {
                return Ok(None);
            }
            return Err(fatal(format!(
                "docker inspect {name} 失败: {}",
                stderr.trim()
            )));
        }
        let parsed: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        Ok(match parsed {
            Value::Array(items) => items.into_iter().next(),
            _ => None,
        })
    }

    async fn exec_cli(&self, args: Vec<String>, timeout_ms: u64) -> Result<(), ExecError> {
        let output = self.cli(&args, timeout_ms).await?;
        if output.status.success() {
            return Ok(());
        }
        Err(fatal(format!(
            "docker {} 失败: {}",
            args.first().map_or("?", String::as_str),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    /// 等容器进入 `Ready`；`Gone` 立刻失败，超时按 `Transient`（可能还在起）。
    async fn wait_ready(&self, name: &str, timeout_ms: u64) -> Result<(), ExecError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        loop {
            match self.inspect(name).await? {
                None => {
                    return Err(ExecError::Sandbox {
                        kind: SandboxFailureKind::Gone,
                        message: format!("容器 {name} 在就绪前消失"),
                    });
                }
                Some(info) => match state_from_inspect(&info) {
                    SandboxState::Ready => return Ok(()),
                    SandboxState::Gone => {
                        return Err(fatal(format!(
                            "容器 {name} 启动后立即退出（{}）",
                            info.get("State")
                                .and_then(|state| state.get("Status"))
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                        )));
                    }
                    _ => {}
                },
            }
            if Instant::now() >= deadline {
                return Err(ExecError::Sandbox {
                    kind: SandboxFailureKind::Transient,
                    message: format!("等容器 {name} 就绪超时（{timeout_ms} ms）"),
                });
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn effective_spec(&self, mut spec: SandboxSpec) -> SandboxSpec {
        if spec.image.is_none() {
            spec.image = Some(self.image.clone());
        }
        spec.cpus = spec.cpus.or(self.cpus);
        spec.memory_mb = spec.memory_mb.or(self.memory_mb);
        spec
    }
}

#[async_trait::async_trait]
impl SandboxProvider for DockerProvider {
    fn kind(&self) -> SandboxProviderKind {
        SandboxProviderKind::Docker
    }

    /// 与 `create` 同一条命名规则：不先起容器也能查状态/停机。
    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(container_name(workspace_id), SandboxProviderKind::Docker)
    }

    fn preview(&self) -> Option<std::sync::Arc<dyn PreviewProvider>> {
        Some(std::sync::Arc::new(DockerPreview {
            binary: self.binary.clone(),
        }))
    }

    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        let name = container_name(&spec.workspace_id);
        let spec = self.effective_spec(spec);
        let args = create_args(&spec, &name, &self.image)?;
        let ready_timeout_ms = spec.ready_timeout_ms;

        if let Some(info) = self.inspect(&name).await? {
            match existing_container_action(state_from_inspect(&info)) {
                ExistingContainer::Reuse => {}
                ExistingContainer::Restart => {
                    self.exec_cli(start_args(&name), 60_000).await?;
                }
                ExistingContainer::Recreate => {
                    self.exec_cli(rm_args(&name), 60_000).await?;
                    self.exec_cli(args, 300_000).await?;
                }
            }
        } else {
            // 并发 create 可能同时看到不存在：撞名视为复用，不报错。
            let output = self.cli(&args, 300_000).await?;
            if !output.status.success()
                && !is_already_exists(&String::from_utf8_lossy(&output.stderr))
            {
                return Err(fatal(format!(
                    "docker run 失败: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
        }

        self.wait_ready(&name, ready_timeout_ms).await?;
        Ok(SandboxHandle::new(name, SandboxProviderKind::Docker))
    }

    async fn state(&self, handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        validate_name(&handle.id)?;
        Ok(match self.inspect(&handle.id).await? {
            // 容器不在 = Gone，不是错误：状态查询要能回答"它没了"。
            None => SandboxState::Gone,
            Some(info) => state_from_inspect(&info),
        })
    }

    async fn stop(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        validate_name(&handle.id)?;
        let output = self.cli(&stop_args(&handle.id), 120_000).await?;
        if output.status.success() || is_not_found(&String::from_utf8_lossy(&output.stderr)) {
            // 已经没了也算停好（幂等）。
            return Ok(());
        }
        Err(fatal(format!(
            "docker stop 失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    /// docker 没有"归档"这个动作：停掉就已经不占计算，文件还在 bind mount 上。
    ///
    /// 照 dsalpha 的做法（`provider's docker.py:518` 直接 raise）：报明确错误，
    /// 让控制面按 `stop` 处理，而不是假装归档成功、之后 restore 找不到东西。
    async fn archive(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Err(fatal(
            "docker 不支持 archive：停机（stop）即释放计算，文件留在挂载上",
        ))
    }

    async fn remove(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        validate_name(&handle.id)?;
        let output = self.cli(&rm_args(&handle.id), 120_000).await?;
        if output.status.success() || is_not_found(&String::from_utf8_lossy(&output.stderr)) {
            return Ok(());
        }
        Err(fatal(format!(
            "docker rm 失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    /// docker 自己不会按空闲停机（`docker stop` 只能被外部触发）。
    ///
    /// 与 dsalpha 的 `autostops = False` 一致：报明确错误，让控制面自己算空闲。
    /// 静默成功会让控制面以为 idle 有兜底，实际上容器永远开着。
    async fn set_auto_stop(&self, _handle: &SandboxHandle, _minutes: u32) -> Result<(), ExecError> {
        Err(fatal(
            "docker 没有 provider 侧的 idle 自动停机：由控制面自己按回合空闲时间调 stop",
        ))
    }

    async fn metadata(&self, handle: &SandboxHandle) -> Result<Value, ExecError> {
        validate_name(&handle.id)?;
        let info = self
            .inspect(&handle.id)
            .await?
            .ok_or_else(|| ExecError::Sandbox {
                kind: SandboxFailureKind::Gone,
                message: format!("容器 {} 不存在", handle.id),
            })?;
        let host_config = info.get("HostConfig").cloned().unwrap_or(Value::Null);
        let mut meta = serde_json::json!({
            "provider": "docker",
            "id": handle.id,
            "state": state_from_inspect(&info),
            "image": info.get("Config").and_then(|config| config.get("Image")).cloned(),
            "created_at": info.get("Created").cloned(),
        });
        // docker 对外部创建的容器报 0：不报假的 0，缺就是缺。
        if let Some(nano_cpus) = host_config
            .get("NanoCpus")
            .and_then(Value::as_f64)
            .filter(|nano_cpus| *nano_cpus > 0.0)
        {
            meta["cpus"] = serde_json::json!(nano_cpus / 1_000_000_000.0);
        }
        if let Some(memory) = host_config
            .get("Memory")
            .and_then(Value::as_u64)
            .filter(|memory| *memory > 0)
        {
            meta["memory_bytes"] = serde_json::json!(memory);
        }
        Ok(meta)
    }

    fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
        match err {
            // CLI 都拉不起来（没装 docker / daemon 没起）：宿主不可用，重试可能好。
            ExecError::Sandbox {
                kind: SandboxFailureKind::Fatal,
                message,
            } if message.contains("无法执行 docker CLI") => SandboxFailureKind::HostUnavailable,
            other => classify_exec_error(other),
        }
    }

    async fn exec_server(
        &self,
        handle: &SandboxHandle,
    ) -> Result<std::sync::Arc<dyn ExecServer>, ExecError> {
        validate_name(&handle.id)?;
        // 不做就绪探测：`create` 已经等到 `Ready`，再 inspect 一次只是多一次
        // CLI 往返；真的不在，第一条 `docker exec` 会给出明确的失败。
        Ok(std::sync::Arc::new(DockerExecServer {
            binary: self.binary.clone(),
            container: handle.id.clone(),
        }))
    }
}

/// docker 的预览能力：**只认已经发布的端口**。
///
/// `create_args` 不发布端口（容器只当执行宿主，见 `docs/design/sandbox-providers.md`
/// §5「不做 preview 端口代理」），所以默认情况下这里返回 `Ok(None)` →
/// HTTP 501 `preview_unsupported`。**不伪造 URL**：端口没映射到宿主时
/// `http://127.0.0.1:<port>` 连的是宿主的别的进程。
#[derive(Debug, Clone)]
pub struct DockerPreview {
    binary: String,
}

/// 从 `docker inspect` 的输出里找 `port` 在宿主上映射到哪个端口。
///
/// 两种写法都认：`NetworkSettings.Ports["8080/tcp"][{HostPort}]`（运行中）
/// 与 `HostConfig.PortBindings["8080/tcp"][{HostPort}]`（配置）。
#[must_use]
pub fn published_host_port(info: &Value, port: u16) -> Option<u16> {
    // 不能用 JSON Pointer：键是 `3000/tcp`，`/` 在 pointer 里是分隔符。
    let key = format!("{port}/tcp");
    let bindings = [
        info.get("NetworkSettings")
            .and_then(|value| value.get("Ports"))
            .and_then(|value| value.get(&key)),
        info.get("HostConfig")
            .and_then(|value| value.get("PortBindings"))
            .and_then(|value| value.get(&key)),
    ];
    bindings
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|binding| binding.get("HostPort").and_then(Value::as_str))
        .find_map(|raw| raw.trim().parse::<u16>().ok())
        .filter(|host_port| *host_port > 0)
}

#[async_trait::async_trait]
impl PreviewProvider for DockerPreview {
    async fn preview_url(
        &self,
        handle: &SandboxHandle,
        port: u16,
    ) -> Result<Option<PreviewUrl>, ExecError> {
        validate_name(&handle.id)?;
        if port == 0 {
            return Err(fatal("端口必须是 1..=65535"));
        }
        // 与 provider 的其他动作一致：查询失败按明确错误上抛，不吞成"不支持"——
        // 否则 daemon 抖动会被前端理解成"这个 provider 没有预览能力"。
        let output = run_cli(&self.binary, &inspect_args(&handle.id), 30_000).await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if is_not_found(&stderr) {
                return Ok(None);
            }
            return Err(fatal(format!(
                "docker inspect {} 失败: {}",
                handle.id,
                stderr.trim()
            )));
        }
        let parsed: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        let info = match parsed {
            Value::Array(items) => items.into_iter().next().unwrap_or(Value::Null),
            other => other,
        };
        Ok(
            published_host_port(&info, port).map(|host_port| PreviewUrl {
                url: format!("http://127.0.0.1:{host_port}"),
                // 本机端口映射没有"过期"概念：容器停了 URL 就失效。
                expires_at: None,
            }),
        )
    }
}

/// 一台 docker 容器里的执行器。工具层只看到 `ExecServer`。
#[derive(Debug, Clone)]
pub struct DockerExecServer {
    binary: String,
    container: String,
}

impl DockerExecServer {
    /// 直接指定容器名构造（测试用；正常走 `DockerProvider::exec_server`）。
    #[must_use]
    pub fn new(binary: impl Into<String>, container: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            container: container.into(),
        }
    }

    async fn cli(
        &self,
        args: &[String],
        timeout_ms: u64,
    ) -> Result<std::process::Output, ExecError> {
        run_cli(&self.binary, args, timeout_ms).await
    }
}

#[async_trait::async_trait]
impl ExecServer for DockerExecServer {
    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        let args = exec_args(&self.container, &request)?;
        let started = Instant::now();
        let child = tokio::process::Command::new(&self.binary)
            .args(&args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(Duration::from_millis(request.timeout_ms), child).await {
            Ok(Ok(output)) => Ok(ExecResult {
                exit_code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                duration_ms: started.elapsed().as_millis() as u64,
                denial: None,
            }),
            Ok(Err(err)) => Err(ExecError::Sandbox {
                kind: SandboxFailureKind::HostUnavailable,
                message: format!("无法执行 docker CLI: {err}"),
            }),
            Err(_) => {
                // 超时后容器里那条命令还在跑。`docker exec` 没有孤儿回收，
                // 直接把容器 kill 掉是唯一能保证"命令真的停了"的做法
                // （容器可重建，工作区在挂载上，不会连带丢文件）。
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::process::Command::new(&self.binary)
                        .args(kill_args(&self.container))
                        .stdin(Stdio::null())
                        .output(),
                )
                .await;
                Err(ExecError::Timeout(request.timeout_ms))
            }
        }
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        let output = self
            .cli(&read_file_args(&self.container, path), 60_000)
            .await?;
        if !output.status.success() {
            return Err(fatal(format!(
                "读取 {path} 失败: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    async fn write_file(
        &self,
        path: &str,
        contents: &str,
        policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        // 预检：容器是隔离边界，但"写哪儿"仍受沙箱策略约束（与 Local 同一条规则）。
        if !policy.allows_write(path) {
            return Err(ExecError::Denied(format!("当前沙箱策略不允许写 {path}")));
        }
        let args = write_file_args(&self.container, path);
        let mut child = tokio::process::Command::new(&self.binary)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| ExecError::Sandbox {
                kind: SandboxFailureKind::HostUnavailable,
                message: format!("无法执行 docker CLI: {err}"),
            })?;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt as _;
            stdin
                .write_all(contents.as_bytes())
                .await
                .map_err(|err| ExecError::Sandbox {
                    kind: SandboxFailureKind::Transient,
                    message: format!("写入容器 stdin 失败: {err}"),
                })?;
            // drop 即关闭 stdin，容器里的 `cat` 才会结束。
        }
        let output = child
            .wait_with_output()
            .await
            .map_err(|err| ExecError::Sandbox {
                kind: SandboxFailureKind::Transient,
                message: format!("等待 docker exec 结束失败: {err}"),
            })?;
        if !output.status.success() {
            return Err(fatal(format!(
                "写入 {path} 失败: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        let output = self
            .cli(&list_dir_args(&self.container, path), 60_000)
            .await?;
        if !output.status.success() {
            return Err(fatal(format!(
                "列举 {path} 失败: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(parse_find_output(&String::from_utf8_lossy(&output.stdout)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Vec<String>` 与字面量比较时省掉一堆 `.to_owned()`。
    fn strings(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    fn spec() -> SandboxSpec {
        SandboxSpec {
            workspace_id: "ws-0123456789abcdef".to_owned(),
            image: Some("roostbot/workspace:test".to_owned()),
            cpus: Some(1.5),
            memory_mb: Some(1024),
            env: vec![
                ("A".to_owned(), "1".to_owned()),
                ("B".to_owned(), "2 2".to_owned()),
            ],
            mounts: vec![("/host/ws".to_owned(), "/workspace".to_owned())],
            auto_stop_minutes: Some(10),
            ready_timeout_ms: 5_000,
        }
    }

    #[test]
    fn container_name_is_stable_and_docker_safe() {
        assert_eq!(
            container_name("ws-0123456789abcdef"),
            "roostbot-ws-ws-012345678"
        );
        // 前 12 个字符里的非法字符替换掉，且首字符永远是字母。
        assert_eq!(container_name("/tmp/weird id"), "roostbot-ws--tmp-weird-i");
        assert_eq!(container_name(""), "roostbot-ws-unknown");
        for raw in ["", "🙂", "/etc/passwd", "a b c"] {
            let name = container_name(raw);
            assert!(validate_name(&name).is_ok(), "{name} 必须是合法 docker 名");
        }
    }

    #[test]
    fn create_args_pins_flag_order_and_escaping() {
        let args = create_args(&spec(), "roostbot-ws-ws-012345678", "default:image").unwrap();
        assert_eq!(
            args,
            strings(&[
                "run",
                "-d",
                "--name",
                "roostbot-ws-ws-012345678",
                "--label",
                "roostbot.workspace_id=ws-0123456789abcdef",
                "--cpus",
                "1.5",
                "--memory",
                "1024m",
                "-e",
                "A=1",
                "-e",
                "B=2 2",
                "-v",
                "/host/ws:/workspace",
                "roostbot/workspace:test",
                "sleep",
                "infinity",
            ])
        );
    }

    #[test]
    fn create_args_rejects_injection_shaped_env_and_mounts() {
        // 键里带 `=` 会把值截断，`-` 开头会被 docker 当成 flag。
        for env in [
            vec![("A=B".to_owned(), "x".to_owned())],
            vec![("-A".to_owned(), "x".to_owned())],
            vec![("A".to_owned(), "x\0y".to_owned())],
            vec![(String::new(), "x".to_owned())],
        ] {
            let mut bad = spec();
            bad.env = env.clone();
            assert!(
                create_args(&bad, "roostbot-ws-x", "default:image").is_err(),
                "env {env:?} 必须被拒"
            );
        }
        // `-v host:container` 里多一个 `:` 会改变挂载语义。
        for mounts in [
            vec![("/host:a".to_owned(), "/workspace".to_owned())],
            vec![(String::new(), "/workspace".to_owned())],
            vec![("/host".to_owned(), String::new())],
        ] {
            let mut bad = spec();
            bad.mounts = mounts.clone();
            assert!(
                create_args(&bad, "roostbot-ws-x", "default:image").is_err(),
                "mount {mounts:?} 必须被拒"
            );
        }
    }

    #[test]
    fn create_args_falls_back_to_default_image_and_checks_resources() {
        let mut spec = spec();
        spec.image = None;
        spec.cpus = None;
        spec.memory_mb = None;
        spec.env.clear();
        spec.mounts.clear();
        let args = create_args(&spec, "roostbot-ws-x", "default:image").unwrap();
        assert_eq!(args[1], "-d");
        assert!(args.ends_with(&strings(&["default:image", "sleep", "infinity"])));

        let mut zero = spec.clone();
        zero.memory_mb = Some(0);
        assert!(create_args(&zero, "roostbot-ws-x", "default:image").is_err());

        let mut negative = spec;
        negative.cpus = Some(-1.0);
        assert!(create_args(&negative, "roostbot-ws-x", "default:image").is_err());
    }

    #[test]
    fn exec_args_keep_argv_elements_verbatim_and_put_cwd_first() {
        let request = ExecRequest {
            command: vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "echo hi; rm -rf / --no-preserve-root".to_owned(),
            ],
            cwd: Some("/workspace/sub dir".to_owned()),
            env: vec![("K".to_owned(), "v".to_owned())],
            timeout_ms: 1_000,
            policy: SandboxPolicy::DangerFullAccess,
        };
        let args = exec_args("roostbot-ws-x", &request).unwrap();
        assert_eq!(
            args,
            strings(&[
                "exec",
                "-i",
                "-w",
                "/workspace/sub dir",
                "-e",
                "K=v",
                "roostbot-ws-x",
                "sh",
                "-c",
                "echo hi; rm -rf / --no-preserve-root",
            ])
        );
        // 含 `;` 的那段是**一个** argv 元素，没有被拼成一条命令字符串。
        assert_eq!(args.len(), 10);
        assert!(args.contains(&"echo hi; rm -rf / --no-preserve-root".to_owned()));
    }

    #[test]
    fn exec_args_reject_empty_argv_and_bad_inputs() {
        let mut request = ExecRequest {
            command: Vec::new(),
            cwd: None,
            env: Vec::new(),
            timeout_ms: 1_000,
            policy: SandboxPolicy::DangerFullAccess,
        };
        assert!(exec_args("roostbot-ws-x", &request).is_err());

        request.command = vec!["ls".to_owned()];
        request.cwd = Some(String::new());
        assert!(exec_args("roostbot-ws-x", &request).is_err());

        request.cwd = None;
        assert!(
            exec_args("-rf", &request).is_err(),
            "- 开头的名字会被当 flag"
        );
        assert!(exec_args("", &request).is_err());
    }

    #[test]
    fn file_helpers_do_not_shell_out_paths() {
        let read = read_file_args("c", "/workspace/a b; rm -rf /");
        assert_eq!(read[2], "cat");
        assert_eq!(read[3], "--");
        assert_eq!(read[4], "/workspace/a b; rm -rf /");

        // 父目录与路径都是 sh 的位置参数，不是拼进脚本的字符串；写之前 mkdir -p
        // （PTC 的 `.roostbot/runs/<id>/` 是新目录，issue #158）。
        let write = write_file_args("c", "/workspace/$(whoami)");
        assert_eq!(write[5], r#"mkdir -p -- "$1" && cat > "$2""#);
        assert_eq!(write[6], "roostbot");
        assert_eq!(write[7], "/workspace");
        assert_eq!(write[8], "/workspace/$(whoami)");
        assert!(!write[5].contains("whoami"));

        // 相对路径没有父目录：`.` 兜底，仍然只经位置参数。
        let relative = write_file_args("c", "out.txt");
        assert_eq!(relative[7], ".");
        assert_eq!(relative[8], "out.txt");

        let list = list_dir_args("c", "/workspace");
        assert_eq!(list[2], "find");
        assert_eq!(list[3], "/workspace");
        assert_eq!(list[9], r"%y\t%s\t%p\n");
    }

    #[test]
    fn lifecycle_verbs_are_single_words_before_the_name() {
        assert_eq!(inspect_args("c"), strings(&["inspect", "c"]));
        assert_eq!(start_args("c"), strings(&["start", "c"]));
        assert_eq!(stop_args("c"), strings(&["stop", "c"]));
        assert_eq!(kill_args("c"), strings(&["kill", "c"]));
        assert_eq!(rm_args("c"), strings(&["rm", "-f", "-v", "c"]));
    }

    #[test]
    fn inspect_status_maps_to_the_five_states() {
        let state =
            |status: &str| state_from_inspect(&serde_json::json!({"State": {"Status": status}}));
        assert_eq!(state("running"), SandboxState::Ready);
        assert_eq!(state("exited"), SandboxState::Stopped);
        assert_eq!(state("paused"), SandboxState::Stopped);
        assert_eq!(state("created"), SandboxState::Starting);
        assert_eq!(state("restarting"), SandboxState::Starting);
        assert_eq!(state("dead"), SandboxState::Gone);
        assert_eq!(state("removing"), SandboxState::Gone);
        // 缺字段也不能算就绪。
        assert_eq!(
            state_from_inspect(&serde_json::json!({})),
            SandboxState::Gone
        );
    }

    #[test]
    fn idempotent_create_reuses_restarts_or_recreates() {
        assert_eq!(
            existing_container_action(SandboxState::Ready),
            ExistingContainer::Reuse
        );
        assert_eq!(
            existing_container_action(SandboxState::Stopped),
            ExistingContainer::Restart
        );
        assert_eq!(
            existing_container_action(SandboxState::Gone),
            ExistingContainer::Recreate
        );
        // 名字只依赖 workspace_id：同一个工作区重试永远打到同一个容器。
        assert_eq!(
            container_name("ws-abc-1234567890"),
            container_name("ws-abc-1234567890")
        );
        assert_ne!(
            container_name("ws-abc-1234567890"),
            container_name("ws-xyz-1234567890")
        );
    }

    #[test]
    fn find_output_parses_into_file_infos() {
        let raw = "d\t4096\t/workspace/src\nf\t12\t/workspace/a.txt\nbogus line\n";
        let files = parse_find_output(raw);
        assert_eq!(files.len(), 2);
        assert!(files[0].is_dir);
        assert_eq!(files[1].path, "/workspace/a.txt");
        assert_eq!(files[1].size, 12);
    }

    #[test]
    fn docker_error_messages_are_recognized() {
        assert!(is_not_found("Error: No such object: roostbot-ws-x"));
        assert!(is_not_found(
            "Error response from daemon: No such container: x"
        ));
        assert!(!is_not_found(
            "Error response from daemon: permission denied"
        ));

        assert!(is_already_exists(
            "docker: Error response from daemon: Conflict. The container name \"/x\" is already in use"
        ));
        assert!(!is_already_exists("no such image"));
    }

    #[test]
    fn classify_error_flags_the_host_when_the_cli_cannot_start() {
        let provider = DockerProvider::new("x");
        let err = ExecError::Sandbox {
            kind: SandboxFailureKind::Fatal,
            message: "无法执行 docker CLI（docker）: No such file or directory".to_owned(),
        };
        assert_eq!(
            provider.classify_error(&err),
            SandboxFailureKind::HostUnavailable
        );
        assert_eq!(
            provider.classify_error(&ExecError::Timeout(5)),
            SandboxFailureKind::Transient
        );
        assert_eq!(
            provider.classify_error(&ExecError::Denied("no".to_owned())),
            SandboxFailureKind::Fatal
        );
    }

    /// 需要真的 docker daemon。默认 `#[ignore]`，且要求 `ROOSTBOT_TEST_DOCKER=1`
    /// 才会实际跑（两道闸：`cargo test` 不会碰容器，`cargo test -- --ignored` 也要显式开）。
    ///
    /// ```bash
    /// ROOSTBOT_TEST_DOCKER=1 cargo test -p roostbot-sandbox -- --ignored
    /// ```
    #[tokio::test]
    #[ignore = "需要 docker daemon（ROOSTBOT_TEST_DOCKER=1 cargo test -- --ignored）"]
    async fn docker_daemon_smoke() {
        if std::env::var("ROOSTBOT_TEST_DOCKER").ok().as_deref() != Some("1") {
            return;
        }
        let provider = DockerProvider::new("debian:bookworm-slim");
        let mut spec = SandboxSpec::new(format!("it-{}", std::process::id()));
        spec.ready_timeout_ms = 120_000;
        let handle = provider.create(spec).await.unwrap();
        assert_eq!(provider.state(&handle).await.unwrap(), SandboxState::Ready);

        let server = provider.exec_server(&handle).await.unwrap();
        let result = server
            .exec(ExecRequest {
                command: vec!["sh".to_owned(), "-c".to_owned(), "echo hello".to_owned()],
                cwd: None,
                env: Vec::new(),
                timeout_ms: 30_000,
                policy: SandboxPolicy::DangerFullAccess,
            })
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("hello"));

        // 批次 10 的验收形状：`run_command` 实际发的就是 `/bin/bash -lc <shell 串>`。
        let result = server
            .exec(ExecRequest {
                command: vec![
                    "/bin/bash".to_owned(),
                    "-lc".to_owned(),
                    "echo hi".to_owned(),
                ],
                cwd: None,
                env: Vec::new(),
                timeout_ms: 30_000,
                policy: SandboxPolicy::DangerFullAccess,
            })
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0, "stderr = {}", result.stderr);
        assert_eq!(result.stdout.trim(), "hi");

        provider.remove(&handle).await.unwrap();
        assert_eq!(provider.state(&handle).await.unwrap(), SandboxState::Gone);
    }

    /// `handle_for` 必须与 `create` 用同一个名字，否则"不先起容器也能停机/查状态"
    /// 会指向另一台机器（或一台都不存在）。
    #[test]
    fn handle_for_matches_the_created_container_name() {
        let provider = DockerProvider::new("debian:bookworm-slim");
        let workspace_id = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
        assert_eq!(
            provider.handle_for(workspace_id).id,
            container_name(workspace_id)
        );
        assert_eq!(
            provider.handle_for(workspace_id).provider,
            SandboxProviderKind::Docker
        );
    }

    /// 预览只认**已发布**的端口；两种 inspect 形状都认，没有就是 `None`。
    #[test]
    fn published_host_port_reads_both_inspect_shapes() {
        let network = serde_json::json!({
            "NetworkSettings": { "Ports": { "3000/tcp": [ { "HostIp": "127.0.0.1", "HostPort": "49153" } ] } }
        });
        assert_eq!(published_host_port(&network, 3000), Some(49153));

        let host_config = serde_json::json!({
            "HostConfig": { "PortBindings": { "8080/tcp": [ { "HostPort": "8080" } ] } }
        });
        assert_eq!(published_host_port(&host_config, 8080), Some(8080));

        // 端口没发布 / 是别的端口 / HostPort 是空串或 0：一律 None（不伪造 URL）。
        let empty = serde_json::json!({ "NetworkSettings": { "Ports": {} } });
        assert_eq!(published_host_port(&empty, 3000), None);
        assert_eq!(published_host_port(&host_config, 3001), None);
        let zero = serde_json::json!({
            "HostConfig": { "PortBindings": { "3000/tcp": [ { "HostPort": "0" } ] } }
        });
        assert_eq!(published_host_port(&zero, 3000), None);
        assert_eq!(published_host_port(&serde_json::json!({}), 3000), None);
    }
}
