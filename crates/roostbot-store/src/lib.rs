//! 存储层：每个模块一个目录（`mod.rs` 放 trait 与领域类型，`memory.rs` / `pg.rs`
//! 是两套实现）。
//!
//! **`lib.rs` 只做模块声明、共享类型（[`StoreError`] / [`StoredThread`]）与
//! crate-root re-export**（保持 `roostbot_store::ThreadStore` 这类旧路径可用）。
//! 新模块只加一行 `pub mod`，不再挤这个文件。
//!
//! 线程侧的设计参考 Codex 的 `thread-store`：**存储中立的 trait** + 一层
//! **projection** 把"事实"（turn / item 行）装配成 UI 要的视图与模型要的消息。
//!
//! **items 是模型上下文的唯一真相**：run 内帧回放走 `FrameBus`（进程内，不落库；
//! `events` 表已由 0033 删除）；跨回合的历史必须走 items。

pub mod approval;
pub mod artifact;
pub mod automation;
pub mod blobs;
pub mod bot;
pub mod bot_market;
pub mod chart_annotation;
pub mod computer;
pub mod desktop;
pub mod inbox;
pub mod insight;
pub mod integration;
pub mod knowledge;
pub mod market;
pub mod mcp;
pub mod memory;
pub mod order;
pub mod plugin;
pub mod review;
pub mod share_link;
pub mod skill;
pub mod subagent;
pub mod thread;
pub mod thread_meta;
pub mod user;
pub mod user_center;
pub mod user_subagent;
pub mod workflow;
pub mod workspace;
pub mod workspace_files;

