//! 工具实现。
//!
//! 与循环分离的理由（对齐 Codex 的 `codex-rs/tools` 与
//! `core/src/tools/handlers/`）：循环只负责调度，工具是产品能力，
//! 增减工具不应该触碰调度代码。
//!
//! 目前有：多 agent 协作四件套（见 `subagent`）、回合计划（见 `plan`）、
//! 文件读写三件套（见 `fs`）、bot 与交棒四件套（见 `bots`）、按名字取技能正文
//! （见 `skills`），以及把多个后端挂成一棵树的 [`CompositeFs`]
//! （记忆 = 文件系统挂载点）。

pub mod agent;
pub mod ask_user;
pub mod bots;
pub mod chart;
pub mod code_exec;
pub mod exec;
pub mod fs;
pub mod knowledge_note;
pub mod plan;
pub mod research;
pub mod skills;
pub mod subagent;
pub mod tool_args;
pub mod widget;
pub mod workflow;

pub use agent::{
    AgentToolDeps, AgentToolError, AgentToolFamily, AgentToolGates, ArtifactService, DISABLED_ENV,
    KnowledgeService, ListKnowledgeNotes, ListRooms, PostToRoom, PublishArtifact,
    ReadKnowledgeNote, ReadRoom, RoomService, ScheduleWakeup, SearchKnowledgeBase, ThreadStatus,
    ThreadStatusService, WriteKnowledgeNote, parse_fire_at, with_agent_tools,
};
pub use ask_user::{AskUser, AskUserArgs};
pub use bots::{
    BotActor, BotCard, BotDelegator, BotDirectory, BotToolsDeps, CREATE_BOT_TOOL, CreateBot,
    DELEGATE_ACTION_KIND, DELEGATE_TOOL, DelegateToAnalyst, DelegatedTask, LIST_BOTS_TOOL,
    ListBots, NewAnalyst, REPORT_TO_TOOL, ReportTo, ThreadReporter, parent_scope, with_bot_tools,
};
pub use chart::{
    Annotation, CHART_ANNOTATION_TOOL_NAMES, ChartAnnotationError, ChartAnnotationService,
    ChartMutation, ChartSnapshot, DEFAULT_TIMEFRAME, DRAW_CHART_ANNOTATION_TOOL,
    DrawChartAnnotation, DrawChartAnnotationArgs, LineStyle, MANAGE_CHART_ANNOTATIONS_TOOL,
    ManageAction, ManageChartAnnotations, ManageChartAnnotationsArgs, MarkerPosition, MarkerShape,
    NewChartAnnotation, TIMEFRAMES, TimePricePoint, chart_annotation_tools, make_chart_id,
    with_chart_annotation_tools,
};
pub use code_exec::{
    Artifact, ArtifactChange, Capability, CapabilitySet, CodeExecError, DEFAULT_TIMEOUT_S,
    ExecuteCode, ExecuteCodeArgs, LOCAL_FILE_TOOLS, MAX_CODE_BYTES, MAX_RPC_CALLS, MAX_TIMEOUT_S,
    MemoryPtcRunStore, NewPtcRun, OUTPUT_LIMIT as CODE_OUTPUT_LIMIT, PUBLIC_BASE_URL_ENV,
    PtcRunOutcome, PtcRunStore, PtcStatus, RPC_BODY_LIMIT, RPC_PATH, RpcBridge, RpcDispatch,
    RpcRejection, RpcRequest, RpcSession, RpcTransport, StoredPtcRun,
    TOOL_NAME as EXECUTE_CODE_TOOL, build_env, code_argv, join_public_url, register_rpc_session,
    render_sdk, rpc_error, rpc_session, rpc_session_count, sitecustomize_source,
    start_remote_bridge, start_rpc_bridge, surface_has_execute_code, unregister_rpc_session,
    with_execute_code,
};
pub use exec::{
    CommandJob, CommandJobId, CommandJobStore, CommandOutcome, CommandStatus, DEFAULT_TIMEOUT_MS,
    DEFAULT_WAIT_SECS, MAX_TIMEOUT_MS, MemoryCommandJobStore, NewCommandJob, OUTPUT_LIMIT,
    RunCommand, RunCommandArgs, TAIL_LIMIT, TOOL_NAME, WAIT_ENV, WORKSPACE_MOUNT, shell_argv,
    wait_from_env,
};
pub use fs::{
    AGENTS_ROOT, CompositeFs, DirEntry, EditFile, EditFileArgs, EditResult, EntryKind, FileSystem,
    FsLimits, Grep, GrepArgs, GrepMatch, GrepResult, ListDir, ListDirResult, LocalFs,
    MAX_GREP_MATCHES, Mount, PLATFORM_SKILLS_MANIFEST, ReadFile, ReadFileResult, RemoveOutcome,
    SKILLS_PREFIX, SandboxFs, USER_MEMORY_PREFIX, Usage, WORKSPACE_MEMORY_PREFIX, WriteFile,
    fs_tools, is_platform_skill_locked, is_within_workspace,
};
pub use knowledge_note::{NOTE_TYPES, compose_note, note_type_for_path};
pub use plan::{PlanState, UpdatePlan};
pub use research::{
    DEFAULT_HISTORY_LIMIT, DEFAULT_KNOWLEDGE_LIMIT, DEFAULT_NEWS_LIMIT, DEFAULT_PROVIDER_TIMEOUT,
    DEFAULT_RESEARCH_TIMEOUT, DEFAULT_WEB_RESULTS, HistoryEntry, HistoryKind, HistoryQuery,
    KNOWLEDGE_SEARCH_TOOL, KnowledgeHit, KnowledgeSearch, KnowledgeSearchArgs,
    KnowledgeSearchService, MAX_HISTORY_LIMIT, MAX_KNOWLEDGE_LIMIT, MAX_KNOWLEDGE_SNIPPET_CHARS,
    MAX_NEWS_LIMIT, MAX_NEWS_SUMMARY_CHARS, MAX_PROVIDER_NAME_CHARS, MAX_SNIPPET_CHARS,
    MAX_TITLE_CHARS, MAX_WEB_RESULTS, NEWS_TOOL, News, NewsFeed, NewsItem, NewsQuery, NewsService,
    NewsToolArgs, PORTFOLIO_TOOL, Portfolio, PortfolioArgs, PortfolioHolding, PortfolioService,
    ResearchActor, ResearchError, ResearchToolsDeps, WEB_SEARCH_TOOL, WORKSPACE_HISTORY_TOOL,
    WebSearch, WebSearchArgs, WebSearchHit, WebSearchProvider, WebSearchReply, WebSearchResult,
    WebSearchService, WorkspaceHistory, WorkspaceHistoryArgs, WorkspaceHistoryService,
    with_research_tools,
};
pub use skills::{
    LOAD_SKILL_TOOL, LoadSkill, LoadSkillArgs, SkillCatalog, SkillDocument, SkillSource,
    SkillToolsDeps, with_skill_tools,
};
pub use subagent::{
    CloseAgent, ReadAgentReport, ResumeAgent, SendMessage, SpawnAgent, UpdateAgent, WaitAgent,
    subagent_tools, subagent_tools_with_roles,
};
pub use tool_args::{
    INVALID_TOOL_ARGUMENTS, SchemaCache, TOOL_SCHEMA_INVALID, ToolArgumentError, global_cache,
    validate_args,
};
pub use widget::{
    GET_PREVIEW_URL_TOOL, GetPreviewUrl, GetPreviewUrlArgs, HTML_WIDGET_ARTIFACT,
    MAX_WIDGET_DATA_BYTES, MAX_WIDGET_HTML_BYTES, PREVIEW_URL_ARTIFACT, PreviewService, PreviewUrl,
    SHOW_WIDGET_TOOL, ShowWidget, ShowWidgetArgs, WIDGET_TOOL_NAMES, WidgetToolDeps,
    with_widget_tools,
};
pub use workflow::{
    CREATE_WORKFLOW_TOOL, CreateWorkflow, CreateWorkflowArgs, DELETE_WORKFLOW_TOOL, DeleteWorkflow,
    DeleteWorkflowArgs, LIST_WORKFLOWS_TOOL, ListWorkflows, ListWorkflowsArgs, RUN_WORKFLOW_TOOL,
    RunWorkflow, RunWorkflowArgs, UPDATE_WORKFLOW_TOOL, UpdateWorkflow, UpdateWorkflowArgs,
    with_workflow_tools,
};

