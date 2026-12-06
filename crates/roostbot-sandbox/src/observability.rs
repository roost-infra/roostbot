//! 沙箱的可观测装饰器：`ProviderRegistry::with_telemetry` 用它包住各 provider。
//!
//! 为什么是**装饰器**而不是在每个 provider 里加字段：
//!
//! - 生产路径是 `apps/server` 构造 [`crate::ProviderRegistry`] 后注入 `AppState`，
//!   registry 的门面方法就是控制面与工具层的唯一入口（`create` / `exec_server`）；
//! - docker / daytona / local / ssh 四个实现各加一遍会重复，且容易漏掉某条错误路径；
//! - 装饰器在**外面**，不改变任何 provider 的行为与报错形状。
//!
//! 打点口径（见 `docs/design/observability.md` §5）：
//!
//! | 指标 | 位置 |
//! |---|---|
//! | `sandbox_acquire_seconds{provider}` | `create`（含等到 Ready 的时间）|
//! | `sandbox_leases_active{provider}` | `create` 首次见到 handle +1，`remove` 成功 -1 |
//! | `sandbox_errors_total{provider,kind}` | 生命周期/执行失败，`kind` 用 provider 的分类 |
//!
//! 另加 `sandbox.exec` span（字段 `provider`、`op`），只包执行面调用。
//!
//! # lease 语义的取舍
//!
//! 这台机器的生命周期是 `create` →（`stop` / `archive`）→ `remove`：`create` **幂等**
//! （同一工作区复用同一台机器，`exec_for_workspace` 每次执行都会调一次），所以
//! `sandbox_leases_active` 不是"create 调用数"，而是**当前活着、且归还前需要 remove
//! 的机器数**：按 `(provider, handle.id)` 去重，`stop` / `archive` 只释放计算不结束
//! lease。进程重启后 gauge 从 0 重新计（与 `runs_running` / `worker_slots_active`
//! 同一口径，没有 DB 对账）。

use std::collections::BTreeSet;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use roostbot_policy::SandboxPolicy;
use roostbot_ports::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, SandboxFailureKind, SandboxHandle,
    SandboxProvider, SandboxProviderKind, SandboxSpec, SandboxState, classify_exec_error,
};
use roostbot_telemetry::Telemetry;
use tracing::Instrument;

/// 一次部署内的观测状态：指标句柄 + 当前活着的沙箱（lease）。
#[derive(Debug)]
pub(crate) struct Observation {
    telemetry: Telemetry,
    /// 当前活着的沙箱：`(provider, handle.id)`。
    ///
    /// 去重是必须的：`create` 幂等，每个工具调用都会调一次。
    leases: Mutex<BTreeSet<(SandboxProviderKind, String)>>,
}

impl Observation {
    pub(crate) fn new(telemetry: Telemetry) -> Self {
        Self {
            telemetry,
            leases: Mutex::new(BTreeSet::new()),
        }
    }

    /// 记一次成功的 `create`：首次见到这个 handle 才 +1。
    fn lease_acquired(&self, handle: &SandboxHandle) {
        // 先释放锁再打点（打点不持有锁）。
        let inserted = self
            .lock_leases()
            .insert((handle.provider, handle.id.clone()));
        if inserted {
            self.telemetry.sandbox_lease_inc(handle.provider.as_str());
        }
    }

    /// 记一次成功的 `remove`：只有真的归还过 lease 才 -1。
    fn lease_released(&self, handle: &SandboxHandle) {
        let removed = self
            .lock_leases()
            .remove(&(handle.provider, handle.id.clone()));
        if removed {
            self.telemetry.sandbox_lease_dec(handle.provider.as_str());
        }
    }

    fn lock_leases(&self) -> std::sync::MutexGuard<'_, BTreeSet<(SandboxProviderKind, String)>> {
        // 打点路径不 panic：锁被毒化时继续用里面的数据（最坏只是少一次 inc/dec）。
        self.leases.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// provider 生命周期失败：按 provider 自己的分类记 `sandbox_errors_total`。
    fn provider_error(&self, provider: &dyn SandboxProvider, err: &ExecError) {
        let kind = provider.classify_error(err);
        self.telemetry
            .sandbox_error(provider.kind().as_str(), kind.as_str());
    }

    /// 执行面失败：只记**基础设施**类；策略拒绝（`Denied` / `PathEscapes`）不是沙箱故障。
    fn exec_error(&self, provider: SandboxProviderKind, err: &ExecError) {
        if let Some(kind) = exec_failure_kind(err) {
            self.telemetry
                .sandbox_error(provider.as_str(), kind.as_str());
        }
    }
}

