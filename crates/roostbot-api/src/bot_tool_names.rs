//! Bot 的工具名映射：**目录 / 存量行里的 dsalpha 旧名 → 本部署 registry 的新名**。
//!
//! 为什么需要这一层（issue #60）：`assets/bot-market/catalog.json` 是*代码*，
//! 但它的 `template.tools_allow` 是从 dsalpha 原样搬过来的旧名单
//! （`get_company_overview` / `WebSearch` / `agent_output` …）。roostbot 的
//! registry 只认自己的名字（`run_command` / `read_file` / `publish_artifact` …），
//! `bot_resolver::narrow_tools` 又按 allow 做**精确**过滤，于是装出来的 Bot 只剩
//! 两个名字恰好同名的行情工具。
//!
//! 规则的唯一实现放在这里，两个入口共用：
//!
//! 1. **安装**（[`map_catalog_tools`]）：严格模式。目录里的每个名字必须是
//!    [`KNOWN_TOOL_NAMES`] 里的名字或 [`LEGACY_TOOL_ALIASES`] 能映射到的名字；
//!    其余一律进 [`ToolMap::dropped`]（回给安装响应）。
//! 2. **存量修复**（[`repair_tools`]）：宽松模式。只处理**已知旧名**，不认识的
//!    名字原样保留——用户自己配置的 MCP direct 工具（`mcp__…`）不能因为一次
//!    修复被清掉。
//!
//! 兜底：映射 / 修复之后 allow **为空而输入非空** → 写空列表（= 全部工具），
//! 绝不能让"一个都没映射上"变成"一个工具都没有"。这与 `narrow_tools` 的
//! 「空 allow = 全集」语义一致（见 `docs/design/bot-market.md`）。

use roostbot_store::BotStoreError;

use crate::bot_resolver::SYSTEM_CREATOR;
use crate::state::AppState;

/// 当前部署可能注册的全部工具名（49 个）。
///
/// 这是**安装 / 修复时的准入集合**，不是某个部署的实际 registry：执行面
/// （`run_command` / `execute_code`）或行情上游（`get_*`）关掉时，这些名字
/// 仍允许留在 allow 里——部署打开能力后它们自然生效。真实运行时仍由
/// `bot_resolver::narrow_tools` 对**实际注册表**求交集。
pub const KNOWN_TOOL_NAMES: &[&str] = &[
    // 文件面
    "read_file",
    "write_file",
    "edit_file",
    "grep",
    "glob",
    "list_dir",
    // 执行面
    "run_command",
    "execute_code",
    // 子代理
    "spawn_agent",
    "send_message",
    "wait_agent",
    "close_agent",
    // Workflow（#180）
    "list_workflows",
    "create_workflow",
    "update_workflow",
    "delete_workflow",
    "run_workflow",
    // 计划 / 能力 / 提问
    "update_plan",
    "ask_user",
    "thread_status",
    "schedule_wakeup",
    "publish_artifact",
    // 交付制品（#184）：内联 widget 与端口预览
    "show_widget",
    "get_preview_url",
    "list_knowledge_notes",
    "read_knowledge_note",
    "write_knowledge_note",
    "search_knowledge_base",
    "link_knowledge_notes",
    "find_related_notes",
    "list_rooms",
    "read_room",
    "post_to_room",
    // bot / 交棒
    "list_bots",
    "create_bot",
    "delegate_to_analyst",
    "report_to",
    "send_bot_message",
    "list_assignments",
    "reply_guest_message",
    "read_own_chat",
    "manage_workspaces",
    "manage_threads",
    "create_room",
    "TodoWrite",
    "reply_to_comment",
    "watch_market",
    // 行情 / 公司数据
    "get_quote",
    "get_daily_prices",
    "get_market_overview",
    "get_company_overview",
    "get_earnings",
    "get_options_chain",
    "screen_stocks",
    "get_sec_filing",
    // 图表标注
    "draw_chart_annotation",
    "manage_chart_annotations",
    // 研究（issue #176）
    "web_search",
    "web_fetch",
    "news",
    "portfolio",
    "knowledge_search",
    "workspace_history",
    // Coding / GitHub（issue #181）：工作区连了 GitHub 才注册。
    "github_pr_read",
    "github_pr_comment",
];

