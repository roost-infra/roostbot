//! 守卫工具（需要人工审批的工具）的默认集合与配置解析。
//!
//! **唯一来源**：api 的审批 broker 与网关的 grant 签发都读这里，避免两处默认
//! 名单漂移（网关签出去的 `guarded` 必须就是 api 弹卡的那一份）。

/// 默认弹卡的**工具**名单。
///
/// 收敛原则（方案 §2/§9）：日常命令与写文件不弹卡，边界交给 sandbox policy；
/// 只有 `publish_artifact` 这种"跨出工作区 / 生成对外链接"的动作默认要问。
///
/// 例外是**本地执行面**：命令直接作用在宿主上、没有隔离边界，所以
/// [`LOCAL_GUARDED_TOOLS`] 会被加回来（`ROOSTBOT_ALLOW_LOCAL_EXEC=1` 生效时）。
pub const DEFAULT_GUARDED_TOOLS: &[&str] = &["publish_artifact"];

/// 本地执行面额外加回的工具（`roostbot-sandbox` 的 local provider 没有隔离）。
pub const LOCAL_GUARDED_TOOLS: &[&str] = &["run_command", "execute_code"];

/// `ROOSTBOT_GUARDED_TOOLS`：纯函数核心（逗号分隔；空 / 未配置 → 默认集合）。
///
/// 显式配置了 env 时以 env 为准（配置即意图，不再自动追加本地执行工具）。
#[must_use]
pub fn guarded_tools_from_config(configured: Option<&str>, local_exec: bool) -> Vec<String> {
    let configured: Vec<String> = configured
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if !configured.is_empty() {
        return configured;
    }
    let mut tools = DEFAULT_GUARDED_TOOLS
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    if local_exec {
        tools.extend(LOCAL_GUARDED_TOOLS.iter().map(|name| (*name).to_owned()));
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_set_only_adds_local_exec_tools_when_asked() {
        assert_eq!(
            guarded_tools_from_config(None, false),
            vec!["publish_artifact"]
        );
        assert_eq!(
            guarded_tools_from_config(None, true),
            vec!["publish_artifact", "run_command", "execute_code"]
        );
    }

    #[test]
    fn explicit_config_wins() {
        assert_eq!(
            guarded_tools_from_config(Some(" write_file , ,publish_artifact "), true),
            vec!["write_file", "publish_artifact"]
        );
        assert_eq!(
            guarded_tools_from_config(Some("  "), true),
            vec!["publish_artifact", "run_command", "execute_code"]
        );
    }
}
