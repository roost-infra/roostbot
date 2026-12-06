//! 领域基座：标识符、错误、时钟、配置、哈希。
//!
//! 这一层**不做 I/O**，也不依赖 axum / sqlx / tokio。所有上层 crate 都可以依赖它，
//! 它不依赖任何上层 —— 这是 workspace 里唯一允许"所有人都依赖"的 crate。

pub mod action;
pub mod clock;
pub mod error;
pub mod flags;
pub mod hash;
pub mod id;
pub mod integrations;
pub mod mcp;
pub mod opaque;
pub mod page;
pub mod paths;
pub mod settings;
pub mod subagent;
pub mod text;
pub mod transport;
pub mod usage;

pub use action::ActionKind;
pub use clock::{Clock, SystemClock};
pub use error::{CoreError, CoreResult};
pub use id::{BotId, ComputerId, ItemId, RunId, ThreadId, TurnId, UserId, WorkspaceId};
pub use integrations::{
    CONSOLE_BASE_URL_ENV, DEFAULT_MARKETPLACE_FILE, Integrations, MARKETPLACE_FILE_ENV,
};
pub use opaque::ProviderOpaqueBlock;
pub use page::{Cursor, Page, PageRequest};
pub use settings::{Env, IntegrationSettings, ProviderSettings, Settings};
pub use subagent::{CheckpointWrite, SubAgentCheckpoint, SubAgentReport};
pub use usage::{ModelUsage, Usage};