/// 执行错误 → 沙箱故障分类；策略拒绝返回 `None`（不污染沙箱健康指标）。
fn exec_failure_kind(err: &ExecError) -> Option<SandboxFailureKind> {
    match err {
        ExecError::Denied(_) | ExecError::PathEscapes(_) => None,
        other => Some(classify_exec_error(other)),
    }
}

/// 生命周期/执行两层的可观测装饰器。
#[derive(Debug)]
pub(crate) struct ObservedProvider {
    inner: Arc<dyn SandboxProvider>,
    observation: Arc<Observation>,
}

impl ObservedProvider {
    pub(crate) fn new(inner: Arc<dyn SandboxProvider>, observation: Arc<Observation>) -> Self {
        Self { inner, observation }
    }

    /// 生命周期失败的错误收口（成功不动）。
    fn check<T>(&self, result: &Result<T, ExecError>) {
        if let Err(err) = result {
            self.observation.provider_error(self.inner.as_ref(), err);
        }
    }
}

#[async_trait]
impl SandboxProvider for ObservedProvider {
    fn kind(&self) -> SandboxProviderKind {
        self.inner.kind()
    }

    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        self.inner.handle_for(workspace_id)
    }

    fn preview(&self) -> Option<Arc<dyn roostbot_ports::PreviewProvider>> {
        self.inner.preview()
    }

    fn file_transfer(&self) -> Option<Arc<dyn roostbot_ports::FileTransferProvider>> {
        self.inner.file_transfer()
    }

    fn sessions(&self) -> Option<Arc<dyn roostbot_ports::SessionProvider>> {
        self.inner.sessions()
    }

    fn env_update(&self) -> Option<Arc<dyn roostbot_ports::EnvProvider>> {
        self.inner.env_update()
    }

    fn metrics(&self) -> Option<Arc<dyn roostbot_ports::MetricsProvider>> {
        self.inner.metrics()
    }

    fn recovery(&self) -> Option<Arc<dyn roostbot_ports::RecoveryProvider>> {
        self.inner.recovery()
    }

    fn map_path(&self, host: &Path) -> Option<String> {
        self.inner.map_path(host)
    }

    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        let started = Instant::now();
        let result = self.inner.create(spec).await;
        // acquire 含"等到 Ready"的墙钟；失败也记，用来区分"起不来"和"起得慢"。
        self.observation
            .telemetry
            .sandbox_acquire(self.inner.kind().as_str(), started.elapsed().as_secs_f64());
        match &result {
            Ok(handle) => self.observation.lease_acquired(handle),
            Err(err) => self.observation.provider_error(self.inner.as_ref(), err),
        }
        result
    }

    async fn state(&self, handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        let result = self.inner.state(handle).await;
        self.check(&result);
        result
    }

    async fn stop(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        let result = self.inner.stop(handle).await;
        self.check(&result);
        result
    }

    async fn archive(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        let result = self.inner.archive(handle).await;
        self.check(&result);
        result
    }

    async fn remove(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        let result = self.inner.remove(handle).await;
        match &result {
            Ok(()) => self.observation.lease_released(handle),
            Err(err) => self.observation.provider_error(self.inner.as_ref(), err),
        }
        result
    }

    async fn set_auto_stop(&self, handle: &SandboxHandle, minutes: u32) -> Result<(), ExecError> {
        let result = self.inner.set_auto_stop(handle, minutes).await;
        self.check(&result);
        result
    }

    async fn metadata(&self, handle: &SandboxHandle) -> Result<serde_json::Value, ExecError> {
        let result = self.inner.metadata(handle).await;
        self.check(&result);
        result
    }

    fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
        self.inner.classify_error(err)
    }

    async fn exec_server(&self, handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError> {
        let result = self.inner.exec_server(handle).await;
        self.check(&result);
        result.map(|inner| {
            let observed = ObservedExecServer {
                inner,
                provider: handle.provider,
                observation: Arc::clone(&self.observation),
            };
            Arc::new(observed) as Arc<dyn ExecServer>
        })
    }

    fn supported_kinds(&self) -> Vec<SandboxProviderKind> {
        self.inner.supported_kinds()
    }

    fn provider_for(&self, kind: SandboxProviderKind) -> Option<Arc<dyn SandboxProvider>> {
        self.inner.provider_for(kind).map(|inner| {
            let observed = Self {
                inner,
                observation: Arc::clone(&self.observation),
            };
            Arc::new(observed) as Arc<dyn SandboxProvider>
        })
    }
}

/// 执行面的 `sandbox.exec` span + 基础设施错误打点。
#[derive(Debug)]
pub(crate) struct ObservedExecServer {
    inner: Arc<dyn ExecServer>,
    provider: SandboxProviderKind,
    observation: Arc<Observation>,
}

