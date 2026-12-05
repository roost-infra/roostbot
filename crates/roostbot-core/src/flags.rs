//! 部署级开关：从环境读一次，回答"这个部署允许什么"。
//!
//! 这些开关原来散落在实现 crate 里（`roostbot-sandbox` / `roostbot-tools`），
//! 后果是**控制面为了问一个策略问题而依赖执行面**——`api` 有 8 处调用
//! `roostbot_sandbox::unsafe_full_access_from_env()`。
//!
//! 放在 core（K 面）的原因：它读的是部署配置（与 `Settings::from_env` 同一层），
//! 而答案被控制面、工具面、执行面**共同**使用。放在任何一面都会让另外两面反向依赖。

/// 这个部署允许**全权**吗（`ROOSTBOT_UNSAFE_FULL_ACCESS=1`）。
///
/// 打开后：
/// - local provider 跳过 `ExecPolicy`（连 shell 元字符也放行）；
/// - 清空审批守卫（工具与动作都不再问人）。
///
/// **只在 `ROOSTBOT_ENV` 是 dev / local / test 时生效**——名字里的 `UNSAFE` 是字面意思，
/// 生产环境即使误设了这个变量也不会开门。
#[must_use]
pub fn unsafe_full_access_from_env() -> bool {
    let enabled = matches!(
        std::env::var("ROOSTBOT_UNSAFE_FULL_ACCESS")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase()),
        Some(ref value) if matches!(value.as_str(), "1" | "true" | "yes")
    );
    if !enabled {
        return false;
    }
    matches!(
        std::env::var("ROOSTBOT_ENV")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("dev" | "local" | "test")
    )
}

/// 本机执行面是否被显式打开（`ROOSTBOT_ALLOW_LOCAL_EXEC=1`）。
///
/// 这是**本地执行面**的唯一开关：`LocalProvider::from_env` 与审批层共用同一份判定
/// ——只有显式打开时，本地执行才算"配置好的执行面"；审批层据此决定要不要把
/// `run_command` / `execute_code` 加回守卫名单（本地命令没有隔离边界）。
#[must_use]
pub fn allow_local_exec_from_env() -> bool {
    matches!(
        std::env::var("ROOSTBOT_ALLOW_LOCAL_EXEC")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase()),
        Some(ref value) if matches!(value.as_str(), "1" | "true" | "yes")
    )
}

/// Daytona 沙箱里的工作区根（`ROOSTBOT_DAYTONA_ROOT`）。
///
/// 控制面算 `default_cwd` 与路径映射时用它；`roostbot-sandbox` 构造镜像挂载时用
/// 同一份值。放在这里是因为**两面都要**：留在实现 crate，控制面就得依赖实现。
pub const DAYTONA_ROOT_ENV: &str = "ROOSTBOT_DAYTONA_ROOT";

/// 默认工作区根（Daytona 镜像里的约定路径）。
pub const DEFAULT_DAYTONA_ROOT: &str = "/home/workspace";

/// 当前配置的 Daytona 工作区根；空值或未设置时用默认。
#[must_use]
pub fn daytona_root_from_env() -> String {
    std::env::var(DAYTONA_ROOT_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_DAYTONA_ROOT.to_owned())
}
