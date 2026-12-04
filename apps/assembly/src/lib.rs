//! 装配根（apps 面）：**唯一允许 `new` 出数据面实现的地方**。
//!
//! # 为什么单独一个 crate
//!
//! 按面规则，控制面（C）不该依赖数据面（D）的实现——但总得有人把实现造出来。
//! 那个"有人"就是装配根，也就是 `apps/*`：`apps → {C, D, H, K}` 是允许的。
//!
//! 所以凡是"构造 impl 并注入"的代码都归这里，而不是 `roostbot-api`：
//! - 模型工厂（[`provider_model_factory`]）：要 `roostbot-providers` 的构造器
//!   与 `roostbot-models` 的目录类型，只有 apps 面能同时看见两者；
//! - 领域 pack（[`install_tool_packs`]）：网关实现要读 `AppState`，所以只能
//!   "先建状态、再装 pack"。
//!
//! `apps/server` 与 `apps/worker` 共用这里——之前两边的 pack 装配是手抄的两份，
//! 抄漏一处（worker 没装）就让 worker 起的回合静默少了行情/SEC 工具。

use std::sync::Arc;

use roostbot_api::AppState;

mod model_factory;

pub use model_factory::ProviderModelFactory;

/// 生产用模型工厂：真实 provider + record/replay（ADR 0028）。
#[must_use]
pub fn provider_model_factory() -> Arc<dyn roostbot_models::catalog::ModelFactory> {
    Arc::new(ProviderModelFactory)
}

/// 按环境变量构造沙箱 provider（`ROOSTBOT_SANDBOX_PROVIDER=docker|daytona|local`）。
///
/// `None` = 未配置或配置无效。配置无效时**不**静默回退到 docker：一个拼错的名字
/// 应该表现为"执行面关闭 + error 日志"，而不是悄悄用了另一台机器。
#[must_use]
pub fn sandbox_provider() -> Option<Arc<dyn roostbot_ports::SandboxProvider>> {
    let configured = std::env::var("ROOSTBOT_SANDBOX_PROVIDER")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())?;
    let settings = roostbot_sandbox::SandboxSettings::from_env();
    match roostbot_sandbox::ProviderRegistry::from_settings(&settings) {
        Ok(registry) => Some(Arc::clone(registry.default_provider())),
        Err(err) => {
            tracing::error!(
                provider = %configured,
                error = %err,
                "沙箱 provider 配置无效，执行面关闭（6 条 sandbox 接口将返回 503）"
            );
            None
        }
    }
}

/// 按环境变量构造桌面运行时（跟随同一份 `sandbox:` 配置）。
#[must_use]
pub fn desktop_runtime() -> Option<Arc<dyn roostbot_ports::desktop::DesktopRuntime>> {
    roostbot_sandbox::desktop_runtime_from_env()
}

/// 装上领域 pack（控制面只认 `ToolPack`，具体 pack 在这里装配）。
///
/// 网关实现读 `AppState`（代理层转发 / SEC 抓取），所以必须在 `build()` 之后调用。
pub fn install_tool_packs(state: &AppState) {
    let finance = roostbot_finance_tools::pack::FinanceToolPack::unavailable()
        .with_sec(roostbot_api::sec_tools::gateway(state));
    let finance = match roostbot_api::market_tools::gateway(state) {
        Some(gateway) => finance.with_market(gateway),
        None => finance,
    };
    state.install_tool_packs(vec![Arc::new(finance)]);
}