impl ObservedExecServer {
    async fn observe<T>(
        &self,
        op: &'static str,
        future: impl Future<Output = Result<T, ExecError>>,
    ) -> Result<T, ExecError> {
        // 每个执行面调用一个 span；`op` 区分命令 / 读 / 写 / 列举，
        // 两个字段都是有限取值（provider 来自枚举）。
        let span = tracing::info_span!("sandbox.exec", provider = %self.provider.as_str(), op = op);
        let result = future.instrument(span).await;
        if let Err(err) = &result {
            self.observation.exec_error(self.provider, err);
        }
        result
    }
}

#[async_trait]
impl ExecServer for ObservedExecServer {
    fn map_path(&self, host: &Path) -> Option<String> {
        self.inner.map_path(host)
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        self.observe("exec", self.inner.exec(request)).await
    }

    async fn read_file(&self, path: &str, policy: &SandboxPolicy) -> Result<String, ExecError> {
        self.observe("read_file", self.inner.read_file(path, policy))
            .await
    }

    async fn write_file(
        &self,
        path: &str,
        contents: &str,
        policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        self.observe("write_file", self.inner.write_file(path, contents, policy))
            .await
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        self.observe("list", self.inner.list(path)).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use super::*;

    // ---- span 捕获（测试模块内全局；本 crate 只有这一个测试会建 sandbox.exec span）----
    static SPANS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static NEXT_SPAN_ID: AtomicU64 = AtomicU64::new(1);

    struct SpanRecorder;

    impl tracing::Subscriber for SpanRecorder {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            if let Ok(mut spans) = SPANS.lock() {
                spans.push(span.metadata().name().to_owned());
            }
            tracing::span::Id::from_u64(NEXT_SPAN_ID.fetch_add(1, Ordering::Relaxed))
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, _event: &tracing::Event<'_>) {}

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    fn span_count(name: &str) -> usize {
        SPANS.lock().map_or(0, |spans| {
            spans.iter().filter(|span| span.as_str() == name).count()
        })
    }

    /// 可控的假 provider：`create_enabled=false` 时构造失败。
    #[derive(Debug)]
    struct FakeProvider {
        create_enabled: AtomicBool,
    }

    impl FakeProvider {
        fn new() -> Self {
            Self {
                create_enabled: AtomicBool::new(true),
            }
        }
    }

    #[async_trait]
    impl SandboxProvider for FakeProvider {
        fn kind(&self) -> SandboxProviderKind {
            SandboxProviderKind::Docker
        }

        fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
            SandboxHandle::new(workspace_id.to_owned(), SandboxProviderKind::Docker)
        }

        async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
            if self.create_enabled.load(Ordering::SeqCst) {
                Ok(self.handle_for(&spec.workspace_id))
            } else {
                Err(ExecError::Unavailable("daemon unreachable".to_owned()))
            }
        }

        async fn state(&self, _handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
            Ok(SandboxState::Ready)
        }

        async fn stop(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
            Ok(())
        }

        async fn archive(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
            Err(ExecError::Sandbox {
                kind: SandboxFailureKind::Fatal,
                message: "not supported".to_owned(),
            })
        }

        async fn remove(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
            Ok(())
        }

        async fn set_auto_stop(
            &self,
            _handle: &SandboxHandle,
            _minutes: u32,
        ) -> Result<(), ExecError> {
            Err(ExecError::Sandbox {
                kind: SandboxFailureKind::Fatal,
                message: "not supported".to_owned(),
            })
        }

        async fn metadata(&self, _handle: &SandboxHandle) -> Result<serde_json::Value, ExecError> {
            Ok(serde_json::json!({}))
        }

        fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
            classify_exec_error(err)
        }

