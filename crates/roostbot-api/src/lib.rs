//! HTTP 面。
//!
//! 契约提醒：前端未动，所以**错误体必须是 `{"detail": …}`**，SSE 帧必须带 `id`，
//! 新建类接口在响应头回 `Content-Location`。这些都在 `error.rs` 与 `routes/` 里。

#![allow(
    // 这一层大量函数是 HTTP 协议/请求形状的直译（参数多、分支同形、按值收再转手），
    // pedantic 的"更函数式写法"提醒会把对照关系打散；逻辑类 lint 仍然生效。
    clippy::too_many_arguments,
    clippy::items_after_statements,
    clippy::similar_names,
    clippy::option_option,
    clippy::cast_possible_wrap,
    clippy::needless_pass_by_value,
    clippy::match_same_arms,
    clippy::wildcard_enum_match_arm,
    clippy::map_clone,
    clippy::unused_self,
    clippy::format_push_string,
    clippy::ref_option,
    clippy::case_sensitive_file_extension_comparisons,
    clippy::used_underscore_binding,
    clippy::many_single_char_names
)]

pub mod admission;
pub mod agent_tools;
pub mod approval_broker;
pub mod artifacts;
pub mod auth;
pub mod automations;
pub mod billing;
pub mod bot_admin_tools;
pub mod bot_market;
pub mod bot_resolver;
pub mod bot_tool_names;
pub mod bot_tools;
mod bots_service;
pub mod brokerages;
// 浏览器运行时：trait + 沙箱真实现 + 测试假实现（见 docs/design/browser.md）。
pub mod browser;
// 浏览器出口代理：把 `browser_policy` 的判定装进一条**真实网络路径**
// （沙箱 Chromium 的 `--proxy-server`），拒绝进审计（见文档 §4.3/§6）。
pub mod browser_egress;
// 浏览器帧的抓取 / 缓存 / latest-wins 合流：WS 帧流与 REST 截图共用一份缓存。
pub mod browser_frames;
// 浏览器导航历史：每个工作区的 URL 栈（back / forward / reload 由控制面算目标）。
pub mod browser_history;
// 浏览器帧流的上行输入：线上形状 → 校验 → MCP 工具调用（限流在这里）。
pub mod browser_input;
// 浏览器接管仲裁：ControlLease（人 / agent 谁在动页面）。
pub mod browser_lease;
// 浏览器出口判定：地址 → 允许/拒绝（判定表；强制走 `browser_egress`）。
pub mod browser_policy;
// 浏览器 MCP 端点配置：解析与校验（见 docs/design/browser.md §5）。
pub mod browser_mcp;
// 浏览器帧流的短期签名票据与线上消息（WS 路由用）。
pub mod browser_stream;
// 浏览器 MCP 的 `tools/list` 快照同步（注册后工具才会出现在 direct 面）。
pub mod browser_snapshot;
pub mod cancels;
pub mod catalog;
pub mod chart_tools;
// Coding 领域（issue #181）：GitHub 连接 + PR / diff / review 评论适配。
pub mod coding;
pub mod command_jobs;
pub mod computers;
pub mod contract;
mod conversation;
pub mod demo_model;
pub mod desktop;
pub mod error;
pub mod frame_bus;
pub mod gateway;
pub mod hitl;
mod images;
pub mod inbox;
pub mod integrations;
pub mod investing_profile;
pub mod knowledge_frontmatter;
pub mod knowledge_index;
pub mod market;
pub mod market_extra_tools;
pub mod market_tools;
pub mod market_watch_middleware;
pub mod mcp_args;
pub mod mcp_direct;
pub mod mcp_oauth;
pub mod mcp_overlay;
pub mod mcp_presets;
pub mod mcp_sidecar;
pub mod mcp_stdio_bridge;
pub mod mcp_surface;
pub mod message_comments;
pub mod message_skills;
mod model_factory;
pub mod news_chain;
pub mod packs;
pub mod platform_skills;
pub mod plugin_catalog;
pub mod plugin_fanout;
// 插件在用户沙箱里的落地（ADR 0054）：stage → install → start → discovery。
pub mod plugin_sandbox;
// URL 安装的来源下载（issue #255）：SSRF 闸门 + 可注入下载器（契约测试离网）。
pub mod plugin_source;
pub mod plugins_package;
pub mod price_monitor;
pub mod ptc_runs;
pub mod ratelimit;
mod research_tools;
pub mod router;
pub mod routes;
pub mod run_lease;
pub mod run_waits;
pub mod runs;
pub mod runtime_context;
pub mod sandbox;
pub mod sec_fetch;
pub mod sec_tools;
pub mod secrets;
pub mod signing;
mod skill_catalog;
pub mod skills_fs;
pub mod skills_prompt;
mod skills_read;
pub mod skills_sync;
pub mod state;
pub mod stream_metrics;
pub mod subagent_roles;
pub mod subagent_spawner;
mod subagent_usage;
pub mod system_prompt;
pub mod telemetry_sampler;
pub mod thread_compaction;
pub mod thread_lifecycle;
pub mod thread_usage;
pub mod tier;
pub mod tool_results;
pub mod tool_surface;
pub mod turn;
pub mod vault;
pub mod workflow_runner;
pub mod workflow_service;
pub mod workspace_backup;
pub mod workspace_copy;
pub mod workspace_move;
pub mod workspace_names;

pub use admission::Admission;
pub use bot_resolver::{ModelChoice, choose_model, guarded_tools, memory_scopes, narrow_tools};
pub use browser::{BrowserCtx, BrowserError, BrowserRuntime, BrowserView, ControlRole};
pub use browser_history::{
    BrowserHistory, HistoryAction, HistoryError, HistoryState, NavigationTarget,
};
pub use browser_lease::{ControlKind, ControlLease, ControlState, TakeOutcome};
pub use catalog::{
    CatalogError, ModelCatalog, ModelEntry, ModelFactory, ModelRole, ModelView, ProviderEntry,
    ResolvedModel, RoleDefaults,
};
pub use demo_model::EchoModel;
pub use error::ApiError;
pub use mcp_surface::{BuiltinMcpCatalog, BuiltinMcpServer, McpOAuthConfig, VaultBlueprint};
pub use router::router;
pub use sec_fetch::{FetchedDocument, HttpSecFetcher, SecFetchError, SecFetcher};
pub use secrets::{SecretBox, SecretError, V1SecretBox, V2SecretBox, VAULT_KEY_ENV};
pub use skills_fs::SkillFs;
pub use skills_prompt::{content_hash, render_skills_prompt, skills_append};
pub use skills_sync::{
    SkillSyncReport, is_agent_installed, sync_workspace_skills, sync_workspace_skills_force,
};
pub use state::{AppState, AppStateBuilder, Stores};