use std::sync::Arc;

use roostbot_agent::ToolRegistry;

/// 把多 agent 协作工具注册进一个 registry。
#[must_use]
pub fn with_subagent_tools(
    registry: ToolRegistry,
    hub: Arc<roostbot_agent::SubAgentHub>,
) -> ToolRegistry {
    with_subagent_tools_and_roles(registry, hub, "")
}

/// 同 [`with_subagent_tools`]，但把**可用角色清单**写进 `spawn_agent` 的描述。
///
/// 角色目录是宿主（`roostbot-api`）的配置，工具层不认识它；所以由调用方把已经
/// 渲染好的一行文字传进来（`subagent_roles::describe_for_tool`）。这样模型才知道
/// `agent_type` 能填什么，而不是靠猜（issue #190 第 4 条）。
#[must_use]
pub fn with_subagent_tools_and_roles(
    registry: ToolRegistry,
    hub: Arc<roostbot_agent::SubAgentHub>,
    roles: &str,
) -> ToolRegistry {
    for tool in subagent::subagent_tools_with_roles(hub, roles) {
        registry.register(tool);
    }
    registry
}

/// 把文件读写工具注册进一个 registry。
///
/// `fs` 是 [`FileSystem`] 的实现：本地用 [`LocalFs`]，将来接容器只需换实现。
#[must_use]
pub fn with_fs_tools(registry: ToolRegistry, fs: Arc<dyn FileSystem>) -> ToolRegistry {
    for tool in fs_tools(fs) {
        registry.register(tool);
    }
    registry
}