        async fn exec_server(
            &self,
            _handle: &SandboxHandle,
        ) -> Result<Arc<dyn ExecServer>, ExecError> {
            Ok(Arc::new(FakeExec))
        }
    }

    /// 固定的假执行器：exec 成功，读取失败（用于覆盖错误路径）。
    #[derive(Debug)]
    struct FakeExec;

    #[async_trait]
    impl ExecServer for FakeExec {
        async fn exec(&self, _request: ExecRequest) -> Result<ExecResult, ExecError> {
            Ok(ExecResult {
                exit_code: 0,
                stdout: "ok".to_owned(),
                stderr: String::new(),
                duration_ms: 1,
                denial: None,
            })
        }

        async fn read_file(
            &self,
            path: &str,
            _policy: &SandboxPolicy,
        ) -> Result<String, ExecError> {
            Err(ExecError::Unavailable(format!("读不到 {path}")))
        }

        async fn write_file(
            &self,
            _path: &str,
            _contents: &str,
            _policy: &SandboxPolicy,
        ) -> Result<(), ExecError> {
            Err(ExecError::Denied("只读".to_owned()))
        }

        async fn list(&self, _path: &str) -> Result<Vec<FileInfo>, ExecError> {
            Ok(Vec::new())
        }
    }

    /// lease 去重：create 幂等（每个工具调用都会调一次），只有首次 +1、remove 才 -1。
    #[tokio::test]
    async fn leases_are_deduplicated_and_released_on_remove() {
        let _ = tracing::subscriber::set_global_default(SpanRecorder);
        let observation = Arc::new(Observation::new(Telemetry::disabled()));
        let provider =
            ObservedProvider::new(Arc::new(FakeProvider::new()), Arc::clone(&observation));

        let handle = provider
            .create(SandboxSpec::new("ws-1"))
            .await
            .expect("假 provider 应成功");
        assert_eq!(observation.lock_leases().len(), 1);

        // 幂等 create：复用同一台机器，不重复计 lease。
        provider
            .create(SandboxSpec::new("ws-1"))
            .await
            .expect("重复 create 应成功");
        assert_eq!(observation.lock_leases().len(), 1);

        provider.remove(&handle).await.expect("remove 应成功");
        assert_eq!(observation.lock_leases().len(), 0);
        // 重复 remove 不产生负计数（集合语义天然幂等）。
        provider.remove(&handle).await.expect("重复 remove 应成功");
        assert_eq!(observation.lock_leases().len(), 0);
    }

    /// create 失败不计 lease；生命周期 / 执行错误的分类路径不 panic。
    #[tokio::test]
    async fn failures_are_classified_without_panicking() {
        let observation = Arc::new(Observation::new(Telemetry::disabled()));
        let inner = Arc::new(FakeProvider::new());
        inner.create_enabled.store(false, Ordering::SeqCst);
        let provider = ObservedProvider::new(inner, Arc::clone(&observation));

        assert!(provider.create(SandboxSpec::new("ws-1")).await.is_err());
        assert_eq!(observation.lock_leases().len(), 0);
        // provider 分类错误（Fatal）与策略拒绝（Denied）都只走打点，不改变返回值。
        assert!(
            provider
                .archive(&provider.handle_for("ws-1"))
                .await
                .is_err()
        );
        assert_eq!(
            provider.handle_for("ws-1"),
            SandboxHandle::new("ws-1", SandboxProviderKind::Docker)
        );
    }

    /// `sandbox.exec` span 会在执行面调用时出现（含文件操作），且返回值原样透传。
    #[tokio::test]
    async fn exec_calls_are_wrapped_in_a_sandbox_exec_span() {
        let _ = tracing::subscriber::set_global_default(SpanRecorder);
        let before = span_count("sandbox.exec");
        let observation = Arc::new(Observation::new(Telemetry::disabled()));
        let provider = ObservedProvider::new(Arc::new(FakeProvider::new()), observation);
        let handle = provider.handle_for("ws-1");
        let server = provider.exec_server(&handle).await.expect("执行器应可用");

        let result = server
            .exec(ExecRequest {
                command: vec!["ls".to_owned()],
                cwd: None,
                env: Vec::new(),
                timeout_ms: 1_000,
                policy: SandboxPolicy::DangerFullAccess,
            })
            .await
            .expect("假执行器成功");
        assert_eq!(result.exit_code, 0);

        // 文件读取失败也只打点，不吞错误。
        assert!(
            server
                .read_file("/x", &SandboxPolicy::DangerFullAccess)
                .await
                .is_err()
        );
        assert!(
            span_count("sandbox.exec") >= before + 2,
            "exec 与 read_file 各应创建一个 sandbox.exec span"
        );
    }

    /// 策略拒绝不是沙箱故障（不污染 `sandbox_errors_total`）。
    #[test]
    fn policy_denials_are_not_sandbox_errors() {
        assert_eq!(exec_failure_kind(&ExecError::Denied("no".to_owned())), None);
        assert_eq!(
            exec_failure_kind(&ExecError::PathEscapes("/etc".to_owned())),
            None
        );
        assert_eq!(
            exec_failure_kind(&ExecError::Unavailable("down".to_owned())),
            Some(SandboxFailureKind::Transient)
        );
        assert_eq!(
            exec_failure_kind(&ExecError::Sandbox {
                kind: SandboxFailureKind::Gone,
                message: "404".to_owned(),
            }),
            Some(SandboxFailureKind::Gone)
        );
    }
}
