//! Postgres 访问层。
//!
//! 约定：
//! - 不使用 ORM，SQL 明文可见（迁移在 `migrations/`，查询在 `repo/`）；
//! - 不使用 `sqlx::query!` 宏，因此**构建不需要数据库**；类型映射走 `FromRow`；
//! - 每个仓储函数都写明它依赖的并发原语（CAS / SKIP LOCKED / 唯一索引）。

pub mod pool;
pub mod repo;

pub use pool::{DbError, connect, migrate};
pub use repo::approvals::{ApprovalRepo, ApprovalRow, NewApprovalRow};
pub use repo::artifacts::{
    AppendOutcome, ArtifactRepo, ArtifactRow, ArtifactUpdateRow, CommentMessageRow, CommentRow,
    GrantRow, LeftOutRow, NewArtifactRow, NewCommentRow, NewVersionRow, QueuedCommentRow,
    VersionRow,
};
pub use repo::automations::{
    AUTOMATION_FIRE_JOB, AutomationRepo, AutomationRow, AutomationUpdateRow, ExecutionRow,
    NewAutomationRow, NewExecutionRow,
};
pub use repo::billing::{
    NewRunSettlement, NewSandboxRun, RunSettlementRepo, RunSettlementRow, SandboxCloseIntentRow,
    SandboxRunRepo, SandboxRunRow, SettlementStatus,
};
pub use repo::bot_market::{BotMarketInstallRow, BotMarketRepo, NewBotMarketInstallRow};
pub use repo::bots::{BotRepo, BotRow, BotVersionRow, NewBotVersionRow};
pub use repo::chart_annotations::{ChartAnnotationRepo, ChartAnnotationRow, NewChartAnnotationRow};
pub use repo::command_jobs::{CommandJobRepo, CommandJobRow, NewCommandJobRow};
pub use repo::computers::{
    ComputerRepo, ComputerRow, NewComputerRow, PrimaryOutcome, SshKeyRow, SshPairingRow,
};
pub use repo::desktop_sessions::{DesktopSessionRepo, DesktopSessionRow, NewDesktopSessionRow};
pub use repo::dm::{DmContactRow, DmInviteRow, DmMessageRow, DmRepo, DmThreadRow};
pub use repo::inbox::{InboxRepo, InboxRow, NewInboxRow};
pub use repo::insights::{ClaimOutcome, InsightCompletion, InsightRepo, InsightRow};
pub use repo::integrations::{IntegrationAccountRow, IntegrationRepo, NewIntegrationAccountRow};
pub use repo::items::ItemRepo;
pub use repo::jobs::{Job, JobRepo};
pub use repo::knowledge::{
    KnowledgeLinkRow, KnowledgeNoteRow, KnowledgeRepo, KnowledgeVersionRow, NewKnowledgeNoteRow,
    NewKnowledgeVersionRow,
};
pub use repo::market::{LimitPoolDbRow, MarketCacheRow, MarketRepo, SentimentDbRow};
pub use repo::orders::{NewOrderAttemptRow, OrderAttemptRow, OrderListFilter, OrderRepo};
pub use repo::plugins::{
    ContentDeskRepo, ContentDeskRow, NewPluginRow, NewPluginSubagentRow, PagePluginRepo,
    PagePluginRow, PluginRepo, PluginRow, PluginSubagentRepo, PluginSubagentRow, PluginUpdateRow,
};
pub use repo::ptc_runs::{NewPtcRunRow, PtcRunOutcomeRow, PtcRunRepo, PtcRunRow};
pub use repo::reviews::{
    NewReviewCommentRow, NewReviewRow, ReviewCommentMessageRow, ReviewCommentRow, ReviewRepo,
    ReviewRow,
};
pub use repo::rooms::{RoomRepo, RoomRoundRow, RoomRow};
pub use repo::run_waits::{CLAIM_STALE_AFTER, NewRunWaitRow, RunWaitRepo, RunWaitRow};
pub use repo::runs::{
    INTERRUPTED_ERROR, ReapedRun, Run, RunRepo, RunStatusDb, interrupted_item, usage_json,
};
pub use repo::share_links::{NewShareLinkRow, ShareLinkRepo, ShareLinkRow, ShareLinkUpdateRow};
pub use repo::skills::{SkillRepo, SkillRow, SkillWrite};
pub use repo::thread_meta::{FeedbackRow, NewFeedbackRow, NewWakeupRow, ThreadMetaRepo, WakeupRow};
pub use repo::threads::{
    ForkResult, ForkSourceRow, RewindResult, ThreadCursor, ThreadRepo, ThreadRow,
};
pub use repo::user_center::{
    AvatarRepo, HoldingRepo, HoldingRow, PushDeviceRepo, PushDeviceRow, PushDeviceUpsertRow,
    ThreadEventRepo, ThreadEventRow, WatchlistItemRow, WatchlistRepo, WatchlistRow,
};
pub use repo::users::{
    ApiKeyRepo, ApiKeyRow, PreferencesRepo, TradingPermissionRepo, TradingPermissionRow, UserRepo,
    UserRow,
};
pub use repo::workspace_files::{
    FileGrantRow, FileUploadRow, NewFileUploadRow, NewWorkspaceFileRow, WorkspaceBackupStateRow,
    WorkspaceEventRow, WorkspaceFileRow, WorkspaceFilesRepo,
};
pub use repo::workspace_moves::{NewWorkspaceMove, WorkspaceMoveRepo, WorkspaceMoveRow};
pub use repo::workspace_tool_settings::{WorkspaceToolSettingsRepo, WorkspaceToolSettingsRow};
pub use repo::workspaces::{NewWorkspace, WorkspaceRepo, WorkspaceRow};