pub use approval::{
    Approval, ApprovalDecision, ApprovalStatus, ApprovalStore, ApprovalStoreError,
    MemoryApprovalStore, NewApproval, PgApprovalStore, rfc3339,
};
pub use artifact::{
    AnchorError, Artifact, ArtifactComment, ArtifactCommentMessage, ArtifactGrant, ArtifactOrigin,
    ArtifactPatch, ArtifactStore, ArtifactVersion, CommentAnchor, CommentDelivery, LeftOutFile,
    LeftOutReason, MemoryArtifactStore, NewArtifact, NewArtifactComment, PgArtifactStore,
};
pub use automation::{
    ABANDONED_AFTER, Automation, AutomationExecution, AutomationFireJob, AutomationPatch,
    AutomationStatus, AutomationStore, AutomationStoreError, ClaimedAutomation, CronError,
    CronSchedule, ExecutionStatus, ExecutionTrigger, MemoryAutomationStore, NewAutomation,
    NextRunUpdate, PgAutomationStore, ThreadStrategy, TriggerType, WAIT_CAP, local_date,
    next_run_in_timezone, parse_timezone, timezone_is_valid,
};
pub use blobs::{BlobError, BlobStore, LocalBlobStore};
pub use bot::{
    ApprovalMode, Bot, BotStatus, BotStore, BotStoreError, BotVersion, DEFAULT_MEMORY_SCOPES,
    DmContact, DmContactStatus, DmInvite, DmInviteStatus, DmMessage, DmThread, MemoryBotStore,
    NewBot, PgBotStore, ROLE_ANALYST, ROLE_CHIEF_OF_STAFF, Room, RoomRound, json_list, string_list,
};
pub use bot_market::{
    BotMarketInstall, BotMarketStore, MemoryBotMarketStore, NewBotMarketInstall, PgBotMarketStore,
};
pub use chart_annotation::{
    ChartAnnotation, ChartAnnotationStore, MemoryChartAnnotationStore, PgChartAnnotationStore,
};
pub use computer::{
    BoundWorkspace, ComputerKind, ComputerRecord, ComputerStatus, ComputerStore,
    ComputerStoreError, MemoryComputerStore, NewComputer, NewSshPairing, PgComputerStore,
    PrimaryOutcome, ResourceTier, SshClientKey, SshPairing, SshPairingStatus, StoredSshKey,
};
pub use desktop::{
    CONTROL_IDLE_TIMEOUT, DESKTOP_HISTORY_LIMIT, DesktopRole, DesktopSession, DesktopSessionStore,
    MemoryDesktopSessionStore, NewDesktopSession, PgDesktopSessionStore, TICKET_BYTES, TICKET_TTL,
};
pub use inbox::{
    InboxItem, InboxKind, InboxStatus, InboxStore, MemoryInboxStore, NewInboxItem, PgInboxStore,
};
pub use insight::{
    ClaimOutcome, GENERATION_STALE_SECS, InsightCompletion, InsightRecord, InsightStore,
    InsightStoreError, MemoryInsightStore, PgInsightStore, STATUS_COMPLETED, STATUS_FAILED,
    STATUS_GENERATING,
};
pub use integration::{
    IntegrationAccount, IntegrationStore, IntegrationStoreError, MemoryIntegrationStore,
    NewIntegrationAccount, PgIntegrationStore, UpstreamCooldown,
};
pub use knowledge::{
    KnowledgeLink, KnowledgeNote, KnowledgeStore, KnowledgeVersion, MemoryKnowledgeStore,
    PgKnowledgeStore,
};
pub use market::{
    DOWN_AFTER_FAILURES, LimitPoolRow, MarketCacheEntry, MarketHealth, MarketStore,
    MarketStoreError, MemoryMarketStore, PgMarketStore, SentimentRow, UpstreamFailure,
    UpstreamState,
};
pub use mcp::{
    BindingPreset, BindingSet, BindingSettings, BindingSource, BindingSplit, DiscoveryErrorKind,
    DiscoveryRecord, DiscoverySnapshot, DiscoveryStatus, MAX_SECRETS_PER_USER,
    MAX_SERVERS_PER_WORKSPACE, MAX_USER_SERVERS, McpPlacement, McpServer, McpServerDraft,
    McpServerKey, McpSnapshotStore, McpStore, McpStoreError, McpTool, McpToolExposureMode,
    McpTransport, McpVaultSecret, MemoryMcpSnapshotHandle, MemoryMcpSnapshotStore, MemoryMcpStore,
    MemoryUserMcpStore, PendingOAuthState, PgMcpSnapshotStore, PgMcpStore, PgUserMcpStore,
    ResolvedTool, SnapshotTool, SnapshotToolDraft, ToolBinding, ToolGroup, ToolKind, ToolSnapshot,
    UserMcpBinding, UserMcpServer, UserMcpServerDraft, UserMcpStore, UserVaultSecret,
    VaultSnapshot, classify_tool, resolve_tool, revokes_approval_rules, split_tools,
};
pub use memory::{DiskMemoryStore, MemoryLimits, MemoryStore};
pub use order::{MemoryOrderStore, OrderAttempt, OrderPage, OrderQuery, OrderStore, PgOrderStore};
pub use plugin::{
    ComponentKind, ContentDeskState, MAX_MANIFEST_BYTES, MAX_PACKAGE_BYTES, MAX_PACKAGE_FILES,
    MAX_PLUGINS_PER_USER, MAX_README_BYTES, MAX_UNPACKED_BYTES, ManifestError, MemoryPluginStore,
    NewPlugin, NewPluginSubagent, PLUGIN_NAME_PATTERN, PagePlugin, PagePluginPatch, PgPluginStore,
    Plugin, PluginComponent, PluginManifest, PluginStore, PluginStoreError, PluginSubagent,
    is_valid_plugin_name, is_valid_version,
};
pub use review::{
    CodeReview, CodeReviewComment, CodeReviewCommentMessage, CodeReviewStore, CommentSide,
    MemoryCodeReviewStore, NewCodeReview, NewCodeReviewComment, PgCodeReviewStore, ReviewStatus,
};
pub use share_link::{
    MemoryShareLinkStore, NewShareLink, PgShareLinkStore, SHARE_PERMISSION_READ, ShareLink,
    ShareLinkPatch, ShareLinkStore,
};
pub use skill::{
    DEFAULT_ENTRY_PATH, MAX_SKILL_BYTES, MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_ENTRY_BYTES,
    MAX_SKILL_FILE_BYTES, MAX_SKILL_FILES, MAX_SKILL_NAME_CHARS, MAX_SKILL_UPLOAD_BYTES,
    MAX_SKILLS_PER_SCOPE, MAX_SKILLS_TOTAL_BYTES, MemorySkillStore, NewSkill, PgSkillStore,
    SkillLimits, SkillPatch, SkillRecord, SkillStore, SkillStoreError, effective_files, tree_hash,
};
pub use subagent::{
    MAX_NAME_LEN, MemorySubAgentStore, NewSubAgent, PgSubAgentStore, SubAgentRecord,
    SubAgentStatus, SubAgentStore, SubAgentStoreError,
};
// `HistoryProjection` / `ProjectionPolicy` / `PROJECTION_WINDOW_ITEMS` 已搬到
// `roostbot-history`（H 面）：上下文投影是 harness 的判断，不是存储的职责。
pub use thread::{
    DeleteOutcome, ForkOutcome, INTERRUPTED_ITEM_MESSAGE, LatestRun, MemoryThreadStore, NewRunWait,
    PgThreadStore, ReapedRun, RetentionPolicy, RewindOutcome, RunWait, RunWaitStatus, ThreadCursor,
    ThreadEvent, ThreadStats, ThreadStore, ThreadSummary, TurnRun, TurnView, history_fingerprint,
};
pub use thread_meta::{
    Feedback, MemoryThreadMetaStore, NewFeedback, NewWakeup, PgThreadMetaStore, ThreadMetaStore,
    ThreadMetaStoreError, Wakeup, WakeupStatus,
};
pub use user::{
    ApiKeyRecord, MemoryUserStore, PgUserStore, TradingLevel, TradingPermissionRecord, UserRecord,
    UserStore,
};
pub use user_center::{
    HoldingPatch, HoldingRecord, MemoryUserCenterStore, NewHolding, NewPushDevice, NewThreadEvent,
    PgUserCenterStore, PushDeviceRecord, ThreadEventKind, ThreadEventRecord, UserCenterError,
    UserCenterStore, WatchlistItemRecord, WatchlistRecord,
};
pub use user_subagent::{
    MemoryUserSubAgentStore, PgUserSubAgentStore, UserSubAgent, UserSubAgentKind,
    UserSubAgentStore, UserSubAgentStoreError, UserSubAgentWrite,
};
pub use workflow::{
    MemoryWorkflowStore, NewWorkflowRun, PgWorkflowStore, WorkflowRecord, WorkflowRun,
    WorkflowRunStatus, WorkflowRunStep, WorkflowSource, WorkflowStore, WorkflowStoreError,
};
pub use workspace::{
    MemoryWorkspaceStore, NewWorkspaceMove, PgWorkspaceStore, WorkspaceMove, WorkspaceMovePhase,
    WorkspaceStore,
};
pub use workspace_files::{
    FileGrant, FileUpload, MemoryWorkspaceFilesStore, NewWorkspaceEvent, NewWorkspaceFile,
    PgWorkspaceFilesStore, UploadStatus, WorkspaceBackupState, WorkspaceEvent, WorkspaceFile,
    WorkspaceFilesStore,
};

use roostbot_core::{ThreadId, WorkspaceId};
use roostbot_protocol::{Item, Thread, Turn};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("线程不存在: {0}")]
    NotFound(ThreadId),
    #[error("工作区不存在: {0}")]
    WorkspaceNotFound(WorkspaceId),
    #[error("用户不存在")]
    UserNotFound,
    #[error("存储不可用: {0}")]
    Unavailable(String),
    #[error("并发冲突: {0}")]
    Conflict(String),
    #[error("制品不存在: {0}")]
    ArtifactNotFound(Uuid),
}

/// 一次加载出来的全部事实。
#[derive(Debug, Clone, Default)]
pub struct StoredThread {
    pub thread: Option<Thread>,
    pub turns: Vec<Turn>,
    pub items: Vec<Item>,
}