/// 有当前等价物的旧名。表里的顺序就是文档里的顺序。
///
/// `get_quote` / `get_daily_prices` / `get_market_overview` 是**同名**旧名，
/// 列出来是为了让映射表完整（它们本来就命中 [`KNOWN_TOOL_NAMES`]）。
pub const LEGACY_TOOL_ALIASES: &[(&str, &str)] = &[
    ("get_quote", "get_quote"),
    ("get_daily_prices", "get_daily_prices"),
    ("get_market_overview", "get_market_overview"),
    ("agent_output", "publish_artifact"),
    // dsalpha 的驼峰名 → 本部署的蛇形名（#184）。存量 Bot 的 allow 里写的是
    // 上游拼法，这两个工具在本仓库真的存在，所以是**映射**而不是丢弃。
    ("ShowWidget", "show_widget"),
    ("GetPreviewUrl", "get_preview_url"),
    // issue #176 之后本部署有了网页搜索工具，存量 Bot 的 `WebSearch` allow 可以生效。
    ("WebSearch", "web_search"),
    ("WebFetch", "web_fetch"),
];

/// 本部署**没有实现**的 dsalpha 旧名：不映射到近似工具，直接丢弃并报告。
///
/// `get_market_movers` / `screen_stocks` 没有对应的行情读接口；`WebFetch` 需要
/// 正文抽取，目前只有 `web_search` 的摘要+链接，不假装等价。硬套到别的工具上
/// 只会让模型拿到语义错误的签名，所以宁可不给。
///
/// `get_company_overview` 在 issue #310 之后是真实工具（同名），不再列在这里。
pub const LEGACY_UNMAPPED_TOOLS: &[&str] = &["get_market_movers"];

/// 一次映射的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolMap {
    /// 写回 `bots.tools_allow` 的名字（去重、保序）。
    pub tools: Vec<String>,
    /// 被丢弃的原始名字（去重、保序）；安装响应据此回 `dropped_tools`。
    pub dropped: Vec<String>,
    /// 输入非空、映射后为空：调用方应写空 allow（= 全部工具）并告警。
    pub fallback_all: bool,
}

/// 安装路径：目录 → 当前 registry 名（严格）。
///
/// 未知名字丢弃；`agent_output` → `publish_artifact`。
#[must_use]
pub fn map_catalog_tools(raw: &[String]) -> ToolMap {
    map_tools(raw, false)
}

/// 存量行修复：只改已知旧名（宽松）。
///
/// - 已知旧名 → 映射 / 丢弃；
/// - 其它名字（含用户配置的 `mcp__…`）原样保留；
/// - 结果为空而输入非空 → [`ToolMap::fallback_all`]。
#[must_use]
pub fn repair_tools(raw: &[String]) -> ToolMap {
    map_tools(raw, true)
}

fn map_tools(raw: &[String], preserve_unknown: bool) -> ToolMap {
    let had_any = raw.iter().any(|name| !name.trim().is_empty());
    let mut tools = Vec::new();
    let mut dropped = Vec::new();

    for name in raw {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if let Some((_, mapped)) = LEGACY_TOOL_ALIASES
            .iter()
            .find(|(legacy, _)| *legacy == name)
        {
            push_unique(&mut tools, mapped);
        } else if LEGACY_UNMAPPED_TOOLS.contains(&name) {
            push_unique(&mut dropped, name);
        } else if preserve_unknown || KNOWN_TOOL_NAMES.contains(&name) {
            push_unique(&mut tools, name);
        } else {
            push_unique(&mut dropped, name);
        }
    }

    ToolMap {
        fallback_all: had_any && tools.is_empty(),
        tools,
        dropped,
    }
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|existing| existing == value) {
        list.push(value.to_owned());
    }
}

/// 这个名字是不是**已知旧名**（有映射或明确不映射）。测试与文档用。
#[must_use]
pub fn is_legacy_tool_name(name: &str) -> bool {
    LEGACY_TOOL_ALIASES
        .iter()
        .any(|(legacy, _)| *legacy == name)
        || LEGACY_UNMAPPED_TOOLS.contains(&name)
}

/// 启动时的一次性修复结果（幂等：没有旧名时 `updated == 0`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BotToolsRepair {
    /// 扫描了多少行活 bot。
    pub scanned: usize,
    /// 实际写回的 bot 数。
    pub updated: usize,
    /// 被丢弃的旧名总数（按 bot 内的 name 计）。
    pub dropped: usize,
    /// 因为映射后为空而清空 allow（= 全量）的 bot 数。
    pub fallback_all: usize,
}

/// 单次扫描上限。每个用户的 bot 上限是 20（见 `bots_service`），1 万行足够覆盖
/// 正常部署；超出部分不修也不影响服务（只是旧名继续不生效）。
pub const REPAIR_SCAN_LIMIT: usize = 10_000;

/// 修所有活 bot 的 `tools_allow`：旧名映射 / 丢弃，映射后为空则清空（全量）。
///
/// 幂等：`repair_tools` 对已经是新名的列表返回原列表，不会写库。启动时调用一次
/// （见 `apps/server/src/main.rs`），失败只告警、不拦启动。
pub async fn repair_installed_bots(state: &AppState) -> Result<BotToolsRepair, BotStoreError> {
    let bots = state.stores.bots.list_all_bots(REPAIR_SCAN_LIMIT).await?;
    let mut report = BotToolsRepair {
        scanned: bots.len(),
        ..BotToolsRepair::default()
    };
    for mut bot in bots {
        let mapped = repair_tools(&bot.tools_allow);
        if mapped.tools == bot.tools_allow {
            continue;
        }
        if mapped.fallback_all {
            report.fallback_all += 1;
            tracing::warn!(
                bot_id = %bot.id,
                old = ?bot.tools_allow,
                "旧工具名全部无法映射：清空 tools_allow（= 全部工具）"
            );
        }
        tracing::info!(
            bot_id = %bot.id,
            name = %bot.name,
            old = ?bot.tools_allow,
            new = ?mapped.tools,
            dropped = ?mapped.dropped,
            "修复 Bot 的旧工具名"
        );
        bot.tools_allow = mapped.tools;
        // 修复是系统维护：审计行记为 `system`，不是任何用户手改。
        state.stores.bots.update_bot(bot, SYSTEM_CREATOR).await?;
        report.updated += 1;
        report.dropped += mapped.dropped.len();
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use roostbot_store::{ApprovalMode, BotStatus, ROLE_ANALYST};

    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn known_names_are_unique_and_counted() {
        let mut seen = std::collections::HashSet::new();
        for name in KNOWN_TOOL_NAMES {
            assert!(seen.insert(*name), "工具名重复: {name}");
        }
        assert_eq!(KNOWN_TOOL_NAMES.len(), 65, "全量工具面是 65 个");
    }

    #[test]
    fn catalog_legacy_names_map_to_the_current_surface() {
        let raw = strings(&[
            "get_quote",
            "get_daily_prices",
            "get_company_overview",
            "get_market_movers",
            "WebSearch",
            "WebFetch",
            "agent_output",
        ]);
        let mapped = map_catalog_tools(&raw);
        assert_eq!(
            mapped.tools,
            strings(&[
                "get_quote",
                "get_daily_prices",
                "get_company_overview",
                "web_search",
                "web_fetch",
                "publish_artifact"
            ])
        );
        assert_eq!(mapped.dropped, strings(&["get_market_movers"]));
        assert!(!mapped.fallback_all);
        assert!(
            mapped
                .tools
                .iter()
                .all(|name| KNOWN_TOOL_NAMES.contains(&name.as_str()))
        );
    }

    #[test]
    fn unknown_catalog_names_are_dropped() {
        let mapped = map_catalog_tools(&strings(&["read_file", "no_such_tool"]));
        assert_eq!(mapped.tools, strings(&["read_file"]));
        assert_eq!(mapped.dropped, strings(&["no_such_tool"]));
    }

    #[test]
    fn an_all_unknown_catalog_list_falls_back_to_everything() {
        let mapped = map_catalog_tools(&strings(&["get_market_movers", "no_such_tool"]));
        assert!(mapped.tools.is_empty());
        assert!(mapped.fallback_all);
        assert_eq!(
            mapped.dropped,
            strings(&["get_market_movers", "no_such_tool"])
        );
    }

    #[test]
    fn empty_catalog_list_is_not_a_fallback() {
        let mapped = map_catalog_tools(&[]);
        assert!(mapped.tools.is_empty());
        assert!(!mapped.fallback_all, "本来就没有限制，没有要兜底的");
    }

    #[test]
    fn repair_preserves_non_legacy_names() {
        // 用户自己配置的 MCP direct 工具 / 新工具名不能被一次修复清掉。
        let mapped = repair_tools(&strings(&[
            "mcp__filesystem__read",
            "read_file",
            "agent_output",
            "WebSearch",
        ]));
        assert_eq!(
            mapped.tools,
            strings(&[
                "mcp__filesystem__read",
                "read_file",
                "publish_artifact",
                "web_search"
            ])
        );
        assert!(mapped.dropped.is_empty());
    }

    #[test]
    fn repair_of_only_unmappable_names_falls_back_to_everything() {
        let mapped = repair_tools(&strings(&["get_market_movers", "get_market_movers"]));
        assert!(mapped.tools.is_empty());
        assert!(mapped.fallback_all);
    }

    #[test]
    fn repair_is_idempotent_on_the_new_surface() {
        let raw = strings(&["get_quote", "get_daily_prices", "publish_artifact"]);
        let mapped = repair_tools(&raw);
        assert_eq!(mapped.tools, raw);
        assert!(mapped.dropped.is_empty());
    }

    #[test]
    fn legacy_identity_names_are_recognized() {
        for name in ["get_quote", "get_daily_prices", "get_market_overview"] {
            assert!(is_legacy_tool_name(name), "{name} 是旧名");
        }
        assert!(!is_legacy_tool_name("read_file"));
    }

    /// 每个随二进制发布的模板：映射后非空且全部落在已知 registry 里。
    #[test]
    fn every_shipped_template_maps_onto_the_registry() {
        let catalog = crate::bot_market::Catalog::load().expect("内置目录必须合法");
        for bot in &catalog.bots {
            let mapped = map_catalog_tools(&bot.template.tools_allow);
            assert!(
                !mapped.tools.is_empty(),
                "模板 {} 映射后不应为空（会退化成全量）",
                bot.slug
            );
            assert!(!mapped.fallback_all, "模板 {} 不该走到全量兜底", bot.slug);
            for name in &mapped.tools {
                assert!(
                    KNOWN_TOOL_NAMES.contains(&name.as_str()),
                    "模板 {} 映射出了 registry 没有的工具 {name}",
                    bot.slug
                );
            }
        }
    }

    fn bot_with_tools(owner: &str, tools: Vec<String>) -> roostbot_store::NewBot {
        roostbot_store::NewBot {
            id: uuid::Uuid::now_v7(),
            user_id: owner.to_owned(),
            workspace_id: None,
            name: format!("bot-{}", uuid::Uuid::now_v7()),
            role: ROLE_ANALYST.to_owned(),
            runtime: "harness".to_owned(),
            persona: String::new(),
            avatar: serde_json::json!({}),
            provider: None,
            model: None,
            skills: Vec::new(),
            tools_allow: tools,
            tools_deny: Vec::new(),
            approval: ApprovalMode::Ask,
            memory_scopes: Vec::new(),
            status: BotStatus::Active,
            primary_thread_id: None,
            created_by: owner.to_owned(),
        }
    }

    fn state() -> AppState {
        use std::sync::Arc;

        use roostbot_core::{Env, Settings};

        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            data_dir: std::env::temp_dir()
                .join(format!("roostbot-bot-tools-{}", uuid::Uuid::now_v7())),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            integrations: roostbot_core::IntegrationSettings::default(),
        };
        AppState::builder(settings, None)
            .with_catalog(Arc::new(crate::catalog::ModelCatalog::dev_echo()))
            .build()
    }

    #[tokio::test]
    async fn repair_rewrites_legacy_rows_and_is_idempotent() {
        let state = state();
        let old = state
            .stores
            .bots
            .create_bot(bot_with_tools(
                "user-a",
                strings(&["get_quote", "WebSearch", "agent_output"]),
            ))
            .await
            .expect("建 bot");
        let clean = state
            .stores
            .bots
            .create_bot(bot_with_tools("user-a", strings(&["read_file"])))
            .await
            .expect("建 bot");
        let fallback = state
            .stores
            .bots
            .create_bot(bot_with_tools("user-b", strings(&["get_market_movers"])))
            .await
            .expect("建 bot");

        let report = repair_installed_bots(&state).await.expect("修复");
        assert_eq!(report.scanned, 3);
        assert_eq!(report.updated, 2, "只有带旧名的两行被写回");
        assert_eq!(report.dropped, 1);
        assert_eq!(report.fallback_all, 1);

        let old = state.stores.bots.get_bot(old.id).await.unwrap().unwrap();
        assert_eq!(
            old.tools_allow,
            strings(&["get_quote", "web_search", "publish_artifact"])
        );
        let clean = state.stores.bots.get_bot(clean.id).await.unwrap().unwrap();
        assert_eq!(clean.tools_allow, strings(&["read_file"]));
        let fallback = state
            .stores
            .bots
            .get_bot(fallback.id)
            .await
            .unwrap()
            .unwrap();
        assert!(fallback.tools_allow.is_empty(), "无映射 = 全量");

        let second = repair_installed_bots(&state).await.expect("再修一次");
        assert_eq!(second.updated, 0, "第二次没有要改的行");
    }
}
